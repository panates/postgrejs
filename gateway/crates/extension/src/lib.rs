//! `postgrejs_agent`: the agent of `postgrejs-agent` as a background worker inside PostgreSQL.
//!
//! Loaded through `shared_preload_libraries`, the library registers one worker. The postmaster
//! starts it with the server, restarts it five seconds after it fails, and stops it with the
//! server. The worker runs the agent crate's own `run` on a tokio `current_thread` runtime, with
//! its settings read from `postgrejs_agent.*` in `postgresql.conf`. Design:
//! docs/decisions/gateway.md, "The agent inside PostgreSQL".

use std::time::Duration;

use pgrx::bgworkers::{BackgroundWorkerBuilder, BgWorkerStartTime};
use pgrx::prelude::*;

mod settings;
mod tickets;
mod validator;
mod worker;

pgrx::pg_module_magic!();

/// Registers the settings and, when the server is preloading the library, the ticket table and
/// the worker. A library loaded later, by `oauth_validator_libraries` alone, has neither, nor
/// `max_tickets`: its validator then refuses every ticket.
#[pg_guard]
pub extern "C-unwind" fn _PG_init() {
    // SAFETY: a flag the postmaster sets while it loads shared_preload_libraries, read on the
    // thread that loads this library.
    let preloading = unsafe { pg_sys::process_shared_preload_libraries_in_progress };
    settings::register(preloading);
    if !preloading {
        return;
    }
    tickets::request();
    BackgroundWorkerBuilder::new("postgrejs-agent")
        .set_type("postgrejs-agent")
        .set_library("postgrejs_agent")
        .set_function("postgrejs_agent_main")
        .set_start_time(BgWorkerStartTime::ConsistentState)
        .set_restart_time(Some(Duration::from_secs(5)))
        .enable_shmem_access(None)
        .load();
}

/// The worker's entry point, which the postmaster calls by name in the worker's process.
#[pg_guard]
#[unsafe(no_mangle)]
pub extern "C-unwind" fn postgrejs_agent_main(_arg: pg_sys::Datum) {
    worker::main();
}
