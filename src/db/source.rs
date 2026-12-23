//! Finds the table whose rows a query shows, so that its result can be edited. Whatever is not
//! understood in full stays read-only, because a wrong guess would change the wrong row.

use crate::config::Kind;
use crate::db::{Column, Rows, Table};
use crate::format::{Piece, Sort, cut};

/// Where the rows of a result come from.
pub struct Source {
    pub table: Table,
    /// One per column of the result, with its name in the table.
    pub columns: Vec<Column>,
    /// Key columns that the result lacks. Without them its rows cannot be told apart.
    pub missing: Vec<String>,
}

/// `SELECT … FROM table` with nothing that combines rows.
pub struct Query {
    pub schema: Option<String>,
    pub table: String,
    picks: Vec<Pick>,
}

enum Pick {
    All,
    /// A column, and its name in the result.
    Column(String, String),
    /// A calculated value.
    Other,
}

/// What may follow the table.
const CLAUSES: [&str; 11] = [
    "WHERE", "PREWHERE", "ORDER", "LIMIT", "OFFSET", "FETCH", "FOR", "SETTINGS", "FORMAT", "ALLOW", "PER",
];
const COMBINES: [&str; 11] = [
    "FROM", "JOIN", "UNION", "INTERSECT", "EXCEPT", "MINUS", "GROUP", "HAVING", "WINDOW", "QUALIFY", "INTO",
];
/// Values that look like a column. A column with such a name needs quotes.
const VALUES: [&str; 3] = ["NULL", "TRUE", "FALSE"];
const POSTGRES_VALUES: [&str; 12] = [
    "USER", "CURRENT_USER", "SESSION_USER", "SYSTEM_USER", "CURRENT_ROLE", "CURRENT_CATALOG",
    "CURRENT_SCHEMA", "CURRENT_DATE", "CURRENT_TIME", "CURRENT_TIMESTAMP", "LOCALTIME", "LOCALTIMESTAMP",
];

fn name(piece: &Piece, kind: Kind) -> Option<String> {
    let text = piece.text;
    if piece.sort == Sort::Word {
        let number = text.starts_with(|c: char| c.is_ascii_digit());
        return (!number).then(|| match kind {
            Kind::ClickHouse => text.into(),
            _ => text.to_ascii_lowercase(),
        });
    }
    let quote = text.chars().next().filter(|c| *c == '"' || *c == '`' && kind == Kind::ClickHouse)?;
    let inner = text.strip_prefix(quote)?.strip_suffix(quote)?;
    let plain = !inner.contains(['"', '`', '\\']) && !inner.is_empty();
    plain.then(|| inner.into())
}

fn is(piece: &Piece, words: &[&str]) -> bool {
    piece.sort == Sort::Word && words.contains(&&*piece.upper)
}

impl Query {
    pub fn read(sql: &str, kind: Kind) -> Option<Self> {
        let mut pieces = cut(sql, kind);
        pieces.retain(|piece| !piece.is_comment());
        pieces.pop_if(|piece| piece.text == ";");
        if pieces.iter().any(|piece| piece.sort == Sort::Mark && piece.text.contains(';')) {
            return None;
        }
        let (select, rest) = pieces.split_first()?;
        if !is(select, &["SELECT"]) || is(rest.first()?, &["DISTINCT", "ALL", "TOP", "JSON"]) {
            return None;
        }
        // The parts outside of all brackets.
        let mut depth = 0;
        let mut outside = vec![];
        for (ix, piece) in rest.iter().enumerate() {
            match piece.text {
                "(" | "[" | "{" => depth += 1,
                ")" | "]" | "}" => depth -= 1,
                _ if depth == 0 => outside.push(ix),
                _ => {}
            }
        }
        let from = *outside.iter().find(|ix| is(&rest[**ix], &["FROM"]))?;

        let mut after = &rest[from + 1..];
        let mut table = name(after.first()?, kind)?;
        let mut schema = None;
        after = &after[1..];
        if after.first().is_some_and(|piece| piece.text == ".") {
            schema = Some(std::mem::replace(&mut table, name(after.get(1)?, kind)?));
            after = &after[2..];
        }
        let mut called = table.clone();
        if let Some(piece) = after.first().filter(|piece| !is(piece, &CLAUSES)) {
            let skip = is(piece, &["AS"]) as usize;
            called = name(after.get(skip)?, kind)?;
            after = &after[skip + 1..];
        }
        if after.first().is_some_and(|piece| !is(piece, &CLAUSES))
            || outside.iter().any(|ix| *ix > from && is(&rest[*ix], &COMBINES))
            // ClickHouse can name a value anywhere, and that name then hides the column.
            || kind == Kind::ClickHouse && after.iter().any(|piece| is(piece, &["AS"]))
        {
            return None;
        }

        let mut picks = vec![];
        let mut start = 0;
        let commas = outside.iter().copied().filter(|ix| *ix < from && rest[*ix].text == ",");
        for end in commas.chain([from]) {
            picks.push(Pick::read(&rest[start..end], &called, kind));
            start = end + 1;
        }
        if kind == Kind::ClickHouse && picks.iter().any(|pick| matches!(pick, Pick::Other)) {
            return None;
        }
        Some(Self { schema, table, picks })
    }

    /// Matches the result with the columns the table has.
    pub fn source(self, table: Table, real: Vec<Column>, rows: &Rows, kind: Kind) -> Option<Source> {
        // The column and its name in the result, or `None` for a calculated value.
        let mut picked: Vec<Option<(Column, String)>> = vec![];
        for pick in self.picks {
            match pick {
                Pick::All => {
                    picked.extend(real.iter().map(|column| Some((column.clone(), column.name.clone()))))
                }
                Pick::Column(name, shown) => {
                    let found = real.iter().find(|column| column.name == name);
                    // There the name given to one column can hide another.
                    let hides = name != shown && real.iter().any(|column| column.name == shown);
                    if kind == Kind::ClickHouse && (found.is_none() || hides) {
                        return None;
                    }
                    picked.push(found.map(|column| (column.clone(), shown)));
                }
                Pick::Other => picked.push(None),
            }
        }
        let fits = |(pick, got): (&Option<(Column, String)>, &Column)| {
            pick.as_ref().is_none_or(|(_, shown)| *shown == got.name)
        };
        if picked.len() != rows.columns.len() || !picked.iter().zip(&rows.columns).all(fits) {
            return None;
        }
        let mut columns: Vec<Column> = vec![];
        // Not the calculated values, which can have the name of a column.
        let mut known: Vec<String> = vec![];
        for (pick, got) in picked.into_iter().zip(&rows.columns) {
            let Some((mut column, _)) = pick else {
                columns.push(got.clone());
                continue;
            };
            if known.contains(&column.name) {
                // Two values for one column could contradict each other.
                (column.key, column.editable, column.insertable) = (false, false, false);
            }
            known.push(column.name.clone());
            columns.push(column);
        }
        let lacks = |column: &&Column| !known.contains(&column.name);
        let missing = real.iter().filter(|column| column.key).filter(lacks);
        let missing = missing.map(|column| column.name.clone()).collect();
        // A new row, or a copy of one, would silently lack the columns that are not shown.
        if real.iter().filter(|column| column.insertable).any(|column| lacks(&column)) {
            columns.iter_mut().for_each(|column| column.insertable = false);
        }
        Some(Source { table, columns, missing })
    }
}

impl Pick {
    fn read(item: &[Piece], table: &str, kind: Kind) -> Self {
        let (mut value, mut shown) = (item, None);
        if let [start @ .., before, last] = item
            && let Some(alias) = name(last, kind)
        {
            if is(before, &["AS"]) {
                (value, shown) = (start, Some(alias));
            } else if name(before, kind).is_some() {
                (value, shown) = (&item[..item.len() - 1], Some(alias));
            }
        }
        if let [of, dot, rest @ ..] = value
            && dot.text == "."
            && name(of, kind).is_some_and(|name| name == table)
        {
            value = rest;
        }
        let [piece] = value else { return Pick::Other };
        if piece.text == "*" && shown.is_none() {
            return Pick::All;
        }
        let fixed = is(piece, &VALUES) || kind == Kind::Postgres && is(piece, &POSTGRES_VALUES);
        match name(piece, kind).filter(|_| !fixed) {
            Some(name) => Pick::Column(name.clone(), shown.unwrap_or(name)),
            None => Pick::Other,
        }
    }
}
