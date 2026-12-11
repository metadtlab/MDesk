//! Mini-side handshake with the independent local service recovery process.
use hbb_common::{
    config::{Config, Config2},
    tokio,
};
use librustdesk::{
    ipc::{self, Data},
    platform::windows::service_handover::GuardInfo,
};
use std::{
    io::{BufRead, BufReader, Write},
    os::windows::process::CommandExt,
    path::Path,
    process::{Child, ChildStdin, Command, Stdio},
    sync::mpsc::{self, Receiver},
    thread,
    time::{Duration, Instant},
};

pub struct ServicePriority {
    child: Option<Child>,
    input: ChildStdin,
    lines: Receiver<String>,
    pub installed: bool,
}

impl ServicePriority {
    /// Acquires the exclusive handover lease, but does not stop the service yet.
    pub fn prepare(installed_profile: &Path) -> Result<Self, String> {
        hbb_common::tcp::init_sodium().map_err(|_| "암호화 초기화에 실패했습니다.".to_owned())?;
        let mut child = Command::new(std::env::current_exe().map_err(|e| e.to_string())?)
            .args([
                "--mini-service-guard",
                &std::process::id().to_string(),
                &librustdesk::common::get_app_name(),
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .creation_flags(0x08000000)
            .spawn()
            .map_err(|e| format!("서비스 복구 프로세스를 시작할 수 없습니다: {e}"))?;
        let input = child.stdin.take().unwrap();
        let output = child.stdout.take().unwrap();
        let (sender, lines) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(output).lines() {
                match line {
                    Ok(line) => {
                        if sender.send(line).is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        });
        let mut guard = Self {
            child: Some(child),
            input,
            lines,
            installed: false,
        };
        let info: GuardInfo = serde_json::from_str(&guard.next_line(Duration::from_secs(15))?)
            .map_err(|_| "서비스 복구 프로세스의 응답이 올바르지 않습니다.".to_owned())?;
        guard.installed = info.installed;
        if info.installed {
            let (identity, settings) = if info.running {
                read_running_identity(installed_profile)?
            } else {
                let identity = Config::read_host_identity(installed_profile).ok();
                let settings_path = installed_profile
                    .with_file_name(format!("{}2.toml", librustdesk::common::get_app_name()));
                let settings = std::fs::read_to_string(settings_path)
                    .ok()
                    .and_then(|s| hbb_common::toml::from_str::<Config2>(&s).ok());
                (identity, settings)
            };
            let identity = identity.unwrap_or_else(|| {
                crate::diagnostic_event(
                    "service_priority.session_identity",
                    "installed identity unavailable; using a Mini session identity",
                );
                Config::new_mini_session_identity()
            });
            Config::adopt_mini_host_identity(identity).map_err(|e| e.to_string())?;
            // Only connectivity settings cross over. Login tokens, registrations,
            // passwords, approval rules and stop-service remain in their profiles.
            if let Some(settings) = settings {
                for key in [
                    "custom-rendezvous-server",
                    "relay-server",
                    "api-server",
                    "key",
                ] {
                    Config::set_option(
                        key.to_owned(),
                        settings.options.get(key).cloned().unwrap_or_default(),
                    );
                }
            }
        } else {
            // Migrate a previous portable identity without changing its source.
            if let Ok(identity) = Config::read_host_identity(installed_profile) {
                Config::adopt_mini_host_identity(identity).map_err(|e| e.to_string())?;
            }
        }
        Ok(guard)
    }

    fn next_line(&self, timeout: Duration) -> Result<String, String> {
        let line = self.lines.recv_timeout(timeout).map_err(|_| {
            "서비스 전환 응답을 받지 못했습니다. Mini를 종료하면 기존 서비스가 복구됩니다."
                .to_owned()
        })?;
        if let Some(error) = line.strip_prefix("ERROR ") {
            return Err(error.to_owned());
        }
        Ok(line)
    }

    /// Called only after certificate verification, immediately before host startup.
    pub fn take_over(mut self) -> Result<(), String> {
        writeln!(self.input, "TAKE_OVER")
            .and_then(|_| self.input.flush())
            .map_err(|e| e.to_string())?;
        if self.next_line(Duration::from_secs(70))? != "READY" {
            return Err("서비스 전환이 완료되지 않았습니다.".to_owned());
        }
        let mut child = self.child.take().unwrap();
        thread::spawn(move || {
            let _ = child.wait();
            // A healthy guard lives until this process exits. Fail closed if the
            // guard is terminated unexpectedly instead of hosting without recovery.
            crate::diagnostic_event("service_guard.lost", "recovery process exited unexpectedly");
            // Do not wait for a modal dialog: the installed host may already
            // have resumed, so Mini must release its identity immediately.
            crate::secure_process_exit(1);
        });
        Ok(())
    }
}

fn read_running_identity(installed_profile: &Path) -> Result<(Option<Config>, Option<Config2>), String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;
    let start = Instant::now();
    loop {
        let result = runtime.block_on(async {
            let mut connection = ipc::connect_installed_for_mini(1_000).await?;
            connection.send(&Data::SyncConfig(None)).await?;
            match connection.next_timeout(1_000).await? {
                Some(Data::SyncConfig(Some(configs))) => Ok(*configs),
                _ => hbb_common::bail!("Installed host did not return its identity"),
            }
        });
        match result {
            Ok((snapshot, settings)) => {
                let identity = snapshot.resolve_running_host_identity(installed_profile);
                if identity.is_some() || start.elapsed() >= Duration::from_secs(6) {
                    return Ok((identity, Some(settings)));
                }
            }
            Err(_) if start.elapsed() < Duration::from_secs(6) => {}
            Err(_) => return Err("설치된 MDesk 서비스의 ID를 확인하지 못했습니다. 기존 서비스를 유지합니다. MDesk 실행 상태를 확인해 주세요.".to_owned()),
        }
        thread::sleep(Duration::from_millis(200));
    }
}

pub fn wait_host_ready() -> Result<(), String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(10) {
        let ready = runtime.block_on(async {
            let mut connection = ipc::connect(500, "").await.ok()?;
            connection.send(&Data::OnlineStatus(None)).await.ok()?;
            match connection.next_timeout(500).await.ok()? {
                Some(Data::OnlineStatus(Some(_))) => Some(()),
                _ => None,
            }
        });
        if ready.is_some() {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(100));
    }
    Err(
        "Mini의 원격 호스트를 시작하지 못했습니다. Mini를 종료하고 기존 서비스를 복구합니다."
            .to_owned(),
    )
}
