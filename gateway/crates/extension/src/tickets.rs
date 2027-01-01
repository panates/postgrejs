//! The ticket table in shared memory: the worker puts each ticket in, and the validator, in the
//! backend that is logging in, takes it out. Its size is `postgrejs_agent.max_tickets`, read
//! when the server starts. The table's own rules are in `postgrejs_agent::slots`.

use std::ptr;

use pgrx::pg_sys;
use pgrx::prelude::*;
use postgrejs_agent::slots::{self, Slot};
use postgrejs_agent::token::TicketStore;
use postgrejs_gateway_core::event;

use crate::settings;

/// The name of the lock's tranche, and of the table in shared memory.
const TRANCHE: &std::ffi::CStr = c"postgrejs_agent";
const TABLE_NAME: &std::ffi::CStr = c"postgrejs_agent tickets";

/// The table as it lies in shared memory: its size, then its entries.
#[repr(C)]
struct Table {
    capacity: usize,
    slots: [Slot; 0],
}

static mut PREVIOUS_REQUEST: pg_sys::shmem_request_hook_type = None;
static mut PREVIOUS_STARTUP: pg_sys::shmem_startup_hook_type = None;

/// This process's view of the table and its lock, set by the startup hook. Null when the
/// library was not preloaded, and so has no table.
static mut TABLE: *mut Table = ptr::null_mut();
static mut LOCK: *mut pg_sys::LWLock = ptr::null_mut();

/// Asks the postmaster for the table and its lock. Called from `_PG_init` while the library is
/// being preloaded, after the settings are defined.
pub fn request() {
    // SAFETY: _PG_init runs once per process, before any hook is called.
    unsafe {
        PREVIOUS_REQUEST = pg_sys::shmem_request_hook;
        pg_sys::shmem_request_hook = Some(on_request);
        PREVIOUS_STARTUP = pg_sys::shmem_startup_hook;
        pg_sys::shmem_startup_hook = Some(on_startup);
    }
}

/// The table's size in bytes, from `max_tickets` as the server read it at start.
fn size() -> usize {
    size_of::<Table>() + settings::max_tickets() * size_of::<Slot>()
}

#[pg_guard]
unsafe extern "C-unwind" fn on_request() {
    // SAFETY: called by the postmaster in shmem_request_hook, as these calls require.
    unsafe {
        if let Some(previous) = PREVIOUS_REQUEST {
            previous();
        }
        pg_sys::RequestAddinShmemSpace(size());
        pg_sys::RequestNamedLWLockTranche(TRANCHE.as_ptr(), 1);
    }
}

#[pg_guard]
unsafe extern "C-unwind" fn on_startup() {
    // SAFETY: called in shmem_startup_hook, in the postmaster and in every process it starts,
    // with the main segment attached. AddinShmemInitLock is MainLWLockArray[21] in PostgreSQL 18
    // and 19 (storage/lwlocklist.h), and pgrx has no binding for the macro.
    unsafe {
        if let Some(previous) = PREVIOUS_STARTUP {
            previous();
        }
        let init_lock = &raw mut (*pg_sys::MainLWLockArray.add(21)).lock;
        pg_sys::LWLockAcquire(init_lock, pg_sys::LWLockMode::LW_EXCLUSIVE);
        let mut found = false;
        let table = pg_sys::ShmemInitStruct(TABLE_NAME.as_ptr(), size(), &mut found).cast::<Table>();
        if !found {
            // Zeroed entries are free ones.
            ptr::write_bytes(table.cast::<u8>(), 0, size());
            (*table).capacity = settings::max_tickets();
        }
        LOCK = &raw mut (*pg_sys::GetNamedLWLockTranche(TRANCHE.as_ptr())).lock;
        pg_sys::LWLockRelease(init_lock);
        TABLE = table;
    }
}

/// Runs `f` on the table's entries under its lock, exclusive or shared. `None` when this
/// process has no table.
fn with_slots<R>(exclusive: bool, f: impl FnOnce(&mut [Slot]) -> R) -> Option<R> {
    // SAFETY: TABLE and LOCK are set once by the startup hook, before any caller runs, and the
    // entries are only touched under LOCK. Every caller is on the process's own thread.
    unsafe {
        let table = TABLE;
        if table.is_null() {
            return None;
        }
        let mode = if exclusive {
            pg_sys::LWLockMode::LW_EXCLUSIVE
        } else {
            pg_sys::LWLockMode::LW_SHARED
        };
        pg_sys::LWLockAcquire(LOCK, mode);
        let slots = std::slice::from_raw_parts_mut((&raw mut (*table).slots).cast::<Slot>(), (*table).capacity);
        let result = f(slots);
        pg_sys::LWLockRelease(LOCK);
        Some(result)
    }
}

/// The time in microseconds, the clock both the worker and the backends read.
fn now() -> i64 {
    // SAFETY: reads the system clock; callable from any PostgreSQL process.
    unsafe { pg_sys::GetCurrentTimestamp() }
}

/// Whether this process has the table: the library was preloaded.
pub fn attached() -> bool {
    // SAFETY: a pointer the startup hook sets once.
    unsafe { !TABLE.is_null() }
}

/// Uses `ticket` up, as the validator does.
///
/// # Errors
///
/// Why the ticket does not let the login in.
pub fn take(ticket: &str, role: &str, database: &str) -> Result<String, &'static str> {
    with_slots(true, |slots| slots::take(slots, now(), ticket, role, database))
        .unwrap_or(Err("the server has no ticket table: postgrejs_agent is not preloaded"))
}

/// The worker's tickets, in the shared table.
pub struct SharedTickets;

impl TicketStore for SharedTickets {
    /// A ticket the table cannot take is dropped, and logged: its login is then refused, and the
    /// proxy falls back to the password.
    fn insert(&self, ticket: String, role: String, database: String, session: String) {
        let kept = with_slots(true, |slots| {
            slots::insert(slots, now(), &ticket, &role, &database, &session)
        })
        .unwrap_or(Err("the server has no ticket table"));
        if let Err(why) = kept {
            event!(
                Warn, "ticket_dropped", { error: why, role: role.clone(), database: database.clone() },
                "{why}: the token login as {role} to {database} falls back to its password"
            );
        }
    }

    fn take(&self, ticket: &str, role: &str, database: &str) -> Result<String, &'static str> {
        take(ticket, role, database)
    }

    fn len(&self) -> usize {
        with_slots(false, |slots| slots::count(slots, now())).unwrap_or(0)
    }
}
