use std::collections::HashMap;
use std::fmt::Debug;
use std::net::IpAddr;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use anyhow::{Context as _, Result, anyhow, bail};
use aws_sdk_s3::Client;
use aws_sdk_s3::config::{
    BehaviorVersion, Config, Credentials, Region, RequestChecksumCalculation,
    ResponseChecksumValidation,
};
use aws_sdk_s3::error::{DisplayErrorContext, ProvideErrorMetadata, SdkError};
use aws_sdk_s3::presigning::PresigningConfig;
use aws_sdk_s3::primitives::{ByteStream, Length};
use aws_sdk_s3::types::{
    BucketLocationConstraint, CompletedMultipartUpload, CompletedPart, CreateBucketConfiguration,
    Delete, ObjectIdentifier,
};
use aws_smithy_http_client::{Builder, tls};
use aws_smithy_runtime_api::client::dns::{DnsFuture, ResolveDns};
use futures::{StreamExt, TryStreamExt, stream};
use tokio::sync::watch;

use crate::config::{Connection, Secrets};
use crate::net::{self, Route};

const PARALLEL: usize = 4;
const MULTIPART_FROM: u64 = 64 << 20;
const PART: u64 = 16 << 20;
/// The S3 limit for copying an object in one request.
const MAX_COPY: u64 = 5 << 30;
const PREVIEW: u64 = 64 << 10;

/// Latest progress line of a long transfer.
pub type Progress = Arc<watch::Sender<String>>;

#[derive(Clone)]
pub struct S3 {
    client: Client,
    region: String,
    aws: bool,
    read_only: bool,
    /// Kept because dropping it closes the SSH tunnel.
    _route: Route,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    /// Full key. Folders end in `/`.
    pub key: String,
    pub size: u64,
    /// Seconds since 1970, 0 when unknown.
    pub modified: i64,
}

impl Entry {
    pub fn is_folder(&self) -> bool {
        self.key.ends_with('/')
    }

    pub fn name(&self) -> &str {
        let trimmed = self.key.trim_end_matches('/');
        trimmed.rsplit('/').next().unwrap_or(trimmed)
    }
}

#[derive(Clone, Debug)]
struct Pinned(IpAddr);

impl ResolveDns for Pinned {
    fn resolve_dns<'a>(&'a self, _: &'a str) -> DnsFuture<'a> {
        DnsFuture::ready(Ok(vec![self.0]))
    }
}

/// The SDK prints only "service error", so show the server's code and message.
fn explain<E, R>(err: SdkError<E, R>) -> anyhow::Error
where
    E: ProvideErrorMetadata + std::error::Error + 'static,
    R: Debug,
{
    if let Some(service) = err.as_service_error() {
        let code = service.code().unwrap_or("Error");
        return match service.message() {
            Some(message) => anyhow!("{code}: {message}"),
            None => anyhow!("{code}"),
        };
    }
    anyhow!("{}", DisplayErrorContext(&err))
}

impl S3 {
    pub async fn connect(conn: Connection, secrets: Secrets, route: Route) -> Result<Self> {
        let region = if conn.region.is_empty() { "us-east-1".into() } else { conn.region.clone() };
        let login = Credentials::new(&conn.user, &secrets.password, None, None, "dataview");
        let mut config = Config::builder()
            .behavior_version(BehaviorVersion::latest())
            .region(Region::new(region.clone()))
            .credentials_provider(login)
            // Many S3-compatible servers reject the newer optional checksums.
            .request_checksum_calculation(RequestChecksumCalculation::WhenRequired)
            .response_checksum_validation(ResponseChecksumValidation::WhenRequired);

        let aws = conn.host.trim().is_empty();
        let mut pinned = None;
        if aws {
            if route.is_tunnel() {
                bail!("AWS S3 over SSH is not supported. Set a host to use a tunnel.");
            }
        } else {
            let (host, mut port) = conn.first_host()?;
            if let Some(local) = route.forward(&host, port).await? {
                pinned = Some(Pinned(local.ip()));
                port = local.port();
            }
            let scheme = if conn.tls { "https" } else { "http" };
            config = config.endpoint_url(format!("{scheme}://{host}:{port}")).force_path_style(true);
        }
        if conn.tls_skip_verify {
            bail!("Skipping TLS checks is not supported for S3. Set the server's CA file instead.");
        }
        let mut trust = tls::TrustStore::empty();
        match net::read_ca(&conn)? {
            Some(pem) => trust = trust.with_pem_certificate(pem),
            None => trust = trust.with_native_roots(true),
        }
        let provider = tls::Provider::Rustls(tls::rustls_provider::CryptoMode::Ring);
        let http = Builder::new()
            .tls_provider(provider)
            .tls_context(tls::TlsContext::builder().with_trust_store(trust).build()?);
        let http = match pinned {
            Some(pinned) => http.build_with_resolver(pinned),
            None => http.build_https(),
        };
        let client = Client::from_conf(config.http_client(http).build());
        Ok(Self { client, region, aws, read_only: conn.read_only, _route: route })
    }

    fn check_writable(&self) -> Result<()> {
        if self.read_only {
            bail!("This connection is read-only");
        }
        Ok(())
    }

    pub async fn buckets(&self) -> Result<Vec<Entry>> {
        let mut pages = self.client.list_buckets().into_paginator().send();
        let mut out = vec![];
        while let Some(page) = pages.next().await {
            for bucket in page.map_err(explain)?.buckets() {
                out.push(Entry {
                    key: format!("{}/", bucket.name().unwrap_or_default()),
                    size: 0,
                    modified: bucket.creation_date().map_or(0, |date| date.secs()),
                });
            }
        }
        Ok(out)
    }

    /// One page of a folder: its subfolders and files, and the token of the next page.
    pub async fn list(
        &self,
        bucket: &str,
        prefix: &str,
        token: Option<String>,
    ) -> Result<(Vec<Entry>, Option<String>)> {
        let page = self
            .client
            .list_objects_v2()
            .bucket(bucket)
            .prefix(prefix)
            .delimiter("/")
            .set_continuation_token(token)
            .send()
            .await
            .map_err(explain)?;
        let folders = page.common_prefixes().iter().filter_map(|folder| folder.prefix());
        let folders = folders.map(|key| Entry { key: key.into(), size: 0, modified: 0 });
        let files = page.contents().iter().map(entry).filter(|entry| entry.key != prefix);
        Ok((folders.chain(files).collect(), page.next_continuation_token().map(Into::into)))
    }

    /// Every object under a key, or the object itself.
    pub async fn walk(&self, bucket: &str, key: &str) -> Result<Vec<Entry>> {
        if !key.is_empty() && !key.ends_with('/') {
            let head = self.client.head_object().bucket(bucket).key(key).send().await;
            let head = head.map_err(explain)?;
            return Ok(vec![Entry {
                key: key.into(),
                size: head.content_length().unwrap_or(0).max(0) as u64,
                modified: head.last_modified().map_or(0, |date| date.secs()),
            }]);
        }
        let mut pages =
            self.client.list_objects_v2().bucket(bucket).prefix(key).into_paginator().send();
        let mut out = vec![];
        while let Some(page) = pages.next().await {
            out.extend(page.map_err(explain)?.contents().iter().map(entry));
        }
        Ok(out)
    }

    pub async fn preview(&self, bucket: &str, entry: &Entry) -> Result<String> {
        if entry.size == 0 {
            return Ok("(empty file)".into());
        }
        let object = self
            .client
            .get_object()
            .bucket(bucket)
            .key(&entry.key)
            .range(format!("bytes=0-{}", PREVIEW - 1))
            .send()
            .await
            .map_err(explain)?;
        let kind = object.content_type().unwrap_or("unknown type").to_string();
        let bytes = object.body.collect().await?.into_bytes();
        let text = match std::str::from_utf8(&bytes) {
            Ok(text) => text,
            // The cut can fall inside a character, which is not the same as binary data.
            Err(err) if err.error_len().is_none() => {
                std::str::from_utf8(&bytes[..err.valid_up_to()])?
            }
            Err(_) => return Ok(format!("(binary file, {kind})")),
        };
        if text.contains('\0') {
            return Ok(format!("(binary file, {kind})"));
        }
        let cut = if entry.size > PREVIEW { "\n\n(only the first 64 KB are shown)" } else { "" };
        Ok(format!("{text}{cut}"))
    }

    pub async fn presign(&self, bucket: &str, key: &str, valid: Duration) -> Result<String> {
        let config = PresigningConfig::expires_in(valid)?;
        let request = self.client.get_object().bucket(bucket).key(key).presigned(config).await;
        Ok(request.map_err(explain)?.uri().to_string())
    }

    pub async fn create_bucket(&self, bucket: &str) -> Result<()> {
        self.check_writable()?;
        let mut request = self.client.create_bucket().bucket(bucket);
        // AWS requires the region here, except for us-east-1, which it rejects.
        if self.aws && self.region != "us-east-1" {
            let place = BucketLocationConstraint::from(self.region.as_str());
            let config = CreateBucketConfiguration::builder().location_constraint(place).build();
            request = request.create_bucket_configuration(config);
        }
        request.send().await.map_err(explain)?;
        Ok(())
    }

    /// The server refuses this while the bucket still holds objects.
    pub async fn delete_bucket(&self, bucket: &str) -> Result<()> {
        self.check_writable()?;
        self.client.delete_bucket().bucket(bucket).send().await.map_err(explain)?;
        Ok(())
    }

    pub async fn delete(&self, bucket: &str, keys: Vec<String>, progress: Progress) -> Result<()> {
        self.check_writable()?;
        let total = keys.len();
        for (ix, chunk) in keys.chunks(1000).enumerate() {
            let ids = chunk
                .iter()
                .map(|key| ObjectIdentifier::builder().key(key).build())
                .collect::<Result<Vec<_>, _>>()?;
            let delete = Delete::builder().set_objects(Some(ids)).quiet(true).build()?;
            let request = self.client.delete_objects().bucket(bucket).delete(delete);
            let result = request.send().await.map_err(explain)?;
            if let Some(error) = result.errors().first() {
                bail!(
                    "{} objects could not be deleted. First: {}: {}",
                    result.errors().len(),
                    error.key().unwrap_or_default(),
                    error.message().unwrap_or_default(),
                );
            }
            progress.send_replace(format!("Deleted {} of {total}", ix * 1000 + chunk.len()));
        }
        Ok(())
    }

    pub async fn make_folder(&self, bucket: &str, key: &str) -> Result<()> {
        self.check_writable()?;
        let body = ByteStream::from_static(b"");
        self.client.put_object().bucket(bucket).key(key).body(body).send().await.map_err(explain)?;
        Ok(())
    }

    /// Copies an object or folder. A move deletes the source only after every copy worked.
    pub async fn copy(
        &self,
        from: (String, String),
        to: (String, String),
        remove: bool,
        progress: Progress,
    ) -> Result<()> {
        self.check_writable()?;
        let ((from_bucket, from_key), (to_bucket, to_key)) = (from, to);
        if from_key.ends_with('/') != to_key.ends_with('/') {
            bail!("A folder must be copied to a folder path, which ends in /");
        }
        if from_bucket == to_bucket && to_key.starts_with(&from_key) && from_key.ends_with('/') {
            bail!("A folder cannot be copied into itself");
        }
        if from_bucket == to_bucket && from_key == to_key {
            bail!("The source and the target are the same");
        }
        let objects = self.walk(&from_bucket, &from_key).await?;
        if let Some(big) = objects.iter().find(|object| object.size > MAX_COPY) {
            // shortcut: no multipart copy, add upload_part_copy if objects above 5 GB need it.
            bail!("{} is above 5 GB, the most S3 can copy in one request", big.key);
        }
        let total = objects.len();
        let requests = objects.iter().map(|object| {
            let key = format!("{to_key}{}", &object.key[from_key.len()..]);
            let source = format!("{}/{}", encode(&from_bucket), encode(&object.key));
            self.client.copy_object().copy_source(source).bucket(&to_bucket).key(key)
        });
        // Collected first, or the future would borrow the list and could not change threads.
        let mut copies = stream::iter(requests.collect::<Vec<_>>())
            .map(|request| async move { request.send().await.map_err(explain) })
            .buffer_unordered(PARALLEL);
        let mut done = 0;
        while copies.try_next().await?.is_some() {
            done += 1;
            progress.send_replace(format!("Copied {done} of {total}"));
        }
        drop(copies);
        if remove {
            let keys = objects.into_iter().map(|object| object.key).collect();
            self.delete(&from_bucket, keys, progress).await?;
        }
        Ok(())
    }

    pub async fn download(&self, bucket: &str, key: &str, to: &Path) -> Result<()> {
        if let Some(folder) = to.parent() {
            tokio::fs::create_dir_all(folder).await?;
        }
        // Written beside the target first, so a failed download never replaces a good file.
        let mut part = to.as_os_str().to_owned();
        part.push(".dataview-part");
        let part = PathBuf::from(part);
        let write = async {
            let object = self.client.get_object().bucket(bucket).key(key).send().await;
            let object = object.map_err(explain)?;
            let modified = object.last_modified().and_then(|date| (*date).try_into().ok());
            let mut body = object.body.into_async_read();
            let mut file = tokio::fs::File::create(&part).await?;
            tokio::io::copy(&mut body, &mut file).await?;
            file.sync_all().await?;
            if let Some(modified) = modified {
                // With the time of the download, a later sync would send the file back.
                file.into_std().await.set_modified(modified)?;
            }
            tokio::fs::rename(&part, to).await?;
            anyhow::Ok(())
        };
        let result = write.await.with_context(|| format!("Could not download {key}"));
        if result.is_err() {
            tokio::fs::remove_file(&part).await.ok();
        }
        result
    }

    pub async fn upload(&self, bucket: &str, key: &str, from: &Path) -> Result<()> {
        self.check_writable()?;
        let size = tokio::fs::metadata(from).await?.len();
        let result = if size < MULTIPART_FROM {
            let body = ByteStream::from_path(from).await?;
            let request = self.client.put_object().bucket(bucket).key(key).body(body);
            request.send().await.map(|_| ()).map_err(explain)
        } else {
            self.upload_parts(bucket, key, from, size).await
        };
        result.with_context(|| format!("Could not upload {}", from.display()))
    }

    async fn upload_parts(&self, bucket: &str, key: &str, from: &Path, size: u64) -> Result<()> {
        let start = self.client.create_multipart_upload().bucket(bucket).key(key);
        let start = start.send().await.map_err(explain)?;
        let id = start.upload_id().context("The server gave no upload id")?;
        // S3 allows 10,000 parts.
        let part = PART.max(size.div_ceil(10_000));
        let parts = stream::iter(0..size.div_ceil(part)).map(|ix| async move {
            let number = ix as i32 + 1;
            let offset = ix * part;
            let body = ByteStream::read_from()
                .path(from)
                .offset(offset)
                .length(Length::Exact(part.min(size - offset)))
                .build()
                .await?;
            let request = self.client.upload_part().bucket(bucket).key(key).upload_id(id);
            let done = request.part_number(number).body(body).send().await.map_err(explain)?;
            let tag = done.e_tag().map(str::to_string);
            anyhow::Ok(CompletedPart::builder().part_number(number).set_e_tag(tag).build())
        });
        let finish = async {
            let parts: Vec<_> = parts.buffered(PARALLEL).try_collect().await?;
            let parts = CompletedMultipartUpload::builder().set_parts(Some(parts)).build();
            let request = self.client.complete_multipart_upload().bucket(bucket).key(key);
            request.upload_id(id).multipart_upload(parts).send().await.map_err(explain)?;
            anyhow::Ok(())
        };
        let result = finish.await;
        if result.is_err() {
            // Unfinished parts are invisible but still cost storage.
            let abort = self.client.abort_multipart_upload().bucket(bucket).key(key);
            abort.upload_id(id).send().await.ok();
        }
        result
    }

    /// Uploads files and folders into a folder of the bucket.
    pub async fn upload_all(
        &self,
        bucket: &str,
        prefix: &str,
        paths: Vec<PathBuf>,
        progress: Progress,
    ) -> Result<usize> {
        self.check_writable()?;
        let mut files = vec![];
        for path in paths {
            let name = path.file_name().context("This path has no name")?.to_string_lossy();
            if path.is_dir() {
                for (relative, file) in local_files(&path)? {
                    files.push((format!("{prefix}{name}/{relative}"), file.path));
                }
            } else {
                files.push((format!("{prefix}{name}"), path.clone()));
            }
        }
        self.transfer(bucket, files, true, progress).await
    }

    /// Downloads one folder into `to`. Refuses to touch files that already exist.
    pub async fn download_all(
        &self,
        bucket: &str,
        prefix: &str,
        to: &Path,
        progress: Progress,
    ) -> Result<usize> {
        let mut files = vec![];
        for object in self.walk(bucket, prefix).await? {
            if object.is_folder() {
                continue;
            }
            let path = local_path(to, &object.key[prefix.len()..])?;
            if path.exists() {
                bail!("{} already exists. Nothing was downloaded.", path.display());
            }
            files.push((object.key, path));
        }
        self.transfer(bucket, files, false, progress).await
    }

    /// Copies new and changed files one way. Never deletes anything on either side.
    pub async fn sync(
        &self,
        bucket: &str,
        prefix: &str,
        folder: &Path,
        upload: bool,
        progress: Progress,
    ) -> Result<usize> {
        if upload {
            self.check_writable()?;
        }
        progress.send_replace("Comparing".into());
        let mut remote: HashMap<String, Entry> = HashMap::new();
        for object in self.walk(bucket, prefix).await? {
            if !object.is_folder() {
                remote.insert(object.key[prefix.len()..].to_string(), object);
            }
        }
        let local = local_files(folder)?;
        if upload {
            let changed = local.into_iter().filter(|(name, file)| {
                remote.get(name).is_none_or(|object| {
                    object.size != file.size || object.modified < file.modified
                })
            });
            let files: Vec<_> =
                changed.map(|(name, file)| (format!("{prefix}{name}"), file.path)).collect();
            self.transfer(bucket, files, true, progress).await
        } else {
            let mut files = vec![];
            for (name, object) in remote {
                let same = local.get(&name).is_some_and(|file| {
                    object.size == file.size && object.modified <= file.modified
                });
                if !same {
                    files.push((object.key, local_path(folder, &name)?));
                }
            }
            self.transfer(bucket, files, false, progress).await
        }
    }

    async fn transfer(
        &self,
        bucket: &str,
        files: Vec<(String, PathBuf)>,
        upload: bool,
        progress: Progress,
    ) -> Result<usize> {
        let total = files.len();
        let verb = if upload { "Uploaded" } else { "Downloaded" };
        let mut jobs = stream::iter(files)
            .map(|(key, path)| async move {
                if upload {
                    self.upload(bucket, &key, &path).await
                } else {
                    self.download(bucket, &key, &path).await
                }
            })
            .buffer_unordered(PARALLEL);
        let mut done = 0;
        progress.send_replace(format!("{verb} 0 of {total} files"));
        while let Some(result) = jobs.next().await {
            result.with_context(|| format!("Stopped after {done} of {total} files"))?;
            done += 1;
            progress.send_replace(format!("{verb} {done} of {total} files"));
        }
        Ok(total)
    }
}

fn entry(object: &aws_sdk_s3::types::Object) -> Entry {
    Entry {
        key: object.key().unwrap_or_default().into(),
        size: object.size().unwrap_or(0).max(0) as u64,
        modified: object.last_modified().map_or(0, |date| date.secs()),
    }
}

struct LocalFile {
    path: PathBuf,
    size: u64,
    modified: i64,
}

/// Files below a folder by their `/`-separated relative path. Symlinks are skipped.
fn local_files(root: &Path) -> Result<HashMap<String, LocalFile>> {
    let mut out = HashMap::new();
    let mut folders = vec![(root.to_path_buf(), String::new())];
    while let Some((folder, prefix)) = folders.pop() {
        let read = std::fs::read_dir(&folder);
        for item in read.with_context(|| format!("Could not read {}", folder.display()))? {
            let item = item?;
            let name = item.file_name();
            let name = name.to_str().with_context(|| {
                format!("{} has a name that is not valid text", item.path().display())
            })?;
            let kind = item.file_type()?;
            if kind.is_dir() {
                folders.push((item.path(), format!("{prefix}{name}/")));
            } else if kind.is_file() && !name.ends_with(".dataview-part") {
                let meta = item.metadata()?;
                let modified = meta.modified()?.duration_since(UNIX_EPOCH).unwrap_or_default();
                out.insert(
                    format!("{prefix}{name}"),
                    LocalFile {
                        path: item.path(),
                        size: meta.len(),
                        modified: modified.as_secs() as i64,
                    },
                );
            }
        }
    }
    Ok(out)
}

/// Object names come from the server, so `../` or an absolute path must not leave the folder.
fn local_path(folder: &Path, relative: &str) -> Result<PathBuf> {
    let path = Path::new(relative);
    if relative.is_empty() || !path.components().all(|part| matches!(part, Component::Normal(_))) {
        bail!("The object name \"{relative}\" is not a safe file name. Nothing was downloaded.");
    }
    Ok(folder.join(path))
}

fn encode(key: &str) -> String {
    let encode = |byte: u8| match byte {
        b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => {
            (byte as char).to_string()
        }
        _ => format!("%{byte:02X}"),
    };
    key.bytes().map(encode).collect()
}
