use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, anyhow, bail};
use futures::TryStreamExt;
use tokio::sync::Mutex;
use tokio_postgres::config::SslMode;
use tokio_postgres::error::SqlState;
use tokio_postgres::{Client, Config, NoTls, SimpleQueryMessage};
use tokio_postgres_rustls::MakeRustlsConnect;

use super::{Cell, Change, Column, PAGE, Rows, Statement, Table, Transaction, first_word};
use crate::config::{Connection, Secrets};
use crate::net::{self, Route};

/// How long to read past the row cap before cancelling the statement.
const PATIENCE: Duration = Duration::from_millis(300);

#[derive(Clone)]
pub struct Pg(Arc<Inner>);

struct Inner {
    conn: Connection,
    secrets: Secrets,
    route: Route,
    client: Mutex<Arc<Client>>,
}

/// The driver prints only "db error", so pull the server's message out.
fn explain(err: tokio_postgres::Error) -> anyhow::Error {
    let Some(db) = err.as_db_error() else { return anyhow!(err) };
    let mut text = format!("{}: {}", db.severity(), db.message());
    for (label, extra) in [("Detail", db.detail()), ("Hint", db.hint())] {
        if let Some(extra) = extra {
            text += &format!("\n{label}: {extra}");
        }
    }
    anyhow!(text)
}

fn tls(conn: &Connection) -> Result<Option<MakeRustlsConnect>> {
    if !conn.tls {
        return Ok(None);
    }
    Ok(Some(MakeRustlsConnect::new(net::tls_config(conn, Some(&conn.first_host()?.0))?)))
}

async fn open(conn: &Connection, secrets: &Secrets, route: &Route) -> Result<Client> {
    let (host, port) = conn.first_host()?;
    let local = route.forward(&host, port).await?;
    let mut config = Config::new();
    config
        .host(&host)
        .port(local.map_or(port, |local| local.port()))
        .user(if conn.user.is_empty() { "postgres" } else { &conn.user })
        .password(&secrets.password)
        .application_name("dataview")
        .connect_timeout(net::CONNECT_TIMEOUT);
    if let Some(local) = local {
        // Dial the tunnel, but keep the real name above for the certificate check.
        config.hostaddr(local.ip());
    }
    if !conn.database.is_empty() {
        config.dbname(&conn.database);
    }
    if conn.read_only {
        config.options("-c default_transaction_read_only=on");
    }
    // The connection future does the socket work and ends when the client is dropped.
    match tls(conn)? {
        Some(tls) => {
            config.ssl_mode(SslMode::Require);
            let (client, connection) = config.connect(tls).await.map_err(explain)?;
            tokio::spawn(connection);
            Ok(client)
        }
        None => {
            config.ssl_mode(SslMode::Disable);
            let (client, connection) = config.connect(NoTls).await.map_err(explain)?;
            tokio::spawn(connection);
            Ok(client)
        }
    }
}

impl Pg {
    pub async fn connect(conn: Connection, secrets: Secrets, route: Route) -> Result<Self> {
        let client = open(&conn, &secrets, &route).await?;
        Ok(Self(Arc::new(Inner { conn, secrets, route, client: Mutex::new(Arc::new(client)) })))
    }

    pub async fn session(&self) -> Result<Self> {
        Self::connect(self.0.conn.clone(), self.0.secrets.clone(), self.0.route.clone()).await
    }

    async fn client(&self) -> Result<Arc<Client>> {
        let mut client = self.0.client.lock().await;
        if client.is_closed() {
            *client = Arc::new(open(&self.0.conn, &self.0.secrets, &self.0.route).await?);
            // Not retried silently: an open transaction or temp table went away with the old one.
            bail!("The connection was lost and has been reopened. Run it again.");
        }
        Ok(client.clone())
    }

    pub async fn cancel(&self) -> Result<()> {
        let token = self.0.client.lock().await.cancel_token();
        match tls(&self.0.conn)? {
            Some(tls) => token.cancel_query(tls).await,
            None => token.cancel_query(NoTls).await,
        }
        .map_err(explain)
    }

    /// The server blocks writes on a read-only connection. This stops turning that off.
    fn allow(&self, sql: &str) -> Result<()> {
        if self.0.conn.read_only {
            let lower = sql.to_ascii_lowercase();
            let flat = lower.split_whitespace().collect::<Vec<_>>().join(" ");
            if flat.contains("read_only")
                || flat.contains("read write")
                || matches!(first_word(sql).as_str(), "reset" | "discard")
            {
                bail!("This connection is read-only");
            }
        }
        Ok(())
    }

    pub async fn transaction(&self) -> Result<Transaction> {
        let sql = "SELECT now() <> statement_timestamp()";
        match self.client().await?.simple_query(sql).await {
            Ok(messages) => Ok(match messages.iter().any(
                |message| matches!(message, SimpleQueryMessage::Row(row) if row.get(0) == Some("t")),
            ) {
                true => Transaction::Open,
                false => Transaction::None,
            }),
            Err(err) if err.code() == Some(&SqlState::IN_FAILED_SQL_TRANSACTION) => {
                Ok(Transaction::Failed)
            }
            Err(err) => Err(explain(err)),
        }
    }

    pub async fn finish(&self, commit: bool) -> Result<()> {
        let sql = if commit { "COMMIT" } else { "ROLLBACK" };
        self.client().await?.batch_execute(sql).await.map_err(explain)
    }

    /// Like `query`, but opens a transaction first if there is none.
    pub async fn query_held(&self, sql: &str, limit: usize) -> Result<Rows> {
        let own = ["begin", "start", "commit", "end", "rollback", "abort"];
        let begin = !own.contains(&&*first_word(sql))
            && self.transaction().await? == Transaction::None;
        if begin {
            self.client().await?.batch_execute("BEGIN").await.map_err(explain)?;
        }
        let result = self.query(sql, limit).await;
        if begin && result.is_err() {
            // Nothing else is in it yet, so do not leave a failed transaction to clean up.
            self.finish(false).await.ok();
        }
        result
    }

    /// Runs an EXPLAIN. With ANALYZE that runs the statement in it, so what it changed is undone.
    pub async fn plan(&self, sql: &str) -> Result<String> {
        self.allow(sql)?;
        let (begin, undo) = match self.transaction().await? {
            Transaction::Open => ("SAVEPOINT dataview", "ROLLBACK TO dataview; RELEASE dataview"),
            Transaction::None => ("BEGIN", "ROLLBACK"),
            Transaction::Failed => bail!("The transaction failed. Roll it back first"),
        };
        let client = self.client().await?;
        client.batch_execute(begin).await.map_err(explain)?;
        let plan = async {
            // Fails on more than one statement. A COMMIT after the first would keep its changes.
            client.prepare(sql).await?;
            client.simple_query(sql).await
        }
        .await;
        let undone = client.batch_execute(undo).await;
        // A lost connection is undone by the server.
        if let Err(err) = undone && !client.is_closed() {
            return Err(explain(err).context("Could not undo the statement. Run ROLLBACK now"));
        }
        let lines = plan.map_err(explain)?.into_iter().filter_map(|message| match message {
            SimpleQueryMessage::Row(row) => row.get(0).map(str::to_string),
            _ => None,
        });
        Ok(lines.collect::<Vec<_>>().join("\n"))
    }

    pub async fn query(&self, sql: &str, limit: usize) -> Result<Rows> {
        self.allow(sql)?;
        // Stopping early cancels the statement, so only do that for a plain read. Inside a
        // transaction it would abort the whole transaction, so there the rest is read and dropped.
        let read = matches!(first_word(sql).as_str(), "select" | "table" | "values");
        let can_cancel = read && self.transaction().await? == Transaction::None;
        self.run(sql, can_cancel, limit).await
    }

    pub(super) async fn run(&self, sql: &str, can_cancel: bool, limit: usize) -> Result<Rows> {
        let client = self.client().await?;
        // The simple protocol returns every type as text, in the same form it accepts back.
        let stream = client.simple_query_raw(sql).await.map_err(explain)?;
        futures::pin_mut!(stream);
        let mut out = Rows::default();
        let (mut full, mut cancelled) = (None, false);
        loop {
            match stream.try_next().await {
                Ok(Some(SimpleQueryMessage::RowDescription(columns))) => {
                    out = Rows {
                        columns: columns.iter().map(|c| Column::plain(c.name(), "")).collect(),
                        ..Default::default()
                    };
                }
                Ok(Some(SimpleQueryMessage::Row(row))) => {
                    if out.rows.len() < limit {
                        let cells = (0..row.len()).map(|ix| row.get(ix).map(str::to_string));
                        out.rows.push(cells.collect());
                    } else {
                        out.more = true;
                        // Most results are over sooner than a cancel would take.
                        let since = *full.get_or_insert_with(Instant::now);
                        if can_cancel && !cancelled && since.elapsed() > PATIENCE {
                            cancelled = true;
                            self.cancel().await?;
                        }
                    }
                }
                Ok(Some(SimpleQueryMessage::CommandComplete(count))) => {
                    if out.columns.is_empty() {
                        out.note = format!("{count} {} affected", if count == 1 { "row" } else { "rows" });
                    }
                }
                Ok(Some(_)) => {}
                Ok(None) => {
                    if cancelled {
                        // It finished before the cancel arrived. Give that something harmless to
                        // hit, or it would stop the next statement.
                        client.simple_query("SELECT pg_sleep(1)").await.ok();
                    }
                    break;
                }
                Err(_) if cancelled => break,
                Err(err) => return Err(explain(err)),
            }
        }
        Ok(out)
    }

    /// The table a name means in this session.
    pub async fn find(&self, schema: Option<&str>, name: &str) -> Result<Option<Table>> {
        let path: Vec<_> = schema.into_iter().chain([name]).map(ident).collect();
        let rows = self
            .query_all(&format!(
                "SELECT n.nspname, c.relname, c.relkind NOT IN ('r', 'p')
                 FROM pg_catalog.pg_class c
                 JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
                 WHERE c.oid = pg_catalog.to_regclass({})",
                literal(&path.join(".")),
            ))
            .await?;
        Ok(rows.into_iter().next().map(|[schema, name, view]| Table { schema, name, view: view == "t" }))
    }

    pub async fn describe(&self, table: &Table) -> Result<Vec<Column>> {
        let rows = self
            .query_all(&format!(
                "SELECT a.attname, pg_catalog.format_type(a.atttypid, a.atttypmod),
                        COALESCE(a.attnum = ANY (i.indkey), false),
                        a.attgenerated = '' AND a.attidentity <> 'a',
                        a.atthasdef OR a.attidentity <> ''
                 FROM pg_catalog.pg_attribute a
                 LEFT JOIN pg_catalog.pg_index i ON i.indrelid = a.attrelid AND i.indisprimary
                 WHERE a.attrelid = {}::regclass AND a.attnum > 0 AND NOT a.attisdropped
                 ORDER BY a.attnum",
                literal(&target(table)),
            ))
            .await?;
        if rows.is_empty() {
            bail!("{} was not found", target(table));
        }
        Ok(rows
            .into_iter()
            .map(|[name, ty, key, writable, auto]| Column {
                name,
                ty,
                key: key == "t",
                editable: writable == "t",
                insertable: writable == "t",
                auto: auto == "t",
            })
            .collect())
    }

    /// Metadata query: no row cap, fixed width, never NULL.
    pub(super) async fn query_all<const N: usize>(&self, sql: &str) -> Result<Vec<[String; N]>> {
        let messages = self.client().await?.simple_query(sql).await.map_err(explain)?;
        Ok(messages
            .iter()
            .filter_map(|message| match message {
                SimpleQueryMessage::Row(row) => {
                    Some(std::array::from_fn(|ix| row.get(ix).unwrap_or_default().to_string()))
                }
                _ => None,
            })
            .collect())
    }

    pub async fn page(
        &self,
        table: &Table,
        columns: &[Column],
        filter: &str,
        sort: Option<(usize, bool)>,
        offset: usize,
    ) -> Result<Rows> {
        let names: Vec<_> = columns.iter().map(|c| ident(&c.name)).collect();
        let mut sql = format!("SELECT {} FROM {}", names.join(", "), target(table));
        if !filter.trim().is_empty() {
            // The line break keeps a trailing `--` comment from eating the rest.
            sql += &format!(" WHERE ({filter}\n)");
        }
        let mut order: Vec<_> = sort
            .iter()
            .map(|(ix, desc)| format!("{}{}", names[*ix], if *desc { " DESC" } else { "" }))
            .collect();
        // Without a full order, pages could repeat or skip rows.
        order.extend(columns.iter().zip(&names).filter(|(c, _)| c.key).map(|(_, n)| n.clone()));
        if !order.is_empty() {
            sql += &format!(" ORDER BY {}", order.join(", "));
        }
        sql += &format!(" LIMIT {} OFFSET {offset}", PAGE + 1);
        let mut rows = self.run(&sql, false, PAGE).await?;
        rows.columns = columns.to_vec();
        Ok(rows)
    }

    pub async fn apply(&self, statements: Vec<Statement>) -> Result<()> {
        // A connection of its own: if this is interrupted, closing it rolls everything back.
        let client = open(&self.0.conn, &self.0.secrets, &self.0.route).await?;
        client.batch_execute("BEGIN").await.map_err(explain)?;
        change(&client, &statements).await?;
        client.batch_execute("COMMIT").await.map_err(explain).context("Commit failed")
    }

    /// Saves in this session, so inside its open transaction if it has one.
    pub async fn apply_here(&self, statements: Vec<Statement>, hold: bool) -> Result<()> {
        let own = match self.transaction().await? {
            Transaction::None => true,
            Transaction::Open => false,
            Transaction::Failed => bail!("The transaction failed. Roll it back first"),
        };
        let client = self.client().await?;
        let begin = if own { "BEGIN" } else { "SAVEPOINT dataview" };
        client.batch_execute(begin).await.map_err(explain)?;
        if let Err(err) = change(&client, &statements).await {
            let undo = if own { "ROLLBACK" } else { "ROLLBACK TO dataview; RELEASE dataview" };
            // A lost connection is undone by the server.
            if let Err(undone) = client.batch_execute(undo).await && !client.is_closed() {
                return Err(explain(undone).context("Could not undo the changes. Run ROLLBACK now"));
            }
            return Err(err);
        }
        let end = match own {
            true if hold => return Ok(()),
            true => "COMMIT",
            false => "RELEASE dataview",
        };
        client.batch_execute(end).await.map_err(explain).context("Commit failed")
    }
}

/// Runs changes that must each hit one row. The caller has a transaction open.
async fn change(client: &Client, statements: &[Statement]) -> Result<()> {
    for statement in statements {
        let results = client
            .simple_query(&statement.sql)
            .await
            .map_err(|err| explain(err).context("Nothing was saved"))?;
        let count = results.iter().find_map(|message| match message {
            SimpleQueryMessage::CommandComplete(count) => Some(*count),
            _ => None,
        });
        if count != Some(1) {
            bail!(
                "Nothing was saved. This changed {} rows instead of 1, so the row was \
                 probably changed or removed by someone else:\n{}",
                count.unwrap_or(0),
                statement.sql,
            );
        }
    }
    Ok(())
}

pub fn ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

pub(super) fn literal(text: &str) -> String {
    if text.contains('\\') {
        // The E form means the same whatever standard_conforming_strings is set to.
        format!("E'{}'", text.replace('\\', "\\\\").replace('\'', "''"))
    } else {
        format!("'{}'", text.replace('\'', "''"))
    }
}

fn value(cell: &Cell) -> String {
    cell.as_deref().map_or("NULL".into(), literal)
}

pub(super) fn target(table: &Table) -> String {
    format!("{}.{}", ident(&table.schema), ident(&table.name))
}

pub fn statement(table: &Table, columns: &[Column], change: &Change) -> Result<Statement> {
    let target = target(table);
    let row_filter = |row: &[Cell]| {
        let keys: Vec<_> = columns
            .iter()
            .zip(row)
            .filter(|(column, _)| column.key)
            .map(|(column, cell)| format!("{} = {}", ident(&column.name), value(cell)))
            .collect();
        if keys.is_empty() {
            bail!("{target} has no primary key, so a single row cannot be picked out");
        }
        Ok(keys.join(" AND "))
    };
    let sql = match change {
        Change::Update { row, set } => {
            let set: Vec<_> = set
                .iter()
                .map(|(ix, cell)| format!("{} = {}", ident(&columns[*ix].name), value(cell)))
                .collect();
            format!("UPDATE {target} SET {} WHERE {}", set.join(", "), row_filter(row)?)
        }
        Change::Delete { row } => format!("DELETE FROM {target} WHERE {}", row_filter(row)?),
        Change::Insert { values } if values.is_empty() => {
            format!("INSERT INTO {target} DEFAULT VALUES")
        }
        Change::Insert { values } => {
            let names: Vec<_> = values.iter().map(|(ix, _)| ident(&columns[*ix].name)).collect();
            let cells: Vec<_> = values.iter().map(|(_, cell)| value(cell)).collect();
            format!("INSERT INTO {target} ({}) VALUES ({})", names.join(", "), cells.join(", "))
        }
    };
    Ok(Statement { sql, check: None, batch: false })
}
