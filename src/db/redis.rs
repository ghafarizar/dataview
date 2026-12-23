use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow, bail};
use futures::future::try_join_all;
use redis::aio::MultiplexedConnection;
use redis::cluster::ClusterClientBuilder;
use redis::cluster_async::ClusterConnection;
use redis::cluster_routing::{RoutingInfo, SingleNodeRoutingInfo};
use redis::{
    AsyncConnectionConfig, Client, Cmd, ConnectionAddr, IntoConnectionInfo, RedisConnectionInfo,
    TlsCertificates, Value, cmd,
};

use super::{Change, Column, LIST};
use crate::config::{Connection, RedisMode, Secrets};
use crate::net::{self, Route};

const TIMEOUT: Duration = Duration::from_secs(30);
/// Strings above this are shown cut off and cannot be edited.
const MAX_STRING: usize = 1 << 20;

#[derive(Clone)]
enum Link {
    Single(MultiplexedConnection),
    Cluster(ClusterConnection),
}

#[derive(Clone)]
pub struct Redis {
    link: Link,
    conn: Arc<Connection>,
    secrets: Arc<Secrets>,
    route: Route,
    /// Primary nodes to scan. Empty outside cluster mode.
    primaries: Vec<(String, u16)>,
}

#[derive(Clone, Debug)]
pub struct Key {
    pub name: Vec<u8>,
    pub ty: String,
}

/// Where a key scan left off. `None` from `scan` means it is complete.
#[derive(Clone, Copy, Debug, Default)]
pub struct Cursor {
    node: usize,
    at: u64,
}

#[derive(Clone, Debug, Default)]
pub struct KeyView {
    pub ty: String,
    /// Seconds left, or `None` when the key never expires.
    pub ttl: Option<i64>,
    pub total: usize,
    pub columns: Vec<Column>,
    pub rows: Vec<Vec<Vec<u8>>>,
    /// The whole value was read, so it is safe to write back.
    pub complete: bool,
}

impl KeyView {
    /// Strings and JSON are edited as one text, everything else as a grid.
    pub fn is_text(&self) -> bool {
        self.columns.len() == 1 && self.columns[0].name == "value"
    }
}

/// Text for display. Bytes that are not UTF-8 are escaped.
pub fn show(bytes: &[u8]) -> String {
    match std::str::from_utf8(bytes) {
        Ok(text) => text.to_string(),
        Err(_) => bytes.escape_ascii().to_string(),
    }
}

/// Sends every host name to one address, so TLS still sees the real name through a tunnel.
struct Pinned(SocketAddr);

impl redis::io::AsyncDNSResolver for Pinned {
    fn resolve<'a, 'b: 'a>(
        &'a self,
        _: &'b str,
        _: u16,
    ) -> redis::RedisFuture<'a, Box<dyn Iterator<Item = SocketAddr> + Send + 'a>> {
        Box::pin(async move { Ok(Box::new(std::iter::once(self.0)) as Box<_>) })
    }
}

fn certificates(conn: &Connection) -> Result<TlsCertificates> {
    Ok(TlsCertificates { client_tls: None, root_cert: net::read_ca(conn)? })
}

fn address(conn: &Connection, host: String, port: u16) -> ConnectionAddr {
    if conn.tls {
        let insecure = conn.tls_skip_verify;
        ConnectionAddr::TcpTls { host, port, insecure, tls_params: None }
    } else {
        ConnectionAddr::Tcp(host, port)
    }
}

async fn dial(
    conn: &Connection,
    route: &Route,
    host: &str,
    port: u16,
    login: RedisConnectionInfo,
) -> Result<MultiplexedConnection> {
    let mut config = AsyncConnectionConfig::new()
        .set_connection_timeout(Some(net::CONNECT_TIMEOUT))
        .set_response_timeout(Some(TIMEOUT));
    if let Some(local) = route.forward(host, port).await? {
        config = config.set_dns_resolver(Pinned(local));
    }
    let info = address(conn, host.to_string(), port).into_connection_info()?.set_redis_settings(login);
    let client = if conn.tls {
        Client::build_with_tls(info, certificates(conn)?)?
    } else {
        Client::open(info)?
    };
    client
        .get_multiplexed_async_connection_with_config(&config)
        .await
        .with_context(|| format!("Could not connect to Redis at {host}:{port}"))
}

impl Redis {
    pub async fn connect(conn: Connection, secrets: Secrets, route: Route) -> Result<Self> {
        let mut login = RedisConnectionInfo::default();
        if !conn.user.is_empty() {
            login = login.set_username(&conn.user);
        }
        if !secrets.password.is_empty() {
            login = login.set_password(&secrets.password);
        }
        let hosts = conn.hosts()?;
        let database: i64 = match conn.database.trim() {
            "" => 0,
            number => number.parse().context("The Redis database must be a number")?,
        };
        let mut primaries = vec![];
        let link = match conn.redis_mode {
            RedisMode::Single => {
                let (host, port) = conn.first_host()?;
                Link::Single(dial(&conn, &route, &host, port, login.set_db(database)).await?)
            }
            RedisMode::Sentinel => {
                let (host, port) =
                    find_master(&conn, &route, &hosts).await.context("Sentinel lookup failed")?;
                Link::Single(dial(&conn, &route, &host, port, login.set_db(database)).await?)
            }
            RedisMode::Cluster => {
                if route.is_tunnel() {
                    bail!(
                        "Redis Cluster does not work over SSH: the cluster sends clients to its \
                         own node addresses. Connect directly or through a VPN."
                    );
                }
                let nodes = hosts.into_iter().map(|(host, port)| address(&conn, host, port));
                let mut builder = ClusterClientBuilder::new(nodes)
                    .connection_timeout(net::CONNECT_TIMEOUT)
                    .response_timeout(TIMEOUT);
                if !conn.user.is_empty() {
                    builder = builder.username(&conn.user);
                }
                if !secrets.password.is_empty() {
                    builder = builder.password(&secrets.password);
                }
                if conn.tls {
                    builder = builder.certs(certificates(&conn)?).tls(if conn.tls_skip_verify {
                        redis::cluster::TlsMode::Insecure
                    } else {
                        redis::cluster::TlsMode::Secure
                    });
                }
                let mut cluster = builder.build()?.get_async_connection().await?;
                primaries = find_primaries(&mut cluster).await?;
                Link::Cluster(cluster)
            }
        };
        let db = Self { link, conn: conn.into(), secrets: secrets.into(), route, primaries };
        db.run(cmd("PING")).await?;
        Ok(db)
    }

    /// A connection of its own, so SELECT, MULTI or a blocking command cannot affect the rest.
    pub async fn session(&self) -> Result<Self> {
        let (conn, secrets) = ((*self.conn).clone(), (*self.secrets).clone());
        Self::connect(conn, secrets, self.route.clone()).await
    }

    async fn run(&self, command: Cmd) -> Result<Value> {
        Ok(match self.link.clone() {
            Link::Single(mut link) => command.query_async(&mut link).await?,
            Link::Cluster(mut link) => command.query_async(&mut link).await?,
        })
    }

    async fn ask<T: redis::FromRedisValue>(&self, command: Cmd) -> Result<T> {
        redis::from_redis_value(self.run(command).await?).map_err(|err| anyhow!("{err}"))
    }

    fn check_writable(&self) -> Result<()> {
        if self.conn.read_only {
            bail!("This connection is read-only");
        }
        Ok(())
    }

    /// Reads keys until a page is full or the keyspace ends.
    pub async fn scan(&self, pattern: &str, from: Cursor) -> Result<(Vec<Key>, Option<Cursor>)> {
        let pattern = if pattern.is_empty() { "*" } else { pattern };
        let mut cursor = from;
        let mut names: Vec<Vec<u8>> = vec![];
        let mut next = Some(cursor);
        // A rare pattern can match nothing for a long time, so also stop after many rounds.
        for _ in 0..200 {
            let mut scan = cmd("SCAN");
            scan.arg(cursor.at).arg("MATCH").arg(pattern).arg("COUNT").arg(1000);
            let reply = match (&self.link, self.primaries.get(cursor.node)) {
                (Link::Cluster(link), Some((host, port))) => {
                    let node =
                        SingleNodeRoutingInfo::ByAddress { host: host.clone(), port: *port };
                    link.clone().route_command(scan, RoutingInfo::SingleNode(node)).await?
                }
                _ => self.run(scan).await?,
            };
            let (at, found): (u64, Vec<Vec<u8>>) =
                redis::from_redis_value(reply).map_err(|err| anyhow!("{err}"))?;
            names.extend(found);
            cursor.at = at;
            if at == 0 {
                cursor.node += 1;
                if cursor.node >= self.primaries.len().max(1) {
                    next = None;
                    break;
                }
            }
            next = Some(cursor);
            if names.len() >= LIST {
                break;
            }
        }
        // SCAN may return a key twice.
        names.sort_unstable();
        names.dedup();
        let types = try_join_all(names.iter().map(|name| {
            let mut ask = cmd("TYPE");
            ask.arg(name);
            self.ask::<String>(ask)
        }))
        .await?;
        let keys = names.into_iter().zip(types).map(|(name, ty)| Key { name, ty });
        // "none" means the key expired between the two calls.
        Ok((keys.filter(|key| key.ty != "none").collect(), next))
    }

    pub async fn view(&self, key: &[u8]) -> Result<KeyView> {
        let ask = |name: &str, args: &[&str]| {
            let mut command = cmd(name);
            command.arg(key);
            for arg in args {
                command.arg(*arg);
            }
            command
        };
        let ty: String = self.ask(ask("TYPE", &[])).await?;
        if ty == "none" {
            bail!("This key no longer exists");
        }
        let ttl: i64 = self.ask(ask("TTL", &[])).await?;
        let mut view = empty_view(&ty);
        view.ttl = (ttl >= 0).then_some(ttl);
        let last = (LIST - 1).to_string();
        let page = LIST.to_string();
        match ty.as_str() {
            "string" => {
                view.total = self.ask(ask("STRLEN", &[])).await?;
                let end = (MAX_STRING - 1).to_string();
                view.rows = vec![vec![self.ask(ask("GETRANGE", &["0", &end])).await?]];
                view.complete = view.total <= MAX_STRING;
            }
            "ReJSON-RL" => {
                view.rows = vec![vec![self.ask(ask("JSON.GET", &[])).await?]];
                view.total = 1;
            }
            "list" => {
                view.total = self.ask(ask("LLEN", &[])).await?;
                let items: Vec<Vec<u8>> = self.ask(ask("LRANGE", &["0", &last])).await?;
                let items = items.into_iter().enumerate();
                view.rows = items.map(|(ix, item)| vec![ix.to_string().into(), item]).collect();
            }
            "hash" | "set" => {
                let (len, scan) = if ty == "hash" { ("HLEN", "HSCAN") } else { ("SCARD", "SSCAN") };
                view.total = self.ask(ask(len, &[])).await?;
                let width = view.columns.len();
                let mut flat: Vec<Vec<u8>> = vec![];
                let mut at = 0u64;
                loop {
                    let args = [at.to_string(), "COUNT".into(), page.clone()];
                    let args = args.each_ref().map(String::as_str);
                    let (next, found): (u64, Vec<Vec<u8>>) = self.ask(ask(scan, &args)).await?;
                    flat.extend(found);
                    at = next;
                    if at == 0 || flat.len() >= LIST * width {
                        break;
                    }
                }
                view.rows = flat.chunks(width).map(<[_]>::to_vec).collect();
                view.rows.sort();
                view.rows.dedup();
            }
            "zset" => {
                view.total = self.ask(ask("ZCARD", &[])).await?;
                let flat: Vec<Vec<u8>> =
                    self.ask(ask("ZRANGE", &["0", &last, "WITHSCORES"])).await?;
                view.rows = flat.chunks(2).map(<[_]>::to_vec).collect();
            }
            "stream" => {
                view.total = self.ask(ask("XLEN", &[])).await?;
                let entries: Vec<(Vec<u8>, Vec<Vec<u8>>)> =
                    self.ask(ask("XREVRANGE", &["+", "-", "COUNT", &page])).await?;
                view.rows = entries
                    .into_iter()
                    .map(|(id, fields)| {
                        let pairs = fields.chunks(2).map(|pair| {
                            format!("{}={}", show(&pair[0]), pair.get(1).map_or("".into(), |v| show(v)))
                        });
                        vec![id, pairs.collect::<Vec<_>>().join("  ").into_bytes()]
                    })
                    .collect();
            }
            other => bail!("Values of type {other} cannot be shown. Use the console for this key."),
        }
        Ok(view)
    }

    /// Runs commands that all touch one key as a single atomic step.
    pub async fn apply(&self, commands: Vec<Cmd>) -> Result<()> {
        self.check_writable()?;
        let mut pipe = redis::pipe();
        pipe.atomic();
        for command in commands {
            pipe.add_command(command).ignore();
        }
        match self.link.clone() {
            Link::Single(mut link) => pipe.exec_async(&mut link).await?,
            Link::Cluster(mut link) => pipe.exec_async(&mut link).await?,
        }
        Ok(())
    }

    pub async fn console(&self, line: &str) -> Result<String> {
        let args = split_args(line)?;
        let Some((name, rest)) = args.split_first() else { return Ok(String::new()) };
        let name = String::from_utf8_lossy(name).to_ascii_uppercase();
        if matches!(name.as_str(), "SUBSCRIBE" | "PSUBSCRIBE" | "SSUBSCRIBE" | "MONITOR") {
            bail!("{name} streams forever and is not supported in this console");
        }
        if self.conn.read_only && !self.is_read(&name).await? {
            bail!("{name} is blocked because this connection is read-only");
        }
        let mut command = cmd(&name);
        for arg in rest {
            command.arg(arg);
        }
        Ok(print(&self.run(command).await?, 0))
    }

    async fn is_read(&self, name: &str) -> Result<bool> {
        if matches!(name, "PING" | "INFO" | "SELECT" | "COMMAND" | "TIME" | "ECHO") {
            return Ok(true);
        }
        let mut info = cmd("COMMAND");
        info.arg("INFO").arg(name);
        // The reply is [[name, arity, [flags], ...]], or a nil entry for unknown commands.
        let Value::Array(list) = self.run(info).await? else { return Ok(false) };
        let Some(Value::Array(command)) = list.into_iter().next() else { return Ok(false) };
        let flags = match command.into_iter().nth(2) {
            Some(Value::Array(flags) | Value::Set(flags)) => flags,
            _ => return Ok(false),
        };
        Ok(flags.iter().any(|flag| match flag {
            Value::SimpleString(flag) => flag == "readonly",
            Value::BulkString(flag) => flag == b"readonly",
            _ => false,
        }))
    }
}

async fn find_master(
    conn: &Connection,
    route: &Route,
    sentinels: &[(String, u16)],
) -> Result<(String, u16)> {
    if conn.sentinel_master.is_empty() {
        bail!("Set the name of the Sentinel master");
    }
    let mut problems = vec![];
    for (host, port) in sentinels {
        let ask = async {
            // The saved login belongs to the data nodes, sentinels are usually open.
            let login = RedisConnectionInfo::default();
            let mut link = dial(conn, route, host, *port, login).await?;
            let mut command = cmd("SENTINEL");
            command.arg("get-master-addr-by-name").arg(&conn.sentinel_master);
            let master: Option<(String, u16)> = command.query_async(&mut link).await?;
            master.ok_or_else(|| anyhow!("no master is named {}", conn.sentinel_master))
        };
        match ask.await {
            Ok(master) => return Ok(master),
            Err(err) => problems.push(format!("{host}:{port}: {err:#}")),
        }
    }
    bail!(problems.join("\n"))
}

async fn find_primaries(cluster: &mut ClusterConnection) -> Result<Vec<(String, u16)>> {
    let mut slots = cmd("CLUSTER");
    slots.arg("SLOTS");
    let Value::Array(ranges) = slots.query_async(cluster).await? else {
        bail!("CLUSTER SLOTS gave an unexpected reply");
    };
    let mut primaries = vec![];
    for range in ranges {
        // [first slot, last slot, [primary ip, port, ...], replicas...]
        let Value::Array(range) = range else { continue };
        let Some(Value::Array(node)) = range.into_iter().nth(2) else { continue };
        let mut node = node.into_iter();
        if let (Some(Value::BulkString(ip)), Some(Value::Int(port))) = (node.next(), node.next()) {
            primaries.push((String::from_utf8(ip)?, u16::try_from(port)?));
        }
    }
    primaries.sort();
    primaries.dedup();
    if primaries.is_empty() {
        bail!("The cluster has no primary nodes with slots");
    }
    if primaries.iter().any(|(ip, _)| ip.parse::<IpAddr>().is_ok_and(|ip| ip.is_unspecified())) {
        bail!("The cluster nodes do not announce a usable address");
    }
    Ok(primaries)
}

/// The grid layout for a type, also used to start a new key.
pub fn empty_view(ty: &str) -> KeyView {
    let column = |name: &str, editable: bool, insertable: bool| Column {
        editable,
        insertable,
        ..Column::plain(name, "")
    };
    let columns = match ty {
        "hash" => vec![column("field", true, true), column("content", true, true)],
        "list" => vec![column("index", false, false), column("item", true, true)],
        "set" => vec![column("member", true, true)],
        "zset" => vec![column("member", true, true), column("score", true, true)],
        "stream" => vec![column("id", false, false), column("fields", false, false)],
        _ => vec![column("value", true, true)],
    };
    KeyView { ty: ty.into(), columns, complete: true, ..Default::default() }
}

pub fn set_text(key: &[u8], ty: &str, text: &str) -> Cmd {
    let mut command;
    if ty == "ReJSON-RL" {
        command = cmd("JSON.SET");
        command.arg(key).arg("$").arg(text);
    } else {
        command = cmd("SET");
        command.arg(key).arg(text).arg("KEEPTTL");
    }
    command
}

/// Turns grid edits into commands. `rows` holds the raw bytes behind each updated or deleted row,
/// in the same order as `changes`, because the grid only knows the displayed text.
pub fn commands(
    key: &[u8],
    ty: &str,
    changes: &[Change],
    rows: &[Option<Vec<Vec<u8>>>],
) -> Result<Vec<Cmd>> {
    let make = |name: &str, args: &[&[u8]]| {
        let mut command = cmd(name);
        command.arg(key);
        for arg in args {
            command.arg(*arg);
        }
        command
    };
    // Unlikely to exist as a real list item, so LREM removes only the marked ones.
    let tombstone = format!("__dataview_deleted_{}__", crate::config::new_id()).into_bytes();
    let (mut out, mut inserts, mut buried) = (vec![], vec![], false);
    for (change, raw) in changes.iter().zip(rows) {
        let raw = raw.as_deref().unwrap_or_default();
        match change {
            Change::Update { set, .. } => {
                let mut new = raw.to_vec();
                for (ix, cell) in set {
                    new[*ix] = cell.clone().unwrap_or_default().into_bytes();
                }
                match ty {
                    "hash" => {
                        if new[0] != raw[0] {
                            out.push(make("HDEL", &[&raw[0]]));
                        }
                        out.push(make("HSET", &[&new[0], &new[1]]));
                    }
                    "list" => out.push(make("LSET", &[&raw[0], &new[1]])),
                    "set" => {
                        out.push(make("SREM", &[&raw[0]]));
                        out.push(make("SADD", &[&new[0]]));
                    }
                    "zset" => {
                        check_score(&new[1])?;
                        if new[0] != raw[0] {
                            out.push(make("ZREM", &[&raw[0]]));
                        }
                        out.push(make("ZADD", &[&new[1], &new[0]]));
                    }
                    _ => bail!("Entries of type {ty} cannot be changed"),
                }
            }
            Change::Delete { .. } => match ty {
                "hash" => out.push(make("HDEL", &[&raw[0]])),
                "set" => out.push(make("SREM", &[&raw[0]])),
                "zset" => out.push(make("ZREM", &[&raw[0]])),
                "stream" => out.push(make("XDEL", &[&raw[0]])),
                "list" => {
                    out.push(make("LSET", &[&raw[0], &tombstone]));
                    buried = true;
                }
                _ => bail!("Entries of type {ty} cannot be deleted"),
            },
            Change::Insert { values } => {
                let get = |wanted: usize| {
                    let found = values.iter().find(|(ix, _)| *ix == wanted);
                    found.and_then(|(_, cell)| cell.clone()).map(String::into_bytes)
                };
                let need = |ix: usize| get(ix).context("Fill in every column of the new row");
                inserts.push(match ty {
                    "hash" => make("HSET", &[&need(0)?, &get(1).unwrap_or_default()]),
                    "list" => make("RPUSH", &[&need(1)?]),
                    "set" => make("SADD", &[&need(0)?]),
                    "zset" => {
                        let score = need(1)?;
                        check_score(&score)?;
                        make("ZADD", &[&score, &need(0)?])
                    }
                    _ => bail!("Entries of type {ty} cannot be added here"),
                });
            }
        }
    }
    if buried {
        out.push(make("LREM", &[b"0", &tombstone]));
    }
    // Last, so appended list items do not shift the indexes used above.
    out.extend(inserts);
    Ok(out)
}

fn check_score(score: &[u8]) -> Result<()> {
    let text = String::from_utf8_lossy(score);
    text.trim().parse::<f64>().map(|_| ()).with_context(|| format!("\"{text}\" is not a score"))
}

pub fn describe(command: &Cmd) -> String {
    let words = command.args_iter().map(|arg| match arg {
        redis::Arg::Simple(bytes) => {
            let text = show(bytes);
            if text.is_empty() || text.contains(char::is_whitespace) {
                format!("{text:?}")
            } else {
                text
            }
        }
        _ => "0".into(),
    });
    words.collect::<Vec<_>>().join(" ")
}

/// Splits a console line like redis-cli: whitespace, single quotes and double quotes with escapes.
fn split_args(line: &str) -> Result<Vec<Vec<u8>>> {
    let mut args = vec![];
    let mut chars = line.trim().chars().peekable();
    while let Some(&first) = chars.peek() {
        if first.is_whitespace() {
            chars.next();
            continue;
        }
        let mut arg = Vec::new();
        let mut quote = None;
        while let Some(&c) = chars.peek() {
            if quote.is_none() && c.is_whitespace() {
                break;
            }
            chars.next();
            match (quote, c) {
                (None, '\'' | '"') => quote = Some(c),
                (Some(open), c) if c == open => quote = None,
                (Some('"'), '\\') => match chars.next() {
                    Some('n') => arg.push(b'\n'),
                    Some('r') => arg.push(b'\r'),
                    Some('t') => arg.push(b'\t'),
                    Some('x') => {
                        let hex: String = chars.by_ref().take(2).collect();
                        arg.push(u8::from_str_radix(&hex, 16).context("Bad \\x escape")?);
                    }
                    Some(other) => arg.extend(other.to_string().bytes()),
                    None => bail!("The line ends in the middle of an escape"),
                },
                (_, c) => arg.extend(c.to_string().bytes()),
            }
        }
        if quote.is_some() {
            bail!("A quote is not closed");
        }
        args.push(arg);
    }
    Ok(args)
}

fn print(value: &Value, depth: usize) -> String {
    let pad = "   ".repeat(depth);
    let list = |values: &[Value]| {
        if values.is_empty() {
            return "(empty)".into();
        }
        let lines = values.iter().enumerate().map(|(ix, value)| {
            let gap = if ix == 0 { "" } else { &pad };
            format!("{gap}{}) {}", ix + 1, print(value, depth + 1))
        });
        lines.collect::<Vec<_>>().join("\n")
    };
    match value {
        Value::Nil => "(nil)".into(),
        Value::Int(number) => format!("(integer) {number}"),
        Value::BulkString(bytes) => show(bytes),
        Value::SimpleString(text) => text.clone(),
        Value::Okay => "OK".into(),
        Value::Double(number) => number.to_string(),
        Value::Boolean(value) => value.to_string(),
        Value::VerbatimString { text, .. } => text.clone(),
        Value::Array(values) | Value::Set(values) => list(values),
        Value::Map(pairs) => {
            let lines = pairs.iter().enumerate().map(|(ix, (key, value))| {
                let gap = if ix == 0 { "" } else { &pad };
                format!("{gap}{} => {}", print(key, depth + 1), print(value, depth + 1))
            });
            lines.collect::<Vec<_>>().join("\n")
        }
        Value::ServerError(err) => format!("(error) {err:?}"),
        other => format!("{other:?}"),
    }
}
