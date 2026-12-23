//! Saved connections. Settings live in a JSON file, passwords live in the OS keyring.

use std::collections::HashMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, anyhow};
use serde::{Deserialize, Serialize};

use crate::http::Request;
use crate::theme::Theme;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
pub enum Kind {
    #[default]
    Postgres,
    ClickHouse,
    Scylla,
    Redis,
    S3,
    Nats,
}

impl Kind {
    pub const ALL: [Kind; 6] =
        [Kind::Postgres, Kind::ClickHouse, Kind::Scylla, Kind::Redis, Kind::S3, Kind::Nats];

    pub fn label(self) -> &'static str {
        match self {
            Kind::Postgres => "PostgreSQL",
            Kind::ClickHouse => "ClickHouse",
            Kind::Scylla => "Scylla",
            Kind::Redis => "Redis",
            Kind::S3 => "S3",
            Kind::Nats => "NATS",
        }
    }

    /// Logo as SVG, from simple-icons (CC0), except the bucket.
    pub fn icon(self) -> &'static [u8] {
        match self {
            Kind::Postgres => include_bytes!("../assets/icons/postgresql.svg"),
            Kind::ClickHouse => include_bytes!("../assets/icons/clickhouse.svg"),
            Kind::Scylla => include_bytes!("../assets/icons/scylladb.svg"),
            Kind::Redis => include_bytes!("../assets/icons/redis.svg"),
            Kind::S3 => include_bytes!("../assets/icons/bucket.svg"),
            Kind::Nats => include_bytes!("../assets/icons/natsdotio.svg"),
        }
    }

    pub fn default_port(self, tls: bool) -> u16 {
        match self {
            Kind::Postgres => 5432,
            // ClickHouse is reached over HTTP, not its native protocol.
            Kind::ClickHouse => if tls { 8443 } else { 8123 },
            Kind::Scylla => 9042,
            Kind::Redis => 6379,
            Kind::S3 => if tls { 443 } else { 9000 },
            Kind::Nats => 4222,
        }
    }

    pub fn is_sql(self) -> bool {
        matches!(self, Kind::Postgres | Kind::ClickHouse | Kind::Scylla)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
pub enum RedisMode {
    #[default]
    Single,
    Cluster,
    Sentinel,
}

#[derive(Clone, Default, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Ssh {
    pub host: String,
    pub port: u16,
    pub user: String,
    /// Empty means password login.
    pub key_file: String,
}

#[derive(Clone, Default, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Connection {
    pub id: String,
    /// Id of the folder it is in, empty for none.
    pub folder: String,
    pub name: String,
    pub kind: Kind,
    /// One host, or several as `a:1,b:2` for Scylla, Redis Cluster and Sentinel.
    pub host: String,
    pub port: u16,
    pub user: String,
    /// Database, keyspace, Redis database number or default bucket.
    pub database: String,
    pub tls: bool,
    pub tls_skip_verify: bool,
    pub ca_file: String,
    pub read_only: bool,
    /// PostgreSQL statements wait for a commit.
    pub manual_commit: bool,
    pub ssh: Option<Ssh>,
    pub redis_mode: RedisMode,
    pub sentinel_master: String,
    pub region: String,
    pub nats_creds: String,
}

impl Connection {
    /// Every configured host with its port.
    pub fn hosts(&self) -> Result<Vec<(String, u16)>> {
        self.host
            .split(',')
            .map(str::trim)
            .filter(|host| !host.is_empty())
            .map(|host| {
                // An address with several colons is a bare IPv6 address, not host:port.
                match host.rsplit_once(':') {
                    Some((name, port)) if !name.contains(':') || name.ends_with(']') => {
                        let port = port.parse().with_context(|| format!("Bad port in \"{host}\""))?;
                        Ok((name.trim_matches(['[', ']']).to_string(), port))
                    }
                    _ => Ok((host.trim_matches(['[', ']']).to_string(), self.port)),
                }
            })
            .collect()
    }

    pub fn first_host(&self) -> Result<(String, u16)> {
        self.hosts()?.into_iter().next().ok_or_else(|| anyhow!("No host is set"))
    }
}

/// A folder in the sidebar.
#[derive(Clone, Default, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Folder {
    pub id: String,
    pub name: String,
    /// Id of the folder it is in, empty for none.
    pub parent: String,
    pub closed: bool,
}

/// An HTTP request in the sidebar. Its tokens are in the file too, as headers and bodies hold
/// them just as often as the auth fields.
#[derive(Clone, Default, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct SavedRequest {
    pub id: String,
    pub name: String,
    /// Id of the folder it is in, empty for none.
    pub folder: String,
    pub request: Request,
}

/// The connections file.
#[derive(Default, Serialize, Deserialize)]
pub struct Saved {
    pub folders: Vec<Folder>,
    pub connections: Vec<Connection>,
    #[serde(default)]
    pub requests: Vec<SavedRequest>,
    /// Names of WireGuard tunnels. They are for the whole computer, not for one connection.
    #[serde(default)]
    pub tunnels: Vec<String>,
}

impl Saved {
    fn parse(json: &str) -> serde_json::Result<Self> {
        let value: serde_json::Value = serde_json::from_str(json)?;
        // Before there was a list of tunnels, a connection named the one it needs.
        let connections = value.get("connections").and_then(|list| list.as_array());
        let named = connections.into_iter().flatten().filter_map(|conn| conn["wireguard"].as_str());
        let named: Vec<_> = named.filter(|name| !name.is_empty()).map(String::from).collect();
        // Before there were folders the file was just the list of connections.
        let mut saved = match value.is_array() {
            true => Self { connections: serde_json::from_value(value)?, ..Default::default() },
            false => serde_json::from_value(value)?,
        };
        for name in named {
            if !saved.tunnels.contains(&name) {
                saved.tunnels.push(name);
            }
        }
        // What is in a folder that is missing or inside itself would never be shown.
        let parents: HashMap<_, _> =
            saved.folders.iter().map(|f| (f.id.clone(), f.parent.clone())).collect();
        let mend = |id: &mut String| {
            let mut at = &*id;
            for _ in 0..=parents.len() {
                match parents.get(at) {
                    Some(parent) => at = parent,
                    None => break,
                }
            }
            if !at.is_empty() {
                id.clear();
            }
        };
        saved.folders.iter_mut().for_each(|folder| mend(&mut folder.parent));
        saved.connections.iter_mut().for_each(|conn| mend(&mut conn.folder));
        saved.requests.iter_mut().for_each(|request| mend(&mut request.folder));
        Ok(saved)
    }
}

#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Secrets {
    pub password: String,
    /// SSH password, or the key passphrase when a key file is set.
    pub ssh: String,
}

impl Secrets {
    fn entry(id: &str) -> Result<keyring::Entry> {
        keyring::Entry::new("dataview", id).context("The OS keyring is not available")
    }

    /// Blocking: talks to the OS keyring.
    pub fn load(id: &str) -> Result<Self> {
        match Self::entry(id)?.get_password() {
            Ok(json) => Ok(serde_json::from_str(&json)?),
            Err(keyring::Error::NoEntry) => Ok(Self::default()),
            Err(err) => Err(err).context("Could not read the password from the OS keyring"),
        }
    }

    /// Blocking: talks to the OS keyring.
    pub fn save(&self, id: &str) -> Result<()> {
        if *self == Self::default() {
            return Self::delete(id);
        }
        Self::entry(id)?
            .set_password(&serde_json::to_string(self)?)
            .context("Could not save the password to the OS keyring")
    }

    /// Blocking: talks to the OS keyring.
    pub fn delete(id: &str) -> Result<()> {
        match Self::entry(id)?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(err) => Err(err).context("Could not remove the password from the OS keyring"),
        }
    }
}

fn path() -> Result<PathBuf> {
    // DATAVIEW_CONFIG lets a second profile (or a trial run) stay away from the real file.
    if let Some(path) = std::env::var_os("DATAVIEW_CONFIG") {
        return Ok(path.into());
    }
    let dir = dirs::config_dir().ok_or_else(|| anyhow!("No config directory on this system"))?;
    Ok(dir.join("dataview").join("connections.json"))
}

pub fn load() -> Result<Saved> {
    let path = path()?;
    match std::fs::read_to_string(&path) {
        Ok(json) => Saved::parse(&json)
            .with_context(|| format!("{} is not valid, fix or remove it", path.display())),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Saved::default()),
        Err(err) => Err(err).with_context(|| format!("Could not read {}", path.display())),
    }
}

pub fn save(saved: &Saved) -> Result<()> {
    write(&path()?, &serde_json::to_string_pretty(saved)?)
}

/// Open tabs with their query text, next to the connections.
pub fn session_path() -> Result<PathBuf> {
    Ok(path()?.with_extension("session.json"))
}

/// The theme the user picked, if any.
pub fn load_theme() -> Result<Option<Theme>> {
    let path = path()?.with_extension("theme.json");
    match std::fs::read(&path) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        text => text
            .map_err(anyhow::Error::from)
            .and_then(|text| Ok(Some(serde_json::from_slice(&text)?)))
            .with_context(|| format!("Could not read {}", path.display())),
    }
}

pub fn save_theme(theme: Theme) -> Result<()> {
    write(&path()?.with_extension("theme.json"), &serde_json::to_string(&theme)?)
}

/// Folder with the saved queries of a connection. Being in there is what links them to it.
pub fn queries_path(connection: &str) -> Result<PathBuf> {
    Ok(path()?.with_extension("queries").join(connection))
}

/// Empty if nothing was saved yet.
pub fn load_session() -> Result<String> {
    let path = session_path()?;
    match std::fs::read_to_string(&path) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        text => text.with_context(|| format!("Could not read {}", path.display())),
    }
}

pub fn save_session(text: &str) -> Result<()> {
    write(&session_path()?, text)
}

fn write(path: &Path, text: &str) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    // Write then rename, so a crash cannot leave a half-written file.
    let temp = path.with_extension("tmp");
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    // Query text can hold secrets, so other users must not read it.
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let result = options.open(&temp).and_then(|mut file| file.write_all(text.as_bytes()));
    result
        .and_then(|()| std::fs::rename(&temp, path))
        .with_context(|| format!("Could not write {}", path.display()))
}

pub fn new_id() -> String {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    format!("{:x}", now.map_or(0, |now| now.as_nanos()))
}
