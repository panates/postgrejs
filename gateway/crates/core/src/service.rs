//! Running as a Windows service, and the stop and reload requests that come with it.
//!
//! With `--service`, a binary hands itself to the Service Control Manager through `dispatch`,
//! which runs it on the manager's thread and turns the manager's controls into requests: Stop and
//! Shutdown into [`request_stop`], ParamChange (`sc.exe control <name> paramchange`) into
//! [`request_reload`]. The binaries wait for them with [`stop_requested`] and
//! [`reload_requested`], beside Ctrl-C and the Unix signals, so the requests themselves are on
//! every platform; only `dispatch` is Windows-only.

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicBool, Ordering};

use tokio::sync::{Notify, watch};

/* A watch rather than a Notify: a stop can arrive while a binary is still reading its
configuration or connecting to the state database, before anything waits for it, and must still
stop it once something does. */
static STOP: LazyLock<watch::Sender<bool>> = LazyLock::new(|| watch::Sender::new(false));
/* notify_one keeps one permit when nothing waits, so reloads asked for while one is under way
make one more reload, not one each. */
static RELOAD: LazyLock<Notify> = LazyLock::new(Notify::new);
static SERVICE: AtomicBool = AtomicBool::new(false);

/// Asks the process to stop, as Ctrl-C does. It stays asked.
pub fn request_stop() {
    STOP.send_replace(true);
}

/// Resolves once [`request_stop`] has been called, even if it was called before this.
pub async fn stop_requested() {
    let mut stopping = STOP.subscribe();
    // The sender is a static, so the channel never closes.
    let _ = stopping.wait_for(|stop| *stop).await;
}

/// Asks the process to read its configuration again, as `SIGHUP` does.
pub fn request_reload() {
    RELOAD.notify_one();
}

/// Resolves on the next [`request_reload`], or at once if one came while nothing waited.
pub async fn reload_requested() {
    RELOAD.notified().await;
}

/// Whether the process runs as a Windows service, under `dispatch`. A service has no console,
/// so Ctrl-C means nothing to it, and standard output and standard error go nowhere.
pub fn is_service() -> bool {
    SERVICE.load(Ordering::Relaxed)
}

/// Runs the future `main` makes, the binary `binary`'s own work, on a multi-threaded tokio runtime
/// and returns its exit code. With `as_service`, it runs it as a Windows service instead, with the
/// log in [`log_path`], and reports how it ended to the Service Control Manager; anywhere but
/// Windows that is an error.
pub fn run<F>(binary: &'static str, as_service: bool, main: impl FnOnce() -> F + Send + 'static) -> ExitCode
where
    F: Future<Output = ExitCode>,
{
    let main = move || match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(runtime) => runtime.block_on(main()),
        Err(e) => {
            crate::event!(Error, "fatal", { error: e.to_string() }, "cannot start the runtime: {e}");
            ExitCode::FAILURE
        }
    };
    if !as_service {
        return main();
    }
    #[cfg(windows)]
    {
        let dispatched = dispatch(move || {
            /* A log that cannot be opened has nowhere to be reported but the exit code, which the
            System event log records. */
            if crate::log_file::start(&log_path(binary)).is_err() {
                return false;
            }
            main() == ExitCode::SUCCESS
        });
        match dispatched {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("{e}");
                ExitCode::FAILURE
            }
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (binary, main);
        eprintln!("--service is for Windows, where it runs the binary as a service; use systemd or a container here");
        ExitCode::FAILURE
    }
}

/// Where a Windows service writes its log: `%ProgramData%\postgrejs\logs\<binary>.log`.
pub fn log_path(binary: &str) -> PathBuf {
    let data = std::env::var_os("ProgramData").map_or_else(|| PathBuf::from(r"C:\ProgramData"), PathBuf::from);
    data.join("postgrejs").join("logs").join(format!("{binary}.log"))
}

/// Writes `line` to standard output, and under a service, where standard output goes nowhere, to
/// the log as well. For the lines that say where a binary listens, which the tests read from
/// standard output.
pub fn say(line: &str) {
    println!("{line}");
    if is_service() {
        crate::event!(Info, "listening", {}, "{line}");
    }
}

/// Resolves when the process is to stop: on [`request_stop`], and outside a service on Ctrl-C and
/// on `SIGTERM` where there is one, which is how a container is stopped.
pub async fn shutdown() {
    if is_service() {
        return stop_requested().await;
    }
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut term) => {
                tokio::select! {
                    () = ctrl_c => {}
                    _ = term.recv() => {}
                    () = stop_requested() => {}
                }
            }
            Err(_) => {
                tokio::select! {
                    () = ctrl_c => {}
                    () = stop_requested() => {}
                }
            }
        }
    }
    #[cfg(not(unix))]
    tokio::select! {
        () = ctrl_c => {}
        () = stop_requested() => {}
    }
}

/// The requests to read the configuration again: `SIGHUP` on Unix, ParamChange under a Windows
/// service, and [`request_reload`] on either.
pub struct Reloads {
    #[cfg(unix)]
    hangups: Option<tokio::signal::unix::Signal>,
}

impl Reloads {
    /// Starts listening for them. Must be called inside a tokio runtime.
    pub fn new() -> Self {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{SignalKind, signal};
            let hangups = match signal(SignalKind::hangup()) {
                Ok(hangups) => Some(hangups),
                Err(e) => {
                    crate::event!(Warn, "reload_unavailable", { error: e.to_string() }, "cannot watch for SIGHUP: {e}");
                    None
                }
            };
            Self { hangups }
        }
        #[cfg(not(unix))]
        Self {}
    }

    /// Resolves on the next request.
    pub async fn next(&mut self) {
        #[cfg(unix)]
        if let Some(hangups) = &mut self.hangups {
            tokio::select! {
                Some(()) = hangups.recv() => {}
                () = reload_requested() => {}
            }
            return;
        }
        reload_requested().await;
    }
}

impl Default for Reloads {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(windows)]
pub use windows::dispatch;

#[cfg(windows)]
mod windows {
    use std::ffi::OsString;
    use std::sync::Mutex;
    use std::sync::atomic::Ordering;
    use std::time::Duration;

    use windows_service::service::{
        ServiceControl, ServiceControlAccept, ServiceExitCode, ServiceState, ServiceStatus, ServiceType,
    };
    use windows_service::service_control_handler::{self, ServiceControlHandlerResult, ServiceStatusHandle};
    use windows_service::{define_windows_service, service_dispatcher};

    /// What `dispatch` runs: true when it ended well.
    type Body = Box<dyn FnOnce() -> bool + Send>;

    static BODY: Mutex<Option<Body>> = Mutex::new(None);
    static STATUS: Mutex<Option<ServiceStatusHandle>> = Mutex::new(None);

    /// How long the manager is told a stop may take: the proxy's goodbye to its agents and the
    /// last of its connections closing.
    const STOP_HINT: Duration = Duration::from_secs(10);

    /// Runs `body` as the Windows service the Service Control Manager started this process for,
    /// and returns when it has ended. `body` returns true when it ended well; false is reported
    /// to the manager as a service-specific error 1, which the System event log records and which
    /// the service's recovery actions restart on.
    ///
    /// # Errors
    ///
    /// When the process was not started by the Service Control Manager, as when `--service` is
    /// given at a command prompt.
    pub fn dispatch(body: impl FnOnce() -> bool + Send + 'static) -> Result<(), String> {
        *BODY.lock().expect("not poisoned") = Some(Box::new(body));
        /* The name in the table is not read for a service that has its process to itself, so it
        need not be the name the service was installed under. */
        service_dispatcher::start("postgrejs", service_entry).map_err(|e| {
            format!("--service is for the Windows Service Control Manager, which did not start this process ({e})")
        })
    }

    define_windows_service!(service_entry, service_main);

    /* The manager's arguments are those of `sc.exe start`, not the command line it was installed
    with; the binary has parsed that already. */
    fn service_main(_: Vec<OsString>) {
        super::SERVICE.store(true, Ordering::Relaxed);
        let handle = match service_control_handler::register("postgrejs", on_control) {
            Ok(handle) => handle,
            Err(_) => return,
        };
        *STATUS.lock().expect("not poisoned") = Some(handle);
        report(ServiceState::Running, ServiceExitCode::Win32(0));
        let body = BODY.lock().expect("not poisoned").take();
        let ok = body.is_none_or(|body| body());
        let code = if ok {
            ServiceExitCode::Win32(0)
        } else {
            ServiceExitCode::ServiceSpecific(1)
        };
        report(ServiceState::Stopped, code);
    }

    fn on_control(control: ServiceControl) -> ServiceControlHandlerResult {
        match control {
            ServiceControl::Stop | ServiceControl::Shutdown => {
                report(ServiceState::StopPending, ServiceExitCode::Win32(0));
                super::request_stop();
                ServiceControlHandlerResult::NoError
            }
            ServiceControl::ParamChange => {
                super::request_reload();
                ServiceControlHandlerResult::NoError
            }
            ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
            _ => ServiceControlHandlerResult::NotImplemented,
        }
    }

    fn report(state: ServiceState, exit_code: ServiceExitCode) {
        let Some(handle) = *STATUS.lock().expect("not poisoned") else {
            return;
        };
        let (controls_accepted, wait_hint) = match state {
            ServiceState::Running => (
                ServiceControlAccept::STOP | ServiceControlAccept::SHUTDOWN | ServiceControlAccept::PARAM_CHANGE,
                Duration::ZERO,
            ),
            ServiceState::StopPending => (ServiceControlAccept::empty(), STOP_HINT),
            _ => (ServiceControlAccept::empty(), Duration::ZERO),
        };
        let _ = handle.set_service_status(ServiceStatus {
            service_type: ServiceType::OWN_PROCESS,
            current_state: state,
            controls_accepted,
            exit_code,
            checkpoint: 0,
            wait_hint,
            process_id: None,
        });
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    /* One test for both, since the requests are process-wide: a stop asked for in one test
    would be seen by another running beside it. */
    #[tokio::test]
    async fn keeps_a_stop_and_one_reload_asked_for_before_anything_waits() {
        let soon = Duration::from_secs(5);
        assert!(!is_service());

        request_reload();
        request_reload();
        tokio::time::timeout(soon, reload_requested())
            .await
            .expect("the reload asked for first");
        assert!(
            tokio::time::timeout(Duration::from_millis(50), reload_requested())
                .await
                .is_err(),
            "two reloads asked for while nothing waited make one"
        );

        request_stop();
        tokio::time::timeout(soon, stop_requested())
            .await
            .expect("the stop asked for first");
        tokio::time::timeout(soon, stop_requested())
            .await
            .expect("and it stays asked");
    }
}
