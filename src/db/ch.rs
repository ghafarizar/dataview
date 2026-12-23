use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context as _, Result, anyhow, bail};
use futures::StreamExt;
use reqwest::Client;
use serde_json::Value;

use super::plan::{self, Explained};
use super::{
    Answer, Body, Cell, Change, Class, Column, Object, PAGE, Rows, Section, Statement, Table, apply_in_order,
    explained, sections,
};
use crate::config::{Connection, Secrets, new_id};
use crate::net::{self, Route};

const FORMAT: &str = "JSONCompactEachRowWithNamesAndTypes";

#[derive(Clone)]
pub struct Ch {
    http: Client,
    url: String,
    conn: Arc<Connection>,
    password: Arc<str>,
    /// Set for editor tabs, so `SET` and temporary tables last between runs.
    session: Option<Arc<str>>,
    query_prefix: Arc<str>,
    query_count: Arc<AtomicU64>,
    /// Kept because dropping it closes the SSH tunnel.
    _route: Route,
}

impl Ch {
    pub async fn connect(conn: Connection, secrets: Secrets, route: Route) -> Result<Self> {
        let (host, port) = conn.first_host()?;
        let mut builder = Client::builder().connect_timeout(net::CONNECT_TIMEOUT).no_proxy();
        let mut port = port;
        if let Some(local) = route.forward(&host, port).await? {
            // Keep the real host name in the URL so TLS and virtual hosts still work.
            builder = builder.resolve(&host, local);
            port = local.port();
        }
        if conn.tls {
            builder = builder.tls_backend_preconfigured(net::tls_config(&conn, Some(&host))?);
        }
        let scheme = if conn.tls { "https" } else { "http" };
        let host = if host.contains(':') { format!("[{host}]") } else { host };
        let db = Self {
            http: builder.build()?,
            url: format!("{scheme}://{host}:{port}/"),
            conn: conn.into(),
            password: secrets.password.into(),
            session: None,
            query_prefix: new_id().into(),
            query_count: Default::default(),
            _route: route,
        };
        db.query("SELECT 1", 1).await?;
        Ok(db)
    }

    pub fn session(&self) -> Self {
        Self {
            session: Some(new_id().into()),
            query_prefix: new_id().into(),
            query_count: Default::default(),
            ..self.clone()
        }
    }

    fn query_id(&self, number: u64) -> String {
        format!("dataview-{}-{number}", self.query_prefix)
    }

    pub async fn cancel(&self) -> Result<()> {
        let id = self.query_id(self.query_count.load(Ordering::SeqCst));
        // Sent outside the session, which is locked by the query being stopped.
        let killer = Self { session: None, query_prefix: new_id().into(), ..self.clone() };
        killer.send(&format!("KILL QUERY WHERE query_id = '{id}' ASYNC"), "", false).await?;
        Ok(())
    }

    async fn send(&self, sql: &str, id: &str, read_only: bool) -> Result<reqwest::Response> {
        let mut params = vec![
            ("default_format", FORMAT),
            ("output_format_json_quote_64bit_integers", "1"),
            ("output_format_json_quote_denormals", "1"),
            ("output_format_json_quote_decimals", "1"),
            ("mutations_sync", "2"),
        ];
        if !id.is_empty() {
            params.push(("query_id", id));
        }
        if !self.conn.database.is_empty() {
            params.push(("database", &self.conn.database));
        }
        if let Some(session) = &self.session {
            params.extend([("session_id", &**session), ("session_timeout", "3600")]);
        }
        if read_only {
            // 2 blocks writes and also blocks changing this setting back.
            params.push(("readonly", "2"));
        }
        let user = if self.conn.user.is_empty() { "default" } else { &self.conn.user };
        let response = self
            .http
            .post(&self.url)
            .query(&params)
            .header("X-ClickHouse-User", user)
            .header("X-ClickHouse-Key", &*self.password)
            .body(sql.to_string())
            .send()
            .await
            .context("Could not reach ClickHouse")?;
        if !response.status().is_success() {
            let status = response.status();
            let text = response.text().await?;
            bail!("{}", if text.is_empty() { status.to_string() } else { text.trim().to_string() });
        }
        Ok(response)
    }

    pub async fn query(&self, sql: &str, limit: usize) -> Result<Rows> {
        self.run(sql, limit).await
    }

    /// Runs an EXPLAIN of any kind.
    pub async fn explain(&self, sql: &str) -> Result<Answer> {
        let text = |rows: Rows| {
            let lines: Vec<_> = rows.rows.into_iter().filter_map(|mut row| row.pop()?).collect();
            lines.join("\n")
        };
        let rows = self.run(sql, usize::MAX).await?;
        // EXPLAIN ESTIMATE gives a table.
        if rows.columns.len() != 1 {
            return Ok(Answer::Rows(rows));
        }
        let shown = text(rows);
        let plan = if shown.starts_with('[') {
            plan::read(&shown)
        } else if let Some(query) = explained(sql) {
            // Asking again is safe, as without ANALYZE nothing runs. An old server may not know JSON.
            let sql = format!("EXPLAIN PLAN json = 1, indexes = 1, description = 1 {query}");
            self.run(&sql, usize::MAX).await.ok().and_then(|rows| plan::read(&text(rows)))
        } else {
            plan::clickhouse(&shown)
        };
        Ok(Answer::Explained(Explained::Plan(plan, shown)))
    }

    async fn run(&self, sql: &str, limit: usize) -> Result<Rows> {
        let id = self.query_id(self.query_count.fetch_add(1, Ordering::SeqCst) + 1);
        let response = self.send(sql, &id, self.conn.read_only).await?;
        let format = response.headers().get("X-ClickHouse-Format").and_then(|f| f.to_str().ok());
        // A FORMAT clause in the query wins, so show that output as plain lines.
        let raw = format.is_some_and(|format| format != FORMAT);
        let mut out = Rows::default();
        if raw {
            out.columns.push(Column::plain("output", ""));
        }
        let mut names: Option<Vec<String>> = None;
        let mut buffer = Vec::new();
        let mut body = response.bytes_stream();
        let mut open = true;
        while open {
            match body.next().await {
                Some(chunk) => buffer.extend_from_slice(&chunk.context("The reply was cut off")?),
                None => {
                    open = false;
                    if !buffer.is_empty() && !buffer.ends_with(b"\n") {
                        buffer.push(b'\n');
                    }
                }
            }
            let mut used = 0;
            while let Some(end) = buffer[used..].iter().position(|b| *b == b'\n') {
                let line = String::from_utf8_lossy(&buffer[used..used + end]).into_owned();
                used += end + 1;
                if raw {
                    out.rows.push(vec![Some(line)]);
                } else if !line.is_empty() {
                    let Ok(values) = serde_json::from_str::<Vec<Value>>(&line) else {
                        // Errors after the first rows arrive as text inside the body.
                        let rest = String::from_utf8_lossy(&buffer[used..]).into_owned();
                        bail!("{}", format!("{line}\n{rest}").trim());
                    };
                    let cells = values.into_iter().map(cell);
                    if out.columns.is_empty() {
                        match names.take() {
                            None => names = Some(cells.flatten().collect()),
                            Some(names) => {
                                out.columns = names
                                    .into_iter()
                                    .zip(cells.flatten())
                                    .map(|(name, ty)| Column::plain(name, ty))
                                    .collect();
                            }
                        }
                        continue;
                    }
                    out.rows.push(cells.collect());
                }
                if out.rows.len() > limit {
                    out.rows.truncate(limit);
                    out.more = true;
                    drop(body);
                    self.cancel().await.ok();
                    return Ok(out);
                }
            }
            buffer.drain(..used);
        }
        if out.columns.is_empty() {
            out.note = "Done".into();
        }
        Ok(out)
    }

    pub async fn objects(&self) -> Result<Vec<Object>> {
        let rows = self
            .run(
                "SELECT * FROM (
                     SELECT database, name,
                         multiIf(engine = 'MaterializedView', 'm', engine LIKE '%View', 'v',
                                 engine = 'Dictionary', 'd', 't') AS class
                     FROM system.tables WHERE NOT is_temporary AND name NOT LIKE '.inner%'
                     UNION ALL
                     SELECT '(global)', name, 'f' FROM system.functions WHERE origin != 'System')
                 ORDER BY multiIf(lower(database) IN ('system', 'information_schema'), 2,
                                  database = '(global)', 1, 0), database,
                          position('tvmdf', class), name",
                usize::MAX,
            )
            .await?;
        Ok(rows
            .rows
            .into_iter()
            .filter_map(|row| {
                let [schema, name, class] = <[Cell; 3]>::try_from(row).ok()?;
                let class = match &*class? {
                    "m" => Class::MaterializedView,
                    "v" => Class::View,
                    "d" => Class::Dictionary,
                    "f" => Class::Function,
                    _ => Class::Table,
                };
                Some(Object::new(schema?, name?, class))
            })
            .collect())
    }

    pub async fn columns(&self) -> Result<Rows> {
        let sql = "SELECT database, table, name, type FROM system.columns
                   ORDER BY database, table, position";
        self.run(sql, usize::MAX).await
    }

    pub async fn inspect(&self, object: &Object) -> Result<Vec<Section>> {
        let (schema, name) = (literal(&object.schema), literal(&object.name));
        let ddl = if object.class == Class::Function {
            format!("SELECT create_query FROM system.functions WHERE name = {name}")
        } else {
            format!("SHOW CREATE TABLE {}", target(&object.table()))
        };
        let ddl = async {
            let rows = self.run(&ddl, usize::MAX).await?;
            let text = rows.rows.into_iter().flatten().flatten().next();
            anyhow::Ok(Section { title: "DDL", body: Body::Text(text.unwrap_or_default()) })
        };
        if object.class == Class::Function {
            return Ok(vec![ddl.await?]);
        }
        let columns = format!(
            "SELECT name AS column, type,
                    trimBoth(concat(default_kind, ' ', default_expression)) AS default,
                    arrayStringConcat(arrayFilter(x -> x != '', [
                        if(is_in_primary_key, 'primary', ''), if(is_in_sorting_key, 'sorting', ''),
                        if(is_in_partition_key, 'partition', '')]), ', ') AS key,
                    compression_codec AS codec, comment
             FROM system.columns WHERE database = {schema} AND table = {name} ORDER BY position"
        );
        let indexes = format!(
            "SELECT name AS index, type_full AS type, expr AS expression, granularity
             FROM system.data_skipping_indices WHERE database = {schema} AND table = {name}"
        );
        let properties = format!(
            "SELECT p.1 AS property, p.2 AS value FROM (
                 SELECT arrayJoin([
                     ('Engine', engine_full), ('Primary key', primary_key),
                     ('Sorting key', sorting_key), ('Partition key', partition_key),
                     ('Rows', ifNull(toString(total_rows), '')),
                     ('Size on disk', ifNull(formatReadableSize(total_bytes), '')),
                     ('Comment', comment)]) AS p
                 FROM system.tables WHERE database = {schema} AND name = {name})
             WHERE p.2 != ''"
        );
        let (columns, indexes, properties, ddl) = futures::try_join!(
            self.run(&columns, usize::MAX),
            self.run(&indexes, usize::MAX),
            self.run(&properties, usize::MAX),
            ddl,
        )?;
        let mut out = sections([
            ("Columns", columns),
            ("Skipping indexes", indexes),
            ("Properties", properties),
        ]);
        out.push(ddl);
        Ok(out)
    }

    /// The table a name means in this session. A temporary one hides others, and is not looked into.
    pub async fn find(&self, schema: Option<&str>, name: &str) -> Result<Option<Table>> {
        let place = match schema {
            Some(schema) => format!("database = {}", literal(schema)),
            None => "(is_temporary OR database = currentDatabase())".into(),
        };
        let sql = format!(
            "SELECT database, name, is_temporary OR engine LIKE '%View' OR engine = 'Dictionary'
             FROM system.tables WHERE {place} AND name = {}",
            literal(name),
        );
        let mut rows = self.run(&sql, usize::MAX).await?.rows;
        let row = rows.pop().filter(|_| rows.is_empty()).and_then(|row| <[Cell; 3]>::try_from(row).ok());
        Ok(row.and_then(|[schema, name, view]| {
            Some(Table { schema: schema?, name: name?, view: view? != "0" })
        }))
    }

    pub async fn describe(&self, table: &Table) -> Result<Vec<Column>> {
        let rows = self
            .run(
                &format!(
                    "SELECT name, type, is_in_sorting_key, is_in_partition_key OR is_in_primary_key,
                            default_kind = 'DEFAULT'
                     FROM system.columns WHERE database = {} AND table = {}
                       AND default_kind NOT IN ('MATERIALIZED', 'ALIAS', 'EPHEMERAL')
                     ORDER BY position",
                    literal(&table.schema),
                    literal(&table.name),
                ),
                usize::MAX,
            )
            .await?;
        if rows.rows.is_empty() {
            bail!("{} was not found", target(table));
        }
        Ok(rows
            .rows
            .into_iter()
            .filter_map(|row| {
                let [name, ty, sorting, fixed, default] = <[Cell; 5]>::try_from(row).ok()?;
                let (ty, key) = (ty?, sorting? == "1");
                let simple = is_simple(&ty);
                // ClickHouse cannot update columns that decide where a row is stored.
                let editable = simple && !key && fixed? != "1";
                Some(Column {
                    name: name?,
                    ty,
                    key,
                    editable,
                    insertable: simple,
                    auto: default? == "1",
                })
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
            sql += &format!(" WHERE ({filter}\n)");
        }
        if let Some((ix, desc)) = sort {
            sql += &format!(" ORDER BY {}{}", names[ix], if desc { " DESC" } else { "" });
        } else {
            // The table's own order keeps pages stable and is cheap to read.
            let key = self
                .run(
                    &format!(
                        "SELECT sorting_key FROM system.tables WHERE database = {} AND name = {}",
                        literal(&table.schema),
                        literal(&table.name),
                    ),
                    1,
                )
                .await?;
            let key = key.rows.into_iter().flatten().flatten().next().unwrap_or_default();
            if !key.is_empty() {
                sql += &format!(" ORDER BY {key}");
            }
        }
        sql += &format!(" LIMIT {} OFFSET {offset}", PAGE + 1);
        let mut rows = self.query(&sql, PAGE).await?;
        rows.columns = columns.to_vec();
        Ok(rows)
    }

    pub async fn apply(&self, statements: Vec<Statement>) -> Result<()> {
        apply_in_order(&statements, |statement| async move {
            if let Some(check) = &statement.check {
                let rows = self.query(check, 1).await?;
                let count = rows.rows.into_iter().flatten().flatten().next().unwrap_or_default();
                if count != "1" {
                    bail!(
                        "{count} rows match instead of 1. ClickHouse has no unique keys, so this \
                         would change the wrong number of rows:\n{}",
                        statement.sql,
                    );
                }
            }
            let Err(err) = self.query(&statement.sql, 1).await else { return Ok(()) };
            let lost = err.chain().filter_map(|cause| cause.downcast_ref::<reqwest::Error>());
            // Without an answer nobody knows, and a new row sent again would be there twice.
            Err(match lost.into_iter().any(|cause| !cause.is_connect()) {
                true => err.context(
                    "The connection was lost, so this change may be saved too. \
                     Look in a query tab before you save again",
                ),
                false => err,
            })
        })
        .await
    }
}

fn cell(value: Value) -> Cell {
    match value {
        Value::Null => None,
        Value::String(text) => Some(text),
        other => Some(other.to_string()),
    }
}

/// Types whose text form round-trips, so they can be compared and written as text.
fn is_simple(ty: &str) -> bool {
    let mut inner = ty;
    for wrapper in ["LowCardinality(", "Nullable("] {
        inner = inner.strip_prefix(wrapper).unwrap_or(inner);
    }
    let nested = [
        "Array", "Map", "Tuple", "Nested", "JSON", "Object", "Variant", "Dynamic",
        "AggregateFunction", "SimpleAggregateFunction", "Point", "Ring", "Polygon", "MultiPolygon",
        "LineString", "MultiLineString",
    ];
    !nested.iter().any(|name| inner.starts_with(name))
}

fn ident(name: &str) -> String {
    format!("`{}`", name.replace('\\', "\\\\").replace('`', "\\`"))
}

fn literal(text: &str) -> String {
    format!("'{}'", text.replace('\\', "\\\\").replace('\'', "\\'"))
}

fn target(table: &Table) -> String {
    format!("{}.{}", ident(&table.schema), ident(&table.name))
}

fn typed(column: &Column, cell: &Cell) -> String {
    match cell {
        None => "NULL".into(),
        // CAST would quietly turn a typo into NULL and 300 into 44 for an Int8.
        Some(text) => format!("accurateCast({}, {})", literal(text), literal(&column.ty)),
    }
}

pub fn statement(table: &Table, columns: &[Column], change: &Change) -> Result<Statement> {
    let target = target(table);
    // Rows have no unique key here, so match on every column that can be compared exactly.
    let row_filter = |row: &[Cell]| {
        let mut parts = vec![];
        for (column, cell) in columns.iter().zip(row) {
            if !is_simple(&column.ty) || column.ty.contains("Float") {
                continue;
            }
            let name = ident(&column.name);
            parts.push(match cell {
                None => format!("isNull({name})"),
                // Comparing key columns in their own type lets the server use the index.
                Some(_) if column.key => format!("{name} = {}", typed(column, cell)),
                Some(text) => format!("toString({name}) = {}", literal(text)),
            });
        }
        if parts.is_empty() {
            return Err(anyhow!("{target} has no column that can identify a row"));
        }
        Ok(parts.join(" AND "))
    };
    let checked = |action: &str, filter: String| Statement {
        sql: format!("ALTER TABLE {target} {action} WHERE {filter}"),
        check: Some(format!("SELECT count() FROM {target} WHERE {filter}")),
        batch: false,
    };
    Ok(match change {
        Change::Update { row, set } => {
            let set: Vec<_> = set
                .iter()
                .map(|(ix, cell)| {
                    format!("{} = {}", ident(&columns[*ix].name), typed(&columns[*ix], cell))
                })
                .collect();
            checked(&format!("UPDATE {}", set.join(", ")), row_filter(row)?)
        }
        Change::Delete { row } => checked("DELETE", row_filter(row)?),
        Change::Insert { values } => {
            if values.is_empty() {
                bail!("Fill in at least one column of the new row");
            }
            let names: Vec<_> = values.iter().map(|(ix, _)| ident(&columns[*ix].name)).collect();
            let cells: Vec<_> = values.iter().map(|(ix, cell)| typed(&columns[*ix], cell)).collect();
            Statement {
                sql: format!(
                    "INSERT INTO {target} ({}) VALUES ({})",
                    names.join(", "),
                    cells.join(", "),
                ),
                check: None,
                batch: false,
            }
        }
    })
}
