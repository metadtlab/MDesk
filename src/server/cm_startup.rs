//! Coordinate CM startup between connections (and host processes) in the same
//! Windows logon session. Each connection still opens its own validated pipe.
use crate::{ipc, platform};
use hbb_common::{anyhow::anyhow, bail, config, log, tokio, ResultType};
use std::{
    io,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    ptr, thread,
    time::{Duration, Instant},
};
use winapi::{
    shared::{
        ntdef::HANDLE,
        winerror::{ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS},
    },
    um::{
        errhandlingapi::GetLastError,
        processthreadsapi::{GetProcessId, OpenProcess},
        synchapi::{CreateMutexW, WaitForSingleObject},
        winbase::{INFINITE, WAIT_OBJECT_0},
        winnt::{PROCESS_QUERY_LIMITED_INFORMATION, SYNCHRONIZE},
    },
};

type Stream = ipc::ConnectionTmpl<parity_tokio_ipc::ConnectionClient>;
#[cfg(test)]
mod tests;

const POLL_INTERVAL: Duration = Duration::from_millis(300);
const MAX_LAUNCH_ATTEMPTS: usize = 10;

// The presence of this named object is the claim; no thread owns the mutex.
// Local\ scopes it to the same session used by launch_user_process.
fn claim_startup(name: &[u16]) -> io::Result<Option<OwnedHandle>> {
    let raw = unsafe { CreateMutexW(ptr::null_mut(), 0, name.as_ptr()) };
    let error = unsafe { GetLastError() };
    if raw.is_null() {
        // A host running as another account can own the marker.
        if error == ERROR_ACCESS_DENIED {
            return Ok(None);
        }
        return Err(io::Error::from_raw_os_error(error as i32));
    }
    let handle = unsafe { OwnedHandle::from_raw_handle(raw.cast()) };
    Ok((error != ERROR_ALREADY_EXISTS).then_some(handle))
}

fn start_or_adopt() -> ResultType<OwnedHandle> {
    let exe = std::env::current_exe()?;
    let name = exe
        .file_name()
        .ok_or_else(|| anyhow!("Missing CM executable name"))?;
    let session = platform::get_current_process_session_id()
        .ok_or_else(|| anyhow!("Missing Windows session for CM"))?;
    // A replacement host can inherit a session with a CM that is still loading.
    for pid in platform::get_pids_of_process_with_first_arg(name.to_string_lossy(), "--cm") {
        let pid = pid.as_u32();
        if platform::get_session_id_of_process(pid) != Some(session) {
            continue;
        }
        let raw = unsafe { OpenProcess(SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if !raw.is_null() {
            let process = unsafe { OwnedHandle::from_raw_handle(raw.cast()) };
            if ipc::ensure_peer_executable_matches_current_by_pid_opt(Some(pid), "_cm").is_ok() {
                log::info!("Waiting for existing CM pid={pid}, session={session}");
                return Ok(process);
            }
        }
    }
    log::info!("Starting CM in Windows session {session}");
    if platform::is_root() {
        let exe = exe
            .to_str()
            .ok_or_else(|| anyhow!("Invalid CM executable path"))?;
        platform::launch_user_process(exe, vec!["--cm"], session, false)
    } else {
        Ok(crate::run_me(vec!["--cm"])?.into())
    }
}

async fn watch_process(
    claim: OwnedHandle,
    launch: impl FnOnce() -> ResultType<OwnedHandle> + Send + 'static,
) -> ResultType<()> {
    let (started, result) = tokio::sync::oneshot::channel();
    // A waiting viewer can disconnect or its Tokio runtime can shut down. The
    // claim stays with the actual process, independently of that viewer.
    thread::Builder::new()
        .name("cm-process-watch".into())
        .spawn(move || {
            let _claim = claim;
            if started.is_closed() {
                return;
            }
            match launch() {
                Ok(process) => {
                    let handle = process.as_raw_handle() as HANDLE;
                    let pid = unsafe { GetProcessId(handle) };
                    log::info!("Watching CM process pid={pid}");
                    let _ = started.send(Ok(()));
                    if unsafe { WaitForSingleObject(handle, INFINITE) } == WAIT_OBJECT_0 {
                        log::info!("CM process exited pid={pid}");
                    } else {
                        log::error!("Failed to wait for CM exit: {}", io::Error::last_os_error());
                    }
                }
                Err(err) => {
                    let _ = started.send(Err(err));
                }
            }
        })?;
    result.await?
}

pub(super) async fn connect(conn_id: i32) -> ResultType<Stream> {
    log::info!("[ClipboardFile] stage=cm.pipe.connect.begin conn={conn_id}");
    connect_with(conn_id, "_cm", start_or_adopt).await
}

async fn connect_with(
    conn_id: i32,
    postfix: &str,
    launch: impl Fn() -> ResultType<OwnedHandle> + Clone + Send + 'static,
) -> ResultType<Stream> {
    let name: Vec<u16> = format!("Local\\{}{postfix}.Startup", config::runtime_namespace())
        .encode_utf16()
        .chain(Some(0))
        .collect();
    let started = Instant::now();
    let mut next_log = Duration::from_secs(5);
    let mut attempts = 0;
    loop {
        match ipc::connect(1000, postfix).await {
            Ok(stream) => return Ok(stream),
            // An existing busy pipe does not need a new listener.
            Err(e) if e.is::<tokio::time::error::Elapsed>() => {}
            Err(e)
                if e.downcast_ref::<io::Error>().is_some_and(|err| {
                    matches!(
                        err.kind(),
                        io::ErrorKind::BrokenPipe
                            | io::ErrorKind::ConnectionReset
                            | io::ErrorKind::ConnectionAborted
                    )
                }) => {}
            Err(e)
                if e.downcast_ref::<io::Error>()
                    .is_some_and(|e| e.kind() == io::ErrorKind::NotFound) =>
            {
                if let Some(claim) = claim_startup(&name)? {
                    if attempts == MAX_LAUNCH_ATTEMPTS {
                        bail!("CM exited repeatedly before its pipe was ready");
                    }
                    attempts += 1;
                    if let Err(e) = watch_process(claim, launch.clone()).await {
                        log::warn!("CM launch attempt {attempts} failed for conn={conn_id}: {e:#}");
                        if attempts == MAX_LAUNCH_ATTEMPTS {
                            return Err(e);
                        }
                        tokio::time::sleep(Duration::from_secs(1)).await;
                    }
                }
            }
            Err(e) => return Err(e),
        }
        if started.elapsed() >= next_log {
            log::info!(
                "Waiting for CM pipe: conn={conn_id}, elapsed_ms={}",
                started.elapsed().as_millis()
            );
            next_log = started.elapsed() + Duration::from_secs(15);
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}
