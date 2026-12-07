//! The agent's settings, from flags, `PGAGENT_*` variables and the TOML file `--config` names. A
//! flag wins over its variable, a variable over the file, and the file over the built-in default,
//! as in the proxy. The file's shape is in docs/decisions/gateway.md, "The agent's configuration".

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use clap::Parser;
use hyper::Uri;
use postgrejs_gateway_core::duration;
use postgrejs_gateway_core::log::{Format, Level};
use postgrejs_gateway_core::pg_tls::PgTls;
use postgrejs_gateway_core::secret::{has_password, mask, readable_by_others, secret};
use postgrejs_gateway_protocol::keys::{Grant, KEY_PREFIX};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncWrite};

/// Runs next to PostgreSQL, dials out to postgrejs-gateway, and relays the sessions it sends to
/// the local server.
///
/// Every option can also be given as an environment variable, named in brackets after it, or in
/// the file --config names. A flag wins over its variable, and a variable over the file. The
/// registration key itself has no flag, which would show it in the process list: give it in
/// PGAGENT_KEY or in the file --key-file names.
#[derive(Parser, Debug, Clone, Default)]
#[command(name = "postgrejs-agent", version)]
pub struct Args {
    /// A TOML configuration file. Only the file named here is read; the agent searches nowhere.
    #[arg(long, value_name = "FILE", env = "PGAGENT_CONFIG")]
    pub config: Option<PathBuf>,

    /// Reads the configuration, reports every error in it, and exits without connecting.
    #[arg(long, conflicts_with = "print_config")]
    pub check: bool,

    /// Prints the configuration in effect as TOML, with passwords replaced by ***, and exits.
    #[arg(long)]
    pub print_config: bool,

    /// Runs as a Windows service, under the Service Control Manager; install.ps1 registers the
    /// service with this flag. The log then goes to
    /// `%ProgramData%\postgrejs\logs\postgrejs-agent.log` rather than to standard error. Windows only.
    #[arg(long, conflicts_with_all = ["check", "print_config"])]
    pub service: bool,

    /// The proxy's agents' listener, such as wss://gateway.example.com:9443.
    #[arg(long, value_name = "URL", env = "PGAGENT_GATEWAY")]
    pub gateway: Option<String>,

    /// A file holding the registration key, which `postgrejs-gateway agent-key` makes.
    #[arg(long, value_name = "FILE", env = "PGAGENT_KEY_FILE")]
    pub key_file: Option<PathBuf>,

    /// The registration key, from PGAGENT_KEY only.
    #[arg(skip = std::env::var("PGAGENT_KEY").ok())]
    pub key: Option<String>,

    /// PEM file with the certificates to check the proxy's against, in place of the operating
    /// system's. For wss:// only.
    #[arg(long, value_name = "FILE", env = "PGAGENT_CA_FILE")]
    pub ca_file: Option<PathBuf>,

    /// How often --ca-file is read to see whether it changed. The next tunnel checks the proxy's
    /// certificate against what it holds then, with no SIGHUP. Default: 1m.
    #[arg(long, value_name = "DURATION", value_parser = duration::parse, env = "PGAGENT_CERTIFICATE_CHECK_INTERVAL")]
    pub certificate_check_interval: Option<Duration>,

    /// The local server's Unix socket: the directory PostgreSQL puts it in, such as
    /// /var/run/postgresql, for port 5432, or the socket file itself.
    #[arg(long, value_name = "PATH", env = "PGAGENT_BACKEND_SOCKET")]
    pub backend_socket: Option<PathBuf>,

    /// The local server's address as host:port, such as 127.0.0.1:5432, in place of a socket.
    #[arg(long, value_name = "ADDRESS", env = "PGAGENT_BACKEND_ADDRESS")]
    pub backend_address: Option<String>,

    /// The server's Unix socket for token logins, which `pg_hba.conf` gives an `oauth` line: a
    /// directory, for port 5432, or the socket file. Needs --validator-socket.
    #[arg(long, value_name = "PATH", env = "PGAGENT_BACKEND_TOKEN_SOCKET")]
    pub backend_token_socket: Option<PathBuf>,

    /// The server's address for token logins as host:port, in place of a token socket.
    #[arg(long, value_name = "ADDRESS", env = "PGAGENT_BACKEND_TOKEN_ADDRESS")]
    pub backend_token_address: Option<String>,

    /// The Unix socket the agent listens on for the PostgreSQL validator module, which asks it
    /// whether a token login's ticket is good.
    #[arg(long, value_name = "PATH", env = "PGAGENT_VALIDATOR_SOCKET")]
    pub validator_socket: Option<PathBuf>,

    /// The group id the validator socket is given, readable and writable by the group, when
    /// PostgreSQL runs as another OS user than the agent. Without it only the agent's user can
    /// connect.
    #[arg(long, value_name = "GID", env = "PGAGENT_VALIDATOR_GROUP")]
    pub validator_group: Option<u32>,

    /// The user id PostgreSQL runs as, when it is not the agent's: the validator socket answers
    /// this user and the agent's own, and no other.
    #[arg(long, value_name = "UID", env = "PGAGENT_VALIDATOR_UID")]
    pub validator_uid: Option<u32>,

    /// A database to relay to. Repeat it for more than one, or give `*` for every database that
    /// allows connections. The environment variable takes a comma-separated list.
    #[arg(
        long = "database",
        value_name = "NAME",
        env = "PGAGENT_DATABASES",
        value_delimiter = ','
    )]
    pub databases: Option<Vec<String>>,

    /// A postgres:// URL for the local server, as any role. The agent reads the names of its
    /// databases, the server's version and whether it is a replica through it.
    #[arg(long, value_name = "URL", env = "PGAGENT_MONITOR_URL", hide_env_values = true)]
    pub monitor_url: Option<String>,

    /// Certificates to check the monitor URL's server against, in place of the system's. With
    /// it the certificate is always checked; without it, only under sslmode=require.
    #[arg(long, value_name = "FILE", env = "PGAGENT_MONITOR_CA_FILE")]
    pub monitor_ca_file: Option<PathBuf>,

    /// How each log line is written: text, a sentence per line, or json, an object per line.
    /// Default: text.
    #[arg(long, value_name = "FORMAT", value_parser = format, env = "PGAGENT_LOG_FORMAT")]
    pub log_format: Option<Format>,

    /// The least severe events written: error, warn, info or debug. Default: info.
    #[arg(long, value_name = "LEVEL", value_parser = level, env = "PGAGENT_LOG_LEVEL")]
    pub log_level: Option<Level>,

    /// Address to serve the metrics and health checks on, over plain HTTP: /metrics for
    /// Prometheus, /healthz and /readyz. Keep it off the internet, such as 127.0.0.1:9091. Port 0
    /// picks a free one, printed as `metrics on http://<address>`. Default: none, and no metrics.
    #[arg(long, value_name = "ADDRESS", env = "PGAGENT_METRICS_LISTEN")]
    pub metrics_listen: Option<String>,

    /// Set by the extension. Its settings are `postgrejs_agent.*` in `postgresql.conf`, which the
    /// errors then name in place of the flags, and its validator reads the tickets itself: token
    /// logins need no validator socket, and take none.
    #[arg(skip)]
    pub extension: bool,
}

/// The agent's settings, once the flags, the variables and the file are merged and checked.
#[derive(Debug, Clone, PartialEq)]
pub struct Settings {
    pub gateway: Gateway,
    pub key: Key,
    /// Where the key came from, when it was a file: a reload reads it again.
    pub key_file: Option<PathBuf>,
    pub ca_file: Option<PathBuf>,
    /// How often `ca_file` is read to see whether it changed.
    pub certificate_check_interval: Duration,
    pub backend: Backend,
    /// The route for token logins, when the agent takes them.
    pub token_backend: Option<Backend>,
    /// Where the validator module reaches the agent; set exactly when `token_backend` is.
    pub validator: Option<Validator>,
    pub databases: Grant,
    pub monitor_url: String,
    pub monitor_ca_file: Option<PathBuf>,
    pub log_format: Format,
    pub log_level: Level,
    /// Where the metrics and health checks are served, when they are. The extension serves none:
    /// PostgreSQL is what is watched there.
    pub metrics_listen: Option<String>,
}

/// The socket the PostgreSQL validator module asks the agent through.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Validator {
    pub socket: PathBuf,
    /// The group id the socket is given, mode `0660`; without it the mode is `0600`.
    pub group: Option<u32>,
    /// A user id answered besides the agent's own.
    pub uid: Option<u32>,
}

/// A proxy's agents' listener.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Gateway {
    /// As it was given, or the address it was reached at directly.
    pub url: String,
    /// `wss://`.
    pub tls: bool,
    /// Where to connect.
    pub host: String,
    pub port: u16,
    /// The name its certificate is checked against and the `Host` header names: the host of the
    /// URL as it was given, also when the agent connects to one of the proxies behind it
    /// directly.
    pub name: String,
    /// The request path, `/` when the URL has none.
    pub path: String,
}

impl Gateway {
    /// The proxy behind this name that advertises `address` (`host:port`), reached directly but
    /// checked against this name's certificate, since the proxies behind one name share it.
    ///
    /// # Errors
    ///
    /// When `address` is not `host:port`.
    pub fn direct(&self, address: &str) -> Result<Gateway, String> {
        let (host, port) = address
            .rsplit_once(':')
            .ok_or_else(|| format!("{address} is not host:port"))?;
        let port = port.parse().map_err(|_| format!("{address} is not host:port"))?;
        let host = host.trim_start_matches('[').trim_end_matches(']');
        if host.is_empty() {
            return Err(format!("{address} names no host"));
        }
        Ok(Gateway {
            url: format!("{}://{address}", if self.tls { "wss" } else { "ws" }),
            tls: self.tls,
            host: host.to_string(),
            port,
            name: self.name.clone(),
            path: self.path.clone(),
        })
    }
}

/// A registration key, kept out of `Debug`.
#[derive(Clone, PartialEq, Eq)]
pub struct Key(pub String);

impl fmt::Debug for Key {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Key(***)")
    }
}

/// How the agent reaches the local server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Backend {
    /// A Unix socket: its directory, for port 5432, or the socket file.
    Socket(PathBuf),
    /// `host:port` over TCP.
    Address(String),
}

impl fmt::Display for Backend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Backend::Socket(path) => write!(f, "{}", path.display()),
            Backend::Address(address) => f.write_str(address),
        }
    }
}

/// A connection to the local server, over either kind of [`Backend`].
pub trait ServerIo: AsyncRead + AsyncWrite + Unpin + Send {}

impl<T: AsyncRead + AsyncWrite + Unpin + Send> ServerIo for T {}

impl Backend {
    /// Opens a connection to the server, the way every relayed login reaches it.
    ///
    /// # Errors
    ///
    /// When the server cannot be reached, or the backend is a Unix socket on a system without
    /// them.
    pub async fn connect(&self) -> io::Result<Box<dyn ServerIo>> {
        match self {
            Backend::Address(address) => {
                let server = tokio::net::TcpStream::connect(address).await?;
                let _ = server.set_nodelay(true);
                Ok(Box::new(server))
            }
            #[cfg(unix)]
            Backend::Socket(path) => {
                let path = if path.is_dir() {
                    path.join(".s.PGSQL.5432")
                } else {
                    path.clone()
                };
                Ok(Box::new(tokio::net::UnixStream::connect(&path).await?))
            }
            #[cfg(not(unix))]
            Backend::Socket(_) => Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "Unix sockets need a Unix system",
            )),
        }
    }
}

impl Settings {
    /// The settings as a configuration file, with the monitor URL's password replaced by `***`.
    /// A key given in `PGAGENT_KEY` is left out.
    pub fn to_toml(&self) -> String {
        let route = |backend: Option<&Backend>| match backend {
            Some(Backend::Socket(path)) => (Some(path.display().to_string()), None),
            Some(Backend::Address(address)) => (None, Some(address.clone())),
            None => (None, None),
        };
        let (socket, address) = route(Some(&self.backend));
        let (token_socket, token_address) = route(self.token_backend.as_ref());
        let printed = Printed {
            version: 1,
            gateway: self.gateway.url.clone(),
            key_file: self.key_file.as_ref().map(|p| p.display().to_string()),
            ca_file: self.ca_file.as_ref().map(|p| p.display().to_string()),
            // Only wss:// has a certificate to check.
            certificate_check_interval: self
                .gateway
                .tls
                .then(|| duration::print(self.certificate_check_interval)),
            backend: PrintedBackend {
                socket,
                address,
                token_socket,
                token_address,
                databases: match &self.databases {
                    Grant::All => vec!["*".to_string()],
                    Grant::Only(names) => names.clone(),
                },
                monitor_url: mask(&self.monitor_url),
                monitor_ca_file: self.monitor_ca_file.as_ref().map(|p| p.display().to_string()),
            },
            validator: self.validator.as_ref().map(|v| PrintedValidator {
                socket: v.socket.display().to_string(),
                group: v.group,
                uid: v.uid,
            }),
            log: PrintedLog {
                format: self.log_format.as_str(),
                level: self.log_level.as_str(),
            },
            metrics: self
                .metrics_listen
                .as_ref()
                .map(|listen| PrintedMetrics { listen: listen.clone() }),
        };
        toml::to_string(&printed).expect("the settings always serialize")
    }

    /// The settings in `self` that differ from `old` and that a running agent cannot take: all
    /// but the key, the CA file, how often it is checked, and the log level.
    pub fn needs_restart(&self, old: &Settings) -> Vec<&'static str> {
        let mut changed = Vec::new();
        for (name, differs) in [
            ("gateway", self.gateway != old.gateway),
            ("backend", self.backend != old.backend),
            (
                "backend.token_socket/token_address",
                self.token_backend != old.token_backend,
            ),
            ("validator", self.validator != old.validator),
            ("backend.databases", self.databases != old.databases),
            ("backend.monitor_url", self.monitor_url != old.monitor_url),
            ("backend.monitor_ca_file", self.monitor_ca_file != old.monitor_ca_file),
            ("log.format", self.log_format != old.log_format),
            ("metrics.listen", self.metrics_listen != old.metrics_listen),
        ] {
            if differs {
                changed.push(name);
            }
        }
        changed
    }
}

/// How often the CA file is read when no setting says.
pub const DEFAULT_CERTIFICATE_CHECK: Duration = Duration::from_secs(60);

/// The extension's setting for `key`, a key of the configuration file as [`load`]'s errors
/// and [`Settings::needs_restart`] name it: `backend.databases` is `postgrejs_agent.databases`.
pub fn extension_setting(key: &str) -> String {
    match key.strip_prefix("backend.").unwrap_or(key) {
        "backend" => "postgrejs_agent.backend_socket/backend_address".to_string(),
        key => format!("postgrejs_agent.{key}"),
    }
}

/// Merges the flags and variables in `args` with the file `args.config` names, and checks the
/// result.
///
/// # Errors
///
/// Every problem found, each as a line for the operator. A file that cannot be read or parsed
/// stops the check there.
pub fn load(args: &Args) -> Result<Settings, Vec<String>> {
    let mut errors = Vec::new();
    let file = match &args.config {
        Some(path) => read_file(path, &mut errors)?,
        None => File::default(),
    };
    let extension = args.extension;
    let at = |key: &str| match &args.config {
        _ if extension => extension_setting(key),
        Some(path) => format!("{key} in {}", path.display()),
        None => key.to_string(),
    };
    // What to do about a missing setting: `flags` for the binary, the setting for the extension.
    let missing = |what: &str, flags: &str, key: &str| {
        if extension {
            format!("no {what}: set {}", extension_setting(key))
        } else {
            format!("no {what}: {flags}")
        }
    };

    let gateway = match args.gateway.as_ref().or(file.gateway.as_ref()) {
        Some(url) => match parse_gateway(url) {
            Ok(gateway) => Some(gateway),
            Err(e) => {
                errors.push(format!("{}: {e}", at("gateway")));
                None
            }
        },
        None => {
            errors.push(missing(
                "gateway",
                "pass --gateway, or set gateway in the configuration file",
                "gateway",
            ));
            None
        }
    };

    let key_file = args.key_file.clone().or(file.key_file.clone());
    let key = match secret(args.key.as_ref(), key_file.as_deref(), "key", &mut errors) {
        Some(key) if key.starts_with(KEY_PREFIX) => Some(Key(key)),
        Some(_) => {
            let from = key_file
                .as_ref()
                .map_or("PGAGENT_KEY".to_string(), |p| p.display().to_string());
            errors.push(format!(
                "{from} does not hold a registration key, which starts with {KEY_PREFIX}"
            ));
            None
        }
        None if args.key.is_none() && key_file.is_none() => {
            errors.push(missing(
                "registration key",
                "set PGAGENT_KEY, or pass --key-file",
                "key_file",
            ));
            None
        }
        None => None,
    };

    let ca_file = args.ca_file.clone().or(file.ca_file.clone());
    if let Some(path) = &ca_file {
        if gateway.as_ref().is_some_and(|g| !g.tls) {
            errors.push(format!("{} is for a wss:// gateway; this one is ws://", at("ca_file")));
        } else if let Err(e) = postgrejs_gateway_core::pg_tls::ca_roots(path) {
            errors.push(format!("{}: {e}", at("ca_file")));
        }
    }

    let certificate_check_interval = match (args.certificate_check_interval, &file.certificate_check_interval) {
        (Some(flag), _) => flag,
        (None, Some(text)) => duration::parse(text).unwrap_or_else(|e| {
            errors.push(format!("{}: {e}", at("certificate_check_interval")));
            DEFAULT_CERTIFICATE_CHECK
        }),
        (None, None) => DEFAULT_CERTIFICATE_CHECK,
    };

    let socket = args.backend_socket.clone().or(file.backend.socket.clone());
    let address = args.backend_address.clone().or(file.backend.address.clone());
    let backend = match (socket, address) {
        (Some(_), Some(_)) => {
            errors.push("give the backend a socket or an address, not both".to_string());
            None
        }
        (Some(path), None) if cfg!(not(unix)) => {
            errors.push(format!(
                "{}: Unix sockets need a Unix system; give the backend an address",
                path.display()
            ));
            None
        }
        (Some(path), None) => Some(Backend::Socket(path)),
        (None, Some(address)) => Some(Backend::Address(address)),
        (None, None) => {
            errors.push(missing(
                "backend",
                "pass --backend-socket or --backend-address, or set [backend] socket or address",
                "backend",
            ));
            None
        }
    };

    let token_socket = args.backend_token_socket.clone().or(file.backend.token_socket.clone());
    let token_address = args
        .backend_token_address
        .clone()
        .or(file.backend.token_address.clone());
    let token_backend = match (token_socket, token_address) {
        (Some(_), Some(_)) => {
            errors.push("give token logins a socket or an address, not both".to_string());
            None
        }
        (Some(path), None) if cfg!(not(unix)) => {
            errors.push(format!(
                "{}: Unix sockets need a Unix system; give token logins an address",
                path.display()
            ));
            None
        }
        (Some(path), None) => Some(Backend::Socket(path)),
        (None, Some(address)) => Some(Backend::Address(address)),
        (None, None) => None,
    };
    let validator_socket = args.validator_socket.clone().or(file.validator.socket.clone());
    let group = args.validator_group.or(file.validator.group);
    let uid = args.validator_uid.or(file.validator.uid);
    let validator = match validator_socket {
        Some(path) if cfg!(not(unix)) => {
            errors.push(format!(
                "{}: the validator socket is a Unix socket, and needs a Unix system",
                path.display()
            ));
            None
        }
        Some(socket) => Some(Validator { socket, group, uid }),
        None => {
            if group.is_some() || uid.is_some() {
                errors.push("validator group and uid need a validator socket".to_string());
            }
            None
        }
    };
    match (&token_backend, &validator) {
        (_, Some(_)) if extension => errors.push("the built-in validator needs no validator socket".to_string()),
        (Some(_), None) if cfg!(unix) && !extension => errors.push(
            "token logins need the validator socket: pass --validator-socket, or set [validator] socket".to_string(),
        ),
        (None, Some(_)) => errors.push(
            "the validator socket is for token logins: pass --backend-token-socket or --backend-token-address, \
             or set [backend] token_socket or token_address"
                .to_string(),
        ),
        _ => {}
    }

    let databases = match args.databases.as_ref().or(file.backend.databases.as_ref()) {
        Some(names) => match names.as_slice() {
            [] => {
                errors.push(format!(
                    "{}: name a database, or * for every one",
                    at("backend.databases")
                ));
                None
            }
            [all] if all == "*" => Some(Grant::All),
            names if names.iter().any(|n| n == "*") => {
                errors.push(format!(
                    "{}: * stands alone, without other databases",
                    at("backend.databases")
                ));
                None
            }
            names => Some(Grant::Only(names.to_vec())),
        },
        None => {
            errors.push(
                missing(
                    "databases",
                    "pass --database, or set [backend] databases",
                    "backend.databases",
                ) + "; * relays to every one",
            );
            None
        }
    };

    let monitor_url = match &args.monitor_url {
        Some(url) => Some(url.clone()),
        None => secret(
            file.backend.monitor_url.as_ref(),
            file.backend.monitor_url_file.as_deref(),
            &at("backend.monitor_url"),
            &mut errors,
        ),
    };
    let monitor_ca_file = args.monitor_ca_file.clone().or(file.backend.monitor_ca_file.clone());
    match &monitor_url {
        Some(url) => match url.parse::<tokio_postgres::Config>() {
            Ok(config) => {
                if let Err(e) = PgTls::new(&config, monitor_ca_file.as_deref()) {
                    errors.push(format!("{}: {e}", at("backend.monitor_ca_file")));
                }
            }
            Err(e) => errors.push(format!("monitor URL {}: {e}", mask(url))),
        },
        None if args.monitor_url.is_none() && file.backend.monitor_url_file.is_none() => errors.push(
            missing(
                "monitor URL",
                "pass --monitor-url, or set [backend] monitor_url",
                "backend.monitor_url",
            ) + "; the agent reads its databases through it",
        ),
        None => {}
    }

    let log_format = match args.log_format {
        Some(format) => format,
        None => match &file.log.format {
            Some(text) => text.parse().unwrap_or_else(|e| {
                errors.push(format!("{}: {e}", at("log.format")));
                Format::Text
            }),
            None => Format::Text,
        },
    };
    let log_level = match args.log_level {
        Some(level) => level,
        None => match &file.log.level {
            Some(text) => text.parse().unwrap_or_else(|e| {
                errors.push(format!("{}: {e}", at("log.level")));
                Level::Info
            }),
            None => Level::Info,
        },
    };

    if !errors.is_empty() {
        return Err(errors);
    }
    Ok(Settings {
        gateway: gateway.expect("checked above"),
        key: key.expect("checked above"),
        key_file,
        ca_file,
        certificate_check_interval,
        backend: backend.expect("checked above"),
        token_backend,
        validator,
        databases: databases.expect("checked above"),
        monitor_url: monitor_url.expect("checked above"),
        monitor_ca_file,
        log_format,
        log_level,
        metrics_listen: args.metrics_listen.clone().or(file.metrics.listen.clone()),
    })
}

/// Reads `ws://` or `wss://`, a host, and a port that defaults to the scheme's.
fn parse_gateway(url: &str) -> Result<Gateway, String> {
    let uri: Uri = url
        .parse()
        .map_err(|e| format!("{url} is not a URL such as wss://gateway.example.com:9443: {e}"))?;
    let tls = match uri.scheme_str() {
        Some("wss") => true,
        Some("ws") => false,
        _ => return Err(format!("{url}: use wss://, or ws:// on a network nobody else reaches")),
    };
    let host = uri
        .host()
        .filter(|h| !h.is_empty())
        .ok_or_else(|| format!("{url} names no host"))?;
    // An IPv6 address arrives in brackets, which neither a socket address nor a TLS name wants.
    let host = host.trim_start_matches('[').trim_end_matches(']').to_string();
    Ok(Gateway {
        url: url.to_string(),
        tls,
        port: uri.port_u16().unwrap_or(if tls { 443 } else { 80 }),
        name: host.clone(),
        host,
        path: uri.path_and_query().map_or("/".to_string(), |p| p.as_str().to_string()),
    })
}

fn format(text: &str) -> Result<Format, String> {
    text.parse()
}

fn level(text: &str) -> Result<Level, String> {
    text.parse()
}

/// Reads the configuration file, adding to `errors` what is wrong with it beyond its syntax.
///
/// # Errors
///
/// When it cannot be read or is not TOML of the expected shape: nothing more can be checked then.
fn read_file(path: &Path, errors: &mut Vec<String>) -> Result<File, Vec<String>> {
    let text = std::fs::read_to_string(path).map_err(|e| vec![format!("cannot read {}: {e}", path.display())])?;
    let file: File = toml::from_str(&text).map_err(|e| vec![format!("{}: {e}", path.display())])?;
    match file.version {
        Some(1) => {}
        Some(v) => errors.push(format!(
            "{}: version {v} is newer than this agent reads; it reads version 1",
            path.display()
        )),
        None => errors.push(format!("{}: version = 1 is missing", path.display())),
    }
    if file.backend.monitor_url.as_deref().is_some_and(has_password) && readable_by_others(path) {
        errors.push(format!(
            "{} holds a password and other users can read it: chmod 600 it, or move the URL to monitor_url_file",
            path.display()
        ));
    }
    Ok(file)
}

#[derive(Deserialize, Default, Debug)]
#[serde(deny_unknown_fields)]
struct File {
    version: Option<i64>,
    gateway: Option<String>,
    key_file: Option<PathBuf>,
    ca_file: Option<PathBuf>,
    certificate_check_interval: Option<String>,
    #[serde(default)]
    backend: BackendSection,
    #[serde(default)]
    validator: ValidatorSection,
    #[serde(default)]
    log: LogSection,
    #[serde(default)]
    metrics: MetricsSection,
}

#[derive(Deserialize, Default, Debug)]
#[serde(deny_unknown_fields)]
struct MetricsSection {
    listen: Option<String>,
}

#[derive(Deserialize, Default, Debug)]
#[serde(deny_unknown_fields)]
struct ValidatorSection {
    socket: Option<PathBuf>,
    group: Option<u32>,
    uid: Option<u32>,
}

#[derive(Deserialize, Default, Debug)]
#[serde(deny_unknown_fields)]
struct BackendSection {
    socket: Option<PathBuf>,
    address: Option<String>,
    token_socket: Option<PathBuf>,
    token_address: Option<String>,
    databases: Option<Vec<String>>,
    monitor_url: Option<String>,
    monitor_url_file: Option<PathBuf>,
    monitor_ca_file: Option<PathBuf>,
}

#[derive(Deserialize, Default, Debug)]
#[serde(deny_unknown_fields)]
struct LogSection {
    format: Option<String>,
    level: Option<String>,
}

#[derive(Serialize)]
struct Printed {
    version: i64,
    gateway: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    key_file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    ca_file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    certificate_check_interval: Option<String>,
    backend: PrintedBackend,
    #[serde(skip_serializing_if = "Option::is_none")]
    validator: Option<PrintedValidator>,
    log: PrintedLog,
    #[serde(skip_serializing_if = "Option::is_none")]
    metrics: Option<PrintedMetrics>,
}

#[derive(Serialize)]
struct PrintedMetrics {
    listen: String,
}

#[derive(Serialize)]
struct PrintedValidator {
    socket: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    group: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    uid: Option<u32>,
}

#[derive(Serialize)]
struct PrintedBackend {
    #[serde(skip_serializing_if = "Option::is_none")]
    socket: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    address: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    token_socket: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    token_address: Option<String>,
    databases: Vec<String>,
    monitor_url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    monitor_ca_file: Option<String>,
}

#[derive(Serialize)]
struct PrintedLog {
    format: &'static str,
    level: &'static str,
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "pgak_AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";

    fn file(name: &str, text: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("postgrejs-agent-config-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(name);
        std::fs::write(&path, text).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        path
    }

    fn flags() -> Args {
        Args {
            gateway: Some("wss://gw.example.com".into()),
            key: Some(KEY.into()),
            backend_address: Some("127.0.0.1:5432".into()),
            databases: Some(vec!["shop".into(), "accounting".into()]),
            monitor_url: Some("postgres://monitor:s3cret@127.0.0.1/postgres".into()),
            ..Args::default()
        }
    }

    #[test]
    fn reads_flags_alone() {
        let s = load(&flags()).unwrap();
        assert_eq!(
            s.gateway,
            Gateway {
                url: "wss://gw.example.com".into(),
                tls: true,
                host: "gw.example.com".into(),
                port: 443,
                name: "gw.example.com".into(),
                path: "/".into(),
            }
        );
        let direct = s.gateway.direct("10.0.1.7:9443").unwrap();
        assert_eq!(direct.url, "wss://10.0.1.7:9443");
        assert_eq!((direct.host.as_str(), direct.port), ("10.0.1.7", 9443));
        assert_eq!(direct.name, "gw.example.com");
        assert_eq!(s.gateway.direct("[fd00::7]:9443").unwrap().host, "fd00::7");
        assert!(s.gateway.direct("10.0.1.7").is_err());
        assert!(s.gateway.direct("10.0.1.7:x").is_err());
        assert!(s.gateway.direct(":9443").is_err());
        assert_eq!(s.key, Key(KEY.into()));
        assert_eq!(format!("{:?}", s.key), "Key(***)");
        assert_eq!(s.backend, Backend::Address("127.0.0.1:5432".into()));
        assert_eq!(s.databases, Grant::Only(vec!["shop".into(), "accounting".into()]));
        assert_eq!((s.log_format, s.log_level), (Format::Text, Level::Info));
    }

    #[test]
    fn reads_the_file_under_the_flags() {
        let key = file("agent.key", &format!("{KEY}\n"));
        let monitor = file("monitor.url", "postgres://monitor:s3cret@127.0.0.1/postgres\n");
        let path = file(
            "agent.toml",
            &format!(
                "version = 1\ngateway = \"ws://10.0.0.7:9443/tunnel\"\nkey_file = \"{}\"\n\
                 [backend]\nsocket = \"/var/run/postgresql\"\ndatabases = [\"*\"]\nmonitor_url_file = \"{}\"\n\
                 [log]\nformat = \"json\"\nlevel = \"debug\"\n",
                key.display(),
                monitor.display()
            ),
        );
        let s = load(&Args {
            config: Some(path.clone()),
            log_level: Some(Level::Warn),
            ..Args::default()
        })
        .unwrap();
        assert_eq!(s.gateway.host, "10.0.0.7");
        assert_eq!((s.gateway.tls, s.gateway.port), (false, 9443));
        assert_eq!(s.gateway.path, "/tunnel");
        assert_eq!(s.key, Key(KEY.into()));
        assert_eq!(s.key_file, Some(key));
        assert_eq!(s.backend, Backend::Socket("/var/run/postgresql".into()));
        assert_eq!(s.databases, Grant::All);
        assert_eq!(s.monitor_url, "postgres://monitor:s3cret@127.0.0.1/postgres");
        assert_eq!((s.log_format, s.log_level), (Format::Json, Level::Warn));

        let printed = s.to_toml();
        assert!(
            printed.contains("monitor_url = \"postgres://monitor:***@127.0.0.1/postgres\""),
            "{printed}"
        );
        assert!(!printed.contains(KEY));
        let reread = file("printed.toml", &printed.replace("monitor:***@", "monitor:s3cret@"));
        let again = load(&Args {
            config: Some(reread),
            log_level: Some(Level::Warn),
            ..Args::default()
        })
        .unwrap();
        assert_eq!(again, s);
    }

    #[test]
    fn reports_every_error() {
        let errors = load(&Args::default()).unwrap_err();
        for expected in [
            "no gateway",
            "no registration key",
            "no backend",
            "no databases",
            "no monitor URL",
        ] {
            assert!(errors.iter().any(|e| e.starts_with(expected)), "{expected}: {errors:?}");
        }

        let errors = load(&Args {
            gateway: Some("https://gw".into()),
            key: Some("not-a-key".into()),
            backend_socket: Some("/tmp".into()),
            databases: Some(vec!["*".into(), "shop".into()]),
            monitor_url: Some("postgres://u:s3cret@db:x/".into()),
            ..flags()
        })
        .unwrap_err();
        assert!(errors[0].contains("use wss://"), "{errors:?}");
        assert_eq!(
            errors[1],
            "PGAGENT_KEY does not hold a registration key, which starts with pgak_"
        );
        assert_eq!(errors[2], "give the backend a socket or an address, not both");
        assert_eq!(errors[3], "backend.databases: * stands alone, without other databases");
        assert!(
            errors[4].starts_with("monitor URL postgres://u:***@db:x/"),
            "{errors:?}"
        );
        assert_eq!(errors.len(), 5);

        let errors = load(&Args {
            gateway: Some("ws://gw:9443".into()),
            ca_file: Some("/nowhere.pem".into()),
            databases: Some(vec![]),
            ..flags()
        })
        .unwrap_err();
        assert_eq!(
            errors,
            [
                "ca_file is for a wss:// gateway; this one is ws://",
                "backend.databases: name a database, or * for every one"
            ]
        );
        let errors = load(&Args {
            ca_file: Some("/nowhere.pem".into()),
            key_file: Some("/nowhere.key".into()),
            ..flags()
        })
        .unwrap_err();
        assert_eq!(errors[0], "key: give it or its _file, not both");
        assert!(errors[1].contains("/nowhere.pem"), "{errors:?}");
    }

    #[test]
    fn checks_the_file() {
        let path = file("newer.toml", "version = 2\n[backend]\nport = 1\n");
        assert!(
            load(&Args {
                config: Some(path),
                ..flags()
            })
            .unwrap_err()[0]
                .contains("unknown field `port`")
        );
        let path = file("versionless.toml", "gateway = \"wss://gw\"\n");
        assert_eq!(
            load(&Args {
                config: Some(path.clone()),
                ..flags()
            })
            .unwrap_err(),
            [format!("{}: version = 1 is missing", path.display())]
        );
        let path = file("newer.toml", "version = 2\n");
        assert!(
            load(&Args {
                config: Some(path),
                ..flags()
            })
            .unwrap_err()[0]
                .contains("newer than this agent reads")
        );
        let path = file(
            "bad-log.toml",
            "version = 1\n[log]\nformat = \"xml\"\nlevel = \"loud\"\n",
        );
        let errors = load(&Args {
            config: Some(path),
            ..flags()
        })
        .unwrap_err();
        assert!(
            errors[0].starts_with("log.format in") && errors[1].starts_with("log.level in"),
            "{errors:?}"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let path = file(
                "open.toml",
                "version = 1\n[backend]\nmonitor_url = \"postgres://u:s3cret@db/postgres\"\n",
            );
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
            let errors = load(&Args {
                config: Some(path),
                monitor_url: None,
                ..flags()
            })
            .unwrap_err();
            assert!(errors[0].contains("other users can read it"), "{errors:?}");
        }
    }

    #[test]
    fn reads_the_token_route_and_the_validator() {
        let s = load(&flags()).unwrap();
        assert_eq!((s.token_backend, s.validator), (None, None));

        let path = file(
            "token.toml",
            "version = 1\n[backend]\ntoken_socket = \"/var/run/postgresql\"\n\
             [validator]\nsocket = \"/run/postgrejs-agent/validator.sock\"\ngroup = 70\n",
        );
        let s = load(&Args {
            config: Some(path),
            validator_uid: Some(70),
            ..flags()
        })
        .unwrap();
        assert_eq!(s.token_backend, Some(Backend::Socket("/var/run/postgresql".into())));
        let validator = Validator {
            socket: "/run/postgrejs-agent/validator.sock".into(),
            group: Some(70),
            uid: Some(70),
        };
        assert_eq!(s.validator, Some(validator));
        let printed = s.to_toml();
        assert!(printed.contains("token_socket = \"/var/run/postgresql\""), "{printed}");
        assert!(
            printed.contains("[validator]\nsocket = \"/run/postgrejs-agent/validator.sock\"\ngroup = 70\nuid = 70"),
            "{printed}"
        );
        let reread = file(
            "token-printed.toml",
            &printed.replace("monitor:***@", "monitor:s3cret@"),
        );
        assert_eq!(
            load(&Args {
                config: Some(reread),
                ..flags()
            })
            .unwrap(),
            s
        );

        let s = load(&Args {
            backend_token_address: Some("127.0.0.1:5433".into()),
            validator_socket: Some("/tmp/v.sock".into()),
            ..flags()
        })
        .unwrap();
        assert_eq!(s.token_backend, Some(Backend::Address("127.0.0.1:5433".into())));
        assert!(s.to_toml().contains("token_address = \"127.0.0.1:5433\""));

        let errors = load(&Args {
            backend_token_address: Some("127.0.0.1:5433".into()),
            ..flags()
        })
        .unwrap_err();
        assert_eq!(
            errors,
            ["token logins need the validator socket: pass --validator-socket, or set [validator] socket"]
        );
        let errors = load(&Args {
            validator_socket: Some("/tmp/v.sock".into()),
            ..flags()
        })
        .unwrap_err();
        assert!(
            errors[0].starts_with("the validator socket is for token logins"),
            "{errors:?}"
        );
        // The extension's validator reads the tickets itself, and takes no socket.
        let s = load(&Args {
            backend_token_address: Some("127.0.0.1:5433".into()),
            extension: true,
            ..flags()
        })
        .unwrap();
        assert_eq!(
            (s.token_backend, s.validator),
            (Some(Backend::Address("127.0.0.1:5433".into())), None)
        );
        let errors = load(&Args {
            backend_token_address: Some("127.0.0.1:5433".into()),
            validator_socket: Some("/tmp/v.sock".into()),
            extension: true,
            ..flags()
        })
        .unwrap_err();
        assert_eq!(errors, ["the built-in validator needs no validator socket"]);
        let errors = load(&Args {
            backend_token_socket: Some("/tmp".into()),
            backend_token_address: Some("127.0.0.1:5433".into()),
            validator_group: Some(70),
            ..flags()
        })
        .unwrap_err();
        assert_eq!(
            errors,
            [
                "give token logins a socket or an address, not both",
                "validator group and uid need a validator socket"
            ]
        );
    }

    #[test]
    fn checks_the_monitor_urls_certificates() {
        let pem = rcgen::generate_simple_self_signed(vec!["db".into()])
            .unwrap()
            .cert
            .pem();
        let ca = file("monitor-ca.pem", &pem);
        let s = load(&Args {
            monitor_ca_file: Some(ca.clone()),
            ..flags()
        })
        .unwrap();
        assert_eq!(s.monitor_ca_file.as_ref(), Some(&ca));
        assert!(
            s.to_toml().contains(&format!("monitor_ca_file = \"{}\"", ca.display())),
            "{}",
            s.to_toml()
        );
        let old = load(&flags()).unwrap();
        assert_eq!(s.needs_restart(&old), ["backend.monitor_ca_file"]);

        let errors = load(&Args {
            monitor_ca_file: Some("/nowhere.pem".into()),
            ..flags()
        })
        .unwrap_err();
        assert!(
            errors[0].starts_with("backend.monitor_ca_file: cannot read certificates from /nowhere.pem"),
            "{errors:?}"
        );
        let errors = load(&Args {
            monitor_ca_file: Some("/nowhere.pem".into()),
            extension: true,
            ..flags()
        })
        .unwrap_err();
        assert!(
            errors[0].starts_with("postgrejs_agent.monitor_ca_file: cannot read"),
            "{errors:?}"
        );
    }

    #[test]
    fn names_the_extensions_settings() {
        let extension = Args {
            extension: true,
            ..Args::default()
        };
        assert_eq!(
            load(&extension).unwrap_err(),
            [
                "no gateway: set postgrejs_agent.gateway",
                "no registration key: set postgrejs_agent.key_file",
                "no backend: set postgrejs_agent.backend_socket/backend_address",
                "no databases: set postgrejs_agent.databases; * relays to every one",
                "no monitor URL: set postgrejs_agent.monitor_url; the agent reads its databases through it",
            ]
        );
        let errors = load(&Args {
            gateway: Some("http://nowhere".into()),
            ca_file: Some("/nowhere.pem".into()),
            databases: Some(vec![]),
            extension: true,
            ..flags()
        })
        .unwrap_err();
        assert!(errors[0].starts_with("postgrejs_agent.gateway: "), "{errors:?}");
        assert!(
            errors[1].starts_with("postgrejs_agent.ca_file: cannot read certificates from /nowhere.pem"),
            "{errors:?}"
        );
        assert_eq!(
            errors[2],
            "postgrejs_agent.databases: name a database, or * for every one"
        );
        let errors = load(&Args {
            gateway: Some("ws://gw:9443".into()),
            ca_file: Some("/nowhere.pem".into()),
            extension: true,
            ..flags()
        })
        .unwrap_err();
        assert_eq!(
            errors,
            ["postgrejs_agent.ca_file is for a wss:// gateway; this one is ws://"]
        );
        // What a reload says needs a restart, in the extension's words.
        assert_eq!(
            [
                "gateway",
                "backend",
                "backend.token_socket/token_address",
                "backend.monitor_url"
            ]
            .map(extension_setting),
            [
                "postgrejs_agent.gateway",
                "postgrejs_agent.backend_socket/backend_address",
                "postgrejs_agent.token_socket/token_address",
                "postgrejs_agent.monitor_url",
            ]
        );
    }

    #[test]
    fn reads_how_often_the_ca_file_is_checked() {
        let s = load(&flags()).unwrap();
        assert_eq!(s.certificate_check_interval, DEFAULT_CERTIFICATE_CHECK);
        assert!(
            s.to_toml().contains("certificate_check_interval = \"1m\"\n"),
            "{}",
            s.to_toml()
        );
        let plain = load(&Args {
            gateway: Some("ws://gw.example.com".into()),
            ..flags()
        })
        .unwrap();
        assert!(!plain.to_toml().contains("certificate_check_interval"));

        let five = file("interval.toml", "version = 1\ncertificate_check_interval = \"5m\"\n");
        let s = load(&Args {
            config: Some(five),
            ..flags()
        })
        .unwrap();
        assert_eq!(s.certificate_check_interval, std::time::Duration::from_secs(300));

        let zero = file(
            "zero-interval.toml",
            "version = 1\ncertificate_check_interval = \"0s\"\n",
        );
        let errors = load(&Args {
            config: Some(zero.clone()),
            ..flags()
        })
        .unwrap_err();
        assert_eq!(
            errors,
            [format!(
                "certificate_check_interval in {}: a duration must be longer than zero",
                zero.display()
            )]
        );
        assert_eq!(
            extension_setting("certificate_check_interval"),
            "postgrejs_agent.certificate_check_interval"
        );
    }

    #[test]
    fn says_what_needs_a_restart() {
        let old = load(&flags()).unwrap();
        let mut new = old.clone();
        new.key = Key(format!("{KEY}B"));
        new.log_level = Level::Debug;
        new.ca_file = Some("/etc/ca.pem".into());
        new.certificate_check_interval = std::time::Duration::from_secs(1);
        assert!(new.needs_restart(&old).is_empty());
        new.gateway.port = 1;
        new.databases = Grant::All;
        assert_eq!(new.needs_restart(&old), ["gateway", "backend.databases"]);
        let mut token = old.clone();
        token.token_backend = Some(Backend::Address("127.0.0.1:5433".into()));
        token.validator = Some(Validator {
            socket: "/tmp/v.sock".into(),
            group: None,
            uid: None,
        });
        assert_eq!(
            token.needs_restart(&old),
            ["backend.token_socket/token_address", "validator"]
        );
    }
}
