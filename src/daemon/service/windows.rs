use std::{
    ffi::OsString,
    fs, io,
    os::windows::io::AsRawHandle,
    path::Path,
    sync::{Mutex, OnceLock},
    time::Duration,
};

use windows_service::{
    define_windows_service,
    service::{
        ServiceControl, ServiceControlAccept, ServiceExitCode, ServiceState, ServiceStatus,
        ServiceType,
    },
    service_control_handler::{self, ServiceControlHandlerResult, ServiceStatusHandle},
    service_dispatcher,
};
use windows_sys::Win32::System::{
    Console::{STD_ERROR_HANDLE, STD_OUTPUT_HANDLE, SetStdHandle},
    Threading::{BELOW_NORMAL_PRIORITY_CLASS, GetCurrentProcess, SetPriorityClass},
};

use super::{RunResult, Shutdown};

type Run = Box<dyn FnOnce(Shutdown) -> RunResult + Send>;
static START: OnceLock<Mutex<Option<(String, Run)>>> = OnceLock::new();

define_windows_service!(entry, service_main);

pub(super) fn dispatch(
    name: String,
    run: impl FnOnce(Shutdown) -> RunResult + Send + 'static,
) -> RunResult {
    START
        .set(Mutex::new(Some((name.clone(), Box::new(run)))))
        .map_err(|_| "SCM dispatcher is already initialized")?;
    service_dispatcher::start(name, entry)?;
    Ok(())
}

fn service_main(_: Vec<OsString>) {
    let (name, run) = START.get().unwrap().lock().unwrap().take().unwrap();
    let mut shutdown = Shutdown::default();
    let signal = shutdown.clone();
    let Ok(handle) = service_control_handler::register(&name, move |control| match control {
        ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
        ServiceControl::Stop | ServiceControl::Shutdown => {
            signal.request();
            ServiceControlHandlerResult::NoError
        }
        _ => ServiceControlHandlerResult::NotImplemented,
    }) else {
        return;
    };
    shutdown.status = Some(handle);
    let result = status(handle, ServiceState::StartPending, 0)
        .map_err(Into::into)
        .and_then(|()| run(shutdown));
    if let Err(error) = &result {
        eprintln!("zdirstat SCM service {name} failed: {error}");
    }
    let _ = status(handle, ServiceState::Stopped, u32::from(result.is_err()));
}

pub(super) fn running(handle: ServiceStatusHandle) -> windows_service::Result<()> {
    status(handle, ServiceState::Running, 0)
}

pub(super) fn stopping(handle: ServiceStatusHandle) -> windows_service::Result<()> {
    status(handle, ServiceState::StopPending, 0)
}

fn status(
    handle: ServiceStatusHandle,
    state: ServiceState,
    code: u32,
) -> windows_service::Result<()> {
    let pending = matches!(
        state,
        ServiceState::StartPending | ServiceState::StopPending
    );
    handle.set_service_status(ServiceStatus {
        service_type: ServiceType::OWN_PROCESS,
        current_state: state,
        controls_accepted: if state == ServiceState::Running {
            ServiceControlAccept::STOP | ServiceControlAccept::SHUTDOWN
        } else {
            ServiceControlAccept::empty()
        },
        exit_code: ServiceExitCode::Win32(code),
        checkpoint: u32::from(pending),
        wait_hint: if pending {
            Duration::from_secs(30)
        } else {
            Duration::ZERO
        },
        process_id: None,
    })
}

pub(super) fn redirect_logs(directory: &Path) -> io::Result<fs::File> {
    fs::create_dir_all(directory)?;
    let file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(directory.join(format!("service.{}.log", std::process::id())))?;
    // The returned file owns the handle for the duration of the managed run.
    // GetCurrentProcess returns a pseudo-handle that must not be closed.
    unsafe {
        if SetStdHandle(STD_ERROR_HANDLE, file.as_raw_handle()) == 0
            || SetStdHandle(STD_OUTPUT_HANDLE, file.as_raw_handle()) == 0
            || SetPriorityClass(GetCurrentProcess(), BELOW_NORMAL_PRIORITY_CLASS) == 0
        {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(file)
}
