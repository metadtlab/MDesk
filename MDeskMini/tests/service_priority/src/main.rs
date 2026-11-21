// Small native harness: exercises the production guardian without the desktop
// engine or any installed MDesk service. The PowerShell driver uses random names.
#[path = "../../../../src/platform/windows/service_handover.rs"]
mod service_handover;
windows_service::define_windows_service!(ffi_service_main, test_service_main);
fn test_service_main(_: Vec<std::ffi::OsString>) {
    use windows_service::{
        service::*,
        service_control_handler::{self, ServiceControlHandlerResult},
    };
    let app = std::env::current_exe()
        .unwrap()
        .file_stem()
        .unwrap()
        .to_string_lossy()
        .to_string();
    assert!(app.starts_with("MiniSmokeTest"));
    let (send, receive) = std::sync::mpsc::channel();
    let status = service_control_handler::register(&app, move |control| match control {
        ServiceControl::Stop => {
            let _ = send.send(());
            ServiceControlHandlerResult::NoError
        }
        ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
        _ => ServiceControlHandlerResult::NotImplemented,
    })
    .unwrap();
    let mut state = ServiceStatus {
        service_type: ServiceType::OWN_PROCESS,
        current_state: ServiceState::Running,
        controls_accepted: ServiceControlAccept::STOP,
        exit_code: ServiceExitCode::Win32(0),
        checkpoint: 0,
        wait_hint: std::time::Duration::default(),
        process_id: None,
    };
    status.set_service_status(state.clone()).unwrap();
    let _ = receive.recv();
    state.current_state = ServiceState::Stopped;
    state.controls_accepted = ServiceControlAccept::empty();
    status.set_service_status(state).unwrap();
}
fn main() {
    let args: Vec<_> = std::env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("--service") => {
            let app = std::env::current_exe()
                .unwrap()
                .file_stem()
                .unwrap()
                .to_string_lossy()
                .to_string();
            assert!(app.starts_with("MiniSmokeTest"));
            windows_service::service_dispatcher::start(&app, ffi_service_main).unwrap();
        }
        Some("parent") => {
            let mut s = String::new();
            std::io::stdin().read_line(&mut s).unwrap();
        }
        Some("guard") => {
            let pid = args[2].parse().unwrap();
            let app = &args[3];
            assert!(app.starts_with("MiniSmokeTest"));
            if let Err(e) = service_handover::run_guard(pid, app) {
                println!("ERROR {e}");
                std::process::exit(1);
            }
        }
        _ => panic!("parent or guard required"),
    }
}
