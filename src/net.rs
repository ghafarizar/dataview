//! Tokio runtime, TLS setup and SSH tunnels shared by every backend.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{Arc, LazyLock};
use std::task::{Context, Poll};
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow, bail};
use russh::client::{self, Handle};
use russh::keys::{HashAlg, PrivateKeyWithHashAlg, load_secret_key};
use rustls::client::WebPkiServerVerifier;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, RootCertStore, SignatureScheme};
use tokio::net::TcpListener;
use tokio::sync::Mutex;
use tokio::task::JoinHandle;

use crate::config::{Connection, Secrets};

pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

// GPUI has its own executor, but every database driver here needs tokio.
static RUNTIME: LazyLock<tokio::runtime::Runtime> = LazyLock::new(|| {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .expect("could not start the tokio runtime")
});

/// Work running on tokio. Dropping it cancels the work.
pub struct Job<T>(JoinHandle<Result<T>>);

pub fn run<T: Send + 'static>(work: impl Future<Output = Result<T>> + Send + 'static) -> Job<T> {
    Job(RUNTIME.spawn(work))
}

pub fn blocking<T: Send + 'static>(work: impl FnOnce() -> Result<T> + Send + 'static) -> Job<T> {
    Job(RUNTIME.spawn_blocking(work))
}

impl<T> Future for Job<T> {
    type Output = Result<T>;
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        Pin::new(&mut self.0)
            .poll(cx)
            .map(|joined| joined.unwrap_or_else(|err| Err(anyhow!("Task failed: {err}"))))
    }
}

impl<T> Drop for Job<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Can check certificates against a fixed host name, or not at all. Needed because a driver that
/// connects through a tunnel, or by node IP, would otherwise compare against the wrong name.
#[derive(Debug)]
struct Verifier {
    inner: Arc<WebPkiServerVerifier>,
    name: Option<ServerName<'static>>,
    skip: bool,
}

impl ServerCertVerifier for Verifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        dialed: &ServerName<'_>,
        ocsp: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        if self.skip {
            return Ok(ServerCertVerified::assertion());
        }
        let name = self.name.as_ref().unwrap_or(dialed);
        self.inner.verify_server_cert(end_entity, intermediates, name, ocsp, now)
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.inner.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.inner.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.inner.supported_verify_schemes()
    }
}

pub fn read_ca(conn: &Connection) -> Result<Option<Vec<u8>>> {
    if conn.ca_file.is_empty() {
        return Ok(None);
    }
    std::fs::read(&conn.ca_file)
        .map(Some)
        .with_context(|| format!("Could not read the CA file {}", conn.ca_file))
}

/// `host` is the name the certificate must carry. `None` uses the name each driver dials.
pub fn tls_config(conn: &Connection, host: Option<&str>) -> Result<ClientConfig> {
    let mut roots = RootCertStore::empty();
    match read_ca(conn)? {
        Some(pem) => {
            for cert in CertificateDer::pem_slice_iter(&pem) {
                roots.add(cert.context("The CA file is not valid PEM")?)?;
            }
            if roots.is_empty() {
                bail!("The CA file has no certificates in it");
            }
        }
        None => {
            roots.add_parsable_certificates(rustls_native_certs::load_native_certs().certs);
            if roots.is_empty() {
                bail!("No trusted certificates were found on this system");
            }
        }
    }
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let verifier = Verifier {
        inner: WebPkiServerVerifier::builder_with_provider(roots.into(), provider.clone()).build()?,
        name: host
            .map(|host| {
                ServerName::try_from(host.to_string())
                    .with_context(|| format!("\"{host}\" is not a valid host name"))
            })
            .transpose()?,
        skip: conn.tls_skip_verify,
    };
    Ok(ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_no_client_auth())
}

struct SshHandler {
    host: String,
    port: u16,
}

impl client::Handler for SshHandler {
    type Error = anyhow::Error;

    async fn check_server_key(&mut self, key: &russh::keys::PublicKeyOrCertificate) -> Result<bool> {
        let russh::keys::PublicKeyOrCertificate::PublicKey { key, .. } = key else {
            bail!("The SSH server uses a host certificate, which is not supported");
        };
        match russh::keys::check_known_hosts(&self.host, self.port, key) {
            Ok(true) => Ok(true),
            Ok(false) => bail!(
                "SSH host {}:{} is not in known_hosts. Its key is {}. Run `ssh -p {} {}` once to \
                 check and accept it, then try again.",
                self.host,
                self.port,
                key.fingerprint(HashAlg::Sha256),
                self.port,
                self.host,
            ),
            Err(err) => Err(err).with_context(|| {
                format!("SSH host key check failed for {}:{}", self.host, self.port)
            }),
        }
    }
}

/// How to reach the servers of one connection: directly, or through an SSH tunnel.
#[derive(Clone)]
pub struct Route(Option<Arc<Tunnel>>);

struct Tunnel {
    ssh: Arc<Handle<SshHandler>>,
    /// Local listener for every remote address asked for so far.
    forwards: Mutex<HashMap<(String, u16), (SocketAddr, JoinHandle<()>)>>,
}

impl Drop for Tunnel {
    fn drop(&mut self) {
        for (_, task) in self.forwards.get_mut().values() {
            task.abort();
        }
    }
}

impl Route {
    pub async fn open(conn: &Connection, secrets: &Secrets) -> Result<Self> {
        let Some(ssh) = &conn.ssh else { return Ok(Self(None)) };
        let config = client::Config {
            keepalive_interval: Some(Duration::from_secs(30)),
            ..Default::default()
        };
        let handler = SshHandler { host: ssh.host.clone(), port: ssh.port };
        let address = (ssh.host.as_str(), ssh.port);
        let connect = client::connect(Arc::new(config), address, handler);
        let mut handle = tokio::time::timeout(CONNECT_TIMEOUT, connect)
            .await
            .map_err(|_| anyhow!("SSH connection to {} timed out", ssh.host))??;
        let auth = if ssh.key_file.is_empty() {
            handle.authenticate_password(&ssh.user, &secrets.ssh).await?
        } else {
            let passphrase = (!secrets.ssh.is_empty()).then_some(secrets.ssh.as_str());
            let key = load_secret_key(&ssh.key_file, passphrase)
                .with_context(|| format!("Could not load the SSH key {}", ssh.key_file))?;
            let hash = handle.best_supported_rsa_hash().await?.flatten();
            let key = PrivateKeyWithHashAlg::new(Arc::new(key), hash);
            handle.authenticate_publickey(&ssh.user, key).await?
        };
        if !auth.success() {
            bail!("The SSH server rejected the login for {}", ssh.user);
        }
        Ok(Self(Some(Arc::new(Tunnel { ssh: Arc::new(handle), forwards: Default::default() }))))
    }

    pub fn is_tunnel(&self) -> bool {
        self.0.is_some()
    }

    /// The local address to dial for a remote one. `None` means dial it directly.
    pub async fn forward(&self, host: &str, port: u16) -> Result<Option<SocketAddr>> {
        let Some(tunnel) = &self.0 else { return Ok(None) };
        let mut forwards = tunnel.forwards.lock().await;
        let key = (host.to_string(), port);
        if let Some((address, _)) = forwards.get(&key) {
            return Ok(Some(*address));
        }
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let ssh = tunnel.ssh.clone();
        let target = key.clone();
        let task = tokio::spawn(async move {
            // Dropping the set when the tunnel closes also ends the open connections.
            let mut open = tokio::task::JoinSet::new();
            while let Ok((mut socket, peer)) = listener.accept().await {
                while open.try_join_next().is_some() {}
                let (ssh, (host, port)) = (ssh.clone(), target.clone());
                open.spawn(async move {
                    let channel = ssh
                        .channel_open_direct_tcpip(host, port.into(), "127.0.0.1", peer.port().into())
                        .await;
                    // On failure the socket closes and the driver reports the lost connection.
                    if let Ok(channel) = channel {
                        let mut stream = channel.into_stream();
                        tokio::io::copy_bidirectional(&mut socket, &mut stream).await.ok();
                    }
                });
            }
        });
        forwards.insert(key, (address, task));
        Ok(Some(address))
    }

    /// Like `forward`, as a host and port for drivers that only take those.
    pub async fn dial(&self, host: &str, port: u16) -> Result<(String, u16)> {
        Ok(match self.forward(host, port).await? {
            Some(local) => (local.ip().to_string(), local.port()),
            None => (host.to_string(), port),
        })
    }
}
