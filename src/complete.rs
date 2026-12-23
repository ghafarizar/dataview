//! Suggestions for the query editor: the tables, columns and keywords that fit at the cursor.

use std::ops::Range;

use crate::config::Kind;
use crate::db::{Class, Columns, Object, split};

/// What a server holds, as far as suggestions need it.
#[derive(Default)]
pub struct Names {
    pub objects: Vec<Object>,
    pub columns: Columns,
}

#[derive(Clone, PartialEq)]
pub struct Suggestion {
    pub insert: String,
    pub label: String,
    pub detail: String,
}

/// The most suggestions worth scrolling through.
const MOST: usize = 50;

const COMMON: &str = " add all alter and as asc avg by count create delete desc distinct drop exists \
from function group if in index insert into is key limit materialized max min not null on or order \
primary rename select set sum table to truncate update using values view where with ";
const SQL: &str = " any between case cast coalesce column constraint cross database default describe \
else end except explain extract false full having ilike inner intersect interval join left like \
offset outer over partition replace right row rows then true union unique when ";
const POSTGRES: &str = " analyze begin check commit conflict current_date current_timestamp do enum \
extension filter first for foreign grant last lateral natural nothing now nulls recursive \
references returning revoke role rollback schema sequence temporary trigger type user vacuum ";
const CLICKHOUSE: &str = " anti array asof attach cluster codec detach dictionary engine final format \
global optimize prewhere sample semi settings show system ttl ";
const CQL: &str = " aggregate allow apply batch begin clustering contains describe false filtering \
frozen grant keyspace list partition per replication revoke role static timestamp token true ttl \
type unlogged use user writetime ";
/// Names that must be quoted to be used as a name.
const RESERVED: &str = " add all and any array as asc between both case cast check collate column \
constraint create cross default delete desc distinct do else end except false fetch for foreign \
from full grant group having ilike in index inner insert intersect into is join keyspace lateral \
leading left like limit natural not null offset on only or order outer primary references rename \
returning right schema select set some table then to token trailing true truncate union unique \
update use user using view when where window with ";

fn has(list: &str, word: &str) -> bool {
    list.contains(&format!(" {} ", word.to_ascii_lowercase()))
}

fn keywords(kind: Kind) -> [&'static str; 3] {
    match kind {
        Kind::ClickHouse => [COMMON, SQL, CLICKHOUSE],
        Kind::Scylla => [COMMON, CQL, ""],
        _ => [COMMON, SQL, POSTGRES],
    }
}

#[derive(PartialEq)]
enum Token {
    Word(String),
    Quoted(String),
    /// A number or a string.
    Value,
    Symbol(char),
    Comment,
}

impl Token {
    fn is(&self, words: &[&str]) -> bool {
        matches!(self, Token::Word(word) if words.iter().any(|w| w.eq_ignore_ascii_case(word)))
    }

    fn name(&self) -> Option<&str> {
        match self {
            Token::Word(name) | Token::Quoted(name) => Some(name),
            _ => None,
        }
    }
}

fn in_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Rough lexer, good enough to find names and clauses in SQL that is still being written.
fn lex(sql: &str) -> Vec<(Range<usize>, Token)> {
    let mut tokens = vec![];
    let mut at = 0;
    while let Some(first) = sql[at..].chars().next() {
        let rest = &sql[at..];
        // Up to and including `end`, or everything when it is missing.
        let until = |from: usize, end: &str| {
            rest.get(from..).and_then(|t| t.find(end)).map_or(rest.len(), |n| from + n + end.len())
        };
        let (len, token) = match first {
            c if c.is_whitespace() => {
                at += c.len_utf8();
                continue;
            }
            '-' if rest.starts_with("--") => (rest.find('\n').unwrap_or(rest.len()), Token::Comment),
            '/' if rest.starts_with("/*") => (until(2, "*/"), Token::Comment),
            '\'' => (until(1, "'"), Token::Value),
            '"' | '`' => {
                let len = until(1, if first == '"' { "\"" } else { "`" });
                (len, Token::Quoted(rest[1..len].trim_end_matches(first).to_string()))
            }
            c if in_word(c) => {
                let len = rest.find(|c| !in_word(c)).unwrap_or(rest.len());
                let number = c.is_ascii_digit();
                (len, if number { Token::Value } else { Token::Word(rest[..len].to_string()) })
            }
            c => (c.len_utf8(), Token::Symbol(c)),
        };
        tokens.push((at..at + len, token));
        at += len;
    }
    tokens
}

/// A table named in the statement.
struct Used<'a> {
    schema: Option<&'a str>,
    table: &'a str,
    alias: Option<&'a str>,
}

impl Used<'_> {
    fn name(&self) -> &str {
        self.alias.unwrap_or(self.table)
    }
}

// shortcut: subqueries are not kept apart, so their tables count for the whole statement. Track
// parentheses if that suggests too much in long queries.
fn used_tables<'a>(tokens: &[&'a Token], kind: Kind) -> Vec<Used<'a>> {
    let is = |ix: usize, symbol| tokens.get(ix) == Some(&&Token::Symbol(symbol));
    let name = |ix: usize| tokens.get(ix).and_then(|token| token.name());
    let mut used = vec![];
    let mut ix = 0;
    while ix < tokens.len() {
        ix += 1;
        if !tokens[ix - 1].is(&["from", "join", "update", "into", "table"]) {
            continue;
        }
        loop {
            while tokens.get(ix).is_some_and(|t| t.is(&["table", "only", "if", "not", "exists"])) {
                ix += 1;
            }
            let Some(mut table) = name(ix) else { break };
            let mut schema = None;
            ix += 1;
            if is(ix, '.')
                && let Some(next) = name(ix + 1)
            {
                schema = Some(std::mem::replace(&mut table, next));
                ix += 2;
            }
            if tokens.get(ix).is_some_and(|t| t.is(&["as"])) {
                ix += 1;
            }
            let alias = match tokens.get(ix) {
                Some(Token::Word(word)) if !keywords(kind).iter().any(|list| has(list, word)) => {
                    Some(&**word)
                }
                Some(Token::Quoted(word)) => Some(&**word),
                _ => None,
            };
            ix += alias.is_some() as usize;
            used.push(Used { schema, table, alias });
            if !is(ix, ',') {
                break;
            }
            ix += 1;
        }
    }
    used
}

/// The keyword that starts the part of the statement the end of `before` is in.
fn clause<'a>(before: &[&'a Token]) -> Option<&'a Token> {
    let mut depth = 0;
    for token in before.iter().rev() {
        match token {
            Token::Symbol(')') => depth += 1,
            Token::Symbol('(') if depth > 0 => depth -= 1,
            _ if depth > 0 => {}
            token
                if token.is(&[
                    "select", "from", "where", "join", "on", "using", "set", "by", "having",
                    "values", "into", "update", "returning", "limit", "prewhere", "settings",
                ]) =>
            {
                return Some(token);
            }
            _ => {}
        }
    }
    None
}

pub struct Suggest<'a> {
    pub kind: Kind,
    /// The schema that needs no prefix.
    pub schema: &'a str,
    pub names: &'a Names,
}

impl Suggest<'_> {
    fn quote(&self, name: &str) -> String {
        let ch = self.kind == Kind::ClickHouse;
        let plain = name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
            && !name.starts_with(|c: char| c.is_ascii_digit())
            // The others turn names without quotes into lower case.
            && (ch || !name.contains(|c: char| c.is_ascii_uppercase()))
            && !has(RESERVED, name);
        match (plain, ch) {
            (true, _) => name.to_string(),
            (_, true) => format!("`{}`", name.replace('\\', "\\\\").replace('`', "\\`")),
            _ => format!("\"{}\"", name.replace('"', "\"\"")),
        }
    }

    fn object(&self, object: &Object, prefix: bool) -> Suggestion {
        let name = self.quote(&object.name);
        // ClickHouse functions belong to no database.
        let global = object.schema == self.schema || object.schema == "(global)";
        Suggestion {
            insert: match prefix && !global {
                true => format!("{}.{name}", self.quote(&object.schema)),
                false => name,
            },
            label: object.name.clone(),
            detail: object.schema.clone(),
        }
    }

    fn columns(&self, schema: Option<&str>, table: &str) -> &[(String, String)] {
        let same = |a: &str, b: &str| a.eq_ignore_ascii_case(b);
        let found = |object: &&Object| {
            object.class.has_rows()
                && same(&object.name, table)
                && schema.is_none_or(|schema| same(&object.schema, schema))
        };
        let objects = || self.names.objects.iter().filter(found);
        let object = objects().find(|o| o.schema == self.schema).or_else(|| objects().next());
        object
            .and_then(|o| self.names.columns.get(&(o.schema.clone(), o.name.clone())))
            .map_or(&[], |columns| columns)
    }

    fn column((name, detail): (&str, &str), insert: String) -> Suggestion {
        Suggestion { insert, label: name.to_string(), detail: detail.to_string() }
    }

    fn after_dot(&self, path: &[&str], used: &[Used]) -> Vec<Suggestion> {
        let (schema, table) = match path {
            [schema, table] => (Some(*schema), *table),
            [name] => {
                let same = |used: &&Used| used.name().eq_ignore_ascii_case(name);
                used.iter().find(same).map_or((None, *name), |used| (used.schema, used.table))
            }
            _ => return vec![],
        };
        let columns = self.columns(schema, table).iter();
        let columns = columns.map(|(name, ty)| Self::column((name, ty), self.quote(name)));
        let inside = self.names.objects.iter().filter(|object| {
            matches!(path, [schema] if object.schema.eq_ignore_ascii_case(schema))
                && (object.class.has_rows() || object.class == Class::Function)
        });
        columns.chain(inside.map(|object| self.object(object, false))).collect()
    }

    fn tables(&self) -> Vec<Suggestion> {
        let objects = || self.names.objects.iter().filter(|object| object.class.has_rows());
        let (own, other): (Vec<_>, Vec<_>) = objects().partition(|o| o.schema == self.schema);
        let tables = own.into_iter().chain(other).map(|object| self.object(object, true));
        let mut schemas: Vec<_> = objects().map(|object| &object.schema).collect();
        schemas.dedup();
        let schemas = schemas.into_iter().map(|schema| {
            Self::column((schema, "schema"), format!("{}.", self.quote(schema)))
        });
        tables.chain(schemas).collect()
    }

    fn operands(&self, used: &[Used]) -> Vec<Suggestion> {
        let mut out = vec![];
        for table in used {
            for (name, ty) in self.columns(table.schema, table.table) {
                let twice = used.iter().any(|other| {
                    !std::ptr::eq(other, table)
                        && self.columns(other.schema, other.table).iter().any(|(n, _)| n == name)
                });
                let insert = match twice {
                    true => format!("{}.{}", self.quote(table.name()), self.quote(name)),
                    false => self.quote(name),
                };
                let detail = match used.len() {
                    1 => ty.clone(),
                    _ => format!("{ty} · {}", table.name()),
                };
                out.push(Self::column((name, &detail), insert));
            }
        }
        if used.is_empty() {
            // No FROM yet, so any column could be meant, except of the server's own tables.
            let own = |object: &&Object| {
                let schema = object.schema.to_ascii_lowercase();
                let system = ["system", "information_schema", "pg_"];
                object.class.has_rows() && !system.iter().any(|start| schema.starts_with(start))
            };
            for object in self.names.objects.iter().filter(own) {
                let key = (object.schema.clone(), object.name.clone());
                for (name, _) in self.names.columns.get(&key).into_iter().flatten() {
                    out.push(Self::column((name, &object.name), self.quote(name)));
                }
            }
        }
        out.extend(used.iter().map(|table| {
            Self::column((table.name(), "table"), format!("{}.", self.quote(table.name())))
        }));
        let functions = self.names.objects.iter().filter(|o| o.class == Class::Function);
        out.extend(functions.map(|object| self.object(object, true)));
        out
    }

    /// Where the word being written starts, and what it could become. `asked` is false while
    /// typing, when only likely suggestions should pop up.
    pub fn at(&self, text: &str, cursor: usize, asked: bool) -> (usize, Vec<Suggestion>) {
        let nothing = (cursor, vec![]);
        let statement = split(text).into_iter().find(|r| r.start <= cursor && cursor <= r.end);
        let statement = statement.unwrap_or(cursor..cursor);
        let (sql, at) = (&text[statement.clone()], cursor - statement.start);
        let start = sql[..at].rfind(|c| !in_word(c)).map_or(0, |ix| {
            ix + sql[ix..].chars().next().map_or(1, char::len_utf8)
        });
        let typed = sql[start..at].to_lowercase();
        let tokens = lex(sql);
        let closed = tokens.iter().any(|(range, token)| {
            matches!(token, Token::Comment | Token::Value | Token::Quoted(_))
                && range.start < at
                && at <= range.end
        });
        if closed {
            return nothing;
        }
        let code = || tokens.iter().filter(|(_, token)| *token != Token::Comment);
        let before: Vec<&Token> =
            code().take_while(|(range, _)| range.end <= start).map(|(_, token)| token).collect();
        // Without the word being written, which would look like a table or an alias.
        let others: Vec<&Token> =
            code().filter(|(range, _)| range.start != start).map(|(_, token)| token).collect();
        let used = used_tables(&others, self.kind);
        let last = before.last().copied();
        let dotted = last == Some(&Token::Symbol('.'));
        if !asked && typed.is_empty() && !dotted {
            return nothing;
        }
        let keyword = |token: &Token| {
            matches!(token, Token::Word(w) if keywords(self.kind).iter().any(|l| has(l, w)))
        };
        let names = if dotted {
            let mut path = vec![];
            let mut rest = &before[..];
            while let [head @ .., name, Token::Symbol('.')] = rest
                && let Some(name) = name.name()
            {
                path.insert(0, name);
                rest = head;
            }
            self.after_dot(&path, &used)
        } else {
            let first = before.len() == 1;
            match last {
                None => vec![],
                Some(token)
                    if token.is(&["from", "join", "into", "update", "table", "truncate"])
                        || first && token.is(&["describe", "desc"]) =>
                {
                    self.tables()
                }
                Some(token) if token.is(&["exists"]) && clause(&before).is_none() => self.tables(),
                Some(Token::Symbol(',')) if clause(&before).is_some_and(|c| c.is(&["from"])) => {
                    self.tables()
                }
                // After a finished name or value only a keyword can follow.
                Some(Token::Value | Token::Quoted(_) | Token::Symbol(')')) => vec![],
                Some(token) if token.is(&["as"]) || token.name().is_some() && !keyword(token) => {
                    vec![]
                }
                Some(_) => self.operands(&used),
            }
        };
        let rank = |label: &str, anywhere: bool| {
            let label = label.to_lowercase();
            match () {
                () if label == typed => Some(0),
                () if label.starts_with(&typed) => Some(1),
                () if anywhere && typed.len() > 1 && label.contains(&typed) => Some(2),
                () => None,
            }
        };
        let mut found: Vec<(i32, Suggestion)> = names
            .into_iter()
            .filter_map(|name| Some((rank(&name.label, true)?, name)))
            .collect();
        // One letter fits too many keywords to bother someone who is writing an alias.
        if !dotted && (asked || typed.len() > 1) {
            let sample = if start < at { &sql[start..at] } else { sql.trim_start() };
            let first = sample.split(|c| !in_word(c)).next().unwrap_or_default();
            let upper = !first.is_empty() && !first.contains(char::is_lowercase);
            let words = keywords(self.kind).into_iter().flat_map(str::split_whitespace);
            found.extend(words.filter_map(|word| {
                let insert = if upper { word.to_uppercase() } else { word.to_string() };
                Some((rank(word, false)?, Self::column((&insert, "keyword"), insert.clone())))
            }));
        }
        found.sort_by_key(|(rank, _)| *rank);
        let mut out: Vec<Suggestion> = vec![];
        for (_, suggestion) in found {
            if out.len() == MOST {
                break;
            }
            if out.iter().all(|other| other.insert != suggestion.insert) {
                out.push(suggestion);
            }
        }
        if matches!(&out[..], [only] if only.insert.eq_ignore_ascii_case(&typed)) {
            return nothing;
        }
        (statement.start + start, out)
    }
}
