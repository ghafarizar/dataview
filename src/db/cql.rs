use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use bigdecimal::BigDecimal;
use futures::StreamExt;
use num_bigint::BigInt;
use scylla::client::session::Session;
use scylla::client::session_builder::SessionBuilder;
use scylla::errors::{DbError, ExecutionError, RequestAttemptError, TranslationError};
use scylla::observability::tracing::TracingInfo;
use scylla::policies::address_translator::{AddressTranslator, UntranslatedPeer};
use scylla::response::PagingState;
use scylla::statement::Statement as Cql3;
use scylla::statement::batch::{Batch, BatchType};
use scylla::value::{CqlValue, Row};
use serde_json::{Map, Value};
use time::{Date, OffsetDateTime, Time};

use super::plan::{Event, Trace};
use super::{
    Body, Cell, Change, Class, Column, Object, PAGE, Rows, Section, Statement, Table, apply_in_order, first_word, sections,
};
use crate::config::{Connection, Secrets};
use crate::net::{self, Route};

#[derive(Clone)]
pub struct Cql {
    session: Arc<Session>,
    read_only: bool,
}

/// The driver talks to every node by its own address, so each one gets its own forward.
struct Tunneled {
    route: Route,
    /// The driver pairs node IPs with the port it dialed first, which is the local tunnel port.
    port: u16,
}

#[async_trait::async_trait]
impl AddressTranslator for Tunneled {
    async fn translate_address(
        &self,
        peer: &UntranslatedPeer,
    ) -> Result<SocketAddr, TranslationError> {
        let address = peer.untranslated_address();
        match self.route.forward(&address.ip().to_string(), self.port).await {
            Ok(Some(local)) => Ok(local),
            Ok(None) => Ok(address),
            Err(err) => Err(TranslationError::IoError(Arc::new(std::io::Error::other(err)))),
        }
    }
}

fn timeline(info: TracingInfo) -> Trace {
    let (nodes, mut events) = (info.nodes().len(), info.events);
    // Every node counts from its own start, so times only compare within a node.
    events.sort_by_key(|event| {
        (event.source != info.coordinator, event.source, event.source_elapsed, event.event_id)
    });
    let mut last = HashMap::new();
    let events: Vec<_> = events
        .into_iter()
        .map(|event| {
            let at = f64::from(event.source_elapsed.unwrap_or(0));
            let node = event.source.map(|node| node.to_string()).unwrap_or_default();
            let thread = event.thread.unwrap_or_default();
            let since = last.insert((node.clone(), thread.clone()), at).unwrap_or(0.);
            Event { node, thread, activity: event.activity.unwrap_or_default(), at, since }
        })
        .collect();
    let duration = f64::from(info.duration.unwrap_or(0));
    let mut summary = vec![
        ("Duration".to_string(), format!("{} ms", duration / 1000.)),
        ("Nodes".to_string(), nodes.to_string()),
    ];
    summary.extend(info.coordinator.map(|node| ("Coordinator".to_string(), node.to_string())));
    let level = info.parameters.and_then(|mut all| all.remove("consistency_level"));
    summary.extend(level.map(|level| ("Consistency".to_string(), level)));
    Trace { total: events.iter().map(|event| event.at).fold(duration, f64::max), events, summary }
}

impl Cql {
    pub async fn connect(conn: Connection, secrets: Secrets, route: Route) -> Result<Self> {
        let hosts = conn.hosts()?;
        let Some((first, port)) = hosts.first() else { bail!("No host is set") };
        let mut builder = SessionBuilder::new().connection_timeout(net::CONNECT_TIMEOUT);
        for (host, port) in &hosts {
            let (host, port) = route.dial(host, *port).await?;
            let host = if host.contains(':') { format!("[{host}]") } else { host };
            builder = builder.known_node(format!("{host}:{port}"));
        }
        if route.is_tunnel() {
            // Shard-aware ports pick a shard by source port, which a tunnel rewrites.
            builder = builder
                .address_translator(Arc::new(Tunneled { route, port: *port }))
                .disallow_shard_aware_port(true);
        }
        if conn.tls {
            let config = Arc::new(net::tls_config(&conn, Some(first))?);
            builder = builder.tls_context(Some(config));
        }
        if !conn.user.is_empty() {
            builder = builder.user(&conn.user, &secrets.password);
        }
        if !conn.database.is_empty() {
            builder = builder.use_keyspace(&conn.database, true);
        }
        let session = builder.build().await.context("Could not connect to Scylla")?;
        Ok(Self { session: Arc::new(session), read_only: conn.read_only })
    }

    pub async fn query(&self, sql: &str, limit: usize) -> Result<Rows> {
        self.run(sql, 0, limit).await
    }

    /// The first word, if a read-only connection may run the statement.
    fn allow(&self, cql: &str) -> Result<String> {
        let word = first_word(cql);
        if self.read_only && !matches!(word.as_str(), "select" | "describe" | "desc" | "list" | "use")
        {
            bail!("This connection is read-only");
        }
        Ok(word)
    }

    /// Runs a statement and reports what each node did. Of a SELECT only the first page.
    pub async fn trace(&self, cql: &str) -> Result<Trace> {
        let word = self.allow(cql)?;
        if word == "use" {
            bail!("USE does not run on the server, so there is nothing to trace");
        }
        let mut statement = Cql3::new(cql);
        statement.set_page_size(PAGE as i32);
        statement.set_tracing(true);
        let result = match word.as_str() {
            "select" => self.session.query_single_page(statement, (), PagingState::start()).await?.0,
            _ => self.session.query_unpaged(statement, ()).await?,
        };
        let id = result.tracing_id().context("Scylla did not trace the statement")?;
        // The nodes write their events after they answer, so wait until no more come in.
        let (mut found, mut last) = (None, Ok(()));
        for _ in 0..20 {
            tokio::time::sleep(Duration::from_millis(150)).await;
            match self.session.get_tracing_info(&id).await {
                Ok(info) => {
                    let before = found.as_ref().map_or(0, |found: &TracingInfo| found.events.len());
                    let done = info.duration.is_some() && info.events.len() == before;
                    found = Some(info);
                    if done {
                        break;
                    }
                }
                Err(err) => last = Err(err),
            }
        }
        let Some(info) = found else {
            last.context("The statement ran, but its trace could not be read")?;
            bail!("The statement ran, but it left no trace");
        };
        Ok(timeline(info))
    }

    async fn run(&self, cql: &str, skip: usize, limit: usize) -> Result<Rows> {
        let word = self.allow(cql)?;
        if word == "use" {
            // The driver has many connections and must switch all of them.
            let name = cql.trim().trim_end_matches(';')[3..].trim();
            let quoted = name.starts_with('"');
            self.session.use_keyspace(name.trim_matches('"'), quoted).await?;
            return Ok(Rows { note: format!("Using {name}"), ..Default::default() });
        }
        let mut statement = Cql3::new(cql);
        // One more than is shown tells if there are more.
        statement.set_page_size(skip.saturating_add(limit).saturating_add(1).min(1000) as i32);
        if word != "select" {
            // Statements without rows cannot be paged.
            let result = self.session.query_unpaged(statement, ()).await?;
            if !result.is_rows() {
                return Ok(Rows { note: "Done".into(), ..Default::default() });
            }
            let result = result.into_rows_result()?;
            let columns = result
                .column_specs()
                .iter()
                .map(|spec| Column::plain(spec.name(), ""))
                .collect();
            let rows = result.rows::<Row>()?.map(|row| Ok(cells(row?))).collect::<Result<_>>()?;
            return Ok(Rows { columns, rows, ..Default::default() });
        }
        let pager = self.session.query_iter(statement, ()).await?;
        let mut out = Rows {
            columns: pager
                .column_specs()
                .iter()
                .map(|spec| Column::plain(spec.name(), ""))
                .collect(),
            ..Default::default()
        };
        // shortcut: later pages reread the earlier ones, keep the paging state if deep paging matters.
        let mut stream = pager.rows_stream::<Row>()?.skip(skip);
        while let Some(row) = stream.next().await {
            if out.rows.len() == limit {
                out.more = true;
                break;
            }
            out.rows.push(cells(row?));
        }
        Ok(out)
    }

    pub async fn objects(&self) -> Result<Vec<Object>> {
        let list = async |columns: &str, table: &str, class: Class| {
            let cql = format!("SELECT keyspace_name, {columns} FROM system_schema.{table}");
            let rows = self.run(&cql, 0, usize::MAX).await?;
            let objects = rows.rows.into_iter().filter_map(move |row| {
                let mut row = row.into_iter();
                let mut object = Object::new(row.next()??, row.next()??, class);
                // Arguments of functions come as a JSON list.
                if let Some(args) = row.next().map(Option::unwrap_or_default) {
                    let args = args.trim_matches(['[', ']']).replace('"', "").replace(',', ", ");
                    object.detail = format!("({args})");
                }
                Some(object)
            });
            anyhow::Ok(objects.collect::<Vec<_>>())
        };
        let (tables, views, types, functions, aggregates) = futures::try_join!(
            list("table_name", "tables", Class::Table),
            list("view_name", "views", Class::MaterializedView),
            list("type_name", "types", Class::Type),
            list("function_name, argument_types", "functions", Class::Function),
            list("aggregate_name, argument_types", "aggregates", Class::Function),
        )?;
        let mut out = [tables, views, types, functions, aggregates].concat();
        out.sort_by_cached_key(|o| {
            (o.schema.starts_with("system"), o.schema.clone(), o.class, o.name.clone())
        });
        Ok(out)
    }

    pub async fn columns(&self) -> Result<Rows> {
        let cql = "SELECT keyspace_name, table_name, column_name, type FROM system_schema.columns";
        self.run(cql, 0, usize::MAX).await
    }

    pub async fn inspect(&self, object: &Object) -> Result<Vec<Section>> {
        let ddl = async |what: &str| {
            let cql = format!("DESCRIBE {what} {}", target(&object.table()));
            let rows = self.run(&cql, 0, usize::MAX).await?;
            // The statement is the last column. Overloaded functions give one row each.
            let parts: Vec<_> = rows.rows.into_iter().filter_map(|mut row| row.pop()?).collect();
            anyhow::Ok(parts.join("\n\n"))
        };
        let ddl = match object.class {
            Class::Type => ddl("TYPE").await,
            Class::MaterializedView => ddl("MATERIALIZED VIEW").await,
            Class::Function => match ddl("FUNCTION").await {
                Ok(text) => Ok(text),
                Err(_) => ddl("AGGREGATE").await,
            },
            _ => ddl("TABLE").await,
        };
        // Old servers cannot describe. That must not hide the columns.
        let text = ddl.unwrap_or_else(|err| format!("-- Not available: {err:#}"));
        let ddl = Section { title: "DDL", body: Body::Text(text) };
        if !object.class.has_rows() {
            return Ok(vec![ddl]);
        }
        let (schema, name) = (literal(&object.schema), literal(&object.name));
        let columns = format!(
            "SELECT column_name AS \"column\", type, kind, position, clustering_order AS \"sorted\"
             FROM system_schema.columns WHERE keyspace_name = {schema} AND table_name = {name}"
        );
        let indexes = format!(
            "SELECT index_name AS \"index\", kind, options FROM system_schema.indexes
             WHERE keyspace_name = {schema} AND table_name = {name}"
        );
        let views = format!(
            "SELECT view_name AS \"view\", where_clause AS \"filter\" FROM system_schema.views
             WHERE keyspace_name = {schema} AND base_table_name = {name} ALLOW FILTERING"
        );
        let (mut columns, indexes, views) = futures::try_join!(
            self.run(&columns, 0, usize::MAX),
            self.run(&indexes, 0, usize::MAX),
            self.run(&views, 0, usize::MAX),
        )?;
        columns.rows.sort_by_cached_key(|row| {
            let kind = row[2].clone().unwrap_or_default();
            let order = ["partition_key", "clustering", "static"].iter().position(|k| *k == kind);
            (order.unwrap_or(3), row[3].clone(), row[0].clone())
        });
        let mut out =
            sections([("Columns", columns), ("Indexes", indexes), ("Materialized views", views)]);
        out.push(ddl);
        Ok(out)
    }

    /// The table a name means in this session.
    pub async fn find(&self, schema: Option<&str>, name: &str) -> Result<Option<Table>> {
        let used = self.session.get_keyspace();
        let Some(schema) = schema.or(used.as_ref().map(|name| name.as_str())) else { return Ok(None) };
        let tables = "SELECT table_name FROM system_schema.tables";
        let cql = format!(
            "{tables} WHERE keyspace_name = {} AND table_name = {}",
            literal(schema),
            literal(name),
        );
        let found = !self.run(&cql, 0, 1).await?.rows.is_empty();
        Ok(found.then(|| Table { schema: schema.into(), name: name.into(), view: false }))
    }

    pub async fn describe(&self, table: &Table) -> Result<Vec<Column>> {
        let rows = self
            .run(
                &format!(
                    "SELECT column_name, type, kind, position FROM system_schema.columns \
                     WHERE keyspace_name = {} AND table_name = {}",
                    literal(&table.schema),
                    literal(&table.name),
                ),
                0,
                usize::MAX,
            )
            .await?;
        let mut found: Vec<(u8, i32, Column)> = rows
            .rows
            .into_iter()
            .filter_map(|row| {
                let [name, ty, kind, position] = <[Cell; 4]>::try_from(row).ok()?;
                let (ty, kind) = (ty?, kind?);
                let key = kind == "partition_key" || kind == "clustering";
                // Static columns belong to the partition, so one grid row must not change them.
                let editable = kind == "regular" && ty != "counter";
                let order = ["partition_key", "clustering", "static"].iter().position(|k| *k == kind);
                Some((
                    order.unwrap_or(3) as u8,
                    position?.parse().unwrap_or(0),
                    Column { name: name?, key, editable, insertable: ty != "counter", ty, auto: false },
                ))
            })
            .collect();
        if found.is_empty() {
            bail!("{} was not found", target(table));
        }
        found.sort_by(|a, b| (a.0, a.1, &a.2.name).cmp(&(b.0, b.1, &b.2.name)));
        Ok(found.into_iter().map(|(_, _, column)| column).collect())
    }

    pub async fn page(
        &self,
        table: &Table,
        columns: &[Column],
        filter: &str,
        _: Option<(usize, bool)>,
        offset: usize,
    ) -> Result<Rows> {
        let names: Vec<_> = columns.iter().map(|c| ident(&c.name)).collect();
        let mut cql = format!("SELECT {} FROM {}", names.join(", "), target(table));
        if !filter.trim().is_empty() {
            // Not wrapped in brackets, so the filter may end with ALLOW FILTERING.
            cql += &format!(" WHERE {filter}");
        }
        let mut rows = self.run(&cql, offset, PAGE).await?;
        rows.columns = columns.to_vec();
        Ok(rows)
    }

    pub async fn apply(&self, statements: Vec<Statement>) -> Result<()> {
        if !statements.iter().all(|statement| statement.batch) {
            return apply_in_order(&statements, |statement| async move {
                self.query(&statement.sql, 1).await.map(|_| ())
            })
            .await;
        }
        if self.read_only {
            bail!("This connection is read-only");
        }
        // A batch gives all its statements the same write time, and then a delete beats a new row
        // with the same key. So each gets its own time, from the server because clocks differ.
        let now = self.query("SELECT toUnixTimestamp(now()) FROM system.local", 1).await?;
        let now = now.rows.into_iter().flatten().flatten().next().unwrap_or_default();
        let now: i64 = now.parse().context("Scylla did not tell its time")?;
        let mut batch = Batch::new(BatchType::Logged);
        // One millisecond on, because `now` was cut to milliseconds.
        let times: Vec<_> = ((now + 1) * 1000..).take(statements.len()).map(|t| (t,)).collect();
        for statement in &statements {
            batch.append_statement(&*statement.sql);
        }
        let Err(err) = self.session.batch(&batch, times).await else { return Ok(()) };
        let refused = matches!(
            err,
            ExecutionError::PrepareError(_)
                | ExecutionError::LastAttemptError(RequestAttemptError::DbError(
                    DbError::Invalid
                        | DbError::Unauthorized
                        | DbError::FunctionFailure { .. }
                        | DbError::Unavailable { .. },
                    _,
                ))
        );
        Err(anyhow::Error::new(err).context(match refused {
            true => "Nothing was saved",
            false => "Scylla did not confirm the save. It may still happen, and you can save again",
        }))
    }
}

fn cells(row: Row) -> Vec<Cell> {
    row.columns.into_iter().map(|value| value.as_ref().and_then(text)).collect()
}

/// Text of a scalar, JSON for anything nested. `fromJson` accepts both back.
fn text(value: &CqlValue) -> Cell {
    match json(value) {
        Value::Null => None,
        Value::String(text) => Some(text),
        other => Some(other.to_string()),
    }
}

fn json(value: &CqlValue) -> Value {
    let list = |values: &[CqlValue]| Value::Array(values.iter().map(json).collect());
    let or_null = |value: &Option<CqlValue>| value.as_ref().map_or(Value::Null, json);
    let scalar = match value {
        CqlValue::Empty => return Value::Null,
        CqlValue::List(v) | CqlValue::Set(v) | CqlValue::Vector(v) => return list(v),
        CqlValue::Tuple(v) => return Value::Array(v.iter().map(or_null).collect()),
        CqlValue::Map(pairs) => {
            let pairs = pairs.iter().map(|(k, v)| (text(k).unwrap_or_default(), json(v)));
            return Value::Object(pairs.collect::<Map<_, _>>());
        }
        CqlValue::UserDefinedType { fields, .. } => {
            let fields = fields.iter().map(|(name, value)| (name.clone(), or_null(value)));
            return Value::Object(fields.collect::<Map<_, _>>());
        }
        CqlValue::Boolean(v) => return (*v).into(),
        CqlValue::Int(v) => return (*v).into(),
        CqlValue::BigInt(v) => return (*v).into(),
        CqlValue::SmallInt(v) => return (*v).into(),
        CqlValue::TinyInt(v) => return (*v).into(),
        CqlValue::Counter(v) => return v.0.into(),
        CqlValue::Ascii(v) | CqlValue::Text(v) => v.clone(),
        // Printed directly, because a JSON number would widen the f32 to different digits.
        CqlValue::Float(v) => v.to_string(),
        CqlValue::Double(v) => v.to_string(),
        CqlValue::Uuid(v) => v.to_string(),
        CqlValue::Timeuuid(v) => v.to_string(),
        CqlValue::Inet(v) => v.to_string(),
        CqlValue::Blob(v) => v.iter().fold("0x".into(), |text, byte| format!("{text}{byte:02x}")),
        CqlValue::Varint(v) => BigInt::from(v.clone()).to_string(),
        CqlValue::Decimal(v) => BigDecimal::from(v.clone()).to_string(),
        CqlValue::Date(v) => match TryInto::<Date>::try_into(*v) {
            Ok(date) => date.to_string(),
            Err(_) => format!("{} days", i64::from(v.0) - (1 << 31)),
        },
        CqlValue::Time(v) => match TryInto::<Time>::try_into(*v) {
            Ok(t) => {
                format!("{:02}:{:02}:{:02}.{:09}", t.hour(), t.minute(), t.second(), t.nanosecond())
            }
            Err(_) => v.0.to_string(),
        },
        CqlValue::Timestamp(v) => match TryInto::<OffsetDateTime>::try_into(*v) {
            Ok(t) => format!(
                "{} {:02}:{:02}:{:02}.{:03}Z",
                t.date(),
                t.hour(),
                t.minute(),
                t.second(),
                t.millisecond(),
            ),
            Err(_) => v.0.to_string(),
        },
        CqlValue::Duration(v) => format!("{}mo{}d{}ns", v.months, v.days, v.nanoseconds),
        other => format!("{other:?}"),
    };
    Value::String(scalar)
}

fn ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn literal(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

fn target(table: &Table) -> String {
    format!("{}.{}", ident(&table.schema), ident(&table.name))
}

const SCALARS: &str = " ascii bigint blob boolean date decimal double duration float inet int \
smallint text time timestamp timeuuid tinyint uuid varchar varint ";

fn typed(column: &Column, cell: &Cell) -> Result<String> {
    let Some(text) = cell else { return Ok("null".into()) };
    let json = if SCALARS.contains(&format!(" {} ", column.ty)) {
        Value::String(text.clone()).to_string()
    } else {
        serde_json::from_str::<Value>(text)
            .with_context(|| format!("{} ({}) needs a JSON value", column.name, column.ty))?
            .to_string()
    };
    Ok(format!("fromJson({})", literal(&json)))
}

pub fn statement(table: &Table, columns: &[Column], change: &Change) -> Result<Statement> {
    let target = target(table);
    let row_filter = |row: &[Cell]| -> Result<String> {
        if columns.iter().zip(row).any(|(column, cell)| column.key && cell.is_none()) {
            bail!("This line only shows the static values of a partition. Change it with a query.");
        }
        let keys = columns
            .iter()
            .zip(row)
            .filter(|(column, _)| column.key)
            .map(|(column, cell)| Ok(format!("{} = {}", ident(&column.name), typed(column, cell)?)))
            .collect::<Result<Vec<_>>>()?;
        if keys.is_empty() {
            bail!("{target} has no primary key");
        }
        Ok(keys.join(" AND "))
    };
    // Scylla allows neither a logged batch nor a write time for counter tables.
    let batch = !columns.iter().any(|column| column.ty == "counter");
    let time = if batch { " USING TIMESTAMP ?" } else { "" };
    let sql = match change {
        Change::Update { row, set } => {
            let set = set
                .iter()
                .map(|(ix, cell)| {
                    Ok(format!("{} = {}", ident(&columns[*ix].name), typed(&columns[*ix], cell)?))
                })
                .collect::<Result<Vec<_>>>()?;
            format!("UPDATE {target}{time} SET {} WHERE {}", set.join(", "), row_filter(row)?)
        }
        Change::Delete { row } => format!("DELETE FROM {target}{time} WHERE {}", row_filter(row)?),
        Change::Insert { values } => {
            let given: HashMap<_, _> = values.iter().map(|(ix, cell)| (*ix, cell)).collect();
            for (ix, column) in columns.iter().enumerate().filter(|(_, c)| c.key) {
                if !matches!(given.get(&ix), Some(Some(_))) {
                    bail!("The new row needs a value for the key column {}", column.name);
                }
            }
            let names: Vec<_> = values.iter().map(|(ix, _)| ident(&columns[*ix].name)).collect();
            let cells = values
                .iter()
                .map(|(ix, cell)| typed(&columns[*ix], cell))
                .collect::<Result<Vec<_>>>()?;
            let (names, cells) = (names.join(", "), cells.join(", "));
            format!("INSERT INTO {target} ({names}) VALUES ({cells}){time}")
        }
    };
    Ok(Statement { sql, check: None, batch })
}
