use anyhow::{Context, Result};
use std::ffi::OsString;
use std::path::Path;
use tracing::{error, info, warn};


/// How long Windows waits for the service at a restart or shutdown (P17.10,
/// the registration's pre-shutdown timeout). It covers the daemon's whole
/// stop: 0.8 s, the delivery wait (`SHUTDOWN_DELIVERY_BUDGET`, 25 s) and the
/// runtime's shutdown (20 s). Windows' own default is 10 s.
pub const PRESHUTDOWN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

pub mod account;
pub mod eventlog;
pub mod self_control;
pub mod tray_control;
pub mod tray_quit;
pub use account::{check_service_logon, grant_service_logon_right, logon_check_from_error, split_account, LogonCheck};
pub const SERVICE_NAME: &str = "OmniIngestService";
pub const SERVICE_DISPLAY_NAME: &str = "OmniDownloader Broadcast Ingest Engine";
pub const SERVICE_DESCRIPTION: &str = "Automated mailbox monitoring, newsroom rundown parsing, browser video extraction, and Sony XDCAM HD422 PAL 1080i50 delivery to the broadcast ingest watchfolder.";

#[cfg(windows)]
mod windows_impl {
    use super::*;
    use std::sync::Mutex;
    use std::time::Duration;
    use windows_service::define_windows_service;
    use windows_service::service::{
        ServiceAccess, ServiceAction, ServiceActionType, ServiceControl, ServiceControlAccept, ServiceErrorControl,
        ServiceExitCode, ServiceFailureActions, ServiceFailureResetPeriod, ServiceInfo, ServiceStartType, ServiceState,
        ServiceStatus, ServiceType,
    };
    use windows_service::service_control_handler::{self, ServiceControlHandlerResult};
    use windows_service::service_dispatcher;
    use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};


    /// The daemon body, handed the stop signal by the service control handler.
    type DaemonRunner = Box<dyn FnOnce(tokio::sync::mpsc::Receiver<()>) -> Result<()> + Send>;

    static DAEMON_RUNNER: Mutex<Option<DaemonRunner>> = Mutex::new(None);

    define_windows_service!(ffi_service_main, my_service_main);

    fn my_service_main(_arguments: Vec<OsString>) {
        if let Err(e) = run_service_impl() {
            error!("Error in service main: {:?}", e);
            // A service that dies here writes nothing anyone will find: the
            // file log may not even be open yet. Event Viewer is where the
            // administrator is already looking.
            crate::eventlog::report(
                crate::eventlog::EventLevel::Error,
                &format!("{SERVICE_DISPLAY_NAME} failed to run: {e:#}"),
            );
        }
    }

    /// How long SCM is told a stop may take: the daemon's own drain plus the
    /// runtime's shutdown budget, with room to spare.
    pub(crate) const STOP_WAIT_HINT: Duration = Duration::from_secs(60);

    /// What the control handler does with one control (P2.15).
    ///
    /// It runs on the dispatcher thread, which is `main`'s and so inside the
    /// `#[tokio::main]` runtime: `blocking_send` there panics, a panic cannot
    /// unwind out of the `extern "system"` callback, and the process aborts
    /// with the stop half done — SCM's caller sees "The pipe has been ended"
    /// (os error 109) and the daemon never logs that it was asked to stop.
    /// `try_send` never blocks; a second Stop while the first is queued is
    /// the same request and is dropped.
    ///
    /// A Stop, Shutdown or Preshutdown (Windows restarting or shutting down,
    /// P17.10) also sets `stop_requested` (P17.2), before the daemon can see
    /// the request: a daemon error after it is then never answered by
    /// Windows' automatic restart.
    pub(crate) fn on_control(
        control: ServiceControl,
        shutdown_tx: &tokio::sync::mpsc::Sender<()>,
        stop_requested: &std::sync::atomic::AtomicBool,
    ) -> ServiceControlHandlerResult {
        match control {
            c if is_stop(c) => {
                stop_requested.store(true, std::sync::atomic::Ordering::SeqCst);
                let _ = shutdown_tx.try_send(());
                ServiceControlHandlerResult::NoError
            }
            ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
            _ => ServiceControlHandlerResult::NotImplemented,
        }
    }

    /// The controls that stop the service (P17.10): an administrator's Stop,
    /// and Windows restarting or shutting down. The handler reports
    /// STOP_PENDING for exactly these, and `on_control` passes exactly these on.
    pub(crate) fn is_stop(control: ServiceControl) -> bool {
        matches!(control, ServiceControl::Stop | ServiceControl::Shutdown | ServiceControl::Preshutdown)
    }

    /// The status while the daemon runs. PRESHUTDOWN rather than SHUTDOWN
    /// (P17.10): Windows then waits up to `PRESHUTDOWN_TIMEOUT` at a restart
    /// instead of a few seconds. The two are mutually exclusive, and
    /// windows-service frees the handler after the first stop control.
    pub(crate) fn running_status() -> ServiceStatus {
        ServiceStatus {
            service_type: ServiceType::OWN_PROCESS,
            current_state: ServiceState::Running,
            controls_accepted: ServiceControlAccept::STOP | ServiceControlAccept::PRESHUTDOWN,
            exit_code: ServiceExitCode::Win32(0),
            checkpoint: 0,
            wait_hint: Duration::default(),
            process_id: None,
        }
    }

    fn stop_pending() -> ServiceStatus {
        ServiceStatus {
            service_type: ServiceType::OWN_PROCESS,
            current_state: ServiceState::StopPending,
            controls_accepted: ServiceControlAccept::empty(),
            exit_code: ServiceExitCode::Win32(0),
            checkpoint: 1,
            wait_hint: STOP_WAIT_HINT,
            process_id: None,
        }
    }

    /// The last status a run reports (P17.2). A non-zero exit code is what
    /// makes Windows run the restart actions `configure_registered` set.
    pub(crate) fn stopped_status(exit_code: ServiceExitCode) -> ServiceStatus {
        ServiceStatus {
            service_type: ServiceType::OWN_PROCESS,
            current_state: ServiceState::Stopped,
            controls_accepted: ServiceControlAccept::empty(),
            exit_code,
            checkpoint: 0,
            wait_hint: Duration::default(),
            process_id: None,
        }
    }

    /// How a run ends: the exit code SCM hears and the Event Log line.
    #[derive(Debug)]
    pub(crate) struct Ending {
        pub(crate) exit_code: ServiceExitCode,
        pub(crate) level: crate::eventlog::EventLevel,
        pub(crate) message: String,
    }

    /// The ending for what the daemon returned (P17.2). A failure nobody asked
    /// for reports a service-specific error, so Windows starts the service
    /// again; a failure after an administrator's Stop (or Windows shutting
    /// down, or an upgrade) reports success, so that Stop is never answered by
    /// an automatic restart.
    pub(crate) fn ending(daemon: &Result<()>, stop_requested: bool) -> Ending {
        use crate::eventlog::EventLevel;
        match daemon {
            Ok(()) => Ending {
                exit_code: ServiceExitCode::Win32(0),
                level: EventLevel::Info,
                message: format!("{SERVICE_DISPLAY_NAME} stopped."),
            },
            Err(e) if stop_requested => Ending {
                exit_code: ServiceExitCode::Win32(0),
                level: EventLevel::Error,
                message: format!(
                    "{SERVICE_DISPLAY_NAME} stopped with an error while it was being stopped: {e:#}. \
                     It was asked to stop, so Windows does not start it again; see logs\\ in the installation folder."
                ),
            },
            // Declined for Setup (P17.2b): not a failure, but not a clean stop
            // either, so Windows keeps trying; a Setup that dies before its own
            // start then leaves a service that starts at the next attempt.
            Err(e) if e.downcast_ref::<crate::StartDeclined>().is_some() => Ending {
                exit_code: ServiceExitCode::ServiceSpecific(2),
                level: EventLevel::Info,
                message: format!(
                    "{SERVICE_DISPLAY_NAME} did not start: Setup is working on this installation. \
                     Windows tries again by itself, and Setup starts the service when it is done."
                ),
            },
            Err(e) => Ending {
                exit_code: ServiceExitCode::ServiceSpecific(1),
                level: EventLevel::Error,
                message: format!(
                    "{SERVICE_DISPLAY_NAME} stopped after an error: {e:#}. \
                     Windows starts it again by itself; if this repeats, see logs\\ in the installation folder."
                ),
            },
        }
    }

    fn run_service_impl() -> Result<()> {
        let (shutdown_tx, shutdown_rx) = tokio::sync::mpsc::channel::<()>(1);
        // Whether SCM asked for the stop (P17.2): a daemon error after that is
        // not a reason to be restarted. `on_control` sets it: only an atomic
        // store, on the dispatcher thread inside the runtime.
        let stop_requested = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let handler_stop = stop_requested.clone();
        // Set once registered: the handler reports STOP_PENDING itself, so SCM
        // waits for the drain instead of calling the service hung. Taken back
        // under the same lock before STOPPED, so a late STOP_PENDING can never
        // follow it.
        let handle_cell: std::sync::Arc<Mutex<Option<service_control_handler::ServiceStatusHandle>>> =
            Default::default();
        let handler_cell = handle_cell.clone();
        let event_handler = move |control_event| -> ServiceControlHandlerResult {
            if is_stop(control_event) {
                let cell = handler_cell.lock().unwrap_or_else(|p| p.into_inner());
                if let Some(h) = cell.as_ref() {
                    let _ = h.set_service_status(stop_pending());
                }
            }
            on_control(control_event, &shutdown_tx, &handler_stop)
        };

        let status_handle = service_control_handler::register(SERVICE_NAME, event_handler)
            .context("Failed registering service control handler")?;
        *handle_cell.lock().unwrap_or_else(|p| p.into_inner()) = Some(status_handle);

        status_handle.set_service_status(running_status())?;

        let runner = {
            let mut lock = DAEMON_RUNNER.lock().unwrap();
            lock.take()
        };

        // The three moments an IT administrator looking at Event Viewer
        // actually needs (plan P6.1). Detail stays in logs/; this is the
        // breadcrumb that says where to look.
        crate::eventlog::report(
            crate::eventlog::EventLevel::Info,
            &format!("{SERVICE_DISPLAY_NAME} started."),
        );

        // No runner registered: nothing ran, a clean stop as before.
        let daemon = match runner {
            Some(run_fn) => run_fn(shutdown_rx),
            None => Ok(()),
        };

        let end = ending(&daemon, stop_requested.load(std::sync::atomic::Ordering::SeqCst));
        crate::eventlog::report(end.level, &end.message);

        let _no_more_pending = {
            let mut cell = handle_cell.lock().unwrap_or_else(|p| p.into_inner());
            cell.take();
            cell
        };
        status_handle.set_service_status(stopped_status(end.exit_code))?;

        Ok(())
    }

    pub fn run_service<F>(runner: F) -> Result<()>
    where
        F: FnOnce(tokio::sync::mpsc::Receiver<()>) -> Result<()> + Send + 'static,
    {
        {
            let mut lock = DAEMON_RUNNER.lock().unwrap();
            *lock = Some(Box::new(runner));
        }

        service_dispatcher::start(SERVICE_NAME, ffi_service_main)
            .context("Failed starting service dispatcher")?;
        Ok(())
    }

    /// What `install` and `reconfigure` both send: the name, display name,
    /// type, start type, error control and command line of the service.
    fn service_info(exe_path: &Path, account_name: Option<OsString>, account_password: Option<OsString>) -> ServiceInfo {
        ServiceInfo {
            name: OsString::from(SERVICE_NAME),
            display_name: OsString::from(SERVICE_DISPLAY_NAME),
            service_type: ServiceType::OWN_PROCESS,
            start_type: ServiceStartType::AutoStart,
            error_control: ServiceErrorControl::Normal,
            executable_path: exe_path.to_path_buf(),
            launch_arguments: vec![OsString::from("run-service")],
            dependencies: vec![],
            account_name,
            account_password,
        }
    }

    /// The `ServiceInfo` of a change: the account and the password always
    /// explicit, never windows-service's "no change" (`None`).
    pub(crate) fn change_info(exe_path: &Path, account: Option<&ServiceAccount>) -> ServiceInfo {
        let c = super::account_change(account);
        service_info(exe_path, Some(OsString::from(&c.account_name)), Some(OsString::from(c.password())))
    }

    /// What a registration gets after the service exists, by `install` and
    /// `reconfigure` alike, so the two cannot drift.
    fn configure_registered(service: &windows_service::service::Service) {
        let _ = service.set_description(SERVICE_DESCRIPTION);

        // Start after the boot rush (network shares and DNS up), and come
        // back by itself after a crash: 1 min, 1 min, 5 min, the count reset
        // after a day without one. An unattended MCR machine has nobody to
        // press "start" at 3 a.m. (plan P9).
        if let Err(e) = service.set_delayed_auto_start(true) {
            info!("Delayed auto-start not set ({e}); the service still starts with Windows");
        }
        let restart = |secs| ServiceAction { action_type: ServiceActionType::Restart, delay: Duration::from_secs(secs) };
        let actions = ServiceFailureActions {
            reset_period: ServiceFailureResetPeriod::After(Duration::from_secs(24 * 3600)),
            reboot_msg: None,
            command: None,
            actions: Some(vec![restart(60), restart(60), restart(300)]),
        };
        if let Err(e) = service.update_failure_actions(actions) {
            info!("Restart-on-failure not set ({})", winapi_detail(&e));
        }
        // Also when the process exits with an error rather than crashing.
        if let Err(e) = service.set_failure_actions_on_non_crash_failures(true) {
            info!("Restart after a non-crash failure not set ({})", winapi_detail(&e));
        }
        // How long Windows waits for the stop at a restart or shutdown (P17.10).
        if let Err(e) = service.set_preshutdown_timeout(PRESHUTDOWN_TIMEOUT) {
            warn!(
                "Shutdown wait not set ({}); at a Windows restart the service gets Windows' default time to stop",
                winapi_detail(&e)
            );
        }
    }

    /// Re-apply what `install` sets after creation, on an upgrade that keeps
    /// the account (P17.10). The account and the command line are untouched.
    pub fn refresh_registration() -> Result<()> {
        let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
            .context("Failed opening Service Manager")?;
        let service = manager
            .open_service(SERVICE_NAME, INSTALL_ACCESS)
            .context("Failed opening the service to refresh its settings")?;
        configure_registered(&service);
        Ok(())
    }

    pub fn install(exe_path: &Path, account: Option<&ServiceAccount>) -> Result<()> {
        let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CREATE_SERVICE)
            .context("Failed opening Service Manager with CREATE_SERVICE access")?;

        // `None` means LocalSystem, which is fine for a single machine writing
        // to a local watchfolder — and wrong the moment the watchfolder is a
        // UNC share, because LocalSystem authenticates to SMB as the *computer
        // account*, which a file server will usually refuse (defect W-13). The
        // caller warns about that; here we just honour what it decided.
        let (account_name, account_password) = match account {
            Some(a) => (
                Some(OsString::from(&a.name)),
                a.password.as_ref().map(OsString::from),
            ),
            None => (None, None),
        };

        let service_info = service_info(exe_path, account_name, account_password);

        let service = manager
            .create_service(&service_info, INSTALL_ACCESS)
            .context("Failed creating Windows Service")?;

        configure_registered(&service);
        grant_restart(account);

        // Register the Event Log source while we still have the administrator
        // rights that creating a service required. A failure here is not fatal
        // — the service will run and log to files either way — but it does mean
        // Event Viewer renders our messages wrapped in a complaint, so say so.
        if let Err(e) = crate::eventlog::register_source() {
            info!("Event Log source not registered ({e:#}); file logging is unaffected");
        }

        match account {
            Some(a) => info!(
                "Successfully installed Windows Service {} running as {}",
                SERVICE_NAME, a.name
            ),
            None => info!(
                "Successfully installed Windows Service {} running as LocalSystem",
                SERVICE_NAME
            ),
        }
        Ok(())
    }

    /// Change the existing registration in place: the same command line and
    /// settings as `install`, the account given (`None` = LocalSystem), then
    /// what `install` applies after creation. The service is never removed, so
    /// a refused change leaves the registration as it was.
    pub fn reconfigure(exe_path: &Path, account: Option<&ServiceAccount>) -> Result<()> {
        let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
            .context("Failed opening Service Manager")?;
        let service = manager
            .open_service(SERVICE_NAME, INSTALL_ACCESS)
            .context("Failed opening the service to change its configuration")?;
        service
            .change_config(&change_info(exe_path, account))
            .map_err(|e| anyhow::anyhow!("Failed changing the service configuration ({})", winapi_detail(&e)))?;
        configure_registered(&service);
        grant_restart(account);
        info!("Windows Service {} now runs as {}", SERVICE_NAME, super::account_change(account).account_name);
        Ok(())
    }

    /// The service's account may stop and start the service (P13.2: the panel's
    /// restart). A refusal does not fail the install; the panel then says so.
    fn grant_restart(account: Option<&ServiceAccount>) {
        if let Err(e) = crate::self_control::grant_self_control(SERVICE_NAME, account.map(|a| a.name.as_str())) {
            info!("The service account was not allowed to restart the service ({e:#}); the admin panel's restart will not work");
        }
    }

    /// Wait until the service has stopped (up to `timeout`), then start it (P13.2).
    pub fn start_after_stop(timeout: Duration) -> Result<()> {
        let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
            .context("Failed opening Service Manager")?;
        let service = manager
            .open_service(SERVICE_NAME, ServiceAccess::START | ServiceAccess::QUERY_STATUS)
            .context("Failed opening the service to start it again")?;
        let state = |s: ServiceState| match s {
            ServiceState::Stopped => crate::ScmState::Stopped,
            ServiceState::StopPending => crate::ScmState::StopPending,
            ServiceState::StartPending => crate::ScmState::StartPending,
            ServiceState::Running => crate::ScmState::Running,
            _ => crate::ScmState::Other,
        };
        let deadline = std::time::Instant::now() + timeout;
        let mut seen_stopping = false;
        loop {
            let now = state(service.query_status()?.current_state);
            seen_stopping |= matches!(now, crate::ScmState::Stopped | crate::ScmState::StopPending);
            match crate::restart_step(now, seen_stopping) {
                crate::RestartStep::Start => break,
                crate::RestartStep::AlreadyStarted => {
                    info!("{SERVICE_NAME} was already started again after the stop");
                    return Ok(());
                }
                crate::RestartStep::Wait => {}
            }
            if std::time::Instant::now() >= deadline {
                anyhow::bail!("{SERVICE_NAME} did not stop within {} s; it was not started again", timeout.as_secs());
            }
            std::thread::sleep(Duration::from_millis(500));
        }
        if let Err(e) = service.start(&[] as &[OsString]) {
            let os_error = match &e {
                windows_service::Error::Winapi(io) => io.raw_os_error(),
                _ => None,
            };
            let after = service.query_status().ok().map(|s| state(s.current_state));
            if crate::start_refusal_is_success(os_error, after) {
                info!("{SERVICE_NAME} was already being started again by someone else");
                return Ok(());
            }
            return Err(anyhow::anyhow!("Failed starting the service again ({})", winapi_detail(&e)));
        }
        Ok(())
    }

    /// Start and see that it stays up for `settle` (P17.2b, [`crate::settle_start`]).
    pub fn start_and_settle(settle: Duration) -> Result<()> {
        let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
            .context("Failed opening Service Manager")?;
        let service = manager
            .open_service(SERVICE_NAME, ServiceAccess::START | ServiceAccess::QUERY_STATUS)
            .context("Failed opening service for starting")?;
        let poll = Duration::from_millis(500);
        let polls = (settle.as_millis() / poll.as_millis()).max(1) as u32;
        let mut start = || {
            service.start(&[] as &[OsString]).map_err(|e| crate::StartRefusal {
                os_error: match &e {
                    windows_service::Error::Winapi(io) => io.raw_os_error(),
                    _ => None,
                },
                error: anyhow::anyhow!("Failed starting service ({})", winapi_detail(&e)),
            })
        };
        let mut state = || {
            service.query_status().ok().map(|s| match s.current_state {
                ServiceState::Stopped => crate::ScmState::Stopped,
                ServiceState::StopPending => crate::ScmState::StopPending,
                ServiceState::StartPending => crate::ScmState::StartPending,
                ServiceState::Running => crate::ScmState::Running,
                _ => crate::ScmState::Other,
            })
        };
        crate::settle_start(&mut start, &mut state, &mut || std::thread::sleep(poll), polls)?;
        info!("Windows Service {} started and stays running", SERVICE_NAME);
        Ok(())
    }

    /// The handle `install` configures the new service through. Restart
    /// failure actions need SERVICE_START as well as SERVICE_CHANGE_CONFIG
    /// (ChangeServiceConfig2, SERVICE_CONFIG_FAILURE_ACTIONS); without it the
    /// call is refused with access denied and the service is never restarted
    /// after a crash (P2.15).
    pub(crate) const INSTALL_ACCESS: ServiceAccess =
        ServiceAccess::CHANGE_CONFIG.union(ServiceAccess::START);

    /// windows-service prints every OS error as "IO error in winapi call";
    /// the OS error itself is in the source.
    fn winapi_detail(e: &windows_service::Error) -> String {
        match std::error::Error::source(e) {
            Some(inner) => format!("{e}: {inner}"),
            None => e.to_string(),
        }
    }

    pub fn uninstall() -> Result<()> {
        let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
            .context("Failed opening Service Manager")?;

        let service = manager
            .open_service(SERVICE_NAME, ServiceAccess::DELETE | ServiceAccess::STOP)
            .context("Failed opening service for deletion")?;

        let _ = service.stop();
        service.delete().context("Failed deleting service")?;
        // Leave the machine as we found it.
        let _ = crate::eventlog::unregister_source();
        info!("Successfully uninstalled Windows Service: {}", SERVICE_NAME);
        Ok(())
    }

    pub fn start() -> Result<()> {
        let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
            .context("Failed opening Service Manager")?;

        let service = manager
            .open_service(SERVICE_NAME, ServiceAccess::START)
            .context("Failed opening service for starting")?;

        service
            .start(&[] as &[OsString])
            .context("Failed starting service")?;
        info!("Successfully triggered start for Windows Service: {}", SERVICE_NAME);
        Ok(())
    }

    pub fn stop() -> Result<()> {
        let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
            .context("Failed opening Service Manager")?;

        let service = manager
            .open_service(SERVICE_NAME, ServiceAccess::STOP)
            .context("Failed opening service for stopping")?;

        service.stop().context("Failed stopping service")?;
        info!("Successfully triggered stop for Windows Service: {}", SERVICE_NAME);
        Ok(())
    }

    /// Whether this process may create services: run as administrator.
    pub fn can_install() -> bool {
        ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CREATE_SERVICE).is_ok()
    }

    /// The executable the installed service runs, if it is installed. The SCM
    /// gives the whole command line (`… omni-ingest.exe run-service`); only the path is returned.
    pub fn installed_exe() -> Option<std::path::PathBuf> {
        let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT).ok()?;
        let service = manager.open_service(SERVICE_NAME, ServiceAccess::QUERY_CONFIG).ok()?;
        Some(super::exe_of_service_config(&service.query_config().ok()?.executable_path))
    }

    pub fn installed_account() -> Option<String> {
        let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT).ok()?;
        let service = manager.open_service(SERVICE_NAME, ServiceAccess::QUERY_CONFIG).ok()?;
        let name = service.query_config().ok()?.account_name?;
        Some(name.to_string_lossy().into_owned())
    }

    /// Stop the service if it runs, and wait until it has (up to `timeout`):
    /// the executable cannot be replaced while the process holds it.
    pub fn stop_and_wait(timeout: Duration) -> Result<()> {
        let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
            .context("Failed opening Service Manager")?;
        let service = manager
            .open_service(SERVICE_NAME, ServiceAccess::STOP | ServiceAccess::QUERY_STATUS)
            .context("Failed opening service")?;
        if service.query_status()?.current_state == ServiceState::Stopped {
            return Ok(());
        }
        let _ = service.stop();
        let deadline = std::time::Instant::now() + timeout;
        while std::time::Instant::now() < deadline {
            let state = match service.query_status()?.current_state {
                ServiceState::Stopped => crate::ScmState::Stopped,
                ServiceState::StopPending => crate::ScmState::StopPending,
                ServiceState::StartPending => crate::ScmState::StartPending,
                ServiceState::Running => crate::ScmState::Running,
                _ => crate::ScmState::Other,
            };
            match crate::stop_step(state) {
                crate::StopStep::Done => return Ok(()),
                // Refused while it was starting (P17.2b): asked again.
                crate::StopStep::SendAgain => {
                    let _ = service.stop();
                }
                crate::StopStep::Wait => {}
            }
            std::thread::sleep(Duration::from_millis(500));
        }
        anyhow::bail!("{SERVICE_NAME} did not stop within {} s", timeout.as_secs())
    }

    pub fn status() -> Result<String> {
        let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
            .context("Failed opening Service Manager")?;

        let service = manager
            .open_service(SERVICE_NAME, ServiceAccess::QUERY_STATUS)
            .context("Failed opening service for status query")?;

        let st = service.query_status().context("Failed querying service status")?;
        let state_str = match st.current_state {
            ServiceState::Running => "RUNNING",
            ServiceState::Stopped => "STOPPED",
            ServiceState::StartPending => "START_PENDING",
            ServiceState::StopPending => "STOP_PENDING",
            ServiceState::Paused => "PAUSED",
            ServiceState::PausePending => "PAUSE_PENDING",
            ServiceState::ContinuePending => "CONTINUE_PENDING",
        };
        Ok(state_str.to_string())
    }
}

#[cfg(not(windows))]
mod non_windows_impl {
    use super::*;

    pub fn run_service<F>(_runner: F) -> Result<()>
    where
        F: FnOnce(tokio::sync::mpsc::Receiver<()>) -> Result<()> + Send + 'static,
    {
        anyhow::bail!("Windows Service execution is only supported on Windows OS.");
    }
    pub fn install(_exe_path: &Path) -> Result<()> {
        anyhow::bail!("Windows Service installation is only supported on Windows OS.");
    }
    pub fn uninstall() -> Result<()> {
        anyhow::bail!("Windows Service uninstallation is only supported on Windows OS.");
    }
    pub fn reconfigure() -> Result<()> {
        anyhow::bail!("Windows Service configuration is only supported on Windows OS.");
    }
    pub fn start() -> Result<()> {
        anyhow::bail!("Windows Service start is only supported on Windows OS.");
    }
    pub fn stop() -> Result<()> {
        anyhow::bail!("Windows Service stop is only supported on Windows OS.");
    }
    pub fn status() -> Result<String> {
        Ok("UNSUPPORTED_OS".into())
    }
}

/// Run as the Windows service. `runner` is the daemon; an `Err` it returns
/// without a Stop having been asked for ends the service with a failure, so
/// Windows' restart actions start it again (P17.2).
pub fn run_service<F>(runner: F) -> Result<()>
where
    F: FnOnce(tokio::sync::mpsc::Receiver<()>) -> Result<()> + Send + 'static,
{
    #[cfg(windows)]
    return windows_impl::run_service(runner);
    #[cfg(not(windows))]
    return non_windows_impl::run_service(runner);
}

/// The account a service runs as (plan P2.8, defect W-13).
///
/// `password: None` covers the accounts Windows does not take a password for:
/// the virtual service account `NT SERVICE\OmniIngestService`, and the built-in
/// `NT AUTHORITY\NetworkService` / `LocalService`. `Debug` hides the password.
#[derive(Clone)]
pub struct ServiceAccount {
    pub name: String,
    pub password: Option<String>,
}

impl std::fmt::Debug for ServiceAccount {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServiceAccount")
            .field("name", &self.name)
            .field("password", &self.password.as_ref().map(|_| "<hidden>"))
            .finish()
    }
}

/// The account part of an in-place change of the registration
/// ([`reconfigure_service`]). Both values are always sent: windows-service
/// reads a missing account as "do not change" (not LocalSystem) and a missing
/// password the same way, which would keep an old password with a new account.
/// `Debug` hides the password.
#[derive(Clone, PartialEq, Eq)]
pub struct AccountChange {
    /// `LocalSystem` for none, the account's name otherwise.
    pub account_name: String,
    password: String,
}

impl AccountChange {
    /// The account's password, or the empty string Windows takes for an
    /// account that has none (the virtual account, the built-ins, LocalSystem).
    pub fn password(&self) -> &str {
        &self.password
    }
}

impl std::fmt::Debug for AccountChange {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AccountChange")
            .field("account_name", &self.account_name)
            .field("password", &if self.password.is_empty() { "<empty>" } else { "<hidden>" })
            .finish()
    }
}

/// What [`reconfigure_service`] sends for `account` (`None` = LocalSystem). Pure.
pub fn account_change(account: Option<&ServiceAccount>) -> AccountChange {
    match account {
        None => AccountChange { account_name: "LocalSystem".into(), password: String::new() },
        Some(a) => AccountChange { account_name: a.name.clone(), password: a.password.clone().unwrap_or_default() },
    }
}

impl ServiceAccount {
    /// A domain or local account, with its password.
    pub fn with_password(name: impl Into<String>, password: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            password: Some(password.into()),
        }
    }

    /// True for the built-in accounts that take no password.
    pub fn is_passwordless_builtin(name: &str) -> bool {
        let n = name.trim().to_ascii_uppercase();
        n.starts_with("NT SERVICE\\")
            || n == "NT AUTHORITY\\NETWORKSERVICE"
            || n == "NT AUTHORITY\\LOCALSERVICE"
            || n == "NT AUTHORITY\\LOCALSYSTEM"
            || n == "LOCALSYSTEM"
    }
}

/// The account a new installation runs as (plan P2.16): the virtual service
/// account. Windows requires it to equal the service name, so it is the literal
/// of `NT SERVICE\` + `SERVICE_NAME` (a test keeps the two together).
pub const DEFAULT_SERVICE_ACCOUNT: &str = "NT SERVICE\\OmniIngestService";

/// Which account an install should use, before any prompt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccountChoice {
    /// LocalSystem (`install_service` takes `None`).
    LocalSystem,
    /// An account Windows takes no password for.
    Passwordless(String),
    /// A domain or local user account; the password has to be asked for.
    NeedsPassword(String),
}

/// The one decision both installers share. Nothing given = the virtual account;
/// `LocalSystem` / `NT AUTHORITY\SYSTEM` is the explicit opt-out.
pub fn default_or_given(account: Option<&str>) -> AccountChoice {
    let Some(name) = account.map(str::trim).filter(|s| !s.is_empty()) else {
        return AccountChoice::Passwordless(DEFAULT_SERVICE_ACCOUNT.to_string());
    };
    let upper = name.to_ascii_uppercase();
    if upper == "LOCALSYSTEM" || upper == "NT AUTHORITY\\SYSTEM" || upper == "NT AUTHORITY\\LOCALSYSTEM" {
        AccountChoice::LocalSystem
    } else if ServiceAccount::is_passwordless_builtin(name) {
        AccountChoice::Passwordless(name.to_string())
    } else {
        AccountChoice::NeedsPassword(name.to_string())
    }
}

/// Whether the network-watchfolder warning applies. LocalSystem, the virtual
/// account and NetworkService all reach SMB as the computer account, which a
/// file server usually refuses; only a user account carries its own identity.
pub fn network_share_warning_applies(watchfolder: &str, choice: &AccountChoice) -> bool {
    needs_network_identity(watchfolder) && !matches!(choice, AccountChoice::NeedsPassword(_))
}

/// Install the service. `account` of `None` means LocalSystem.
pub fn install_service(exe_path: &Path, account: Option<&ServiceAccount>) -> Result<()> {
    #[cfg(windows)]
    return windows_impl::install(exe_path, account);
    #[cfg(not(windows))]
    {
        let _ = account;
        return non_windows_impl::install(exe_path);
    }
}

/// Change the installed service in place: its command line (`exe_path
/// run-service`), the settings `install_service` gives it, and the account
/// (`None` = LocalSystem). The registration is never removed.
pub fn reconfigure_service(exe_path: &Path, account: Option<&ServiceAccount>) -> Result<()> {
    #[cfg(windows)]
    return windows_impl::reconfigure(exe_path, account);
    #[cfg(not(windows))]
    {
        let _ = (exe_path, account);
        return non_windows_impl::reconfigure();
    }
}

/// Re-apply what `install_service` sets after creation (description, delayed
/// start, restart actions, non-crash flag, shutdown wait) without touching the
/// account or the command line (P17.10: an upgrade that keeps the account).
pub fn refresh_service_registration() -> Result<()> {
    #[cfg(windows)]
    return windows_impl::refresh_registration();
    #[cfg(not(windows))]
    anyhow::bail!("Windows services are only available on Windows")
}

pub fn uninstall_service() -> Result<()> {
    #[cfg(windows)]
    return windows_impl::uninstall();
    #[cfg(not(windows))]
    return non_windows_impl::uninstall();
}

pub fn start_service() -> Result<()> {
    #[cfg(windows)]
    return windows_impl::start();
    #[cfg(not(windows))]
    return non_windows_impl::start();
}

pub fn stop_service() -> Result<()> {
    #[cfg(windows)]
    return windows_impl::stop();
    #[cfg(not(windows))]
    return non_windows_impl::stop();
}

/// The service's state as `service restart-self` reads it (P13.2b).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScmState {
    Stopped,
    StopPending,
    StartPending,
    Running,
    Other,
}

/// What `service restart-self` does next (P13.2b).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestartStep {
    /// Not stopped yet: wait.
    Wait,
    /// Stopped: start it.
    Start,
    /// Someone else (another helper, the SCM's recovery, an administrator)
    /// already started it again after the stop: done.
    AlreadyStarted,
}

/// The next step of `service restart-self` for the state just read.
/// `seen_stopping`: a stop has been seen (stop-pending or stopped) since the
/// helper began, so a running service is a started-again one, not the old one.
pub fn restart_step(state: ScmState, seen_stopping: bool) -> RestartStep {
    match state {
        ScmState::Stopped => RestartStep::Start,
        ScmState::StartPending | ScmState::Running if seen_stopping => RestartStep::AlreadyStarted,
        _ => RestartStep::Wait,
    }
}

/// ERROR_SERVICE_ALREADY_RUNNING.
pub const ERROR_SERVICE_ALREADY_RUNNING: i32 = 1056;

/// Whether a refused start still means the restart succeeded (P13.2b): the
/// service is already running, or starting, because someone else started it.
pub fn start_refusal_is_success(os_error: Option<i32>, state_after: Option<ScmState>) -> bool {
    os_error == Some(ERROR_SERVICE_ALREADY_RUNNING) || matches!(state_after, Some(ScmState::StartPending | ScmState::Running))
}

/// The daemon runner's answer when Setup holds its mark (P17.2b): the run ends
/// with a service-specific code, so Windows' restart cycle goes on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StartDeclined;

impl std::fmt::Display for StartDeclined {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Setup is working on this installation")
    }
}

impl std::error::Error for StartDeclined {}

/// What a stop that waits does at one poll (P17.2b).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopStep {
    /// Stopped.
    Done,
    /// Stopping, or a state to wait out: nothing is sent.
    Wait,
    /// Starting or running: the SCM refuses a Stop while a service starts, so
    /// the first one may have been lost; sent again.
    SendAgain,
}

/// The poll decision of a stop that waits, for the state just read. Never a
/// second Stop to a service that already answered STOP_PENDING.
pub fn stop_step(state: ScmState) -> StopStep {
    match state {
        ScmState::Stopped => StopStep::Done,
        ScmState::StartPending | ScmState::Running => StopStep::SendAgain,
        ScmState::StopPending | ScmState::Other => StopStep::Wait,
    }
}

/// A start the SCM refused: its OS error, if any, and the error to report.
#[derive(Debug)]
pub struct StartRefusal {
    pub os_error: Option<i32>,
    pub error: anyhow::Error,
}

/// How many times [`settle_start`] starts a service it sees stop again.
const SETTLE_STARTS: u32 = 2;

/// Start the service and see that it stays up (P17.2b), over an injected SCM.
///
/// A start refused because it already runs or is starting counts as started
/// ([`start_refusal_is_success`]); any other refusal is the error. Then the
/// state is read `polls` times, `pause` before each: an instance that was on
/// its way out (it saw Setup's mark and declined) shows as `Stopped`, and the
/// service is started once more and watched again. Stopped a second time: it
/// does not stay running.
pub fn settle_start(
    start: &mut dyn FnMut() -> std::result::Result<(), StartRefusal>,
    state: &mut dyn FnMut() -> Option<ScmState>,
    pause: &mut dyn FnMut(),
    polls: u32,
) -> Result<()> {
    for _ in 0..SETTLE_STARTS {
        if let Err(refused) = start() {
            if !start_refusal_is_success(refused.os_error, state()) {
                return Err(refused.error);
            }
        }
        let stopped = (0..polls).any(|_| {
            pause();
            state() == Some(ScmState::Stopped)
        });
        if !stopped {
            return Ok(());
        }
    }
    anyhow::bail!(
        "{SERVICE_NAME} does not stay running: it stopped again right after it was started. \
         See logs\\ in the installation folder and Event Viewer → Windows Logs → Application"
    )
}

/// Setup's start (P17.2b): [`settle_start`] against the SCM, watching for
/// `settle` (polled every 500 ms). `start_service` keeps the plain start.
pub fn start_service_and_settle(settle: std::time::Duration) -> Result<()> {
    #[cfg(windows)]
    return windows_impl::start_and_settle(settle);
    #[cfg(not(windows))]
    {
        let _ = settle;
        return non_windows_impl::start();
    }
}

/// `omni-ingest service restart-self` (P13.2): wait until the service has
/// stopped, up to `timeout`, and start it again.
pub fn start_service_after_stop(timeout: std::time::Duration) -> Result<()> {
    #[cfg(windows)]
    return windows_impl::start_after_stop(timeout);
    #[cfg(not(windows))]
    {
        let _ = timeout;
        anyhow::bail!("Windows services are only available on Windows")
    }
}

pub fn query_service_status() -> Result<String> {
    #[cfg(windows)]
    return windows_impl::status();
    #[cfg(not(windows))]
    return non_windows_impl::status();
}

/// Whether this process may install services (it runs as administrator).
pub fn can_install_services() -> bool {
    #[cfg(windows)]
    return windows_impl::can_install();
    #[cfg(not(windows))]
    return false;
}

/// The executable of a service's registered command line, which the SCM
/// stores whole: `"C:\Program Files\X\a.exe" run-service` → the quoted part;
/// unquoted → the longest prefix ending in `.exe` (any case) before whitespace
/// or the end, which also reads a path with spaces someone set by hand with
/// `sc`; no `.exe` at all → the whole string; empty → empty.
pub fn exe_of_service_command(command: &str) -> std::path::PathBuf {
    let s = command.trim();
    if let Some(rest) = s.strip_prefix('"') {
        return std::path::PathBuf::from(rest.split('"').next().unwrap_or(rest));
    }
    let lower = s.to_ascii_lowercase();
    let longest = lower
        .match_indices(".exe")
        .map(|(i, _)| i + 4)
        .filter(|&end| s[end..].chars().next().is_none_or(char::is_whitespace))
        .last();
    std::path::PathBuf::from(match longest {
        Some(end) => &s[..end],
        None => s,
    })
}

/// The executable in what `query_config` reports as `executable_path`, which
/// windows-service fills with the SCM's whole command line.
pub fn exe_of_service_config(executable_path: &Path) -> std::path::PathBuf {
    exe_of_service_command(&executable_path.to_string_lossy())
}

/// The executable the installed service points at (its path, without the
/// command line's arguments); `None` when the service is not installed.
pub fn installed_service_exe() -> Option<std::path::PathBuf> {
    #[cfg(windows)]
    return windows_impl::installed_exe();
    #[cfg(not(windows))]
    return None;
}

/// The account the installed service runs as (`LocalSystem` for the default);
/// `None` when it is not installed or cannot be read.
pub fn installed_service_account() -> Option<String> {
    #[cfg(windows)]
    return windows_impl::installed_account();
    #[cfg(not(windows))]
    return None;
}

/// Stop the service and wait until it has stopped (no-op when stopped).
pub fn stop_service_and_wait(timeout: std::time::Duration) -> Result<()> {
    #[cfg(windows)]
    return windows_impl::stop_and_wait(timeout);
    #[cfg(not(windows))]
    {
        let _ = timeout;
        return non_windows_impl::stop();
    }
}


#[cfg(test)]
mod restart_tests {
    use super::*;

    /// P13.2b: the helper starts the service once it has stopped; a service
    /// someone else already started again is a success, not a 3-minute wait
    /// and an error; the old, not yet stopped service is waited for.
    #[test]
    fn the_restart_helper_waits_for_the_stop_and_accepts_a_start_by_someone_else() {
        use RestartStep::*;
        use ScmState::*;
        assert_eq!(restart_step(Running, false), Wait, "the old process has not stopped yet");
        assert_eq!(restart_step(StopPending, true), Wait);
        assert_eq!(restart_step(Stopped, true), Start);
        assert_eq!(restart_step(Stopped, false), Start);
        assert_eq!(restart_step(StartPending, true), AlreadyStarted);
        assert_eq!(restart_step(Running, true), AlreadyStarted);
        assert_eq!(restart_step(StartPending, false), Wait);
    }

    /// Runs [`settle_start`] over scripted answers: one per start (`None` =
    /// accepted, `Some(os_error)` = refused), one state per read (the last one
    /// repeats). How many starts were made, and the result.
    fn settle(starts: &[Option<i32>], states: &[ScmState]) -> (usize, Result<()>) {
        let mut made = 0;
        let mut read = 0;
        let r = settle_start(
            &mut || {
                made += 1;
                match starts.get(made - 1).copied().flatten() {
                    None => Ok(()),
                    Some(code) => Err(StartRefusal { os_error: Some(code), error: anyhow::anyhow!("refused {code} (test)") }),
                }
            },
            &mut || {
                read += 1;
                Some(states[(read - 1).min(states.len() - 1)])
            },
            &mut || {},
            8,
        );
        (made, r)
    }

    /// P17.2b: Setup's start meets a service Windows is restarting, or one on
    /// its way out after it saw Setup's mark.
    #[test]
    fn setup_s_start_settles_a_service_that_runs_or_stops_once() {
        use ScmState::*;
        // Already running (a restart Windows fired) and stays up.
        let (made, r) = settle(&[Some(ERROR_SERVICE_ALREADY_RUNNING)], &[Running]);
        assert!(r.is_ok() && made == 1, "{r:?}");
        // Started, then the instance that saw the mark stops: started once more, stays up.
        let (made, r) = settle(&[None, None], &[Running, Stopped, StartPending, Running]);
        assert!(r.is_ok(), "{r:?}");
        assert_eq!(made, 2, "exactly one more start");
        // Stopped again: it does not stay running.
        let (made, r) = settle(&[None, None], &[Running, Stopped, Running, Stopped]);
        assert_eq!(made, 2);
        let e = r.unwrap_err().to_string();
        assert!(e.contains("does not stay running") && e.contains("Event Viewer"), "{e}");
        // Any other refusal is the error, with no second start.
        let (made, r) = settle(&[Some(5)], &[Stopped]);
        assert_eq!(made, 1);
        assert_eq!(r.unwrap_err().to_string(), "refused 5 (test)");
    }

    /// P17.2b: a Stop the SCM refused while the service was starting is sent
    /// again; one that answered STOP_PENDING is never sent a second.
    #[test]
    fn a_stop_that_waits_asks_again_only_while_the_service_starts_or_runs() {
        use ScmState::*;
        assert_eq!(stop_step(Stopped), StopStep::Done);
        assert_eq!(stop_step(StopPending), StopStep::Wait);
        assert_eq!(stop_step(Other), StopStep::Wait);
        assert_eq!(stop_step(StartPending), StopStep::SendAgain);
        assert_eq!(stop_step(Running), StopStep::SendAgain);
    }

    #[test]
    fn a_start_refused_because_it_already_runs_is_a_success() {
        assert!(start_refusal_is_success(Some(ERROR_SERVICE_ALREADY_RUNNING), None));
        assert!(start_refusal_is_success(Some(5), Some(ScmState::StartPending)));
        assert!(start_refusal_is_success(None, Some(ScmState::Running)));
        assert!(!start_refusal_is_success(Some(5), Some(ScmState::Stopped)), "access denied with the service stopped is a failure");
        assert!(!start_refusal_is_success(Some(1053), None));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The SCM returns the whole command line; comparing that with the install
    /// folder's exe never matched, so every upgrade re-registered the service.
    #[test]
    fn the_installed_executable_is_the_path_not_the_command_line() {
        let exe = |s: &str| exe_of_service_command(s);
        assert_eq!(exe(r"C:\OmniIngest\omni-ingest.exe run-service"), Path::new(r"C:\OmniIngest\omni-ingest.exe"));
        assert_eq!(
            exe(r#""C:\Program Files\Omni Ingest\omni-ingest.exe" run-service"#),
            Path::new(r"C:\Program Files\Omni Ingest\omni-ingest.exe")
        );
        assert_eq!(exe(r"C:\OmniIngest\omni-ingest.exe"), Path::new(r"C:\OmniIngest\omni-ingest.exe"));
        assert_eq!(exe(r#""C:\OmniIngest\omni-ingest.exe""#), Path::new(r"C:\OmniIngest\omni-ingest.exe"));
        assert_eq!(exe(""), Path::new(""));
        assert_eq!(exe("   "), Path::new(""));
    }

    /// What `installed_exe` hands on is the path, for every form the SCM stores.
    #[test]
    fn the_service_config_s_executable_path_is_read_as_the_executable() {
        for (raw, exe) in [
            (r"C:\OmniIngest\omni-ingest.exe run-service", r"C:\OmniIngest\omni-ingest.exe"),
            (r#""C:\Program Files\Omni Ingest\omni-ingest.exe" run-service"#, r"C:\Program Files\Omni Ingest\omni-ingest.exe"),
            (r"C:\OmniIngest\omni-ingest.exe", r"C:\OmniIngest\omni-ingest.exe"),
        ] {
            assert_eq!(exe_of_service_config(Path::new(raw)), Path::new(exe), "{raw}");
        }
    }

    #[test]
    fn a_hand_edited_unquoted_path_with_spaces_is_read_to_its_last_exe() {
        let exe = |s: &str| exe_of_service_command(s);
        assert_eq!(
            exe(r"C:\Program Files\Omni Ingest\omni-ingest.EXE run-service"),
            Path::new(r"C:\Program Files\Omni Ingest\omni-ingest.EXE")
        );
        assert_eq!(exe(r"C:\tools.exe dir\omni-ingest.exe run-service"), Path::new(r"C:\tools.exe dir\omni-ingest.exe"));
        // ".exe" inside a folder name is not the end of the path.
        assert_eq!(exe(r"C:\a.exed\omni-ingest.exe run-service"), Path::new(r"C:\a.exed\omni-ingest.exe"));
        // No .exe at all: the whole string.
        assert_eq!(exe(r"C:\Omni Ingest\omni-ingest run-service"), Path::new(r"C:\Omni Ingest\omni-ingest run-service"));
    }

    #[test]
    fn builtin_accounts_that_take_no_password_are_recognised() {
        // Prompting for a password for one of these and then passing an empty
        // string makes CreateService fail with a misleading "logon failure".
        for name in [
            r"NT SERVICE\OmniIngestService",
            r"nt service\omniingestservice",
            r"NT AUTHORITY\NetworkService",
            r"NT AUTHORITY\LocalService",
            "LocalSystem",
        ] {
            assert!(
                ServiceAccount::is_passwordless_builtin(name),
                "{name} should not be prompted for a password"
            );
        }

        for name in [r"NEWSROOM\svc_omni", r".\omniservice", "svc_omni@example.org"] {
            assert!(
                !ServiceAccount::is_passwordless_builtin(name),
                "{name} is a real account and does need a password"
            );
        }
    }

    /// P2.15: SCM's Stop reaches the handler on `main`'s thread, inside the
    /// `#[tokio::main]` runtime. Blocking there panicked and aborted the
    /// process mid-stop (os error 109, no shutdown logged).
    #[cfg(windows)]
    #[tokio::test]
    async fn a_stop_inside_a_runtime_neither_panics_nor_blocks_and_reaches_the_daemon() {
        use windows_service::service::ServiceControl;
        use windows_service::service_control_handler::ServiceControlHandlerResult;
        let (tx, mut rx) = tokio::sync::mpsc::channel::<()>(1);
        let stop = std::sync::atomic::AtomicBool::new(false);
        for c in [ServiceControl::Stop, ServiceControl::Shutdown, ServiceControl::Preshutdown, ServiceControl::Stop] {
            // The channel holds one: the second and third find it full and
            // must return at once rather than wait for the daemon.
            assert!(matches!(windows_impl::on_control(c, &tx, &stop), ServiceControlHandlerResult::NoError));
        }
        assert!(rx.try_recv().is_ok(), "the stop request reaches the daemon");
        assert!(matches!(
            windows_impl::on_control(ServiceControl::Interrogate, &tx, &stop),
            ServiceControlHandlerResult::NoError
        ));
        // A daemon that already returned (receiver gone) is no reason to panic either.
        drop(rx);
        assert!(matches!(windows_impl::on_control(ServiceControl::Stop, &tx, &stop), ServiceControlHandlerResult::NoError));
    }

    /// P17.2: a Stop or Shutdown marks the stop as asked for, before the daemon
    /// can receive it, so a daemon error after an administrator's Stop (or an
    /// upgrade's) never makes Windows restart the service. Nothing else does.
    #[cfg(windows)]
    #[test]
    fn a_stop_or_shutdown_marks_the_stop_as_asked_for_before_the_daemon_sees_it() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use windows_service::service::ServiceControl;
        use windows_service::service_control_handler::ServiceControlHandlerResult;

        // Preshutdown: Windows restarting or shutting down (P17.10).
        for c in [ServiceControl::Stop, ServiceControl::Shutdown, ServiceControl::Preshutdown] {
            let (tx, mut rx) = tokio::sync::mpsc::channel::<()>(1);
            let stop = AtomicBool::new(false);
            let r = windows_impl::on_control(c, &tx, &stop);
            assert!(matches!(r, ServiceControlHandlerResult::NoError), "{c:?} is answered NoError");
            assert!(rx.try_recv().is_ok(), "{c:?} reaches the daemon");
            assert!(stop.load(Ordering::SeqCst), "{c:?} is marked as asked for by the time the daemon receives it");
        }

        for c in [ServiceControl::Interrogate, ServiceControl::Pause] {
            let (tx, mut rx) = tokio::sync::mpsc::channel::<()>(1);
            let stop = AtomicBool::new(false);
            let r = windows_impl::on_control(c, &tx, &stop);
            assert!(!stop.load(Ordering::SeqCst), "{c:?} is not a stop");
            assert!(rx.try_recv().is_err(), "{c:?} does not reach the daemon");
            if c == ServiceControl::Pause {
                assert!(matches!(r, ServiceControlHandlerResult::NotImplemented));
            }
        }
    }

    /// P2.15: restart-on-failure was refused at install (access denied shown
    /// only as "IO error in winapi call") because the handle lacked START.
    #[cfg(windows)]
    #[test]
    fn the_install_handle_may_set_restart_failure_actions() {
        use windows_service::service::ServiceAccess;
        assert!(windows_impl::INSTALL_ACCESS.contains(ServiceAccess::CHANGE_CONFIG));
        assert!(windows_impl::INSTALL_ACCESS.contains(ServiceAccess::START));
        assert!(windows_impl::STOP_WAIT_HINT.as_secs() >= 50, "covers the 25 s delivery wait plus the 20 s runtime shutdown");
        // P17.10: a Windows restart waits at least as long as a Stop, and the
        // value fits the u32 milliseconds windows-service panics beyond.
        assert!(PRESHUTDOWN_TIMEOUT >= windows_impl::STOP_WAIT_HINT, "a restart waits as long as a Stop");
        assert!(PRESHUTDOWN_TIMEOUT.as_millis() <= u32::MAX as u128);
    }

    /// P17.10: Windows restarting (Preshutdown) is a stop like an
    /// administrator's, so the handler reports STOP_PENDING for it.
    #[cfg(windows)]
    #[test]
    fn a_windows_restart_is_a_stop_the_service_reports_as_pending() {
        use windows_service::service::ServiceControl;
        for c in [ServiceControl::Stop, ServiceControl::Shutdown, ServiceControl::Preshutdown] {
            assert!(windows_impl::is_stop(c), "{c:?} is a stop");
        }
        for c in [ServiceControl::Interrogate, ServiceControl::Pause, ServiceControl::Continue, ServiceControl::ParamChange] {
            assert!(!windows_impl::is_stop(c), "{c:?} is not a stop");
        }
    }

    /// P17.10: the running service takes PRESHUTDOWN, so Windows waits for its
    /// stop at a restart; never SHUTDOWN as well (mutually exclusive, and
    /// windows-service frees the handler after the first stop control).
    #[cfg(windows)]
    #[test]
    fn the_running_service_accepts_stop_and_preshutdown_not_shutdown() {
        use windows_service::service::{ServiceControlAccept, ServiceExitCode, ServiceState};
        let s = windows_impl::running_status();
        assert_eq!(s.current_state, ServiceState::Running);
        assert_eq!(s.controls_accepted, ServiceControlAccept::STOP | ServiceControlAccept::PRESHUTDOWN);
        assert!(!s.controls_accepted.contains(ServiceControlAccept::SHUTDOWN));
        assert_eq!(s.exit_code, ServiceExitCode::Win32(0));
    }

    /// P17.2: a daemon that fails on its own reports a non-zero exit code, the
    /// only thing that makes Windows run the restart actions; one that fails
    /// after an administrator's Stop (or an upgrade's) must not be restarted.
    #[cfg(windows)]
    #[test]
    fn a_daemon_failure_ends_the_service_with_an_error_unless_a_stop_was_asked_for() {
        use crate::eventlog::EventLevel;
        use windows_service::service::ServiceExitCode;
        let failed = || -> Result<()> { Err(anyhow::anyhow!("config.json cannot be used: test-only reason")) };

        let e = windows_impl::ending(&failed(), false);
        assert_eq!(e.exit_code, ServiceExitCode::ServiceSpecific(1), "a failure nobody asked for is restarted by Windows");
        assert_eq!(e.level, EventLevel::Error);
        assert!(e.message.contains("config.json cannot be used: test-only reason"), "{}", e.message);
        assert!(e.message.contains(SERVICE_DISPLAY_NAME), "{}", e.message);

        let e = windows_impl::ending(&failed(), true);
        assert_eq!(e.exit_code, ServiceExitCode::Win32(0), "an administrator's Stop is never answered by a restart");
        assert_eq!(e.level, EventLevel::Error);
        assert!(e.message.contains("test-only reason"), "{}", e.message);

        // P17.2b: declined for Setup: Info, and a non-zero code so Windows keeps
        // trying; after a Stop, a clean end like any other.
        let declined = || -> Result<()> { Err(anyhow::Error::new(StartDeclined)) };
        let e = windows_impl::ending(&declined(), false);
        assert_eq!(e.exit_code, ServiceExitCode::ServiceSpecific(2), "Windows' restart cycle goes on");
        assert_eq!(e.level, EventLevel::Info);
        assert!(e.message.contains("did not start: Setup is working on this installation"), "{}", e.message);
        assert!(!e.message.contains("stopped after an error"), "{}", e.message);
        assert_eq!(windows_impl::ending(&declined(), true).exit_code, ServiceExitCode::Win32(0));
        // A real failure that merely mentions Setup is still a failure.
        let e = windows_impl::ending(&Err(anyhow::anyhow!("Setup is working on this installation")), false);
        assert_eq!(e.exit_code, ServiceExitCode::ServiceSpecific(1));

        for stop in [false, true] {
            let e = windows_impl::ending(&Ok(()), stop);
            assert_eq!(e.exit_code, ServiceExitCode::Win32(0));
            assert_eq!(e.level, EventLevel::Info);
            assert_eq!(e.message, format!("{SERVICE_DISPLAY_NAME} stopped."));
        }
    }

    #[cfg(windows)]
    #[test]
    fn the_stopped_status_carries_the_exit_code_and_accepts_no_controls() {
        use windows_service::service::{ServiceControlAccept, ServiceExitCode, ServiceState};
        for code in [ServiceExitCode::Win32(0), ServiceExitCode::ServiceSpecific(1)] {
            let s = windows_impl::stopped_status(code);
            assert_eq!(s.current_state, ServiceState::Stopped);
            assert_eq!(s.controls_accepted, ServiceControlAccept::empty());
            assert_eq!(s.exit_code, code);
        }
    }

    /// P13.1b2 B1: a change always names the account and a password, never
    /// windows-service's "no change", which would keep the old account (for
    /// LocalSystem) or the old password (for a new account).
    #[test]
    fn an_account_change_always_names_the_account_and_a_password() {
        let system = account_change(None);
        assert_eq!((system.account_name.as_str(), system.password()), ("LocalSystem", ""));
        let virt = ServiceAccount { name: DEFAULT_SERVICE_ACCOUNT.into(), password: None };
        let c = account_change(Some(&virt));
        assert_eq!((c.account_name.as_str(), c.password()), (DEFAULT_SERVICE_ACCOUNT, ""));
        let named = ServiceAccount::with_password(r"NEWSROOM\svc_test", "Tr0ub4dor-test-only");
        let c = account_change(Some(&named));
        assert_eq!((c.account_name.as_str(), c.password()), (r"NEWSROOM\svc_test", "Tr0ub4dor-test-only"));
        for shown in [format!("{c:?}"), format!("{named:?}")] {
            assert!(!shown.contains("Tr0ub4dor-test-only"), "{shown}");
            assert!(shown.contains("<hidden>") && shown.contains(r"NEWSROOM\\svc_test"), "{shown}");
        }
    }

    /// What reaches `ChangeServiceConfigW`: the install's command line and
    /// settings, and both account values present.
    #[cfg(windows)]
    #[test]
    fn the_change_sends_the_install_s_settings_and_never_none_for_the_account() {
        use windows_service::service::{ServiceErrorControl, ServiceStartType, ServiceType};
        let exe = Path::new(r"C:\OmniTest\omni-ingest.exe");
        let named = ServiceAccount::with_password(r"NEWSROOM\svc_test", "Tr0ub4dor-test-only");
        let virt = ServiceAccount { name: DEFAULT_SERVICE_ACCOUNT.into(), password: None };
        for (account, name, password) in [
            (None, "LocalSystem", ""),
            (Some(&virt), DEFAULT_SERVICE_ACCOUNT, ""),
            (Some(&named), r"NEWSROOM\svc_test", "Tr0ub4dor-test-only"),
        ] {
            let info = windows_impl::change_info(exe, account);
            assert_eq!(info.account_name.as_deref(), Some(std::ffi::OsStr::new(name)));
            assert_eq!(info.account_password.as_deref(), Some(std::ffi::OsStr::new(password)));
            assert_eq!(info.name, SERVICE_NAME);
            assert_eq!(info.display_name, SERVICE_DISPLAY_NAME);
            assert_eq!(info.service_type, ServiceType::OWN_PROCESS);
            assert_eq!(info.start_type, ServiceStartType::AutoStart);
            assert_eq!(info.error_control, ServiceErrorControl::Normal);
            assert_eq!(info.executable_path, exe);
            assert_eq!(info.launch_arguments, ["run-service"]);
        }
    }

    #[test]
    fn a_mapped_drive_letter_counts_as_a_network_watchfolder() {
        use omni_core::paths::{DriveKind, DriveLookup};
        struct Mapped;
        impl DriveLookup for Mapped {
            fn drive_kind(&self, l: char) -> DriveKind {
                if l == 'Z' { DriveKind::Remote } else { DriveKind::Other }
            }
            fn connection(&self, _: char) -> Option<String> {
                Some(r"\\nas\ingest".into())
            }
            fn persistent_mapping(&self, _: char) -> Option<String> {
                None
            }
        }
        assert!(needs_network_identity_with(r"Z:\watch", &Mapped));
        assert!(!needs_network_identity_with(r"D:\watch", &Mapped));
    }

    #[test]
    fn a_unc_watchfolder_is_what_makes_localsystem_wrong() {
        // LocalSystem authenticates to SMB as the computer account, which a
        // file server usually refuses -- so delivery fails at the last step,
        // after a correct MXF has already been produced (defect W-13).
        assert!(needs_network_identity(r"\\dalet\ingest"));
        assert!(needs_network_identity(r"//dalet/ingest"));
        assert!(!needs_network_identity(r"D:\watchfolder"));
        assert!(!needs_network_identity("watchfolder"));
    }

    #[test]
    fn the_default_account_is_the_virtual_account_named_after_the_service() {
        assert_eq!(DEFAULT_SERVICE_ACCOUNT, format!("NT SERVICE\\{SERVICE_NAME}"));
    }

    #[test]
    fn no_account_means_the_virtual_account_and_localsystem_is_the_opt_out() {
        let virt = AccountChoice::Passwordless(DEFAULT_SERVICE_ACCOUNT.to_string());
        assert_eq!(default_or_given(None), virt);
        assert_eq!(default_or_given(Some("  ")), virt);
        for s in ["LocalSystem", "localsystem", "NT AUTHORITY\\SYSTEM", "nt authority\\localsystem"] {
            assert_eq!(default_or_given(Some(s)), AccountChoice::LocalSystem, "{s}");
        }
        assert_eq!(default_or_given(Some("DOMAIN\\svc")), AccountChoice::NeedsPassword("DOMAIN\\svc".into()));
        assert_eq!(
            default_or_given(Some("NT SERVICE\\Other")),
            AccountChoice::Passwordless("NT SERVICE\\Other".into())
        );
    }

    #[test]
    fn the_share_warning_covers_every_computer_identity_but_not_a_user_account() {
        let unc = r"\\dalet\ingest";
        assert!(network_share_warning_applies(unc, &default_or_given(None)));
        assert!(network_share_warning_applies(unc, &default_or_given(Some("LocalSystem"))));
        assert!(!network_share_warning_applies(unc, &default_or_given(Some("DOMAIN\\svc"))));
        assert!(!network_share_warning_applies(r"D:\watchfolder", &default_or_given(None)));
        assert!(!network_share_warning_applies(r"D:\watchfolder", &default_or_given(Some("LocalSystem"))));
    }
}

/// True when the watchfolder is on another machine, so the service needs an
/// identity the file server will accept.
pub fn needs_network_identity(watchfolder: &str) -> bool {
    needs_network_identity_with(watchfolder, &omni_core::paths::SystemDrives)
}

/// `needs_network_identity` with the drive lookup injected. A mapped drive
/// letter counts: it is refused at install, but the account warning must not
/// depend on that.
pub fn needs_network_identity_with(watchfolder: &str, drives: &dyn omni_core::paths::DriveLookup) -> bool {
    let w = watchfolder.trim();
    w.starts_with(r"\\") || w.starts_with("//") || omni_core::paths::is_mapped_drive_with(w, drives)
}
