//! The worker's settings, `postgrejs_agent.*` in `postgresql.conf`, turned into the agent's own
//! [`Args`], so that the agent crate checks them as it checks the binary's flags.
//!
//! Every setting can change on a reload and only a superuser can read it: it says where the
//! agent connects and where its key is. The key itself is never a setting, only `key_file`.

use std::ffi::{CStr, CString};
use std::path::PathBuf;

use pgrx::guc::{GucContext, GucFlags, GucRegistry, GucSetting};
use pgrx::pg_sys;
use postgrejs_agent::config::Args;

static GATEWAY: GucSetting<Option<CString>> = GucSetting::<Option<CString>>::new(None);
static KEY_FILE: GucSetting<Option<CString>> = GucSetting::<Option<CString>>::new(None);
static CA_FILE: GucSetting<Option<CString>> = GucSetting::<Option<CString>>::new(None);
static DATABASES: GucSetting<Option<CString>> = GucSetting::<Option<CString>>::new(None);
static MONITOR_URL: GucSetting<Option<CString>> = GucSetting::<Option<CString>>::new(None);
static BACKEND_SOCKET: GucSetting<Option<CString>> = GucSetting::<Option<CString>>::new(None);
static BACKEND_ADDRESS: GucSetting<Option<CString>> = GucSetting::<Option<CString>>::new(None);

/// Defines the settings and reserves the `postgrejs_agent.` prefix.
pub fn register() {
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
        c"postgrejs_agent.backend_socket",
        c"This server's Unix socket for relayed logins. Defaults to unix_socket_directories.",
        &BACKEND_SOCKET,
    );
    string(
        c"postgrejs_agent.backend_address",
        c"This server's host:port for relayed logins, in place of the socket.",
        &BACKEND_ADDRESS,
    );
    // SAFETY: called from _PG_init, on the thread that loads the library.
    unsafe { pg_sys::MarkGUCPrefixReserved(c"postgrejs_agent".as_ptr()) };
}

fn string(name: &'static CStr, description: &'static CStr, setting: &'static GucSetting<Option<CString>>) {
    GucRegistry::define_string_guc(
        name,
        description,
        c"See docs/BROWSER.md in the postgrejs repository.",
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
        backend_socket,
        backend_address,
        databases: text(&DATABASES).map(|list| {
            list.split(',')
                .map(|name| name.trim().to_string())
                .filter(|name| !name.is_empty())
                .collect()
        }),
        monitor_url,
        ..Args::default()
    }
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
