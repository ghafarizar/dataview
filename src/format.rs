//! Lays out SQL and CQL. Only spaces, line breaks and the case of keywords may change.

use std::ops::Range;

use anyhow::{Result, bail, ensure};

use crate::config::Kind;

const STEP: usize = 2;
/// Brackets up to this length stay on one line.
const SHORT: usize = 80;
/// Lists of plain values are filled up to here.
const FULL: usize = 100;
/// Brackets are laid out by recursion.
const DEEPEST: usize = 200;

#[derive(Clone, Copy, PartialEq)]
pub enum Sort {
    /// A name, keyword or number.
    Word,
    /// Anything in quotes.
    Text,
    Mark,
    /// Ends with the line.
    Remark,
    /// `/* … */`
    Block,
}

pub struct Piece<'a> {
    pub text: &'a str,
    /// The spaces in front of it.
    before: &'a str,
    pub sort: Sort,
    pub upper: String,
    keyword: bool,
}

impl Piece<'_> {
    pub fn is_comment(&self) -> bool {
        matches!(self.sort, Sort::Remark | Sort::Block)
    }

    fn lines(&self) -> usize {
        self.before.matches('\n').count()
    }

    /// Something can follow it only as an operator or a new clause.
    fn ends_value(&self) -> bool {
        match self.sort {
            Sort::Word if self.keyword => {
                ["NULL", "END", "ASC", "DESC", "FIRST", "LAST", "PARTITION", "FINAL", "TOTALS", "FILL", "ALL"]
                    .contains(&&*self.upper)
            }
            Sort::Word | Sort::Text => true,
            _ => matches!(self.text, ")" | "]" | "}" | "*"),
        }
    }
}

pub fn format(text: &str, kind: Kind) -> Result<String> {
    let mut pieces = cut(text, kind);
    mark(&mut pieces, kind);
    let close = pairs(&pieces)?;
    let mut writer = Writer { pieces: &pieces, close: &close, kind, ..Default::default() };
    let (mut start, mut copied) = (0, false);
    while start < pieces.len() {
        let mut end = start;
        while end < pieces.len() && pieces[end].text != ";" {
            end = close[end].max(end) + 1;
        }
        let copy = !writer.can_format(start..end);
        writer.on = Some(0);
        // Short commands below each other stay together.
        writer.blank = !(copy && copied && pieces[start].lines() < 2);
        writer.statement(start..end, copy);
        copied = copy;
        start = end;
        if start < pieces.len() {
            writer.put(start);
            start += 1;
        }
        while start < pieces.len() && pieces[start].is_comment() && pieces[start].lines() == 0 {
            writer.put(start);
            start += 1;
        }
    }
    let out = writer.text;
    let now = cut(&out, kind);
    let same = |(old, new): (&Piece, &Piece)| {
        old.text == new.text || old.keyword && old.text.eq_ignore_ascii_case(new.text)
    };
    // A formatter must never change what runs.
    ensure!(
        now.len() == pieces.len() && pieces.iter().zip(&now).all(same),
        "Not formatted, because that would change the query"
    );
    Ok(out)
}

pub fn cut(text: &str, kind: Kind) -> Vec<Piece<'_>> {
    let bytes = text.as_bytes();
    let is_word = |byte: u8| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'$') || !byte.is_ascii();
    let remark = |rest: &str| match kind {
        _ if rest.starts_with("--") => true,
        Kind::Scylla => rest.starts_with("//"),
        Kind::ClickHouse => rest.starts_with("# ") || rest.starts_with("#!"),
        _ => false,
    };
    let mut pieces: Vec<Piece> = vec![];
    let (mut at, mut space) = (0, 0);
    while let Some(first) = text[at..].chars().next() {
        if first.is_whitespace() {
            at += first.len_utf8();
            continue;
        }
        let (start, rest) = (at, &text[at..]);
        let sort = match bytes[at] {
            _ if remark(rest) => {
                at += rest.find('\n').unwrap_or(rest.len());
                Sort::Remark
            }
            b'/' if rest.starts_with("/*") => {
                at += block_end(rest, kind == Kind::Postgres);
                Sort::Block
            }
            quote @ (b'\'' | b'"' | b'`') => {
                let escapes = match kind {
                    Kind::ClickHouse => true,
                    Kind::Postgres => {
                        quote == b'\''
                            && start == space
                            && pieces.last().is_some_and(|last| last.text.eq_ignore_ascii_case("e"))
                    }
                    _ => false,
                };
                at += 1;
                while at < bytes.len() && bytes[at] != quote {
                    at += if escapes && bytes[at] == b'\\' { 2 } else { 1 };
                }
                at = (at + 1).min(bytes.len());
                while !text.is_char_boundary(at) {
                    at += 1;
                }
                Sort::Text
            }
            b'$' if kind == Kind::Postgres && dollar_end(rest).is_some() => {
                at += dollar_end(rest).unwrap_or(1);
                Sort::Text
            }
            byte if is_word(byte) => {
                let number = byte.is_ascii_digit();
                while at < bytes.len() && (is_word(bytes[at]) || number && bytes[at] == b'.') {
                    at += 1;
                }
                Sort::Word
            }
            byte if OPERATOR.contains(&byte) => {
                while at < bytes.len()
                    && OPERATOR.contains(&bytes[at])
                    && (at == start || !remark(&text[at..]) && !text[at..].starts_with("/*"))
                {
                    at += 1;
                }
                Sort::Mark
            }
            _ => {
                at += first.len_utf8();
                Sort::Mark
            }
        };
        let (text, before) = (&text[start..at], &text[space..start]);
        pieces.push(Piece { text, before, sort, upper: text.to_ascii_uppercase(), keyword: false });
        space = at;
    }
    pieces
}

const OPERATOR: &[u8] = b"+-*/<>=~!@#%^&|?:";

fn block_end(text: &str, nested: bool) -> usize {
    let (mut at, mut depth) = (2, 1);
    while depth > 0 {
        let Some(close) = text[at..].find("*/") else { return text.len() };
        match text[at..at + close].find("/*").filter(|_| nested) {
            Some(open) => (at, depth) = (at + open + 2, depth + 1),
            None => (at, depth) = (at + close + 2, depth - 1),
        }
    }
    at
}

/// The end of `$tag$ … $tag$`.
fn dollar_end(text: &str) -> Option<usize> {
    let tag = &text[..text[1..].find('$')? + 2];
    let name = &tag[1..tag.len() - 1];
    let valid = name.chars().all(|c| c.is_alphanumeric() || c == '_')
        && !name.starts_with(|c: char| c.is_ascii_digit());
    let body = &text[tag.len()..];
    valid.then(|| body.find(tag).map_or(text.len(), |end| end + 2 * tag.len()))
}

/// Words that are hardly ever a name.
const PLAIN: &str = " SELECT DISTINCT FROM WHERE HAVING UNION EXCEPT INTERSECT JOIN INNER OUTER FULL \
CROSS LATERAL NATURAL ON USING AND OR NOT IN IS NULL LIKE ILIKE BETWEEN CASE WHEN THEN ELSE AS \
INSERT INTO VALUES UPDATE DELETE CREATE TABLE ALTER DROP TRUNCATE RETURNING RECURSIVE EXISTS CONFLICT \
CONSTRAINT PRIMARY FOREIGN REFERENCES UNIQUE CHECK DEFAULT EXPLAIN GRANT REVOKE BEGIN COMMIT ROLLBACK \
MATERIALIZED TEMPORARY CASCADE ALL UNBOUNDED PRECEDING FOLLOWING ";

/// Finds the keywords. ClickHouse tells `events` from `EVENTS`, so a word that may be a name stays.
fn mark(pieces: &mut [Piece], kind: Kind) {
    let clickhouse = kind == Kind::ClickHouse;
    let real: Vec<usize> = (0..pieces.len()).filter(|ix| !pieces[*ix].is_comment()).collect();
    let mut cases = 0;
    let mut statement = "";
    let words: Vec<String> = real.iter().map(|ix| pieces[*ix].upper.clone()).collect();
    for at in 0..real.len() {
        let piece = &pieces[real[at]];
        if at == 0 || words[at - 1] == ";" {
            statement = &words[at];
        }
        if piece.sort != Sort::Word || piece.text.starts_with(|c: char| c.is_ascii_digit()) {
            continue;
        }
        let find = |by: isize| at.checked_add_signed(by).and_then(|at| Some(&pieces[*real.get(at)?]));
        let word = |by: isize| find(by).map_or("", |piece| &*piece.upper);
        let (last, next) = (word(-1), word(1));
        let touches = |by: isize| {
            let gap = if by < 0 { piece.before } else { find(1).map_or(" ", |next| next.before) };
            gap.is_empty()
        };
        // Part of a longer name, a parameter, or a type of CQL.
        if touches(-1) && matches!(last, "." | ":" | "@" | "%") || touches(1) && matches!(next, "." | "<") {
            continue;
        }
        let after_value = find(-1).is_some_and(Piece::ends_value);
        let starts = matches!(piece.upper.as_str(), "SELECT" | "WITH" | "MATERIALIZED" | "NOT" | "VALUES");
        let named = last == "AS" && find(-1).is_some_and(|last| last.keyword) && !starts;
        let joins = |word: &str| {
            matches!(word, "JOIN" | "LEFT" | "RIGHT" | "INNER" | "FULL" | "CROSS" | "ANY" | "ALL" | "ASOF" | "SEMI")
                || matches!(word, "ANTI" | "OUTER")
        };
        let keyword = !named
            && match &*piece.upper {
                // These are functions as well.
                "AND" | "OR" | "IN" | "LIKE" | "ILIKE" if next == "(" => after_value || matches!(last, "NOT" | "GLOBAL"),
                "ALL" if clickhouse => matches!(last, "UNION" | "EXCEPT" | "INTERSECT") || joins(next),
                // timestamp with time zone
                "WITH" => next != "TIME",
                word if PLAIN.contains(&format!(" {word} ")) => true,
                "LEFT" | "RIGHT" => next != "(",
                "END" => cases > 0,
                "BY" => matches!(last, "GROUP" | "ORDER" | "PARTITION" | "CLUSTER") || clickhouse && after_value,
                "GROUP" => next == "BY" || last == "WITHIN",
                "ORDER" | "PARTITION" | "CLUSTER" => next == "BY" || next == "LIMIT",
                "LIMIT" | "OFFSET" | "FETCH" => {
                    after_value && !matches!(next, "" | "," | ")" | "=" | "FROM" | "AS")
                }
                "ASC" | "DESC" | "PREWHERE" => after_value,
                "SET" => true,
                "IF" => matches!(next, "EXISTS" | "NOT") || kind == Kind::Scylla,
                "REPLACE" => last == "OR",
                "VIEW" => matches!(last, "CREATE" | "MATERIALIZED" | "REPLACE" | "DROP" | "TEMPORARY"),
                "KEY" => matches!(last, "PRIMARY" | "FOREIGN"),
                "OVER" => last == ")",
                "FILTER" => last == ")" && next == "(",
                "WITHIN" => next == "GROUP",
                "NULLS" => matches!(next, "FIRST" | "LAST"),
                "FIRST" | "LAST" => last == "NULLS",
                "ROWS" | "RANGE" => matches!(next, "BETWEEN" | "UNBOUNDED" | "CURRENT"),
                "CURRENT" => next == "ROW",
                "ROW" => last == "CURRENT",
                "WINDOW" => word(2) == "AS",
                "ANALYZE" => std::ptr::eq(statement, &*words[at]) || last == "EXPLAIN" || word(-2) == "EXPLAIN",
                "VERBOSE" => last == "ANALYZE" || last == "EXPLAIN",
                "FUNCTION" | "PROCEDURE" | "TRIGGER" | "INDEX" | "SCHEMA" | "DATABASE" | "TYPE" | "KEYSPACE" => {
                    matches!(last, "CREATE" | "REPLACE" | "DROP" | "ALTER" | "UNIQUE")
                }
                "RETURNS" | "LANGUAGE" => !clickhouse && statement == "CREATE",
                "SIMILAR" => next == "TO",
                "TO" => last == "SIMILAR" || matches!(statement, "GRANT" | "SET" | "ALTER"),
                "ADD" | "COLUMN" => statement == "ALTER",
                "AT" => next == "TIME" && word(2) == "ZONE",
                "TIME" => last == "AT",
                "ZONE" => word(-2) == "AT",
                "APPLY" => next == "BATCH",
                "BATCH" => matches!(last, "BEGIN" | "APPLY" | "UNLOGGED"),
                "CLUSTERING" => next == "ORDER",
                "DO" => matches!(next, "NOTHING" | "UPDATE"),
                "NOTHING" => last == "DO",
                "FOR" => matches!(next, "UPDATE" | "SHARE"),
                "SHARE" => last == "FOR",
                "ALLOW" => next == "FILTERING",
                "FILTERING" => last == "ALLOW",
                "TTL" => last == "USING",
                "TOTALS" | "FILL" | "ORDINALITY" => last == "WITH",
                "ENGINE" => clickhouse && next == "=",
                "FINAL" => clickhouse && after_value,
                "SETTINGS" => clickhouse && after_value && word(2) == "=",
                "FORMAT" => clickhouse && after_value && matches!(word(2), "" | ";"),
                "ARRAY" => clickhouse && next == "JOIN",
                "ANY" | "ASOF" | "SEMI" | "ANTI" => clickhouse && joins(next),
                "GLOBAL" => clickhouse && (joins(next) || matches!(next, "IN" | "NOT")),
                _ => false,
            };
        match &*piece.upper {
            "CASE" if keyword => cases += 1,
            "END" if keyword => cases -= 1,
            _ => {}
        }
        pieces[real[at]].keyword = keyword;
    }
}

/// Where the bracket at each place closes. 0 where there is none.
fn pairs(pieces: &[Piece]) -> Result<Vec<usize>> {
    let (mut close, mut open, mut cases) = (vec![0; pieces.len()], vec![], 0usize);
    for (ix, piece) in pieces.iter().enumerate() {
        match piece.text {
            "(" | "[" | "{" => open.push(ix),
            ")" | "]" | "}" => {
                let want = match piece.text {
                    ")" => "(",
                    "]" => "[",
                    _ => "{",
                };
                match open.pop() {
                    Some(start) if pieces[start].text == want => close[start] = ix,
                    _ => bail!("Not formatted, because a {} has no {want} before it", piece.text),
                }
            }
            _ if piece.keyword && piece.upper == "CASE" => cases += 1,
            _ if piece.keyword && piece.upper == "END" => cases -= 1,
            _ => {}
        }
        ensure!(open.len() + cases <= DEEPEST, "Not formatted, because it has too many brackets in each other");
    }
    match open.pop() {
        Some(start) => bail!("Not formatted, because a {} is never closed", pieces[start].text),
        None => Ok(close),
    }
}

/// How a clause is laid out.
#[derive(Clone, Copy, PartialEq)]
enum Clause {
    /// Its parts are below it.
    List,
    /// Its conditions are below it.
    Where,
    From,
    /// All on one line.
    Line,
    /// The queries before the main one.
    With,
    Join,
}

#[derive(Default)]
struct Writer<'a> {
    pieces: &'a [Piece<'a>],
    close: &'a [usize],
    kind: Kind,
    text: String,
    /// Where the current line starts.
    line: usize,
    /// The next piece goes on a new line that starts there.
    on: Option<usize>,
    /// With an empty line in between.
    blank: bool,
    last: Option<usize>,
}

impl Writer<'_> {
    fn key(&self, ix: usize) -> &str {
        self.pieces.get(ix).filter(|piece| piece.keyword).map_or("", |piece| &piece.upper)
    }

    fn before(&self, ix: usize) -> &str {
        if ix == 0 { "" } else { self.key(ix - 1) }
    }

    fn start_line(&mut self) -> bool {
        let Some(on) = self.on.take() else { return false };
        if !self.text.is_empty() {
            self.text.push_str(if self.blank { "\n\n" } else { "\n" });
            self.text.extend(std::iter::repeat_n(' ', on));
            self.line = on;
        }
        self.blank = false;
        true
    }

    fn put(&mut self, ix: usize) {
        let piece = &self.pieces[ix];
        if piece.text == ";" && self.on.is_some() {
            self.on = Some(0);
        }
        let own_line = piece.lines() > 0 || self.last.is_none();
        if piece.is_comment() && !own_line {
            // It is about what is before it, so it comes before the line break.
            self.text.push(' ');
            self.text.push_str(piece.text);
        } else {
            let texts = self.last.is_some_and(|last| self.pieces[last].sort == Sort::Text);
            // Two strings are only one to PostgreSQL with a line break in between.
            if piece.lines() > 0 && (piece.is_comment() || texts && piece.sort == Sort::Text) {
                self.on.get_or_insert(self.line);
            }
            if !self.start_line() && self.last.is_some_and(|last| self.space(last, ix)) {
                self.text.push(' ');
            }
            self.text.push_str(if piece.keyword { &piece.upper } else { piece.text });
        }
        let next = self.pieces.get(ix + 1).map_or(0, Piece::lines);
        if piece.sort == Sort::Remark || piece.sort == Sort::Block && next > 0 {
            self.on.get_or_insert(self.line);
        }
        self.last = Some(ix);
    }

    fn space(&self, last: usize, next: usize) -> bool {
        let (last, next) = (&self.pieces[last], &self.pieces[next]);
        // In CQL those are also for types, as in list<int>.
        let compares = |text: &str| self.kind != Kind::Scylla && matches!(text, "<" | ">");
        let spaced = |text: &str| matches!(text, "=" | "<>" | "!=" | ">=" | "<=" | "||") || compares(text);
        match (last.text, next.text) {
            (_, "," | ";" | ")") | ("(", _) => false,
            (",", _) => true,
            (".", _) | (_, ".") => !next.before.is_empty(),
            (")", _) if matches!(next.sort, Sort::Word | Sort::Text) => true,
            (_, "(") if last.keyword => true,
            (a, b) if spaced(a) || spaced(b) => true,
            _ => !next.before.is_empty(),
        }
    }

    fn flat(&mut self, range: Range<usize>) {
        range.for_each(|ix| self.put(ix));
    }

    /// If it is no longer than that on one line.
    fn fits(&self, range: Range<usize>, most: usize) -> bool {
        let mut length = 0;
        for ix in range.clone() {
            let piece = &self.pieces[ix];
            length += piece.text.chars().count();
            length += (ix > range.start && self.space(ix - 1, ix)) as usize;
            if length > most || piece.is_comment() || piece.text.contains('\n') {
                return false;
            }
        }
        true
    }

    fn first(&self, range: Range<usize>) -> Option<usize> {
        range.into_iter().find(|ix| !self.pieces[*ix].is_comment())
    }

    fn can_format(&self, range: Range<usize>) -> bool {
        let Some(first) = self.first(range.clone()) else { return true };
        let has = |word: &str, most: usize| range.clone().take(most).any(|ix| self.pieces[ix].upper == word);
        match self.key(first) {
            // What follows FORMAT is data, not SQL.
            "INSERT" => !(self.kind == Kind::ClickHouse && has("FORMAT", usize::MAX)),
            "SELECT" | "WITH" | "UPDATE" | "DELETE" | "EXPLAIN" | "VALUES" => true,
            // Not the one that updates statistics.
            "ANALYZE" => has("SELECT", usize::MAX),
            "CREATE" => has("TABLE", first - range.start + 6) || has("VIEW", first - range.start + 6),
            _ => self.pieces[first].text == "(",
        }
    }

    fn statement(&mut self, range: Range<usize>, copy: bool) {
        if !copy {
            return self.query(range, 0, false);
        }
        let insert = self.first(range.clone()).is_some_and(|first| self.key(first) == "INSERT");
        for ix in range {
            let piece = &self.pieces[ix];
            if !self.start_line() && self.last.is_some() {
                self.text.push_str(piece.before);
            }
            let upper = piece.keyword && !insert;
            self.text.push_str(if upper { &piece.upper } else { piece.text });
            self.last = Some(ix);
            if piece.sort == Sort::Remark && self.pieces.get(ix + 1).is_some_and(|next| next.text == ";") {
                self.on = Some(0);
            }
        }
    }

    /// The clause that starts here, and of how many words its name is.
    fn clause(&self, ix: usize, lines: bool, first: &str, selected: bool, joined: bool) -> Option<(Clause, usize)> {
        let (word, last, next) = (self.key(ix), self.before(ix), self.key(ix + 1));
        let create = first == "CREATE" && !selected;
        if lines && !matches!(word, "ORDER" | "PARTITION" | "ROWS" | "RANGE") {
            return None;
        }
        Some(match word {
            "SELECT" => (Clause::List, 1 + matches!(next, "DISTINCT" | "ALL") as usize),
            "FROM" if last == "DISTINCT" && matches!(self.before(ix - 1), "IS" | "NOT") => return None,
            "FROM" => (Clause::From, 1),
            "WHERE" | "PREWHERE" | "HAVING" => (Clause::Where, 1),
            "RETURNING" | "SET" | "VALUES" => (Clause::List, 1),
            // CLUSTERING ORDER BY
            "ORDER" if create && self.pieces[ix - 1].upper == "CLUSTERING" => return None,
            "GROUP" | "ORDER" | "PARTITION" if next == "BY" => {
                (if lines || create { Clause::Line } else { Clause::List }, 2)
            }
            "ROWS" | "RANGE" => (Clause::Line, 1),
            "PRIMARY" if create => (Clause::Line, 2),
            "ENGINE" if create => (Clause::Line, 1),
            "LIMIT" if last == "PARTITION" => return None,
            "LIMIT" | "OFFSET" | "FETCH" | "SETTINGS" | "FORMAT" | "WINDOW" | "FOR" | "ALLOW" => (Clause::Line, 1),
            "CREATE" | "EXPLAIN" => (Clause::Line, 1),
            "IF" if self.kind == Kind::Scylla && !create => (Clause::Line, 1),
            "UNION" | "EXCEPT" | "INTERSECT" => (Clause::Line, 1 + matches!(next, "ALL" | "DISTINCT") as usize),
            "USING" if !joined && matches!(first, "INSERT" | "UPDATE" | "DELETE") => (Clause::Line, 1),
            "INSERT" => (Clause::Line, 1),
            "UPDATE" if !matches!(last, "DO" | "FOR") => (Clause::Line, 1),
            "DELETE" => (Clause::Line, 1 + (next == "FROM") as usize),
            "ON" if next == "CONFLICT" => (Clause::Line, 2),
            "WITH" if create => (Clause::Line, 1),
            "WITH" if !selected => (Clause::With, 1),
            _ => {
                let part = |ix: &usize| {
                    let word = self.key(*ix);
                    matches!(word, "LEFT" | "RIGHT" | "INNER" | "FULL" | "CROSS" | "NATURAL" | "OUTER" | "ARRAY")
                        || matches!(word, "ANY" | "ALL" | "ASOF" | "SEMI" | "ANTI" | "GLOBAL")
                };
                let words = (ix..self.pieces.len()).take_while(part).count();
                if self.key(ix + words) != "JOIN" {
                    return None;
                }
                (Clause::Join, words + 1)
            }
        })
    }

    /// Lays out a whole query. With `lines` it is what can be in a window instead.
    fn query(&mut self, range: Range<usize>, base: usize, lines: bool) {
        let first = self.first(range.clone()).map_or(String::new(), |first| self.key(first).to_string());
        let (mut selected, mut joined, mut between) = (false, false, false);
        let mut table = first == "CREATE";
        let mut clause = Clause::Line;
        let mut ix = range.start;
        while ix < range.end {
            if let Some((kind, words)) = self.clause(ix, lines, &first, selected, joined) {
                selected |= self.key(ix) == "SELECT";
                between = false;
                self.on = Some(if kind == Clause::Join && clause == Clause::From { base + STEP } else { base });
                let words = words.min(range.end - ix);
                self.flat(ix..ix + words);
                ix += words;
                if kind == Clause::Join {
                    joined = true;
                    continue;
                }
                (clause, joined) = (kind, false);
                // DISTINCT ON (…)
                if self.before(ix) == "DISTINCT" && self.key(ix) == "ON" && self.close.get(ix + 1).is_some_and(|end| *end > 0) {
                    self.put(ix);
                    self.bracket(ix + 1, false);
                    ix = self.close[ix + 1] + 1;
                }
                if matches!(kind, Clause::List | Clause::Where | Clause::From) {
                    self.on = Some(base + STEP);
                }
                continue;
            }
            match self.key(ix) {
                "BETWEEN" => between = true,
                "AND" if between => between = false,
                "AND" | "OR" if clause == Clause::Where => self.on = Some(base + STEP),
                "AND" | "OR" if joined => self.on = Some(base + 2 * STEP),
                _ => {}
            }
            if self.pieces[ix].text == "," {
                self.put(ix);
                match clause {
                    Clause::With => self.on = Some(base),
                    Clause::Line => {}
                    _ => self.on = Some(base + STEP),
                }
                joined = false;
                ix += 1;
                continue;
            }
            let columns = table && !selected && self.pieces[ix].text == "(";
            table &= !columns;
            ix = self.part(ix, columns);
        }
    }

    /// One piece, or all of a bracket or CASE. Returns what comes after it.
    fn part(&mut self, ix: usize, columns: bool) -> usize {
        match self.pieces[ix].text {
            "(" => {
                self.bracket(ix, columns);
                self.close[ix] + 1
            }
            "[" | "{" => {
                self.flat(ix..self.close[ix] + 1);
                self.close[ix] + 1
            }
            _ if self.key(ix) == "CASE" => self.case(ix),
            _ => {
                self.put(ix);
                ix + 1
            }
        }
    }

    fn bracket(&mut self, open: usize, columns: bool) {
        let end = self.close[open];
        let inside = open + 1..end;
        let mut first = self.first(inside.clone());
        while let Some(ix) = first.filter(|ix| self.pieces[*ix].text == "(") {
            first = self.first(ix + 1..end);
        }
        let query = first.is_some_and(|ix| matches!(self.key(ix), "SELECT" | "WITH" | "INSERT" | "UPDATE" | "DELETE"));
        if !query && !columns && self.fits(open..end + 1, SHORT) {
            return self.flat(open..end + 1);
        }
        self.put(open);
        let base = self.line;
        self.on = Some(base + STEP);
        let mut window = false;
        let mut plain = true;
        let mut ix = inside.start;
        while ix < end {
            window |= matches!(self.key(ix), "ORDER" | "PARTITION") && self.key(ix + 1) == "BY";
            plain &= self.close[ix] == 0
                && (ix == inside.start || (self.pieces[ix].text == ",") != (self.pieces[ix - 1].text == ","));
            ix = self.close[ix].max(ix) + 1;
        }
        if query || window {
            self.query(inside, base + STEP, !query);
        } else {
            let (mut between, mut angles) = (false, 0);
            let mut ix = inside.start;
            while ix < end {
                match self.key(ix) {
                    "BETWEEN" => between = true,
                    "AND" if between => between = false,
                    "AND" | "OR" => self.on = Some(base + STEP),
                    _ => {}
                }
                let piece = self.pieces[ix].text;
                if self.kind == Kind::Scylla && self.pieces[ix].sort == Sort::Mark {
                    // The comma in map<text, int> is not between two columns.
                    angles += piece.matches('<').count() as isize - piece.matches('>').count() as isize;
                }
                let comma = piece == "," && angles == 0;
                ix = self.part(ix, false);
                if comma && (columns || !plain || self.column() > FULL) {
                    self.on = Some(base + STEP);
                }
            }
        }
        self.on = Some(base);
        self.put(end);
    }

    fn column(&self) -> usize {
        self.text.len() - self.text.rfind('\n').map_or(0, |at| at + 1)
    }

    fn case(&mut self, start: usize) -> usize {
        let (mut end, mut depth) = (start, 0);
        while end < self.pieces.len() {
            match self.key(end) {
                "CASE" => depth += 1,
                "END" => depth -= 1,
                _ => {}
            }
            if depth == 0 || self.pieces[end].text == ")" {
                break;
            }
            end = self.close[end].max(end) + 1;
        }
        if depth != 0 {
            self.put(start);
            return start + 1;
        }
        if self.fits(start..end + 1, SHORT) {
            self.flat(start..end + 1);
            return end + 1;
        }
        self.put(start);
        let base = self.line;
        let mut ix = start + 1;
        while ix < end {
            if matches!(self.key(ix), "WHEN" | "ELSE") {
                self.on = Some(base + STEP);
            }
            ix = self.part(ix, false);
        }
        self.on = Some(base);
        self.put(end);
        end + 1
    }
}
