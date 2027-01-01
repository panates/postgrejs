//! The OAuth validator, `validator=postgrejs_agent` in `pg_hba.conf` and `postgrejs_agent` in
//! `oauth_validator_libraries`. It runs in the backend that is logging in and takes the ticket
//! out of the shared table itself, where the phase 5 module asks the standalone agent over a
//! socket.
//!
//! pgrx has no bindings for `libpq/oauth.h`, so its types are restated here as PostgreSQL 18
//! and 19 declare them.

use std::ffi::{CStr, CString, c_char, c_int, c_void};

use pgrx::pg_sys;
use pgrx::prelude::*;

use crate::tickets;

/// `PG_OAUTH_VALIDATOR_MAGIC`.
const MAGIC: u32 = 0x2025_0220;

#[repr(C)]
pub struct ValidatorModuleState {
    sversion: c_int,
    private_data: *mut c_void,
}

#[repr(C)]
pub struct ValidatorModuleResult {
    authorized: bool,
    authn_id: *mut c_char,
    /// Left as the server set it, null: `log` already says why.
    #[cfg(feature = "pg19")]
    error_detail: *mut c_char,
}

type Validate = unsafe extern "C-unwind" fn(
    *const ValidatorModuleState,
    *const c_char,
    *const c_char,
    *mut ValidatorModuleResult,
) -> bool;

#[repr(C)]
pub struct OAuthValidatorCallbacks {
    magic: u32,
    startup_cb: Option<unsafe extern "C-unwind" fn(*mut ValidatorModuleState)>,
    shutdown_cb: Option<unsafe extern "C-unwind" fn(*mut ValidatorModuleState)>,
    validate_cb: Option<Validate>,
}

static CALLBACKS: OAuthValidatorCallbacks = OAuthValidatorCallbacks {
    magic: MAGIC,
    startup_cb: None,
    shutdown_cb: None,
    validate_cb: Some(validate),
};

/// What PostgreSQL calls to find the validator, once per login.
#[unsafe(no_mangle)]
pub extern "C-unwind" fn _PG_oauth_validator_module_init() -> *const OAuthValidatorCallbacks {
    &CALLBACKS
}

/// The start of `Port` in PostgreSQL 18 and 19, as far as `database_name`. pgrx declares `Port`
/// opaque, and the database is not known anywhere else during authentication. The layout is fixed
/// for a major version; the token login tests fail if it is wrong.
#[repr(C)]
struct PortStart {
    sock: c_int,
    noblock: bool,
    proto: u32,
    laddr: pg_sys::SockAddr,
    raddr: pg_sys::SockAddr,
    remote_host: *mut c_char,
    remote_hostname: *mut c_char,
    remote_hostname_resolv: c_int,
    remote_hostname_errcode: c_int,
    remote_port: *mut c_char,
    local_host: [c_char; 64],
    database_name: *mut c_char,
}

/* Measured with a C program against the headers of PostgreSQL 18.7 and 19.0 on 64-bit Linux:
offsetof(Port, database_name) is 384 in both, and the result grew from 16 bytes to 24 in 19. The
build stops if the restatement drifts from them. */
#[cfg(all(target_os = "linux", target_pointer_width = "64"))]
const _: () = {
    assert!(std::mem::offset_of!(PortStart, database_name) == 384);
    assert!(size_of::<ValidatorModuleResult>() == if cfg!(feature = "pg19") { 24 } else { 16 });
};

/// The database of the login in progress.
fn database() -> Option<String> {
    // SAFETY: MyProcPort is the backend's own connection, set before authentication, and
    // PortStart restates the start of its type.
    unsafe {
        let port = pg_sys::MyProcPort.cast::<PortStart>();
        if port.is_null() || (*port).database_name.is_null() {
            return None;
        }
        Some(CStr::from_ptr((*port).database_name).to_string_lossy().into_owned())
    }
}

/// Writes `message` to the server's log and not to the client, as a refused login's reason is
/// for the operator.
fn log(message: impl Into<String>) {
    let message: String = message.into();
    ereport!(
        PgLogLevel::LOG_SERVER_ONLY,
        PgSqlErrorCode::ERRCODE_SUCCESSFUL_COMPLETION,
        message
    );
}

/// Lets the login in when `token` is a ticket the worker keeps for `role` and the login's
/// database. Returns `false`, an error, only when the question cannot be answered.
#[pg_guard]
unsafe extern "C-unwind" fn validate(
    _state: *const ValidatorModuleState,
    token: *const c_char,
    role: *const c_char,
    result: *mut ValidatorModuleResult,
) -> bool {
    // SAFETY: PostgreSQL passes NUL-terminated strings and a result to fill in.
    let (token, role, result) = unsafe {
        (
            CStr::from_ptr(token).to_string_lossy(),
            CStr::from_ptr(role).to_string_lossy(),
            &mut *result,
        )
    };
    result.authorized = false;
    if !tickets::attached() {
        log("postgrejs_agent must be in shared_preload_libraries for token logins");
        return false;
    }
    let Some(database) = database() else {
        log("postgrejs_agent found no database name for the login");
        return false;
    };
    match tickets::take(&token, &role, &database) {
        Ok(authn_id) => {
            let authn_id = CString::new(authn_id).expect("the table holds no zero bytes");
            result.authorized = true;
            // SAFETY: copies into the current memory context, as PostgreSQL expects.
            result.authn_id = unsafe { pg_sys::pstrdup(authn_id.as_ptr()) };
        }
        Err(why) => log(format!(
            "postgrejs_agent refused the ticket for role \"{role}\" and database \"{database}\": {why}"
        )),
    }
    true
}
