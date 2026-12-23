//! Colors, checks and line breaks for the languages the text field can show.

use std::ops::Range;

use roxmltree::{Document, ParsingOptions};

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Syntax {
    Sql,
    Json,
    /// XML and HTML.
    Markup,
    Script,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Token {
    Keyword,
    Str,
    Number,
    Comment,
}

/// What is wrong with a text, and where.
#[derive(Debug, PartialEq)]
pub struct Problem {
    pub at: usize,
    pub text: String,
}

type Tokens = Vec<(Range<usize>, Token)>;

/// Rough lexers. They only have to be good enough for colors.
pub fn tokenize(syntax: Syntax, text: &str) -> Tokens {
    match syntax {
        Syntax::Sql => sql(text),
        Syntax::Json => json(text),
        Syntax::Markup => markup(text),
        Syntax::Script => script(text),
    }
}

/// The end of a string that starts at `start` with its quote. It ends with the line if `one_line`.
fn string_end(bytes: &[u8], start: usize, one_line: bool) -> usize {
    let mut ix = start + 1;
    while ix < bytes.len() {
        match bytes[ix] {
            b'\\' => ix += 1,
            b'\n' if one_line => return ix,
            byte if byte == bytes[start] => return ix + 1,
            _ => {}
        }
        ix += 1;
    }
    // An escape at the very end jumps over it.
    bytes.len()
}

fn word_end(bytes: &[u8], start: usize, more: &[u8]) -> usize {
    let part = |byte: &u8| byte.is_ascii_alphanumeric() || more.contains(byte) || !byte.is_ascii();
    start + bytes[start..].iter().take_while(|byte| part(byte)).count()
}

fn json(text: &str) -> Tokens {
    let bytes = text.as_bytes();
    let (mut tokens, mut ix) = (vec![], 0);
    while ix < bytes.len() {
        let start = ix;
        let token = match bytes[ix] {
            b'"' => {
                ix = string_end(bytes, ix, true);
                let next = bytes[ix..].iter().find(|byte| !byte.is_ascii_whitespace());
                if next == Some(&b':') { Token::Keyword } else { Token::Str }
            }
            b'-' | b'0'..=b'9' | b'a'..=b'z' => {
                ix = word_end(bytes, ix + 1, b".+-");
                Token::Number
            }
            _ => {
                ix += 1;
                continue;
            }
        };
        tokens.push((start..ix, token));
    }
    tokens
}

const SCRIPT_WORDS: &str = " async await break case catch class const continue debugger default \
delete do else export extends false finally for from function get if import in instanceof let new \
null of return set static super switch this throw true try typeof undefined var void while yield ";

fn script(text: &str) -> Tokens {
    let bytes = text.as_bytes();
    let (mut tokens, mut ix) = (vec![], 0);
    while ix < bytes.len() {
        let start = ix;
        let next = bytes.get(ix + 1);
        let token = match bytes[ix] {
            b'/' if next == Some(&b'/') => {
                ix = text[ix..].find('\n').map_or(bytes.len(), |n| ix + n);
                Token::Comment
            }
            b'/' if next == Some(&b'*') => {
                ix = text[ix + 2..].find("*/").map_or(bytes.len(), |n| ix + n + 4);
                Token::Comment
            }
            quote @ (b'"' | b'\'' | b'`') => {
                ix = string_end(bytes, ix, quote != b'`');
                Token::Str
            }
            b'0'..=b'9' => {
                ix = word_end(bytes, ix, b"._");
                Token::Number
            }
            byte if byte.is_ascii_alphabetic() || b"_$".contains(&byte) || !byte.is_ascii() => {
                ix = word_end(bytes, ix, b"_$");
                if !SCRIPT_WORDS.contains(&format!(" {} ", &text[start..ix])) {
                    continue;
                }
                Token::Keyword
            }
            _ => {
                ix += 1;
                continue;
            }
        };
        tokens.push((start..ix, token));
    }
    tokens
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Piece {
    Text,
    CData,
    Open,
    Close,
    Empty,
    /// Comments, instructions and the document type.
    Other,
}

/// Splits XML, or HTML where the content of scripts and styles is plain text.
fn pieces(text: &str, html: bool) -> Vec<(Range<usize>, Piece)> {
    let bytes = text.as_bytes();
    let until = |from: usize, end: &str| {
        text.get(from..).and_then(|rest| rest.find(end)).map_or(text.len(), |n| from + n + end.len())
    };
    let (mut pieces, mut ix) = (vec![], 0);
    while ix < bytes.len() {
        let start = ix;
        let rest = &text[ix..];
        let piece = if rest.starts_with("<!--") {
            ix = until(ix + 4, "-->");
            Piece::Other
        } else if rest.starts_with("<![CDATA[") {
            ix = until(ix + 9, "]]>");
            Piece::CData
        } else if rest.starts_with("<?") {
            ix = until(ix + 2, "?>");
            Piece::Other
        } else if rest.starts_with("<!") {
            // The document type can hold declarations in brackets.
            let (end, open) = (until(ix, ">"), rest.find('['));
            ix = if open.is_some_and(|open| ix + open < end) { until(until(ix, "]"), ">") } else { end };
            Piece::Other
        } else if is_tag(rest) {
            ix += 1;
            while ix < bytes.len() && bytes[ix] != b'>' {
                ix = match bytes[ix] {
                    quote @ (b'"' | b'\'') => {
                        let end = bytes[ix + 1..].iter().position(|byte| *byte == quote);
                        end.map_or(bytes.len(), |n| ix + n + 2)
                    }
                    _ => ix + 1,
                };
            }
            ix = (ix + 1).min(bytes.len());
            match () {
                _ if rest.starts_with("</") => Piece::Close,
                _ if text[start..ix].ends_with("/>") => Piece::Empty,
                _ => Piece::Open,
            }
        } else {
            ix += 1;
            while ix < bytes.len() && !(bytes[ix] == b'<' && is_markup(&text[ix..])) {
                ix += 1;
            }
            Piece::Text
        };
        pieces.push((start..ix, piece));
        if html && piece == Piece::Open {
            let name = &text[start + 1..word_end(bytes, start + 1, b"")];
            if name.eq_ignore_ascii_case("script") || name.eq_ignore_ascii_case("style") {
                let closes = |at: &usize| {
                    let after = text.as_bytes().get(at + 2..at + 2 + name.len());
                    after.is_some_and(|after| after.eq_ignore_ascii_case(name.as_bytes()))
                };
                let mut ends = text[ix..].match_indices("</").map(|(n, _)| ix + n);
                let end = ends.find(closes).unwrap_or(text.len());
                if end > ix {
                    pieces.push((ix..end, Piece::Text));
                    ix = end;
                }
            }
        }
    }
    pieces
}

fn is_tag(text: &str) -> bool {
    let name = text.strip_prefix("</").or_else(|| text.strip_prefix('<'));
    name.and_then(|name| name.chars().next()).is_some_and(|c| c.is_alphabetic() || c == '_')
}

fn is_markup(text: &str) -> bool {
    text.starts_with("<!") || text.starts_with("<?") || is_tag(text)
}

fn markup(text: &str) -> Tokens {
    let bytes = text.as_bytes();
    let mut tokens = vec![];
    for (range, piece) in pieces(text, true) {
        match piece {
            Piece::Text => {}
            Piece::CData => tokens.push((range, Token::Str)),
            Piece::Other => tokens.push((range, Token::Comment)),
            Piece::Open | Piece::Close | Piece::Empty => {
                let name = range.start + if piece == Piece::Close { 2 } else { 1 };
                let mut ix = word_end(bytes, name, b"_-:.").min(range.end);
                tokens.push((range.start..ix, Token::Keyword));
                while ix < range.end {
                    let start = ix;
                    let token = match bytes[ix] {
                        quote @ (b'"' | b'\'') => {
                            let end = bytes[ix + 1..range.end].iter().position(|byte| *byte == quote);
                            ix = end.map_or(range.end, |n| ix + n + 2);
                            Token::Str
                        }
                        b'>' | b'/' => {
                            ix += 1;
                            Token::Keyword
                        }
                        byte if byte.is_ascii_whitespace() || byte == b'=' => {
                            ix += 1;
                            continue;
                        }
                        _ => {
                            ix = word_end(bytes, ix + 1, b"_-:.@").min(range.end);
                            Token::Number
                        }
                    };
                    tokens.push((start..ix, token));
                }
            }
        }
    }
    tokens
}

pub fn check_json(text: &str) -> Option<Problem> {
    let err = serde_json::from_str::<serde::de::IgnoredAny>(text).err()?;
    let (line, column) = (err.line(), err.column());
    let start = text.split_inclusive('\n').take(line.saturating_sub(1)).map(str::len).sum::<usize>();
    // The column counts bytes, and can point into a character.
    let mut at = (start + column.saturating_sub(1)).min(text.len());
    while !text.is_char_boundary(at) {
        at -= 1;
    }
    let what = err.to_string();
    let what = what.rsplit_once(" at line ").map_or(&*what, |(what, _)| what);
    Some(Problem { at, text: format!("Line {line}, column {column}: {what}") })
}

fn parse_xml(text: &str) -> Result<Document<'_>, roxmltree::Error> {
    Document::parse_with_options(text, ParsingOptions { allow_dtd: true, ..Default::default() })
}

pub fn check_xml(text: &str) -> Option<Problem> {
    let err = parse_xml(text).err()?;
    let pos = err.pos();
    let mut lines = text.split_inclusive('\n');
    let start: usize = lines.by_ref().take(pos.row as usize - 1).map(str::len).sum();
    let line = lines.next().unwrap_or_default();
    let column = line.char_indices().nth(pos.col as usize - 1).map_or(line.len(), |(ix, _)| ix);
    let (place, what) = (format!(" at {pos}"), err.to_string());
    let what = what.strip_suffix(&*place).unwrap_or(&what);
    Some(Problem { at: start + column, text: format!("Line {}, column {}: {what}", pos.row, pos.col) })
}

/// XML with a line for each tag. None if it is not valid, or if line breaks could change what it
/// says because text and tags are mixed.
pub fn pretty_xml(text: &str) -> Option<String> {
    let document = parse_xml(text).ok()?;
    let says = |node: &roxmltree::Node| {
        node.is_text() && node.text().is_some_and(|text| !text.trim().is_empty())
    };
    let mixed = document.descendants().any(|node| {
        node.children().any(|child| says(&child)) && node.children().any(|child| !child.is_text())
    });
    if mixed {
        return None;
    }
    let pieces = pieces(text.trim_start_matches('\u{feff}'), false);
    let text = text.trim_start_matches('\u{feff}');
    let (mut out, mut depth, mut last) = (String::with_capacity(text.len() * 2), 0usize, Piece::Other);
    for (ix, (range, piece)) in pieces.iter().enumerate() {
        let (piece, content) = (*piece, &text[range.clone()]);
        if piece == Piece::Text && content.trim().is_empty() {
            let before = ix.checked_sub(1).map(|ix| pieces[ix].1);
            let after = pieces.get(ix + 1).map(|(_, piece)| *piece);
            // Spaces that are all of an element, or next to other text, can matter.
            let alone = before == Some(Piece::Open) && after == Some(Piece::Close);
            if !alone && before != Some(Piece::CData) && after != Some(Piece::CData) {
                continue;
            }
        }
        if piece == Piece::Close {
            depth = depth.saturating_sub(1);
        }
        let inline = match piece {
            Piece::Text | Piece::CData => true,
            Piece::Close => matches!(last, Piece::Open | Piece::Text | Piece::CData),
            _ => out.is_empty(),
        };
        if !inline {
            out.push('\n');
            out.extend(std::iter::repeat_n("  ", depth));
        }
        out.push_str(content);
        if piece == Piece::Open {
            depth += 1;
        }
        last = piece;
    }
    Some(out)
}

const KEYWORDS: &str = " add all allow alter analyze and any array as asc attach batch begin between by \
cascade case cast check clustering column commit constraint create cross database default delete \
desc describe detach distinct drop else end engine exists explain extract false filter final \
first following for foreign format from full function global grant group having if ilike in index \
inner insert intersect interval into is join key keyspace last lateral left like limit \
materialized merge natural not null nulls offset on optimize or order outer over partition \
preceding prewhere primary recursive references rename replace replication returning revoke right \
role rollback row rows sample schema select set settings show static system table temporary then \
to token trigger true truncate ttl type union unique unlogged update use using values view when \
where window with ";

/// Shared by SQL and CQL.
fn sql(text: &str) -> Vec<(Range<usize>, Token)> {
    let bytes = text.as_bytes();
    let mut tokens = vec![];
    let mut ix = 0;
    while ix < bytes.len() {
        let start = ix;
        let token = match bytes[ix] {
            b'-' if bytes.get(ix + 1) == Some(&b'-') => {
                ix = text[ix..].find('\n').map_or(bytes.len(), |n| ix + n);
                Some(Token::Comment)
            }
            b'/' if bytes.get(ix + 1) == Some(&b'*') => {
                ix = text[ix + 2..].find("*/").map_or(bytes.len(), |n| ix + n + 4);
                Some(Token::Comment)
            }
            b'\'' => {
                ix = text[ix + 1..].find('\'').map_or(bytes.len(), |n| ix + n + 2);
                Some(Token::Str)
            }
            b'"' => {
                ix = text[ix + 1..].find('"').map_or(bytes.len(), |n| ix + n + 2);
                None
            }
            b'0'..=b'9' => {
                while ix < bytes.len() && (bytes[ix].is_ascii_alphanumeric() || bytes[ix] == b'.') {
                    ix += 1;
                }
                Some(Token::Number)
            }
            b if b.is_ascii_alphabetic() || b == b'_' => {
                while ix < bytes.len() && (bytes[ix].is_ascii_alphanumeric() || bytes[ix] == b'_') {
                    ix += 1;
                }
                let word = format!(" {} ", text[start..ix].to_ascii_lowercase());
                KEYWORDS.contains(&word).then_some(Token::Keyword)
            }
            _ => {
                ix += text[ix..].chars().next().map_or(1, char::len_utf8);
                None
            }
        };
        if let Some(token) = token {
            tokens.push((start..ix, token));
        }
    }
    tokens
}
