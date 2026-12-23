use std::path::Path;

use anyhow::{Context as _, Result, anyhow, bail};
use async_nats::jetstream::{self, consumer, stream};
use async_nats::{Client, ConnectOptions, ServerAddr, Subscriber};
use futures::{StreamExt, TryStreamExt};
use time::OffsetDateTime;

use super::{Column, LIST, Rows};
use crate::config::{Connection, Secrets};
use crate::net::{self, Route};

const MESSAGES: usize = 100;

#[derive(Clone)]
pub struct Nats {
    client: Client,
    js: jetstream::Context,
    read_only: bool,
    /// Kept because dropping it closes the SSH tunnel.
    _route: Route,
}

/// A value in a key-value bucket. The revision makes sure a save cannot undo a newer one.
#[derive(Clone, Debug)]
pub struct KvEntry {
    pub value: Vec<u8>,
    pub revision: u64,
    pub history: Rows,
}

impl Nats {
    pub async fn connect(conn: Connection, secrets: Secrets, route: Route) -> Result<Self> {
        let mut options = if !conn.nats_creds.is_empty() {
            ConnectOptions::with_credentials_file(&conn.nats_creds)
                .await
                .with_context(|| format!("Could not read {}", conn.nats_creds))?
        } else if !conn.user.is_empty() {
            ConnectOptions::with_user_and_password(conn.user.clone(), secrets.password)
        } else if !secrets.password.is_empty() {
            ConnectOptions::with_token(secrets.password)
        } else {
            ConnectOptions::new()
        };
        options = options.name("dataview").connection_timeout(net::CONNECT_TIMEOUT);
        let hosts = conn.hosts()?;
        if conn.tls {
            let pin = route.is_tunnel().then(|| hosts.first().map(|(host, _)| host.as_str()));
            options = options
                .require_tls(true)
                .tls_client_config(net::tls_config(&conn, pin.flatten())?);
        }
        if route.is_tunnel() {
            // The cluster advertises addresses that only work on the far side of the tunnel.
            options = options.ignore_discovered_servers();
        }
        let mut servers = vec![];
        for (host, port) in &hosts {
            let (host, port) = route.dial(host, *port).await?;
            let host = if host.contains(':') { format!("[{host}]") } else { host };
            servers.push(format!("nats://{host}:{port}").parse::<ServerAddr>()?);
        }
        let client = options.connect(servers).await.context("Could not connect to NATS")?;
        let js = jetstream::new(client.clone());
        Ok(Self { js, client, read_only: conn.read_only, _route: route })
    }

    fn check_writable(&self) -> Result<()> {
        if self.read_only {
            bail!("This connection is read-only");
        }
        Ok(())
    }

    pub async fn subscribe(&self, subject: &str) -> Result<Subscriber> {
        let subscriber = self.client.subscribe(subject.to_string()).await?;
        self.client.flush().await?;
        Ok(subscriber)
    }

    pub async fn publish(&self, subject: &str, payload: String) -> Result<()> {
        self.check_writable()?;
        self.client.publish(subject.to_string(), payload.into()).await?;
        self.client.flush().await?;
        Ok(())
    }

    pub async fn request(&self, subject: &str, payload: String) -> Result<String> {
        self.check_writable()?;
        let reply = self.client.request(subject.to_string(), payload.into()).await?;
        Ok(super::redis::show(&reply.payload))
    }

    pub async fn streams(&self) -> Result<Rows> {
        let mut infos: Vec<stream::Info> =
            self.js.streams().try_collect().await.map_err(no_jetstream)?;
        infos.sort_by(|a, b| a.config.name.cmp(&b.config.name));
        Ok(table(
            &["stream", "subjects", "messages", "bytes", "first", "last", "consumers", "retention"],
            infos.into_iter().map(|info| {
                vec![
                    info.config.name,
                    info.config.subjects.join(", "),
                    info.state.messages.to_string(),
                    info.state.bytes.to_string(),
                    info.state.first_sequence.to_string(),
                    info.state.last_sequence.to_string(),
                    info.state.consumer_count.to_string(),
                    format!("{:?}", info.config.retention),
                ]
            }),
        ))
    }

    pub async fn consumers(&self, stream: &str) -> Result<Rows> {
        let stream = self.js.get_stream(stream).await?;
        let infos: Vec<consumer::Info> = stream.consumers().try_collect().await?;
        Ok(table(
            &["consumer", "kind", "filter", "pending", "unacked", "redelivered", "delivered", "acked"],
            infos.into_iter().map(|info| {
                let config = &info.config;
                let push = config.deliver_subject.is_some();
                let mut filters = config.filter_subjects.clone();
                if !config.filter_subject.is_empty() {
                    filters.push(config.filter_subject.clone());
                }
                vec![
                    info.name.clone(),
                    if push { "push" } else { "pull" }.into(),
                    filters.join(", "),
                    info.num_pending.to_string(),
                    info.num_ack_pending.to_string(),
                    info.num_redelivered.to_string(),
                    info.delivered.stream_sequence.to_string(),
                    info.ack_floor.stream_sequence.to_string(),
                ]
            }),
        ))
    }

    /// A page of stored messages from a sequence, or the newest page. Reads by sequence, so it
    /// creates no consumer and cannot acknowledge or remove anything.
    pub async fn messages(&self, stream: &str, from: Option<u64>, filter: &str) -> Result<Rows> {
        let stream = self.js.get_stream(stream).await?;
        let state = &stream.cached_info().state;
        let newest = state.last_sequence.saturating_sub(MESSAGES as u64 - 1);
        let mut next = from.unwrap_or(newest).max(state.first_sequence).max(1);
        let filter = if filter.trim().is_empty() { ">" } else { filter.trim() };
        let mut found = vec![];
        while found.len() < MESSAGES && next <= state.last_sequence {
            let request = stream.raw_message_builder().sequence(next).next_by_subject(filter);
            let message = match request.send().await {
                Ok(message) => message,
                Err(err) if err.kind() == stream::RawMessageErrorKind::NoMessageFound => break,
                Err(err) => return Err(err.into()),
            };
            next = message.sequence + 1;
            found.push(vec![
                message.sequence.to_string(),
                stamp(message.time),
                message.subject.to_string(),
                headers(&message.headers),
                super::redis::show(&message.payload),
            ]);
        }
        let mut rows = table(&["sequence", "time", "subject", "headers", "payload"], found);
        rows.more = rows.rows.len() == MESSAGES && next <= state.last_sequence;
        Ok(rows)
    }

    /// Bucket names of one kind. Buckets are streams with a name prefix.
    async fn buckets(&self, prefix: &str) -> Result<Vec<String>> {
        let names: Vec<String> = self.js.stream_names().try_collect().await.map_err(no_jetstream)?;
        let mut names: Vec<String> =
            names.iter().filter_map(|name| name.strip_prefix(prefix)).map(Into::into).collect();
        names.sort();
        Ok(names)
    }

    pub async fn kv_buckets(&self) -> Result<Vec<String>> {
        self.buckets("KV_").await
    }

    pub async fn object_buckets(&self) -> Result<Vec<String>> {
        self.buckets("OBJ_").await
    }

    pub async fn kv_keys(&self, bucket: &str) -> Result<Rows> {
        let store = self.js.get_key_value(bucket).await?;
        let mut stream = store.keys().await?;
        let (mut keys, mut more) = (vec![], false);
        while let Some(key) = stream.try_next().await? {
            // shortcut: shows the first page only, add a key filter if buckets grow past it.
            if keys.len() == LIST {
                more = true;
                break;
            }
            keys.push(vec![key]);
        }
        keys.sort();
        let mut rows = table(&["key"], keys);
        rows.more = more;
        Ok(rows)
    }

    pub async fn kv_get(&self, bucket: &str, key: &str) -> Result<KvEntry> {
        let store = self.js.get_key_value(bucket).await?;
        let entry = store.entry(key).await?.ok_or_else(|| anyhow!("This key no longer exists"))?;
        let history: Vec<_> = store.history(key).await?.try_collect().await?;
        let history = history.into_iter().rev().map(|entry| {
            vec![
                entry.revision.to_string(),
                format!("{:?}", entry.operation),
                stamp(entry.created),
                super::redis::show(&entry.value),
            ]
        });
        Ok(KvEntry {
            value: entry.value.to_vec(),
            revision: entry.revision,
            history: table(&["revision", "operation", "time", "value"], history),
        })
    }

    /// Saves over the given revision, or creates the key when there is none.
    pub async fn kv_put(
        &self,
        bucket: &str,
        key: &str,
        value: String,
        revision: Option<u64>,
    ) -> Result<()> {
        self.check_writable()?;
        let store = self.js.get_key_value(bucket).await?;
        match revision {
            Some(revision) => {
                store.update(key, value.into(), revision).await.map_err(|err| {
                    anyhow!("Not saved, the key may have changed since it was opened: {err}")
                })?;
            }
            None => {
                store.create(key, value.into()).await?;
            }
        }
        Ok(())
    }

    pub async fn kv_delete(&self, bucket: &str, key: &str, revision: u64) -> Result<()> {
        self.check_writable()?;
        let store = self.js.get_key_value(bucket).await?;
        store.delete_expect_revision(key, Some(revision)).await?;
        Ok(())
    }

    pub async fn objects(&self, bucket: &str) -> Result<Rows> {
        let store = self.js.get_object_store(bucket).await?;
        let mut infos: Vec<_> = store.list().await?.try_collect().await?;
        infos.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(table(
            &["object", "bytes", "modified", "description"],
            infos.into_iter().map(|info| {
                vec![
                    info.name,
                    info.size.to_string(),
                    info.modified.map_or(String::new(), stamp),
                    info.description.unwrap_or_default(),
                ]
            }),
        ))
    }

    pub async fn download(&self, bucket: &str, object: &str, to: &Path) -> Result<()> {
        let store = self.js.get_object_store(bucket).await?;
        let mut object = store.get(object).await?;
        let mut part = to.as_os_str().to_owned();
        part.push(".dataview-part");
        let write = async {
            let mut file = tokio::fs::File::create(&part).await?;
            tokio::io::copy(&mut object, &mut file).await?;
            file.sync_all().await?;
            tokio::fs::rename(&part, to).await
        };
        let result = write.await;
        if result.is_err() {
            tokio::fs::remove_file(&part).await.ok();
        }
        Ok(result?)
    }
}

/// One line per live message: time, subject, reply subject, headers, payload.
pub fn live_row(message: async_nats::Message) -> Vec<Option<String>> {
    let now = OffsetDateTime::now_utc();
    vec![
        Some(stamp(now)),
        Some(message.subject.to_string()),
        message.reply.map(|reply| reply.to_string()),
        message.headers.as_ref().map(headers),
        Some(super::redis::show(&message.payload)),
    ]
}

pub fn live_columns() -> Vec<Column> {
    ["time", "subject", "reply", "headers", "payload"].map(|name| Column::plain(name, "")).into()
}

pub fn batches(subscriber: Subscriber) -> impl futures::Stream<Item = Vec<async_nats::Message>> {
    subscriber.ready_chunks(500)
}

fn no_jetstream(err: impl std::fmt::Display) -> anyhow::Error {
    anyhow!("JetStream is not available on this server or for this user: {err}")
}

fn headers(map: &async_nats::HeaderMap) -> String {
    let pairs = map.iter().flat_map(|(name, values)| {
        values.iter().map(move |value| format!("{name}: {}", value.as_str()))
    });
    pairs.collect::<Vec<_>>().join(", ")
}

pub fn stamp(time: OffsetDateTime) -> String {
    let time = time.to_offset(time::UtcOffset::UTC);
    let (h, m, s) = time.to_hms();
    format!("{} {h:02}:{m:02}:{s:02}.{:03}Z", time.date(), time.millisecond())
}

fn table(names: &[&str], rows: impl IntoIterator<Item = Vec<String>>) -> Rows {
    Rows {
        columns: names.iter().map(|name| Column::plain(*name, "")).collect(),
        rows: rows.into_iter().map(|row| row.into_iter().map(Some).collect()).collect(),
        ..Default::default()
    }
}
