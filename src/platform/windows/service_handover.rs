//! Temporary SCM handover. No service installation/deletion, configuration
//! changes, shell commands or process termination are used here.
use serde::{Deserialize, Serialize};
use std::{
    ffi::OsStr,
    io::{self, BufRead, Write},
    os::windows::ffi::OsStrExt,
    path::{Path, PathBuf},
    ptr::null_mut,
    thread,
    time::{Duration, Instant},
};
use winapi::{
    shared::{
        ntdef::HANDLE,
        winerror::{ERROR_ALREADY_EXISTS, ERROR_FILE_NOT_FOUND, WAIT_TIMEOUT},
    },
    um::{
        handleapi::CloseHandle,
        namedpipeapi::WaitNamedPipeW,
        processthreadsapi::OpenProcess,
        synchapi::{CreateMutexW, OpenMutexW, ReleaseMutex, WaitForSingleObject},
        winbase::{QueryFullProcessImageNameW, INFINITE, WAIT_ABANDONED, WAIT_OBJECT_0},
        winnt::{PROCESS_QUERY_LIMITED_INFORMATION, SYNCHRONIZE},
    },
};
use windows_service::{
    service::{Service, ServiceAccess, ServiceState},
    service_manager::{ServiceManager, ServiceManagerAccess},
};

const TRANSITION_TIMEOUT: Duration = Duration::from_secs(30);

fn error(e: impl std::fmt::Display) -> io::Error {
    io::Error::other(e.to_string())
}
fn wide(s: impl AsRef<OsStr>) -> Vec<u16> {
    s.as_ref().encode_wide().chain(Some(0)).collect()
}
struct Handle(HANDLE);
impl Drop for Handle {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.0);
        }
    }
}

fn lease_name(app: &str) -> String {
    format!("Global\\{app}Mini.ServiceHandover")
}

/// Kept by the user-facing host from process entry through shutdown. The
/// recovery child has its own lease, which can outlive the host.
pub struct MiniInstance {
    _handle: Handle,
}

impl MiniInstance {
    pub fn try_acquire() -> io::Result<Option<Self>> {
        Self::try_acquire_named(r"Global\MDeskMini.PrimaryHost")
    }

    fn try_acquire_named(name: &str) -> io::Result<Option<Self>> {
        let name = wide(name);
        let raw = unsafe { CreateMutexW(null_mut(), 0, name.as_ptr()) };
        let status = io::Error::last_os_error();
        if raw.is_null() {
            return Err(status);
        }
        let handle = Handle(raw);
        if status.raw_os_error() == Some(ERROR_ALREADY_EXISTS as i32) {
            return Ok(None);
        }
        Ok(Some(Self { _handle: handle }))
    }
}

/// New installed clients wait while Mini owns the handover instead of launching
/// another host with the same peer ID during the service's intentional downtime.
pub fn handover_active(app: &str) -> bool {
    let handle = unsafe { OpenMutexW(SYNCHRONIZE, 0, wide(lease_name(app)).as_ptr()) };
    if handle.is_null() {
        return io::Error::last_os_error().raw_os_error() != Some(ERROR_FILE_NOT_FOUND as i32);
    }
    let _handle = Handle(handle);
    true
}

struct Lease(Handle);
impl Lease {
    fn acquire(app: &str) -> io::Result<Self> {
        let handle = unsafe { CreateMutexW(null_mut(), 0, wide(lease_name(app)).as_ptr()) };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        let handle = Handle(handle);
        match unsafe { WaitForSingleObject(handle.0, 0) } {
            WAIT_OBJECT_0 | WAIT_ABANDONED => Ok(Self(handle)),
            _ => Err(error(
                "다른 Mini가 실행 중이거나 이전 서비스를 복구하고 있습니다.",
            )),
        }
    }
}
impl Drop for Lease {
    fn drop(&mut self) {
        unsafe {
            ReleaseMutex(self.0 .0);
        }
    }
}

fn open_service(app: &str, control: bool) -> io::Result<Option<Service>> {
    let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
        .map_err(error)?;
    let access = ServiceAccess::QUERY_CONFIG
        | ServiceAccess::QUERY_STATUS
        | if control {
            ServiceAccess::STOP | ServiceAccess::START
        } else {
            ServiceAccess::empty()
        };
    match manager.open_service(app, access) {
        Ok(service) => Ok(Some(service)),
        Err(windows_service::Error::Winapi(e)) if e.raw_os_error() == Some(1060) => Ok(None),
        Err(e) => Err(error(e)),
    }
}

// QueryServiceConfig returns the entire binary command line, not just a path.
// Accept the exact product service form; never execute or shell-parse it.
pub fn service_executable(command: &Path, app: &str) -> io::Result<PathBuf> {
    let command = command
        .to_str()
        .ok_or_else(|| error("Invalid service command"))?;
    let executable = command
        .trim()
        .strip_suffix(" --service")
        .ok_or_else(|| error("Unexpected installed service command"))?
        .trim();
    let executable = if executable.starts_with('"') && executable.ends_with('"') {
        &executable[1..executable.len() - 1]
    } else {
        executable
    };
    let path = PathBuf::from(executable);
    if executable.contains('"')
        || !path.is_absolute()
        || !path.file_name().is_some_and(|name| {
            name.to_string_lossy()
                .eq_ignore_ascii_case(&format!("{app}.exe"))
        })
    {
        return Err(error("Unexpected installed service executable"));
    }
    Ok(path)
}

/// SCM has one architecture-independent service database (unlike uninstall keys).
pub fn installed_executable(app: &str) -> io::Result<Option<PathBuf>> {
    open_service(app, false)?
        .map(|service| {
            service_executable(&service.query_config().map_err(error)?.executable_path, app)?
                .canonicalize()
        })
        .transpose()
}

fn parent_process(pid: u32) -> io::Result<Handle> {
    let handle = unsafe { OpenProcess(SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        return Err(io::Error::last_os_error());
    }
    let handle = Handle(handle);
    let mut name = vec![0u16; 32768];
    let mut len = name.len() as u32;
    if unsafe { QueryFullProcessImageNameW(handle.0, 0, name.as_mut_ptr(), &mut len) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let parent = PathBuf::from(String::from_utf16_lossy(&name[..len as usize])).canonicalize()?;
    if !parent
        .to_string_lossy()
        .eq_ignore_ascii_case(&std::env::current_exe()?.canonicalize()?.to_string_lossy())
    {
        return Err(error("Recovery parent is not this Mini executable"));
    }
    Ok(handle) // Hold the process object throughout; PID reuse cannot fool recovery.
}

fn parent_alive(parent: &Handle) -> bool {
    unsafe { WaitForSingleObject(parent.0, 0) == WAIT_TIMEOUT }
}

fn wait_state(service: &Service, target: ServiceState) -> io::Result<()> {
    let start = Instant::now();
    while service.query_status().map_err(error)?.current_state != target {
        if start.elapsed() >= TRANSITION_TIMEOUT {
            return Err(error("Windows 서비스 상태 전환 시간이 초과되었습니다."));
        }
        thread::sleep(Duration::from_millis(100));
    }
    Ok(())
}

pub fn pipe_absent(app: &str) -> io::Result<bool> {
    let pipe = wide(format!("\\\\.\\pipe\\{app}\\query"));
    if unsafe { WaitNamedPipeW(pipe.as_ptr(), 1) } != 0 {
        return Ok(false);
    }
    match io::Error::last_os_error().raw_os_error() {
        Some(2) | Some(3) => Ok(true),
        Some(121) | Some(231) => Ok(false),
        _ => Err(io::Error::last_os_error()),
    }
}

fn wait_host_exit(app: &str, parent: &Handle) -> io::Result<()> {
    let start = Instant::now();
    while !pipe_absent(app)? {
        if !parent_alive(parent) {
            return Err(error("Mini exited during handover"));
        }
        if start.elapsed() >= TRANSITION_TIMEOUT {
            return Err(error("설치된 MDesk의 원격 호스트가 종료되지 않았습니다. MDesk 창을 닫고 다시 실행해 주세요."));
        }
        thread::sleep(Duration::from_millis(100));
    }
    Ok(())
}

#[derive(Serialize, Deserialize)]
pub struct GuardInfo {
    pub installed: bool,
    pub running: bool,
}

fn announce(line: &str) -> io::Result<()> {
    let mut output = io::stdout().lock();
    writeln!(output, "{line}")?;
    output.flush()
}

fn originally_running(state: ServiceState) -> io::Result<bool> {
    match state {
        ServiceState::Running => Ok(true),
        ServiceState::Stopped => Ok(false),
        _ => Err(error(
            "MDesk 서비스가 시작/종료 중입니다. 잠시 후 다시 실행해 주세요.",
        )),
    }
}

fn restore(service: &Service, original_command: &Path) -> io::Result<()> {
    // Do not start a replacement service installed during this session.
    if service.query_config().map_err(error)?.executable_path != original_command {
        return Err(error(
            "MDesk 서비스 경로가 변경되어 자동 복구를 중단했습니다.",
        ));
    }
    if service.query_status().map_err(error)?.current_state == ServiceState::StopPending {
        wait_state(service, ServiceState::Stopped)?;
    }
    match service.query_status().map_err(error)?.current_state {
        ServiceState::Running => Ok(()),
        ServiceState::StartPending => wait_state(service, ServiceState::Running),
        ServiceState::Stopped => {
            service.start::<&str>(&[]).map_err(error)?;
            wait_state(service, ServiceState::Running)
        }
        _ => Err(error("MDesk 서비스를 자동 복구할 수 없는 상태입니다.")),
    }
}

trait ServiceControl {
    fn running(&self) -> io::Result<bool>;
    fn stop_and_wait(&self) -> io::Result<()>;
    fn restore(&self) -> io::Result<()>;
}

struct InstalledService<'a> {
    service: &'a Service,
    command: &'a Path,
}
impl ServiceControl for InstalledService<'_> {
    fn running(&self) -> io::Result<bool> {
        originally_running(self.service.query_status().map_err(error)?.current_state)
    }
    fn stop_and_wait(&self) -> io::Result<()> {
        self.service.stop().map_err(error)?;
        wait_state(self.service, ServiceState::Stopped)
    }
    fn restore(&self) -> io::Result<()> {
        restore(self.service, self.command)
    }
}

fn with_service_paused<S: ServiceControl>(
    service: Option<&S>,
    running: bool,
    host: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    let mut restore_needed = false;
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if let Some(service) = service {
            if service.running()? != running {
                return Err(error(
                    "MDesk 서비스 상태가 변경되었습니다. 다시 실행해 주세요.",
                ));
            }
            if running {
                restore_needed = true; // Before STOP: ambiguous failures also recover.
                service.stop_and_wait()?;
            }
        }
        host()
    }));
    if restore_needed {
        service.unwrap().restore()?;
    }
    match result {
        Ok(result) => result,
        Err(panic) => std::panic::resume_unwind(panic),
    }
}

/// Separate copy of the local Mini executable, not a model/worker. It is started
/// before STOP, survives Mini's process::exit/crash, and restores only a service
/// that was running when this handover began. Never kill this process on Drop.
pub fn run_guard(pid: u32, app: &str) -> io::Result<()> {
    if app.is_empty()
        || app.len() > 64
        || !app
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(error("Invalid service name"));
    }
    let parent = parent_process(pid)?;
    let _lease = Lease::acquire(app)?;
    let service = open_service(app, true)?;
    let command = service
        .as_ref()
        .map(|s| s.query_config().map(|c| c.executable_path).map_err(error))
        .transpose()?;
    if let Some(command) = &command {
        service_executable(command, app)?.canonicalize()?;
    }
    let running = service
        .as_ref()
        .map(|s| originally_running(s.query_status().map_err(error)?.current_state))
        .transpose()?
        .unwrap_or(false);
    announce(
        &serde_json::to_string(&GuardInfo {
            installed: service.is_some(),
            running,
        })
        .map_err(error)?,
    )?;
    let mut request = String::new();
    io::stdin().lock().read_line(&mut request)?;
    if request.trim() != "TAKE_OVER" || !parent_alive(&parent) {
        return Ok(());
    }
    let service = service.as_ref().map(|service| InstalledService {
        service,
        command: command.as_ref().unwrap(),
    });
    with_service_paused(service.as_ref(), running, || {
        wait_host_exit(app, &parent)?;
        if !parent_alive(&parent) {
            return Err(error("Mini exited during handover"));
        }
        announce("READY")?;
        if unsafe { WaitForSingleObject(parent.0, INFINITE) } != WAIT_OBJECT_0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};
    struct FakeService {
        running: Cell<bool>,
        stop_fails: bool,
        events: RefCell<Vec<&'static str>>,
    }
    impl FakeService {
        fn new(running: bool, stop_fails: bool) -> Self {
            Self {
                running: Cell::new(running),
                stop_fails,
                events: RefCell::new(vec![]),
            }
        }
    }
    impl ServiceControl for FakeService {
        fn running(&self) -> io::Result<bool> {
            Ok(self.running.get())
        }
        fn stop_and_wait(&self) -> io::Result<()> {
            self.events.borrow_mut().push("stop");
            self.running.set(false);
            if self.stop_fails {
                Err(error("ambiguous stop failure"))
            } else {
                Ok(())
            }
        }
        fn restore(&self) -> io::Result<()> {
            self.events.borrow_mut().push("restore");
            self.running.set(true);
            Ok(())
        }
    }
    #[test]
    fn restores_after_normal_exit_startup_error_and_ambiguous_stop() {
        for (stop_fails, host_fails) in [(false, false), (false, true), (true, false)] {
            let service = FakeService::new(true, stop_fails);
            let result = with_service_paused(Some(&service), true, || {
                assert!(
                    !service.running.get(),
                    "never host before service stop completed"
                );
                service.events.borrow_mut().push("host");
                if host_fails {
                    Err(error("host startup failed"))
                } else {
                    Ok(())
                }
            });
            assert_eq!(result.is_err(), stop_fails || host_fails);
            assert!(service.running.get());
            assert_eq!(
                *service.events.borrow(),
                if stop_fails {
                    vec!["stop", "restore"]
                } else {
                    vec!["stop", "host", "restore"]
                }
            );
        }
    }
    #[test]
    fn preserves_stopped_absent_and_externally_changed_services() {
        let stopped = FakeService::new(false, false);
        with_service_paused(Some(&stopped), false, || Ok(())).unwrap();
        assert!(!stopped.running.get());
        assert!(stopped.events.borrow().is_empty());
        assert!(with_service_paused(Some(&stopped), true, || panic!("must not host")).is_err());
        assert!(stopped.events.borrow().is_empty());
        with_service_paused::<FakeService>(None, false, || Ok(())).unwrap();
    }
    #[test]
    fn restores_even_when_guard_host_callback_panics() {
        let service = FakeService::new(true, false);
        assert!(
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| with_service_paused(
                Some(&service),
                true,
                || panic!("simulated panic")
            )))
            .is_err()
        );
        assert!(service.running.get());
        assert_eq!(*service.events.borrow(), vec!["stop", "restore"]);
    }

    #[test]
    fn primary_instance_rejects_a_second_process_before_handover_and_allows_relaunch() {
        const CHILD: &str = "MDESK_MINI_TEST_PRIMARY_MUTEX";
        if let Ok(name) = std::env::var(CHILD) {
            assert!(MiniInstance::try_acquire_named(&name).unwrap().is_none());
            return;
        }
        let app = format!("MiniInstanceTest{}", std::process::id());
        let name = format!(r"Local\{app}.PrimaryHost");
        let first = MiniInstance::try_acquire_named(&name).unwrap().unwrap();
        assert!(!handover_active(&app));
        let duplicate = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("primary_instance_rejects_a_second_process_before_handover_and_allows_relaunch")
            .env(CHILD, &name)
            .output()
            .unwrap();
        assert!(duplicate.status.success(), "{}", String::from_utf8_lossy(&duplicate.stdout));
        let _recovery_lease = Lease::acquire(&app).unwrap();
        drop(first);
        assert!(MiniInstance::try_acquire_named(&name).unwrap().is_some());
    }

    #[test]
    fn exclusive_lease_and_pipe_probe_use_only_an_isolated_namespace() {
        let app = format!("MiniLeaseTest{}", std::process::id());
        assert!(!handover_active(&app));
        assert!(pipe_absent(&app).unwrap());
        let lease = Lease::acquire(&app).unwrap();
        assert!(handover_active(&app));
        let other = app.clone();
        assert!(thread::spawn(move || Lease::acquire(&other).is_err())
            .join()
            .unwrap());
        drop(lease);
        assert!(!handover_active(&app));
    }
    #[test]
    fn accepts_both_architectures_and_spaces_without_shell_execution() {
        for folder in [
            r"C:\Program Files\MDesk",
            r"C:\Program Files (x86)\MDesk",
            r"D:\원격 앱",
        ] {
            let command = format!("\"{folder}\\MDesk.exe\" --service");
            assert_eq!(
                service_executable(Path::new(&command), "MDesk").unwrap(),
                PathBuf::from(format!(r"{folder}\MDesk.exe"))
            );
        }
    }
    #[test]
    fn rejects_unrelated_or_ambiguous_service_commands() {
        for command in [
            r"cmd.exe /c MDesk.exe --service",
            r"MDesk.exe --service",
            r"C:\MDesk.exe --server",
            r"C:\Other.exe --service",
            r"C:\MDesk.exe --service & calc",
        ] {
            assert!(
                service_executable(Path::new(command), "MDesk").is_err(),
                "{command}"
            );
        }
    }
    #[test]
    fn only_a_running_service_is_restored() {
        assert!(originally_running(ServiceState::Running).unwrap());
        assert!(!originally_running(ServiceState::Stopped).unwrap());
        for state in [
            ServiceState::StartPending,
            ServiceState::StopPending,
            ServiceState::Paused,
        ] {
            assert!(originally_running(state).is_err());
        }
    }
}
