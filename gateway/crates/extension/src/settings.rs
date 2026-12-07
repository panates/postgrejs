//! The worker's settings, `postgrejs_agent.*` in `postgresql.conf`, turned into the agent's own
//! [`Args`], so that the agent crate checks them as it checks the binary's flags.
//!
//! Every setting can change on a reload and only a superuser can read it: it says where the
//! agent connects and where its key is. The key itself is never a setting, only `key_file`.

use std::ffi::{CStr, CString};
use std::path::PathBuf;
use std::time::Duration;

use pgrx::guc::{GucContext, GucFlags, GucRegistry, GucSetting};
use pgrx::pg_sys;
use postgrejs_agent::config::Args;

static GATEWAY: GucSetting<Option<CString>> = GucSetting::<Option<CString>>::new(None);
static KEY_FILE: GucSetting<Option<CString>> = GucSetting::<Option<CString>>::new(None);
static CA_FILE: GucSetting<Option<CString>> = GucSetting::<Option<CString>>::new(None);
static DATABASES: GucSetting<Option<CString>> = GucSetting::<Option<CString>>::new(None);
static MONITOR_URL: GucSetting<Option<CString>> = GucSetting::<Option<CString>>::new(None);
static MONITOR_CA_FILE: GucSetting<Option<CString>> = GucSetting::<Option<CString>>::new(None);
static BACKEND_SOCKET: GucSetting<Option<CString>> = GucSetting::<Option<CString>>::new(None);
static BACKEND_ADDRESS: GucSetting<Option<CString>> = GucSetting::<Option<CString>>::new(None);
static TOKEN_SOCKET: GucSetting<Option<CString>> = GucSetting::<Option<CString>>::new(None);
static TOKEN_ADDRESS: GucSetting<Option<CString>> = GucSetting::<Option<CString>>::new(None);
static MAX_TICKETS: GucSetting<i32> = GucSetting::<i32>::new(1024);
static CERTIFICATE_CHECK_INTERVAL: GucSetting<i32> = GucSetting::<i32>::new(60);

/// Defines the settings and reserves the `postgrejs_agent.` prefix. `max_tickets` only while
/// the server is `preloading` the library: PostgreSQL ends any backend that defines a
/// server-start setting after the server has started, and the validator's own loading, in the
/// backend of a token login, is such a case.
pub fn register(preloading: bool) {
    string(
        c"postgrejs_agent.gateway",
        c"The proxy's agents' listener, as ws:// or wss://.",
        &GATEWAY,
    );
    string(
        c"postgrejs_agent.key_file",
        c"The file that holds the agent's registration key.",
        &KEY_FILE,
    );
    string(
        c"postgrejs_agent.ca_file",
        c"Certificates to check the proxy's against, in place of the system's.",
        &CA_FILE,
    );
    string(
        c"postgrejs_agent.databases",
        c"The databases to relay to, separated by commas, or * for all.",
        &DATABASES,
    );
    string(
        c"postgrejs_agent.monitor_url",
        c"How the agent reads this server. Defaults to its socket, as the server's OS user.",
        &MONITOR_URL,
    );
    string(
        c"postgrejs_agent.monitor_ca_file",
        c"Certificates to check monitor_url's server against. With it the certificate is always checked.",
        &MONITOR_CA_FILE,
    );
    string(
        c"postgrejs_agent.backend_socket",
        c"This server's Unix socket for relayed logins. Defaults to unix_socket_directories.",
        &BACKEND_SOCKET,
    );
    string(
        c"postgrejs_agent.backend_address",
        c"This server's host:port for relayed logins, in place of the socket.",
        &BACKEND_ADDRESS,
    );
    string(
        c"postgrejs_agent.token_socket",
        c"The Unix socket for token logins, whose pg_hba.conf line is oauth with validator=postgrejs_agent.",
        &TOKEN_SOCKET,
    );
    string(
        c"postgrejs_agent.token_address",
        c"The host:port for token logins, in place of token_socket.",
        &TOKEN_ADDRESS,
    );
    GucRegistry::define_int_guc(
        c"postgrejs_agent.certificate_check_interval",
        c"How often ca_file is read to see whether it changed.",
        c"The next tunnel checks the proxy's certificate against what the file holds then.",
        &CERTIFICATE_CHECK_INTERVAL,
        1,
        86_400,
        GucContext::Sighup,
        GucFlags::SUPERUSER_ONLY | GucFlags::UNIT_S,
    );
    if !preloading {
        // SAFETY: called from _PG_init, on the thread that loads the library.
        unsafe { pg_sys::MarkGUCPrefixReserved(c"postgrejs_agent".as_ptr()) };
        return;
    }
    GucRegistry::define_int_guc(
        c"postgrejs_agent.max_tickets",
        c"How many token logins can wait for the validator at once.",
        c"Sizes the ticket table in shared memory. A ticket that finds it full is dropped, and its login falls back to the password.",
        &MAX_TICKETS,
        16,
        1 << 20,
        GucContext::Postmaster,
        GucFlags::default(),
    );
    // SAFETY: called from _PG_init, on the thread that loads the library.
    unsafe { pg_sys::MarkGUCPrefixReserved(c"postgrejs_agent".as_ptr()) };
}

fn string(name: &'static CStr, description: &'static CStr, setting: &'static GucSetting<Option<CString>>) {
    GucRegistry::define_string_guc(
        name,
        description,
        c"See https://www.postgrejs.com/docs/guides/gateway/agents#extension-settings",
        setting,
        GucContext::Sighup,
        GucFlags::SUPERUSER_ONLY,
    );
}

/// A setting's value, or `None` when it is empty.
fn text(setting: &GucSetting<Option<CString>>) -> Option<String> {
    setting
        .get()
        .map(|value| value.to_string_lossy().trim().to_string())
        .filter(|value| !value.is_empty())
}

/// The agent's arguments as the settings give them now. Where they leave the server out, the
/// agent reaches it through its own socket: the first of `unix_socket_directories`, at the port
/// the server listens on, as the server's OS user.
pub fn args() -> Args {
    let backend_address = text(&BACKEND_ADDRESS);
    let backend_socket = match text(&BACKEND_SOCKET) {
        Some(socket) => Some(PathBuf::from(socket)),
        None if backend_address.is_none() => own_socket().map(|(dir, port)| dir.join(format!(".s.PGSQL.{port}"))),
        None => None,
    };
    let monitor_url = text(&MONITOR_URL).or_else(|| {
        own_socket().map(|(dir, port)| {
            let user = os_user().unwrap_or_else(|| "postgres".into());
            format!("host={} port={port} user={user} dbname=postgres", dir.display())
        })
    });
    Args {
        gateway: text(&GATEWAY),
        key_file: text(&KEY_FILE).map(PathBuf::from),
        ca_file: text(&CA_FILE).map(PathBuf::from),
        // Between 1 and 86400 seconds, which PostgreSQL checks.
        certificate_check_interval: Some(Duration::from_secs(
            CERTIFICATE_CHECK_INTERVAL.get().unsigned_abs().into(),
        )),
        backend_socket,
        backend_address,
        databases: text(&DATABASES).map(|list| {
            list.split(',')
                .map(|name| name.trim().to_string())
                .filter(|name| !name.is_empty())
                .collect()
        }),
        monitor_url,
        monitor_ca_file: text(&MONITOR_CA_FILE).map(PathBuf::from),
        backend_token_socket: text(&TOKEN_SOCKET).map(PathBuf::from),
        backend_token_address: text(&TOKEN_ADDRESS),
        extension: true,
        ..Args::default()
    }
}

/// The ticket table's size, as the server read it at start.
pub fn max_tickets() -> usize {
    MAX_TICKETS.get() as usize
}

/// The first of the server's socket directories and its port, when it listens on a socket.
fn own_socket() -> Option<(PathBuf, i32)> {
    // SAFETY: both are set by the postmaster before any worker starts, and read on the worker's
    // own thread.
    let (dirs, port) = unsafe { (pg_sys::Unix_socket_directories, pg_sys::PostPortNumber) };
    if dirs.is_null() {
        return None;
    }
    // SAFETY: a NUL-terminated string the postmaster owns for as long as it runs.
    let dirs = unsafe { CStr::from_ptr(dirs) }.to_string_lossy().into_owned();
    let first = dirs.split(',').next()?.trim().trim_matches('"');
    (!first.is_empty()).then(|| (PathBuf::from(first), port))
}

/// The name of the OS user the server runs as, which `peer` authentication maps to the role of
/// the same name.
fn os_user() -> Option<String> {
    // SAFETY: getpwuid returns a pointer into static storage or null; it is read at once, on the
    // worker's only thread that looks it up.
    unsafe {
        let entry = libc::getpwuid(libc::geteuid());
        if entry.is_null() {
            return None;
        }
        Some(CStr::from_ptr((*entry).pw_name).to_string_lossy().into_owned())
    }
}
