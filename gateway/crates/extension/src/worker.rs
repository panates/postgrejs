//! The worker's process: PostgreSQL's signals, a tokio runtime on the worker's own thread, and the
//! agent running on it until the server stops.

use std::sync::{Arc, OnceLock};
use std::thread::{self, ThreadId};
use std::time::Duration;

use pgrx::bgworkers::{BackgroundWorker, SignalWakeFlags};
use pgrx::pg_sys;
use postgrejs_agent::config::{self, Settings};
use postgrejs_agent::run::{Agent, Options, run};
use postgrejs_gateway_core::event;
use postgrejs_gateway_core::log::{self, Level};

use crate::tickets::SharedTickets;

/// How often the worker looks at the flags PostgreSQL's signal handlers set.
const TICK: Duration = Duration::from_millis(100);

/// The worker's own thread, the only one that may call into PostgreSQL.
static MAIN: OnceLock<ThreadId> = OnceLock::new();

/// Why the agent stopped.
enum Stop {
    /// The server is stopping, or the postmaster is gone.
    Shutdown,
    /// A reload changed a setting only a new agent can take. The postmaster starts the worker
    /// again five seconds after it exits with an error.
    Restart,
}

pub fn main() {
    BackgroundWorker::attach_signal_handlers(SignalWakeFlags::SIGHUP | SignalWakeFlags::SIGTERM);
    let _ = MAIN.set(thread::current().id());
    log::set_sink(sink);
    follow_log_min_messages();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .on_thread_start(block_signals)
        .build()
        .expect("a current_thread runtime builds");
    let stop = runtime.block_on(serve());
    // Every task, the tunnels among them, ends with the runtime.
    drop(runtime);
    if let Stop::Restart = stop {
        // SAFETY: called on the worker's own thread, after the runtime is gone.
        unsafe { pg_sys::proc_exit(1) };
    }
}

/// Runs the agent until the server stops it. Settings with errors leave the worker waiting for
/// a reload that fixes them.
async fn serve() -> Stop {
    let mut current = start();
    let mut ticks = tokio::time::interval(TICK);
    loop {
        ticks.tick().await;
        if BackgroundWorker::sigterm_received() || !postmaster_alive() {
            return Stop::Shutdown;
        }
        if !BackgroundWorker::sighup_received() {
            continue;
        }
        // SAFETY: on the worker's own thread, as every process does on a reload.
        unsafe { pg_sys::ProcessConfigFile(pg_sys::GucContext::PGC_SIGHUP) };
        follow_log_min_messages();
        let Some((settings, agent)) = &mut current else {
            current = start();
            continue;
        };
        let next = match load() {
            Some(next) => next,
            None => continue,
        };
        let changed: Vec<String> = next
            .needs_restart(settings)
            .into_iter()
            .map(config::extension_setting)
            .collect();
        if changed.is_empty() {
            agent.reload(settings, &next);
        } else {
            event!(
                Info, "restarting", { settings: changed.join(", ") },
                "reload: {} changed; the agent starts again with it", changed.join(", ")
            );
            return Stop::Restart;
        }
    }
}

/// Starts the agent with the settings as they are now, or says why it cannot.
fn start() -> Option<(Settings, Arc<Agent>)> {
    let settings = load()?;
    match Agent::with_tickets(&settings, name(), Options::default(), Arc::new(SharedTickets)) {
        Ok(agent) => {
            tokio::spawn(run(agent.clone()));
            Some((settings, agent))
        }
        Err(e) => {
            event!(Error, "fatal", { error: e.clone() }, "{e}; waiting for a reload");
            None
        }
    }
}

/// The settings, or `None` after logging what is wrong with them.
fn load() -> Option<Settings> {
    match config::load(&crate::settings::args()) {
        Ok(settings) => Some(settings),
        Err(errors) => {
            for e in &errors {
                event!(Error, "settings_invalid", { error: e }, "{e}");
            }
            event!(
                Error,
                "settings_invalid",
                {},
                "the settings have errors; the agent waits for a reload"
            );
            None
        }
    }
}

/// The name the agent gives the proxy: the host and the worker's process.
fn name() -> String {
    let mut buf = [0u8; 256];
    // SAFETY: gethostname writes at most `buf.len()` bytes into `buf`.
    let host = match unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) } {
        0 => String::from_utf8_lossy(&buf[..buf.iter().position(|&b| b == 0).unwrap_or(buf.len())]).into_owned(),
        _ => "postgresql".into(),
    };
    format!("{host}/postgresql-{}", std::process::id())
}

fn postmaster_alive() -> bool {
    // SAFETY: reads the postmaster's death pipe; on the worker's own thread.
    unsafe { pg_sys::PostmasterIsAliveInternal() }
}

/// Writes the agent's lines to the server's log, at the level each event carries: errors and
/// warnings as `WARNING`, since an `ERROR` would end the worker, the rest as `LOG` and `DEBUG1`.
/// A line from a thread other than the worker's own goes to standard error.
fn sink(level: Level, _event: &str, line: &str) {
    if MAIN.get() != Some(&thread::current().id()) {
        eprintln!("postgrejs-agent: {line}");
        return;
    }
    match level {
        Level::Error | Level::Warn => pgrx::warning!("postgrejs-agent: {line}"),
        Level::Info => pgrx::log!("postgrejs-agent: {line}"),
        Level::Debug => pgrx::debug1!("postgrejs-agent: {line}"),
    }
}

/// Formats the agent's debug lines only when `log_min_messages` would keep them.
fn follow_log_min_messages() {
    // SAFETY: a setting of this process, read on its own thread.
    #[cfg(feature = "pg18")]
    let min = unsafe { pg_sys::log_min_messages };
    // 19 keeps one level for each type of process. The header declares the array without its
    // length, which bindgen turns into a length of 0, so the element is read through a pointer.
    // SAFETY: as above, and the server's array has an element for every `BackendType`.
    #[cfg(feature = "pg19")]
    let min = unsafe {
        (&raw const pg_sys::log_min_messages)
            .cast::<i32>()
            .add(pg_sys::BackendType::B_BG_WORKER as usize)
            .read()
    };
    log::set_level(if min <= pg_sys::DEBUG1 as i32 {
        Level::Debug
    } else {
        Level::Info
    });
}

/// Keeps every signal away from the threads tokio starts for blocking work, so that PostgreSQL's
/// handlers only ever run on the worker's own thread.
fn block_signals() {
    // SAFETY: fills a local signal set and blocks it on the calling thread only.
    unsafe {
        let mut all: libc::sigset_t = std::mem::zeroed();
        libc::sigfillset(&mut all);
        libc::pthread_sigmask(libc::SIG_BLOCK, &all, std::ptr::null_mut());
    }
}
