//! Connections: the pool, and TLS the way Postgres users expect it.
//!
//! The connection string is a normal Postgres one, in URL form
//! (`postgresql://user:pass@host:5432/db?sslmode=verify-full`) or keyword form
//! (`host=... user=... dbname=...`). TLS follows the libpq `sslmode` values:
//!
//! | sslmode | Encrypted | Certificate chain checked | Host name checked |
//! |---|---|---|---|
//! | `disable` | no | – | – |
//! | `prefer` (default) | if the server offers it | no | no |
//! | `require` | yes | no | no |
//! | `verify-ca` | yes | yes | no |
//! | `verify-full` | yes | yes | yes |
//!
//! `sslrootcert=<file>` names a PEM bundle of trusted roots (for Amazon RDS, the RDS
//! certificate bundle). Without it the system trust store is used.
//!
//! TLS is implemented with rustls, so the static binaries need no OpenSSL.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use deadpool_postgres::{Manager, ManagerConfig, Pool, RecyclingMethod};
use jennydb_core::Error;
use rustls::client::WebPkiServerVerifier;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, verify_tls12_signature, verify_tls13_signature};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{
    CertificateError, ClientConfig, DigitallySignedStruct, RootCertStore, SignatureScheme,
};
use tokio_postgres::config::SslMode;
use tokio_postgres_rustls::MakeRustlsConnect;

use crate::Result;
use crate::error::{connection_failed, from_pool};

/// SPEC-GAP: the spec does not size the pool. Small, because every JennyDB process
/// holds its own pool and Postgres connections are expensive.
const POOL_SIZE: usize = 8;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// The whole of making a connection: TCP, TLS, authentication. A server that accepts
/// the connection and then says nothing must not hang the caller.
const CREATE_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a statement waits for a lock held by someone else before it fails with a
/// retryable error. Another database user can hold a row lock or keep a transaction
/// open for as long as it likes; without a limit, so would every call that meets it.
pub(crate) const LOCK_TIMEOUT: &str = "120s";

/// How the connection is protected. See the module docs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum TlsMode {
    Disable,
    Prefer,
    Require,
    VerifyCa,
    VerifyFull,
}

impl TlsMode {
    fn parse(value: &str) -> Result<TlsMode> {
        match value {
            "disable" => Ok(TlsMode::Disable),
            // libpq's "allow" tries without TLS first; treated as "prefer" here.
            "allow" | "prefer" => Ok(TlsMode::Prefer),
            "require" => Ok(TlsMode::Require),
            "verify-ca" => Ok(TlsMode::VerifyCa),
            "verify-full" => Ok(TlsMode::VerifyFull),
            _ => Err(Error::invalid_argument(
                "sslmode",
                "must be disable, prefer, require, verify-ca or verify-full",
            )),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            TlsMode::Disable => "disable",
            TlsMode::Prefer => "prefer",
            TlsMode::Require => "require",
            TlsMode::VerifyCa => "verify-ca",
            TlsMode::VerifyFull => "verify-full",
        }
    }
}

/// A parsed connection string.
#[derive(Debug, Clone)]
pub(crate) struct ConnSpec {
    pub config: tokio_postgres::Config,
    pub tls: TlsMode,
    pub root_cert: Option<PathBuf>,
    /// `JENNYDB_PASSWORD_COMMAND`: prints the password, for short-lived tokens.
    pub password_command: Option<String>,
}

impl ConnSpec {
    /// Parses a connection string. `sslmode` and `sslrootcert` are handled here (the
    /// Postgres client library knows only part of them); the rest is passed on.
    pub fn parse(conn: &str) -> Result<ConnSpec> {
        let conn = conn.trim();
        let is_url = conn.starts_with("postgres://") || conn.starts_with("postgresql://");
        let (rest, sslmode, sslrootcert) = if is_url {
            take_tls_from_url(conn)
        } else {
            take_tls_from_keywords(conn)?
        };
        let mut tls = match sslmode {
            Some(value) => TlsMode::parse(&value)?,
            None => TlsMode::Prefer,
        };
        let root_cert = match sslrootcert.as_deref() {
            None | Some("") | Some("system") => None,
            Some(path) => Some(PathBuf::from(path)),
        };
        match (tls, &root_cert) {
            // As in libpq: with a root certificate file, "require" also checks the chain.
            (TlsMode::Require, Some(_)) => tls = TlsMode::VerifyCa,
            // Checking the chain against every public CA without checking the name would
            // accept a certificate issued to anyone. libpq refuses this combination too.
            (TlsMode::VerifyCa, None) => {
                return Err(Error::invalid_argument(
                    "sslrootcert",
                    "sslmode=verify-ca needs sslrootcert=<CA file>; to trust the system roots use sslmode=verify-full",
                ));
            }
            _ => {}
        }
        let mut config: tokio_postgres::Config =
            rest.parse().map_err(|_: tokio_postgres::Error| {
                // The cause is deliberately not shown: it can quote part of the string,
                // and the string can hold a password.
                connection_failed("the connection string is not valid")
            })?;
        // sslmode was removed above, so the library must not have seen one. If it did,
        // the two parsers disagree about the string, and guessing could silently turn
        // encryption off.
        if config.get_ssl_mode() != SslMode::Prefer {
            return Err(Error::invalid_argument(
                "sslmode",
                "could not be read unambiguously; write it once, as a plain parameter",
            ));
        }
        config.ssl_mode(match tls {
            TlsMode::Disable => SslMode::Disable,
            TlsMode::Prefer => SslMode::Prefer,
            _ => SslMode::Require,
        });
        if config.get_connect_timeout().is_none() {
            config.connect_timeout(CONNECT_TIMEOUT);
        }
        if config.get_application_name().is_none() {
            config.application_name("jennydb");
        }
        Ok(ConnSpec {
            config,
            tls,
            root_cert,
            password_command: None,
        })
    }
}

/// Removes `sslmode` and `sslrootcert` from the query of a connection URL.
///
/// The URL is split exactly the way the Postgres client library splits it: credentials
/// end at the first `@`, the query starts at the first `?` after that, and parameter
/// names are percent-decoded. (A `?` in the password, or `ssl%6Dode=`, must not hide
/// the parameter from this function while the library still sees it.)
fn take_tls_from_url(url: &str) -> (String, Option<String>, Option<String>) {
    let after_scheme = url.find("://").map_or(0, |i| i + 3);
    let after_credentials = url[after_scheme..]
        .find('@')
        .map_or(after_scheme, |i| after_scheme + i + 1);
    let Some(query_at) = url[after_credentials..]
        .find('?')
        .map(|i| after_credentials + i)
    else {
        return (url.to_owned(), None, None);
    };
    let (base, query) = (&url[..query_at], &url[query_at + 1..]);
    let (mut mode, mut root, mut kept) = (None, None, Vec::new());
    for pair in query.split('&').filter(|p| !p.is_empty()) {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        match percent_decode(key).as_str() {
            "sslmode" => mode = Some(percent_decode(value)),
            "sslrootcert" => root = Some(percent_decode(value)),
            _ => kept.push(pair),
        }
    }
    let rest = if kept.is_empty() {
        base.to_owned()
    } else {
        format!("{base}?{}", kept.join("&"))
    };
    (rest, mode, root)
}

/// Removes `sslmode` and `sslrootcert` from a `key=value key='quoted value'` string.
fn take_tls_from_keywords(conn: &str) -> Result<(String, Option<String>, Option<String>)> {
    let (mut mode, mut root, mut kept) = (None, None, String::new());
    let mut chars = conn.char_indices().peekable();
    while let Some(&(start, c)) = chars.peek() {
        if c.is_whitespace() {
            chars.next();
            continue;
        }
        // One `key = value` item, where the value may be quoted with backslash escapes.
        let mut key_end = start;
        while let Some(&(i, c)) = chars.peek() {
            if c == '=' || c.is_whitespace() {
                key_end = i;
                break;
            }
            key_end = i + c.len_utf8();
            chars.next();
        }
        let key = &conn[start..key_end];
        if key.is_empty() {
            // A stray '=': the library would stop reading here and ignore the rest,
            // including any sslmode that follows.
            return Err(connection_failed("the connection string is not valid"));
        }
        while chars
            .peek()
            .is_some_and(|(_, c)| c.is_whitespace() || *c == '=')
        {
            chars.next();
        }
        let mut value = String::new();
        let mut item_end = conn.len();
        if chars.peek().is_some_and(|(_, c)| *c == '\'') {
            chars.next();
            while let Some((i, c)) = chars.next() {
                match c {
                    '\\' => value.extend(chars.next().map(|(_, c)| c)),
                    '\'' => {
                        item_end = i + 1;
                        break;
                    }
                    c => value.push(c),
                }
            }
        } else {
            while let Some(&(i, c)) = chars.peek() {
                if c.is_whitespace() {
                    item_end = i;
                    break;
                }
                if c == '\\' {
                    chars.next();
                    value.extend(chars.next().map(|(_, c)| c));
                } else {
                    value.push(c);
                    chars.next();
                }
            }
        }
        match key {
            "sslmode" => mode = Some(value),
            "sslrootcert" => root = Some(value),
            _ => {
                kept.push_str(&conn[start..item_end]);
                kept.push(' ');
            }
        }
    }
    Ok((kept, mode, root))
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = |b: u8| (b as char).to_digit(16).map(|d| d as u8);
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex(bytes[i + 1]), hex(bytes[i + 2]))
        {
            out.push(hi << 4 | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Accepts the server certificate without checking the host name (`verify-ca`), or
/// without checking it at all (`require`, `prefer`). Handshake signatures are always
/// verified.
#[derive(Debug)]
struct LenientVerifier {
    provider: Arc<CryptoProvider>,
    /// `Some`: the chain must lead to a trusted root. `None`: any certificate.
    chain: Option<Arc<WebPkiServerVerifier>>,
}

impl ServerCertVerifier for LenientVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, rustls::Error> {
        let Some(chain) = &self.chain else {
            return Ok(ServerCertVerified::assertion());
        };
        match chain.verify_server_cert(end_entity, intermediates, server_name, ocsp_response, now) {
            // The chain is good; only the name differs, which verify-ca does not check.
            Err(rustls::Error::InvalidCertificate(
                CertificateError::NotValidForName | CertificateError::NotValidForNameContext { .. },
            )) => Ok(ServerCertVerified::assertion()),
            other => other,
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// Loads the trusted roots: the given PEM bundle, or the system store (falling back to
/// the bundled Mozilla roots when the system has none, as in a minimal container).
fn load_roots(root_cert: Option<&PathBuf>) -> Result<RootCertStore> {
    let mut roots = RootCertStore::empty();
    match root_cert {
        Some(path) => {
            let certs = CertificateDer::pem_file_iter(path)
                .and_then(|iter| iter.collect::<std::result::Result<Vec<_>, _>>())
                .map_err(|e| {
                    Error::invalid_argument(
                        "sslrootcert",
                        format_args!("cannot read certificates from {} ({e})", path.display()),
                    )
                })?;
            let (added, _) = roots.add_parsable_certificates(certs);
            if added == 0 {
                return Err(Error::invalid_argument(
                    "sslrootcert",
                    format_args!("{} contains no usable certificate", path.display()),
                ));
            }
        }
        None => {
            let native = rustls_native_certs::load_native_certs();
            // An operator who points SSL_CERT_FILE or SSL_CERT_DIR at a private CA must
            // get that CA or an error, never a silent fall-back to the public roots.
            let configured = ["SSL_CERT_FILE", "SSL_CERT_DIR"]
                .iter()
                .any(|v| std::env::var_os(v).is_some());
            if configured && (!native.errors.is_empty() || native.certs.is_empty()) {
                return Err(Error::invalid_argument(
                    "sslrootcert",
                    "the trust store named by SSL_CERT_FILE or SSL_CERT_DIR could not be loaded",
                ));
            }
            roots.add_parsable_certificates(native.certs);
            if roots.is_empty() {
                // A minimal container with no CA bundle at all.
                roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
            }
        }
    }
    Ok(roots)
}

/// The TLS crypto provider.
///
/// ring keeps the build down to a C compiler and makes static (musl) binaries
/// straightforward. rustls marks it deprecated only because it has no post-quantum key
/// exchange; switching to aws-lc-rs is a change to this one function.
#[allow(deprecated)]
fn crypto_provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

fn tls_config(tls: TlsMode, root_cert: Option<&PathBuf>) -> Result<ClientConfig> {
    let provider = crypto_provider();
    let failed = |e: rustls::Error| connection_failed(format_args!("TLS setup failed ({e})"));
    let builder = ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .map_err(failed)?;
    let config = match tls {
        TlsMode::VerifyFull => builder
            .with_root_certificates(load_roots(root_cert)?)
            .with_no_client_auth(),
        TlsMode::VerifyCa => {
            let chain = WebPkiServerVerifier::builder_with_provider(
                Arc::new(load_roots(root_cert)?),
                provider.clone(),
            )
            .build()
            .map_err(|e| connection_failed(format_args!("TLS setup failed ({e})")))?;
            builder
                .dangerous()
                .with_custom_certificate_verifier(Arc::new(LenientVerifier {
                    provider,
                    chain: Some(chain),
                }))
                .with_no_client_auth()
        }
        TlsMode::Disable | TlsMode::Prefer | TlsMode::Require => builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(LenientVerifier {
                provider,
                chain: None,
            }))
            .with_no_client_auth(),
    };
    Ok(config)
}

/// The environment variable that names a command printing the password.
pub const PASSWORD_COMMAND_VAR: &str = "JENNYDB_PASSWORD_COMMAND";
/// A password from the command is reused for new connections for this long. Cloud IAM
/// tokens last 15 minutes (Amazon RDS) or longer (Azure, Google Cloud).
/// SPEC-GAP: not configurable; short enough for every provider named in SPEC A.17.
const PASSWORD_REUSE: Duration = Duration::from_secs(300);
/// The longest the command may take.
const PASSWORD_COMMAND_TIMEOUT: Duration = Duration::from_secs(30);

/// `JENNYDB_PASSWORD_COMMAND` (SPEC A.17): a shell command that prints the password,
/// run for new connections, so that short-lived tokens from a company's identity
/// provider work: `aws rds generate-db-auth-token ...`, `az account get-access-token
/// --resource-type oss-rdbms --query accessToken -o tsv`, `gcloud sql generate-login-token`.
/// What it prints is never shown anywhere.
pub struct PasswordCommand {
    command: String,
    last: std::sync::Mutex<Option<(String, std::time::Instant)>>,
}

impl PasswordCommand {
    pub fn new(command: String) -> PasswordCommand {
        PasswordCommand {
            command,
            last: std::sync::Mutex::new(None),
        }
    }

    /// The password: the last one if it is recent, otherwise a new one from the
    /// command. When the command fails and an older password exists, that one is used
    /// (Postgres then says whether it is still good) and the failure goes to stderr.
    pub async fn fresh(&self) -> Result<String> {
        let last = self.last.lock().map(|l| l.clone()).unwrap_or(None);
        if let Some((password, at)) = &last
            && at.elapsed() < PASSWORD_REUSE
        {
            return Ok(password.clone());
        }
        match self.run().await {
            Ok(password) => {
                if let Ok(mut l) = self.last.lock() {
                    *l = Some((password.clone(), std::time::Instant::now()));
                }
                Ok(password)
            }
            Err(e) => match last {
                Some((password, _)) => {
                    eprintln!("jennydb: {} {}", e.message, e.hint);
                    Ok(password)
                }
                None => Err(e),
            },
        }
    }

    async fn run(&self) -> Result<String> {
        let failed = |detail: String| {
            Error::new(
                jennydb_core::ErrorCode::ConnectionFailed,
                format!("{PASSWORD_COMMAND_VAR} failed: {detail}."),
                format!(
                    "Run the command yourself to see why. It must print the password or token, \
                     and nothing else, on standard output. Unset {PASSWORD_COMMAND_VAR} to use \
                     the password in the connection string."
                ),
            )
        };
        #[cfg(windows)]
        let mut command = {
            let mut c = tokio::process::Command::new("cmd");
            c.arg("/C").arg(&self.command);
            c
        };
        #[cfg(not(windows))]
        let mut command = {
            let mut c = tokio::process::Command::new("sh");
            c.arg("-c").arg(&self.command);
            c
        };
        command
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        let output = tokio::time::timeout(PASSWORD_COMMAND_TIMEOUT, command.output())
            .await
            .map_err(|_| {
                failed(format!(
                    "it did not finish within {PASSWORD_COMMAND_TIMEOUT:?}"
                ))
            })?
            .map_err(|e| failed(format!("it could not be started ({e})")))?;
        if !output.status.success() {
            // Its error output, not its standard output: that is where a token would be.
            let why = String::from_utf8_lossy(&output.stderr)
                .lines()
                .map(str::trim)
                .find(|l| !l.is_empty())
                .map(|l| l.chars().take(200).collect::<String>())
                .unwrap_or_default();
            return Err(failed(format!(
                "it exited with {}{}",
                output.status,
                if why.is_empty() {
                    String::new()
                } else {
                    format!(": {why}")
                }
            )));
        }
        let password = String::from_utf8(output.stdout)
            .map_err(|_| failed("it printed something that is not text".to_owned()))?;
        let password = password.trim_end_matches(['\r', '\n']).to_owned();
        if password.is_empty() {
            return Err(failed("it printed nothing".to_owned()));
        }
        Ok(password)
    }
}

/// Connects with a password from a [`PasswordCommand`].
struct CommandConnect {
    tls: MakeRustlsConnect,
    password: Arc<PasswordCommand>,
}

impl deadpool_postgres::Connect for CommandConnect {
    fn connect(
        &self,
        pg_config: &tokio_postgres::Config,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = std::result::Result<
                        (tokio_postgres::Client, tokio::task::JoinHandle<()>),
                        tokio_postgres::Error,
                    >,
                > + Send
                + '_,
        >,
    > {
        let mut config = pg_config.clone();
        let tls = self.tls.clone();
        Box::pin(async move {
            match self.password.fresh().await {
                Ok(password) => {
                    config.password(password);
                }
                // Without a password Postgres refuses with its own clear error.
                Err(e) => eprintln!("jennydb: {} {}", e.message, e.hint),
            }
            let (client, connection) = config.connect(tls).await?;
            let task = tokio::spawn(async move {
                let _ = connection.await;
            });
            Ok((client, task))
        })
    }
}

/// A pool of connections to one JennyDB database. Cheap to clone; safe to share.
#[derive(Clone)]
pub struct Store {
    pub(crate) pool: Pool,
    pub(crate) tls: TlsMode,
    pub(crate) local: bool,
}

impl Store {
    /// Connects to the database named by a Postgres connection string and checks that
    /// it is reachable. Does not require the schema to exist; see [`Store::init`] and
    /// [`Store::ensure_ready`].
    ///
    /// When `JENNYDB_PASSWORD_COMMAND` is set, the password comes from that command
    /// instead (see [`PasswordCommand`]).
    pub async fn connect(conn: &str) -> Result<Store> {
        let mut spec = ConnSpec::parse(conn)?;
        spec.password_command = std::env::var(PASSWORD_COMMAND_VAR)
            .ok()
            .filter(|c| !c.trim().is_empty());
        Store::connect_spec(spec).await
    }

    pub(crate) async fn connect_spec(spec: ConnSpec) -> Result<Store> {
        let connector = MakeRustlsConnect::new(tls_config(spec.tls, spec.root_cert.as_ref())?);
        // "Local" only when every address the client can end up at is this machine.
        // hostaddr overrides host for where the connection actually goes.
        let hosts = spec.config.get_hosts();
        let addrs = spec.config.get_hostaddrs();
        let hosts_local = !hosts.is_empty()
            && hosts.iter().all(|host| match host {
                tokio_postgres::config::Host::Tcp(name) => {
                    matches!(name.as_str(), "localhost" | "127.0.0.1" | "::1")
                }
                #[allow(unreachable_patterns)] // Unix sockets exist only on Unix targets
                _ => true,
            });
        let local = if addrs.is_empty() {
            hosts_local
        } else {
            addrs.iter().all(|a| a.is_loopback())
        };
        let manager_config = ManagerConfig {
            recycling_method: RecyclingMethod::Fast,
        };
        let manager = match spec.password_command {
            None => Manager::from_config(spec.config, connector, manager_config),
            Some(command) => {
                let password = Arc::new(PasswordCommand::new(command));
                // Now, so that a command that does not work says so at once and clearly.
                password.fresh().await?;
                Manager::from_connect(
                    spec.config,
                    CommandConnect {
                        tls: connector,
                        password,
                    },
                    manager_config,
                )
            }
        };
        let pool = Pool::builder(manager)
            .max_size(POOL_SIZE)
            .runtime(deadpool_postgres::Runtime::Tokio1)
            .create_timeout(Some(CREATE_TIMEOUT))
            .post_create(deadpool_postgres::Hook::async_fn(|client, _| {
                Box::pin(async move {
                    client
                        .batch_execute(&format!("SET lock_timeout = '{LOCK_TIMEOUT}'"))
                        .await
                        .map_err(deadpool_postgres::HookError::Backend)
                })
            }))
            .build()
            .map_err(|e| {
                connection_failed(format_args!("cannot build the connection pool ({e})"))
            })?;
        let store = Store {
            pool,
            tls: spec.tls,
            local,
        };
        drop(store.client().await?); // fail now, not on first use
        Ok(store)
    }

    /// A connection from the pool.
    pub(crate) async fn client(&self) -> Result<deadpool_postgres::Object> {
        self.pool.get().await.map_err(|e| from_pool(&e))
    }

    /// A pooled connection, for the other JennyDB crates that run their own
    /// transactions (the merge crate). Never hold one while calling a `Store` method:
    /// with a full pool every task would wait for a second connection.
    #[doc(hidden)]
    pub async fn connection(&self) -> Result<deadpool_postgres::Object> {
        self.client().await
    }

    /// The TLS mode this store was asked to use.
    pub fn tls_mode(&self) -> TlsMode {
        self.tls
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jennydb_core::ErrorCode;
    use tokio_postgres::config::Host;

    #[test]
    fn url_form() {
        let spec = ConnSpec::parse(
            "postgresql://agent:s3cret@db.internal:6432/research?sslmode=verify-full&sslrootcert=%2Fetc%2Frds%20ca.pem&application_name=x",
        )
        .unwrap();
        assert_eq!(spec.tls, TlsMode::VerifyFull);
        assert_eq!(spec.root_cert, Some(PathBuf::from("/etc/rds ca.pem")));
        assert_eq!(spec.config.get_user(), Some("agent"));
        assert_eq!(spec.config.get_dbname(), Some("research"));
        assert_eq!(spec.config.get_hosts(), [Host::Tcp("db.internal".into())]);
        assert_eq!(spec.config.get_ports(), [6432]);
        assert_eq!(spec.config.get_application_name(), Some("x"));
        assert_eq!(spec.config.get_ssl_mode(), SslMode::Require);
    }

    #[test]
    fn defaults() {
        let spec = ConnSpec::parse("postgres://u@localhost/db").unwrap();
        assert_eq!(spec.tls, TlsMode::Prefer);
        assert_eq!(spec.root_cert, None);
        assert_eq!(spec.config.get_ssl_mode(), SslMode::Prefer);
        assert_eq!(spec.config.get_application_name(), Some("jennydb"));
        assert_eq!(spec.config.get_connect_timeout(), Some(&CONNECT_TIMEOUT));
        let off = ConnSpec::parse("postgres://u@localhost/db?sslmode=disable").unwrap();
        assert_eq!(off.config.get_ssl_mode(), SslMode::Disable);
    }

    #[test]
    fn keyword_form() {
        let spec = ConnSpec::parse(
            "host=/var/run/postgresql user=agent sslmode = verify-ca dbname='my db' sslrootcert='/etc/it\\'s ca.pem' password='p w'",
        )
        .unwrap();
        assert_eq!(spec.tls, TlsMode::VerifyCa);
        assert_eq!(spec.root_cert, Some(PathBuf::from("/etc/it's ca.pem")));
        assert_eq!(spec.config.get_user(), Some("agent"));
        assert_eq!(spec.config.get_dbname(), Some("my db"));
        assert_eq!(spec.config.get_password(), Some(&b"p w"[..]));
    }

    #[test]
    fn sslmode_values() {
        for (value, mode) in [
            ("disable", TlsMode::Disable),
            ("allow", TlsMode::Prefer),
            ("prefer", TlsMode::Prefer),
            ("require", TlsMode::Require),
            ("verify-ca", TlsMode::VerifyCa),
            ("verify-full", TlsMode::VerifyFull),
        ] {
            let root = if value == "verify-ca" {
                "&sslrootcert=/etc/ca.pem"
            } else {
                ""
            };
            let spec =
                ConnSpec::parse(&format!("postgres://u@h/db?sslmode={value}{root}")).unwrap();
            assert_eq!(spec.tls, mode);
            if value != "allow" {
                assert_eq!(mode.as_str(), value);
            }
        }
        let e = ConnSpec::parse("postgres://u@h/db?sslmode=verify_full").unwrap_err();
        assert_eq!(e.code, ErrorCode::InvalidArgument);
    }

    #[test]
    fn sslmode_cannot_be_hidden_from_the_pre_parser() {
        // Each of these was once read as "prefer" while the library, and libpq, read
        // "require": the password would have gone out in clear text.
        let require = [
            "postgresql://app:Pa?ss@db.example.com/prod?sslmode=require",
            "postgresql://app:Pass@db.example.com/prod?ssl%6Dode=require",
            "postgresql://app:Pa?s&x=1@db.example.com/prod?sslmode=require",
            "postgresql://db.example.com/prod?sslmode=require",
            "postgresql://app:p%40ss@db.example.com/prod?application_name=a&sslmode=require",
        ];
        for conn in require {
            let spec = ConnSpec::parse(conn).unwrap_or_else(|e| panic!("{conn}: {e}"));
            assert_eq!(spec.tls, TlsMode::Require, "{conn}");
            assert_eq!(spec.config.get_ssl_mode(), SslMode::Require, "{conn}");
        }
        let spec =
            ConnSpec::parse("postgresql://app:Pa?ss@db.example.com/prod?sslmode=require").unwrap();
        assert_eq!(
            spec.config.get_password(),
            Some(&b"Pa?ss"[..]),
            "the password is not damaged"
        );

        // A stray '=' makes the library ignore the rest of a keyword string: refused.
        for conn in [
            "host=h user=u = sslmode=verify-full",
            "host=h =x sslmode=require",
        ] {
            assert!(ConnSpec::parse(conn).is_err(), "{conn}");
        }
        // Last one wins, as in libpq.
        let spec =
            ConnSpec::parse("postgresql://h/db?sslmode=disable&sslmode=verify-full").unwrap();
        assert_eq!(spec.tls, TlsMode::VerifyFull);
    }

    #[test]
    fn root_certificate_rules_follow_libpq() {
        // require + a root file checks the chain, like verify-ca.
        let spec =
            ConnSpec::parse("postgresql://h/db?sslmode=require&sslrootcert=/etc/ca.pem").unwrap();
        assert_eq!(spec.tls, TlsMode::VerifyCa);
        // verify-ca needs a file; the system store is only for verify-full.
        for conn in [
            "postgresql://h/db?sslmode=verify-ca",
            "postgresql://h/db?sslmode=verify-ca&sslrootcert=system",
        ] {
            let e = ConnSpec::parse(conn).unwrap_err();
            assert_eq!(e.code, ErrorCode::InvalidArgument, "{conn}");
        }
        assert!(ConnSpec::parse("postgresql://h/db?sslmode=verify-full").is_ok());
    }

    #[test]
    fn local_means_every_address_is_this_machine() {
        let local = |conn: &str| {
            let spec = ConnSpec::parse(conn).unwrap();
            let (hosts, addrs) = (spec.config.get_hosts(), spec.config.get_hostaddrs());
            let hosts_local = !hosts.is_empty()
                && hosts.iter().all(|h| match h {
                    Host::Tcp(name) => matches!(name.as_str(), "localhost" | "127.0.0.1" | "::1"),
                    #[allow(unreachable_patterns)]
                    _ => true,
                });
            if addrs.is_empty() {
                hosts_local
            } else {
                addrs.iter().all(|a| a.is_loopback())
            }
        };
        assert!(local("postgresql://u@localhost/db"));
        assert!(local("host=/var/run/postgresql user=u dbname=d"));
        assert!(!local("postgresql://u@db.example.com/db"));
        assert!(!local("hostaddr=203.0.113.5 user=u dbname=d"));
        assert!(!local(
            "host=localhost hostaddr=203.0.113.5 user=u dbname=d"
        ));
        assert!(local("host=localhost hostaddr=127.0.0.1 user=u dbname=d"));
    }

    #[test]
    fn errors_never_contain_the_password() {
        for conn in [
            "postgresql://agent:hunter2secret@host:notaport/db",
            "postgresql://agent:hunter2secret@host/db?nonsense=1",
            "host=h user=u password=hunter2secret bogus_option=1",
            "postgresql://agent:hunter2secret@host/db?sslmode=bogus",
        ] {
            let e = ConnSpec::parse(conn).unwrap_err();
            let shown = format!("{e} {e:?}");
            assert!(!shown.contains("hunter2secret"), "{shown}");
        }
    }

    #[test]
    fn missing_root_cert_file_is_reported() {
        let e = load_roots(Some(&PathBuf::from("/nonexistent/ca.pem"))).unwrap_err();
        assert_eq!(e.code, ErrorCode::InvalidArgument);
        assert!(e.hint.starts_with("Field sslrootcert:"));
    }

    // ---- TLS verification, against a real TLS server in this process -----------------

    use rcgen::{BasicConstraints, CertificateParams, CertifiedIssuer, IsCa, KeyPair};
    use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    struct TestCa {
        issuer: CertifiedIssuer<'static, KeyPair>,
        pem_path: PathBuf,
    }

    fn new_ca(name: &str) -> TestCa {
        let mut params = CertificateParams::new(Vec::<String>::new()).unwrap();
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        params
            .distinguished_name
            .push(rcgen::DnType::CommonName, name);
        let issuer = CertifiedIssuer::self_signed(params, KeyPair::generate().unwrap()).unwrap();
        let pem_path = std::env::temp_dir().join(format!(
            "jennydb-test-ca-{}-{}-{name}.pem",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::write(&pem_path, issuer.pem()).unwrap();
        TestCa { issuer, pem_path }
    }

    /// Starts a TLS server whose certificate is issued by `ca` for the name "localhost".
    /// Returns its port. It answers every successful handshake with "ok".
    async fn tls_server(ca: &TestCa) -> u16 {
        let key = KeyPair::generate().unwrap();
        let params = CertificateParams::new(vec!["localhost".to_owned()]).unwrap();
        let cert = params.signed_by(&key, &ca.issuer).unwrap();
        let config = rustls::ServerConfig::builder_with_provider(crypto_provider())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![cert.der().clone()],
                PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der())),
            )
            .unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                let acceptor = acceptor.clone();
                tokio::spawn(async move {
                    if let Ok(mut tls) = acceptor.accept(socket).await {
                        let _ = tls.write_all(b"ok").await;
                        let _ = tls.shutdown().await;
                    }
                });
            }
        });
        port
    }

    /// Whether a client configured for `mode` completes a handshake with the server,
    /// believing it is talking to `name`.
    async fn handshake(port: u16, mode: TlsMode, roots: &TestCa, name: &str) -> bool {
        let config = tls_config(mode, Some(&roots.pem_path)).unwrap();
        let connector = tokio_rustls::TlsConnector::from(Arc::new(config));
        let socket = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        let name = ServerName::try_from(name.to_owned()).unwrap();
        match connector.connect(name, socket).await {
            Ok(mut tls) => {
                let mut reply = Vec::new();
                tls.read_to_end(&mut reply).await.is_ok() && reply == b"ok"
            }
            Err(_) => false,
        }
    }

    #[tokio::test]
    async fn sslmode_decides_what_is_verified() {
        let trusted = new_ca("trusted");
        let other = new_ca("other");
        let port = tls_server(&trusted).await;

        // (mode, right CA + right name, right CA + wrong name, wrong CA)
        let expectations = [
            (TlsMode::Prefer, true, true, true),
            (TlsMode::Require, true, true, true),
            (TlsMode::VerifyCa, true, true, false),
            (TlsMode::VerifyFull, true, false, false),
        ];
        for (mode, right, wrong_name, wrong_ca) in expectations {
            assert_eq!(
                handshake(port, mode, &trusted, "localhost").await,
                right,
                "{mode:?}: trusted CA, right name"
            );
            assert_eq!(
                handshake(port, mode, &trusted, "db.example.com").await,
                wrong_name,
                "{mode:?}: trusted CA, wrong name"
            );
            assert_eq!(
                handshake(port, mode, &trusted, "127.0.0.1").await,
                wrong_name,
                "{mode:?}: trusted CA, IP address not in the certificate"
            );
            assert_eq!(
                handshake(port, mode, &other, "localhost").await,
                wrong_ca,
                "{mode:?}: untrusted CA"
            );
        }
        for ca in [trusted, other] {
            let _ = std::fs::remove_file(ca.pem_path);
        }
    }

    #[tokio::test]
    async fn verify_modes_reject_an_expired_certificate() {
        let ca = new_ca("trusted");
        let key = KeyPair::generate().unwrap();
        let mut params = CertificateParams::new(vec!["localhost".to_owned()]).unwrap();
        params.not_before = rcgen::date_time_ymd(2020, 1, 1);
        params.not_after = rcgen::date_time_ymd(2020, 12, 31);
        let cert = params.signed_by(&key, &ca.issuer).unwrap();
        let config = rustls::ServerConfig::builder_with_provider(crypto_provider())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![cert.der().clone()],
                PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der())),
            )
            .unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                if let Ok(mut tls) = acceptor.accept(socket).await {
                    let _ = tls.write_all(b"ok").await;
                    let _ = tls.shutdown().await;
                }
            }
        });
        // verify-ca forgives a name mismatch only; an expired certificate still fails.
        assert!(!handshake(port, TlsMode::VerifyCa, &ca, "localhost").await);
        assert!(!handshake(port, TlsMode::VerifyCa, &ca, "db.example.com").await);
        assert!(!handshake(port, TlsMode::VerifyFull, &ca, "localhost").await);
        assert!(handshake(port, TlsMode::Require, &ca, "localhost").await);
        let _ = std::fs::remove_file(ca.pem_path);
    }

    #[test]
    fn tls_configs_build_for_every_mode() {
        for mode in [
            TlsMode::Disable,
            TlsMode::Prefer,
            TlsMode::Require,
            TlsMode::VerifyCa,
            TlsMode::VerifyFull,
        ] {
            tls_config(mode, None).unwrap();
        }
    }
}
