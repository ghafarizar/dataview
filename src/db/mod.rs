//! Backends. PostgreSQL, ClickHouse and Scylla share the `Sql` interface below.

pub mod ch;
pub mod cql;
pub mod nats;
pub mod pg;
mod pg_objects;
pub mod plan;
pub mod redis;
pub mod s3;
pub mod source;

use std::collections::HashMap;

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

use crate::config::{Connection, Kind, Secrets};
use crate::net::Route;
use plan::{Explained, Trace};
use source::{Query, Source};

/// Rows shown per page, and the most rows kept from one query.
/// Rows of a table shown at once, and of a query unless more were asked for.
pub const PAGE: usize = 100;
/// Names, or parts of a value, read at once from Redis and NATS.
pub const LIST: usize = 1000;

/// One value as text. `None` is NULL.
pub type Cell = Option<String>;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Column {
    pub name: String,
    pub ty: String,
    /// Part of the key that identifies a row.
    pub key: bool,
    /// Can be changed on an existing row.
    pub editable: bool,
    /// Can be given a value in a new row.
    pub insertable: bool,
    /// The database fills it in when a new row leaves it out.
    pub auto: bool,
}

impl Column {
    pub fn plain(name: impl Into<String>, ty: impl Into<String>) -> Self {
        Self { name: name.into(), ty: ty.into(), ..Default::default() }
    }
}

#[derive(Clone, Debug, Default)]
pub struct Rows {
    pub columns: Vec<Column>,
    pub rows: Vec<Vec<Cell>>,
    pub note: String,
    /// More rows exist past the ones kept.
    pub more: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Table {
    pub schema: String,
    pub name: String,
    pub view: bool,
}

/// What a schema can hold, in the order the sidebar lists it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Class {
    Table,
    View,
    MaterializedView,
    Dictionary,
    Function,
    Enum,
    Type,
    Sequence,
}

impl Class {
    pub fn label(self) -> &'static str {
        match self {
            Class::Table => "Tables",
            Class::View => "Views",
            Class::MaterializedView => "Materialized views",
            Class::Dictionary => "Dictionaries",
            Class::Function => "Functions",
            Class::Enum => "Enums",
            Class::Type => "Types",
            Class::Sequence => "Sequences",
        }
    }

    pub fn has_rows(self) -> bool {
        self <= Class::Dictionary
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Object {
    pub schema: String,
    pub name: String,
    pub class: Class,
    /// Shown after the name. For functions the arguments, which tell overloads apart.
    pub detail: String,
    /// The server's own id, only set where the name is not enough.
    pub id: String,
}

impl Object {
    pub fn new(schema: String, name: String, class: Class) -> Self {
        Self { schema, name, class, detail: String::new(), id: String::new() }
    }

    pub fn table(&self) -> Table {
        let view = self.class != Class::Table;
        Table { schema: self.schema.clone(), name: self.name.clone(), view }
    }
}

/// One part of an object's description, such as its indexes or its DDL.
#[derive(Clone, Debug)]
pub struct Section {
    pub title: &'static str,
    pub body: Body,
}

#[derive(Clone, Debug)]
pub enum Body {
    Rows(Rows),
    Text(String),
}

/// The parts that have anything in them.
fn sections<const N: usize>(parts: [(&'static str, Rows); N]) -> Vec<Section> {
    let parts = parts.into_iter().filter(|(_, rows)| !rows.rows.is_empty());
    parts
        .map(|(title, mut rows)| {
            rows.columns.iter_mut().for_each(|column| column.ty.clear());
            Section { title, body: Body::Rows(rows) }
        })
        .collect()
}

/// What a statement typed in an editor gave.
pub enum Answer {
    Rows(Rows),
    Explained(Explained),
}

/// Name and type of the columns of every table, by schema and table.
pub type Columns = HashMap<(String, String), Vec<(String, String)>>;

/// A staged edit. `row` holds the values as they were read.
#[derive(Clone, Debug)]
pub enum Change {
    Update { row: Vec<Cell>, set: Vec<(usize, Cell)> },
    Insert { values: Vec<(usize, Cell)> },
    Delete { row: Vec<Cell> },
}

#[derive(Clone, Debug, PartialEq)]
pub struct Statement {
    pub sql: String,
    /// Query that must return exactly 1 before `sql` may run.
    pub check: Option<String>,
    /// Goes into one Scylla batch with the others, with its write time as the only bound value.
    pub batch: bool,
}

/// Attached to the error of a save that stopped part way.
#[derive(Debug)]
pub struct Partial {
    pub saved: usize,
    total: usize,
}

impl std::fmt::Display for Partial {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        let Self { saved, total } = self;
        write!(f, "Change {} of {total} failed", saved + 1)?;
        match saved {
            0 => Ok(()),
            1 => write!(f, ". The one before it was saved"),
            _ => write!(f, ". The {saved} before it were saved"),
        }
    }
}

/// Whether an editor tab has changes that wait for a commit.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Transaction {
    #[default]
    None,
    Open,
    /// A statement in it failed, so the server only accepts a rollback.
    Failed,
}

#[derive(Clone)]
pub enum Sql {
    Pg(pg::Pg),
    Ch(ch::Ch),
    Cql(cql::Cql),
}

macro_rules! each {
    ($self:expr, $db:ident => $body:expr) => {
        match $self {
            Sql::Pg($db) => $body,
            Sql::Ch($db) => $body,
            Sql::Cql($db) => $body,
        }
    };
}

impl Sql {
    pub async fn connect(conn: Connection, secrets: Secrets, route: Route) -> Result<Self> {
        Ok(match conn.kind {
            Kind::Postgres => Sql::Pg(pg::Pg::connect(conn, secrets, route).await?),
            Kind::ClickHouse => Sql::Ch(ch::Ch::connect(conn, secrets, route).await?),
            Kind::Scylla => Sql::Cql(cql::Cql::connect(conn, secrets, route).await?),
            other => bail!("{} is not an SQL database", other.label()),
        })
    }

    /// A handle for one editor tab, so its transactions and settings stay its own.
    pub async fn session(&self) -> Result<Self> {
        Ok(match self {
            Sql::Pg(db) => Sql::Pg(db.session().await?),
            Sql::Ch(db) => Sql::Ch(db.session()),
            Sql::Cql(db) => Sql::Cql(db.clone()),
        })
    }

    /// Everything in the database, sorted by schema, then class.
    pub async fn objects(&self) -> Result<Vec<Object>> {
        each!(self, db => db.objects().await)
    }

    /// Columns, indexes, source and so on of one object.
    pub async fn inspect(&self, object: &Object) -> Result<Vec<Section>> {
        each!(self, db => db.inspect(object).await)
    }

    /// Read in one go, because suggestions need them without waiting.
    pub async fn columns(&self) -> Result<Columns> {
        let mut columns = Columns::new();
        for row in each!(self, db => db.columns().await)?.rows {
            if let Ok([Some(schema), Some(table), Some(name), ty]) = <[Cell; 4]>::try_from(row) {
                columns.entry((schema, table)).or_default().push((name, ty.unwrap_or_default()));
            }
        }
        Ok(columns)
    }

    pub async fn describe(&self, table: &Table) -> Result<Vec<Column>> {
        each!(self, db => db.describe(table).await)
    }

    pub async fn page(
        &self,
        table: &Table,
        columns: &[Column],
        filter: &str,
        sort: Option<(usize, bool)>,
        offset: usize,
    ) -> Result<Rows> {
        each!(self, db => db.page(table, columns, filter, sort, offset).await)
    }

    /// With `hold` PostgreSQL keeps the changes in a transaction until `finish`.
    /// What a statement under EXPLAIN changed is always undone.
    pub async fn query(&self, sql: &str, hold: bool, limit: usize) -> Result<Answer> {
        if let Some(sql) = explains(sql) {
            return match self {
                Sql::Pg(db) => {
                    let text = db.plan(&sql).await?;
                    Ok(Answer::Explained(Explained::Plan(plan::read(&text), text)))
                }
                Sql::Ch(db) => db.explain(&sql).await,
                Sql::Cql(_) => bail!("Scylla has no EXPLAIN. The Trace button shows what each node did"),
            };
        }
        let rows = match self {
            Sql::Pg(db) if hold => db.query_held(sql, limit).await,
            _ => each!(self, db => db.query(sql, limit).await),
        };
        rows.map(Answer::Rows)
    }

    pub async fn transaction(&self) -> Result<Transaction> {
        match self {
            Sql::Pg(db) => db.transaction().await,
            _ => Ok(Transaction::None),
        }
    }

    /// Commits or rolls back the open transaction.
    pub async fn finish(&self, commit: bool) -> Result<()> {
        match self {
            Sql::Pg(db) => db.finish(commit).await,
            _ => Ok(()),
        }
    }

    /// Runs a statement and tells what each node did. What it changed stays.
    pub async fn trace(&self, sql: &str) -> Result<Trace> {
        match self {
            Sql::Cql(db) => db.trace(sql).await,
            _ => bail!("Only Scylla has traces"),
        }
    }

    /// Asks the server to stop the statement this session is running.
    pub async fn cancel(&self) -> Result<()> {
        match self {
            Sql::Pg(db) => db.cancel().await,
            Sql::Ch(db) => db.cancel().await,
            // Scylla has no way to cancel. Dropping the request stops the client side.
            Sql::Cql(_) => Ok(()),
        }
    }

    pub fn statements(
        &self,
        table: &Table,
        columns: &[Column],
        changes: &[Change],
    ) -> Result<Vec<Statement>> {
        changes
            .iter()
            .map(|change| match self {
                Sql::Pg(_) => pg::statement(table, columns, change),
                Sql::Ch(_) => ch::statement(table, columns, change),
                Sql::Cql(_) => cql::statement(table, columns, change),
            })
            .collect()
    }

    pub async fn apply(&self, statements: Vec<Statement>) -> Result<()> {
        each!(self, db => db.apply(statements).await)
    }

    /// Like `apply`, but as part of what an editor tab does. With `hold`, or when a transaction is
    /// open already, PostgreSQL keeps the changes in it until `finish`.
    pub async fn apply_here(&self, statements: Vec<Statement>, hold: bool) -> Result<()> {
        match self {
            Sql::Pg(db) => db.apply_here(statements, hold).await,
            _ => self.apply(statements).await,
        }
    }

    /// The table behind the result of a statement, if it plainly shows rows of one.
    pub async fn source(&self, sql: &str, rows: &Rows) -> Result<Option<Source>> {
        let kind = match self {
            Sql::Pg(_) => Kind::Postgres,
            Sql::Ch(_) => Kind::ClickHouse,
            Sql::Cql(_) => Kind::Scylla,
        };
        let Some(query) = Query::read(sql, kind).filter(|_| !rows.columns.is_empty()) else {
            return Ok(None);
        };
        let table = each!(self, db => db.find(query.schema.as_deref(), &query.table).await)?;
        let Some(table) = table.filter(|table| !table.view) else { return Ok(None) };
        let real = self.describe(&table).await?;
        Ok(query.source(table, real, rows, kind))
    }

    pub fn sortable(&self) -> bool {
        !matches!(self, Sql::Cql(_))
    }
}

/// Runs statements one by one where the server has no transactions.
async fn apply_in_order<F>(statements: &[Statement], run: impl Fn(Statement) -> F) -> Result<()>
where
    F: Future<Output = Result<()>>,
{
    for (done, statement) in statements.iter().enumerate() {
        if let Err(err) = run(statement.clone()).await {
            return Err(err.context(Partial { saved: done, total: statements.len() }));
        }
    }
    Ok(())
}

pub fn first_word(sql: &str) -> String {
    let word = skip_comments(sql).chars().take_while(|c| c.is_ascii_alphabetic());
    word.collect::<String>().to_ascii_lowercase()
}

/// The text after its first word.
fn after_word(sql: &str) -> &str {
    skip_comments(sql).trim_start_matches(|c: char| c.is_ascii_alphabetic())
}

/// The statement to send if this one asks for a plan. `ANALYZE SELECT …` works like
/// `EXPLAIN ANALYZE SELECT …`, but `ANALYZE some_table` still updates statistics.
fn explains(sql: &str) -> Option<String> {
    match &*first_word(sql) {
        "explain" => return Some(sql.to_string()),
        "analyze" | "analyse" => {}
        _ => return None,
    }
    let mut rest = after_word(sql);
    if first_word(rest) == "verbose" {
        rest = after_word(rest);
    }
    let after = after_word(rest);
    let whole = !after.starts_with(|c: char| c.is_alphanumeric() || matches!(c, '_' | '$' | '.'));
    let query = match &*first_word(rest) {
        "select" | "with" => whole,
        // A table can have these names, but then no other name follows.
        "insert" | "update" | "delete" | "merge" => {
            whole && skip_comments(after).starts_with(|c: char| c.is_alphabetic() || c == '"')
        }
        _ => false,
    };
    query.then(|| format!("EXPLAIN {sql}"))
}

/// The query in a ClickHouse `EXPLAIN` or `EXPLAIN PLAN`, without the settings before it.
fn explained(sql: &str) -> Option<&str> {
    let mut rest = after_word(sql);
    if first_word(rest) == "plan" {
        rest = after_word(rest);
    }
    loop {
        rest = skip_comments(rest);
        let name = rest.find(|c: char| !c.is_alphanumeric() && c != '_').unwrap_or(rest.len());
        let Some(value) = skip_comments(&rest[name..]).strip_prefix('=').filter(|_| name > 0) else { break };
        let value = value.trim_start();
        let end = value.find(|c: char| c.is_whitespace() || c == ',').unwrap_or(value.len());
        let next = value[end..].trim_start();
        rest = next.strip_prefix(',').unwrap_or(next);
    }
    let query = rest.starts_with('(') || matches!(&*first_word(rest), "select" | "with");
    query.then_some(rest)
}

fn skip_comments(sql: &str) -> &str {
    let mut rest = sql.trim_start();
    loop {
        rest = if let Some(tail) = rest.strip_prefix("--") {
            tail.split_once('\n').map_or("", |(_, tail)| tail)
        } else if let Some(tail) = rest.strip_prefix("/*") {
            tail.split_once("*/").map_or("", |(_, tail)| tail)
        } else {
            return rest;
        }
        .trim_start();
    }
}

/// Byte ranges of the statements in a script, split on `;` outside quotes and comments.
pub fn split(text: &str) -> Vec<std::ops::Range<usize>> {
    let bytes = text.as_bytes();
    let (mut ranges, mut start, mut ix) = (vec![], 0, 0);
    let find = |from: usize, needle: &str| {
        text.get(from..).and_then(|t| t.find(needle)).map_or(text.len(), |n| from + n + needle.len())
    };
    while ix < bytes.len() {
        match bytes[ix] {
            quote @ (b'\'' | b'"' | b'`') => {
                ix += 1;
                // A doubled quote just closes and reopens, which gives the same result.
                while ix < bytes.len() && bytes[ix] != quote {
                    ix += 1;
                }
                ix += 1;
            }
            b'-' if bytes.get(ix + 1) == Some(&b'-') => ix = find(ix, "\n"),
            b'/' if bytes.get(ix + 1) == Some(&b'*') => ix = find(ix + 2, "*/"),
            b'$' => {
                // PostgreSQL dollar quoting: $$ ... $$ or $tag$ ... $tag$.
                let tag = text[ix + 1..]
                    .find('$')
                    .map(|n| &text[ix..ix + n + 2])
                    .filter(|tag| {
                        let name = &tag[1..tag.len() - 1];
                        name.chars().all(|c| c.is_alphanumeric() || c == '_')
                            && !name.starts_with(|c: char| c.is_ascii_digit())
                    });
                ix = tag.map_or(ix + 1, |tag| find(ix + tag.len(), tag));
            }
            b';' => {
                ranges.push(start..ix);
                ix += 1;
                start = ix;
            }
            _ => ix += 1,
        }
    }
    ranges.push(start..text.len());
    ranges.retain(|range| !first_word(&text[range.clone()]).is_empty());
    ranges
}
