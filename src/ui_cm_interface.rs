#[cfg(not(any(target_os = "android", target_os = "ios")))]
use crate::ipc::Connection;
#[cfg(not(any(target_os = "ios")))]
use crate::ipc::{self, Data};
#[cfg(target_os = "windows")]
use crate::{clipboard::ClipboardSide, ipc::ClipboardNonFile};
#[cfg(target_os = "windows")]
use clipboard::ContextSend;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
use hbb_common::tokio::sync::mpsc::unbounded_channel;
use hbb_common::{
    allow_err,
    config::Config,
    fs::is_write_need_confirmation,
    fs::{self, get_string, new_send_confirm, DigestCheckResult},
    log,
    message_proto::*,
    protobuf::Message as _,
    tokio::{
        self,
        sync::mpsc::{self, UnboundedSender},
        task::spawn_blocking,
    },
};
#[cfg(target_os = "windows")]
use hbb_common::{config::keys::*, tokio::sync::Mutex as TokioMutex, ResultType};
use serde_derive::Serialize;
#[cfg(any(target_os = "android", target_os = "ios", feature = "flutter"))]
use std::iter::FromIterator;
#[cfg(target_os = "windows")]
use std::os::windows::fs::MetadataExt;
#[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
use std::process::Command;
#[cfg(target_os = "windows")]
use std::sync::Arc;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
use std::time::{Duration, Instant};
use std::{
    collections::HashMap,
    ops::{Deref, DerefMut},
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicI64, Ordering},
        RwLock,
    },
};

#[derive(Serialize, Clone)]
pub struct Client {
    pub id: i32,
    pub authorized: bool,
    pub disconnected: bool,
    pub is_file_transfer: bool,
    pub is_view_camera: bool,
    pub is_terminal: bool,
    pub port_forward: String,
    pub name: String,
    pub peer_id: String,
    pub ip: String,
    pub keyboard: bool,
    pub clipboard: bool,
    pub audio: bool,
    pub file: bool,
    /// Effective file-transfer capability for this connection. This remains
    /// false until the connection reports both host and peer permission as
    /// enabled, so Explorer direct-send fails closed during login races.
    #[serde(skip)]
    #[cfg(target_os = "windows")]
    pub effective_file_transfer_enabled: bool,
    /// Explicit protocol capability reported by the controller. Never infer
    /// this from a version string because unknown peers must fail closed.
    #[serde(skip)]
    #[cfg(target_os = "windows")]
    pub direct_file_receive_supported: bool,
    pub restart: bool,
    pub recording: bool,
    pub block_input: bool,
    pub from_switch: bool,
    pub in_voice_call: bool,
    pub incoming_voice_call: bool,
    #[serde(skip)]
    #[cfg(not(any(target_os = "ios")))]
    tx: UnboundedSender<Data>,
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
struct IpcTaskRunner<T: InvokeUiCM> {
    stream: Connection,
    cm: ConnectionManager<T>,
    tx: mpsc::UnboundedSender<Data>,
    rx: mpsc::UnboundedReceiver<Data>,
    close: bool,
    running: bool,
    conn_id: i32,
    #[cfg(target_os = "windows")]
    file_transfer_enabled: bool,
    #[cfg(target_os = "windows")]
    file_transfer_enabled_peer: bool,
}

lazy_static::lazy_static! {
    static ref CLIENTS: RwLock<HashMap<i32, Client>> = Default::default();
}

static CLICK_TIME: AtomicI64 = AtomicI64::new(0);
#[cfg(not(any(target_os = "android", target_os = "ios")))]
const FILE_PROGRESS_UI_INTERVAL: Duration = Duration::from_millis(500);
#[cfg(target_os = "windows")]
static EXPLORER_SEND_MENU_REGISTERED: AtomicBool = AtomicBool::new(false);

#[cfg(target_os = "windows")]
fn is_default_remote_client(client: &Client) -> bool {
    client.authorized
        && !client.disconnected
        && !client.is_file_transfer
        && !client.is_view_camera
        && !client.is_terminal
        && client.port_forward.is_empty()
}

#[cfg(target_os = "windows")]
fn refresh_explorer_send_to_controller_menu() {
    let should_register = {
        let clients = CLIENTS.read().unwrap();
        let mut active_clients = clients
            .values()
            .filter(|client| is_default_remote_client(client));
        active_clients
            .next()
            .map(|client| {
                client.direct_file_receive_supported && client.effective_file_transfer_enabled
            })
            .unwrap_or(false)
            && active_clients.next().is_none()
    };

    if should_register {
        if !EXPLORER_SEND_MENU_REGISTERED.swap(true, Ordering::SeqCst) {
            if let Err(err) = crate::platform::windows::register_explorer_send_to_controller_menu()
            {
                EXPLORER_SEND_MENU_REGISTERED.store(false, Ordering::SeqCst);
                log::warn!("Failed to register Explorer send menu: {err}");
            }
        }
    } else if EXPLORER_SEND_MENU_REGISTERED.swap(false, Ordering::SeqCst) {
        crate::platform::windows::unregister_explorer_send_to_controller_menu();
    }
}

#[derive(Clone)]
pub struct ConnectionManager<T: InvokeUiCM> {
    pub ui_handler: T,
}

pub trait InvokeUiCM: Send + Clone + 'static + Sized {
    fn add_connection(&self, client: &Client);

    fn remove_connection(&self, id: i32, close: bool);

    fn new_message(&self, id: i32, text: String);

    fn change_theme(&self, dark: String);

    fn change_language(&self);

    fn show_elevation(&self, show: bool);

    fn update_voice_call_state(&self, client: &Client);

    fn file_transfer_log(&self, action: &str, log: &str);
}

impl<T: InvokeUiCM> Deref for ConnectionManager<T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        &self.ui_handler
    }
}

impl<T: InvokeUiCM> DerefMut for ConnectionManager<T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.ui_handler
    }
}

impl<T: InvokeUiCM> ConnectionManager<T> {
    fn add_connection(
        &self,
        id: i32,
        is_file_transfer: bool,
        is_view_camera: bool,
        is_terminal: bool,
        port_forward: String,
        peer_id: String,
        name: String,
        ip: String,
        authorized: bool,
        keyboard: bool,
        clipboard: bool,
        audio: bool,
        file: bool,
        direct_file_receive_supported: bool,
        restart: bool,
        recording: bool,
        block_input: bool,
        from_switch: bool,
        #[cfg(not(any(target_os = "ios")))] tx: mpsc::UnboundedSender<Data>,
    ) {
        let client = Client {
            id,
            authorized,
            disconnected: false,
            is_file_transfer,
            is_view_camera,
            is_terminal,
            port_forward,
            name: name.clone(),
            peer_id: peer_id.clone(),
            ip: ip.clone(),
            keyboard,
            clipboard,
            audio,
            file,
            #[cfg(target_os = "windows")]
            effective_file_transfer_enabled: false,
            #[cfg(target_os = "windows")]
            direct_file_receive_supported,
            restart,
            recording,
            block_input,
            from_switch,
            #[cfg(not(any(target_os = "ios")))]
            tx,
            in_voice_call: false,
            incoming_voice_call: false,
        };
        CLIENTS
            .write()
            .unwrap()
            .retain(|_, c| !(c.disconnected && c.peer_id == client.peer_id));
        CLIENTS.write().unwrap().insert(id, client.clone());
        #[cfg(target_os = "windows")]
        refresh_explorer_send_to_controller_menu();
        self.ui_handler.add_connection(&client);
    }

    #[inline]
    #[cfg(target_os = "windows")]
    fn is_authorized(&self, id: i32) -> bool {
        CLIENTS
            .read()
            .unwrap()
            .get(&id)
            .map(|c| c.authorized)
            .unwrap_or(false)
    }

    fn remove_connection(&self, id: i32, close: bool) {
        let cleanup_started = std::time::Instant::now();
        log::info!("[ClipboardFile] stage=cm.cleanup.begin pid={} conn={} close={}",
            std::process::id(), id, close);
        if close {
            CLIENTS.write().unwrap().remove(&id);
        } else {
            CLIENTS
                .write()
                .unwrap()
                .get_mut(&id)
                .map(|c| c.disconnected = true);
        }
        #[cfg(target_os = "windows")]
        refresh_explorer_send_to_controller_menu();

        #[cfg(target_os = "windows")]
        {
            crate::clipboard::try_empty_clipboard_files(ClipboardSide::Host, id);
        }

        #[cfg(any(target_os = "android"))]
        if CLIENTS
            .read()
            .unwrap()
            .iter()
            .filter(|(_k, v)| !v.is_file_transfer && !v.is_terminal)
            .next()
            .is_none()
        {
            if let Err(e) =
                scrap::android::call_main_service_set_by_name("stop_capture", None, None)
            {
                log::debug!("stop_capture err:{}", e);
            }
        }

        self.ui_handler.remove_connection(id, close);
        log::info!("[ClipboardFile] stage=cm.cleanup.end pid={} conn={} elapsed_ms={}",
            std::process::id(), id, cleanup_started.elapsed().as_millis());
    }

    #[cfg(target_os = "windows")]
    fn update_effective_file_transfer_permission(&self, id: i32, enabled: bool) {
        if let Some(client) = CLIENTS.write().unwrap().get_mut(&id) {
            client.effective_file_transfer_enabled = enabled;
        }
        refresh_explorer_send_to_controller_menu();
    }

    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    fn show_elevation(&self, show: bool) {
        self.ui_handler.show_elevation(show);
    }

    #[cfg(not(target_os = "ios"))]
    fn voice_call_started(&self, id: i32) {
        if let Some(client) = CLIENTS.write().unwrap().get_mut(&id) {
            client.incoming_voice_call = false;
            client.in_voice_call = true;
            self.ui_handler.update_voice_call_state(client);
        }
    }

    #[cfg(not(target_os = "ios"))]
    fn voice_call_incoming(&self, id: i32) {
        if let Some(client) = CLIENTS.write().unwrap().get_mut(&id) {
            client.incoming_voice_call = true;
            client.in_voice_call = false;
            self.ui_handler.update_voice_call_state(client);
        }
    }

    #[cfg(not(target_os = "ios"))]
    fn voice_call_closed(&self, id: i32, _reason: &str) {
        if let Some(client) = CLIENTS.write().unwrap().get_mut(&id) {
            client.incoming_voice_call = false;
            client.in_voice_call = false;
            self.ui_handler.update_voice_call_state(client);
        }
    }
}

#[inline]
#[cfg(not(any(target_os = "ios")))]
pub fn check_click_time(id: i32) {
    if let Some(client) = CLIENTS.read().unwrap().get(&id) {
        allow_err!(client.tx.send(Data::ClickTime(0)));
    };
}

#[inline]
pub fn get_click_time() -> i64 {
    CLICK_TIME.load(Ordering::SeqCst)
}

#[inline]
#[cfg(not(any(target_os = "ios")))]
pub fn authorize(id: i32) {
    if let Some(client) = CLIENTS.write().unwrap().get_mut(&id) {
        client.authorized = true;
        allow_err!(client.tx.send(Data::Authorize));
    };
    #[cfg(target_os = "windows")]
    refresh_explorer_send_to_controller_menu();
}

#[inline]
#[cfg(not(any(target_os = "ios")))]
pub fn close(id: i32) {
    if let Some(client) = CLIENTS.read().unwrap().get(&id) {
        allow_err!(client.tx.send(Data::Close));
    };
}

#[inline]
pub fn remove(id: i32) {
    CLIENTS.write().unwrap().remove(&id);
    #[cfg(target_os = "windows")]
    refresh_explorer_send_to_controller_menu();
}

// server mode send chat to peer
#[inline]
#[cfg(not(any(target_os = "ios")))]
pub fn send_chat(id: i32, text: String) {
    let clients = CLIENTS.read().unwrap();
    if let Some(client) = clients.get(&id) {
        allow_err!(client.tx.send(Data::ChatMessage { text }));
    }
}

#[inline]
#[cfg(not(any(target_os = "ios")))]
pub fn switch_permission(id: i32, name: String, enabled: bool) {
    let mut clients = CLIENTS.write().unwrap();
    if let Some(client) = clients.get_mut(&id) {
        #[cfg(target_os = "windows")]
        if name == "file" {
            client.file = enabled;
            if !enabled {
                client.effective_file_transfer_enabled = false;
            }
        }
        allow_err!(client.tx.send(Data::SwitchPermission { name, enabled }));
    };
    drop(clients);
    #[cfg(target_os = "windows")]
    refresh_explorer_send_to_controller_menu();
}

#[cfg(all(target_os = "windows", not(any(target_os = "ios"))))]
pub fn open_file_transfer_folder(
    path: String,
    selected_name: Option<String>,
) -> Result<(), String> {
    let clients = CLIENTS.read().unwrap();
    let active_clients = clients
        .values()
        .filter(|client| is_default_remote_client(client))
        .collect::<Vec<_>>();

    match active_clients.as_slice() {
        [] => Err("No active remote controller.".to_owned()),
        [client] => client
            .tx
            .send(Data::OpenFileTransferFolder {
                path,
                selected_name,
                result: None,
            })
            .map_err(|err| err.to_string()),
        _ => Err("Multiple remote controllers are connected.".to_owned()),
    }
}

#[cfg(all(target_os = "windows", not(any(target_os = "ios"))))]
pub fn start_direct_file_transfer(source_path: String) -> Result<(), String> {
    let source_path = validate_direct_transfer_source(&source_path)?;
    let clients = CLIENTS.read().unwrap();
    let active_clients = clients
        .values()
        .filter(|client| is_default_remote_client(client))
        .collect::<Vec<_>>();

    match active_clients.as_slice() {
        [] => Err("No active remote controller.".to_owned()),
        [client] if !client.direct_file_receive_supported => {
            Err("The active remote controller does not support direct file receive.".to_owned())
        }
        [client] if !client.effective_file_transfer_enabled => {
            Err("File transfer is disabled for the active remote controller.".to_owned())
        }
        [client] => client
            .tx
            .send(Data::DirectFileTransfer {
                source_path,
                result: None,
            })
            .map_err(|err| err.to_string()),
        _ => Err("Multiple remote controllers are connected.".to_owned()),
    }
}

#[cfg(all(target_os = "windows", not(any(target_os = "ios"))))]
fn validate_direct_transfer_source(source_path: &str) -> Result<String, String> {
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;

    let source = PathBuf::from(source_path);
    if !source.is_absolute() {
        return Err("The selected path must be absolute.".to_owned());
    }
    let source_metadata = std::fs::symlink_metadata(&source)
        .map_err(|err| format!("The selected file or folder is unavailable: {err}"))?;
    if source_metadata.file_type().is_symlink()
        || source_metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    {
        return Err("Symbolic links and reparse points cannot be transferred directly.".to_owned());
    }
    let source = std::fs::canonicalize(source)
        .map_err(|err| format!("The selected file or folder is unavailable: {err}"))?;
    let metadata = std::fs::metadata(&source)
        .map_err(|err| format!("The selected file or folder is unavailable: {err}"))?;
    if !metadata.is_file() && !metadata.is_dir() {
        return Err("Only a regular file or folder can be transferred.".to_owned());
    }
    source
        .to_str()
        .map(str::to_owned)
        .ok_or_else(|| "The selected path contains unsupported characters.".to_owned())
}

#[inline]
#[cfg(target_os = "android")]
pub fn switch_permission_all(name: String, enabled: bool) {
    for (_, client) in CLIENTS.read().unwrap().iter() {
        allow_err!(client.tx.send(Data::SwitchPermission {
            name: name.clone(),
            enabled
        }));
    }
}

#[cfg(any(target_os = "android", target_os = "ios", feature = "flutter"))]
#[inline]
pub fn get_clients_state() -> String {
    let clients = CLIENTS.read().unwrap();
    let res = Vec::from_iter(clients.values().cloned());
    serde_json::to_string(&res).unwrap_or("".into())
}

#[inline]
pub fn get_clients_length() -> usize {
    let clients = CLIENTS.read().unwrap();
    clients.len()
}

#[inline]
#[cfg(feature = "flutter")]
#[cfg(not(any(target_os = "ios")))]
pub fn switch_back(id: i32) {
    if let Some(client) = CLIENTS.read().unwrap().get(&id) {
        allow_err!(client.tx.send(Data::SwitchSidesBack));
    };
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
impl<T: InvokeUiCM> IpcTaskRunner<T> {
    async fn run(&mut self) {
        use hbb_common::config::LocalConfig;

        // for tmp use, without real conn id
        let mut write_jobs: Vec<fs::TransferJob> = Vec::new();

        #[cfg(target_os = "windows")]
        let is_authorized = self.cm.is_authorized(self.conn_id);

        #[cfg(target_os = "windows")]
        let rx_clip_holder;
        let mut rx_clip;
        let _tx_clip;
        #[cfg(target_os = "windows")]
        if self.conn_id > 0 && is_authorized {
            log::debug!("Clipboard is enabled from client peer: type 1");
            let conn_id = self.conn_id;
            rx_clip_holder = (
                clipboard::get_rx_cliprdr_server(conn_id),
                Some(crate::SimpleCallOnReturn {
                    b: true,
                    f: Box::new(move || {
                        clipboard::remove_channel_by_conn_id(conn_id);
                    }),
                }),
            );
            rx_clip = rx_clip_holder.0.lock().await;
        } else {
            log::debug!("Clipboard is enabled from client peer, actually useless: type 2");
            let rx_clip2;
            (_tx_clip, rx_clip2) = unbounded_channel::<clipboard::ClipboardFile>();
            rx_clip_holder = (Arc::new(TokioMutex::new(rx_clip2)), None);
            rx_clip = rx_clip_holder.0.lock().await;
        }
        #[cfg(not(target_os = "windows"))]
        {
            (_tx_clip, rx_clip) = unbounded_channel::<i32>();
        }

        #[cfg(target_os = "windows")]
        {
            if ContextSend::is_enabled() {
                log::debug!("Clipboard is enabled");
                allow_err!(
                    self.stream
                        .send(&Data::ClipboardFile(clipboard::ClipboardFile::MonitorReady))
                        .await
                );
            }
        }
        let (tx_log, mut rx_log) = mpsc::unbounded_channel::<String>();
        let mut last_file_progress_ui = Instant::now();

        self.running = false;
        loop {
            tokio::select! {
                res = self.stream.next() => {
                    match res {
                        Err(err) => {
                            log::info!("cm ipc connection closed: {}", err);
                            break;
                        }
                        Ok(Some(data)) => {
                            match data {
                                Data::Login{id, is_file_transfer, is_view_camera, is_terminal, port_forward, peer_id, name, ip, authorized, keyboard, clipboard, audio, file, file_transfer_enabled: _file_transfer_enabled, direct_file_receive_supported, restart, recording, block_input, from_switch} => {
                                    let login_started = Instant::now();
                                    log::info!("[ClipboardFile] stage=cm.login.begin pid={} conn={} authorized={}",
                                        std::process::id(), id, authorized);
                                    log::debug!("conn_id: {}", id);
                                    self.cm.add_connection(id, is_file_transfer, is_view_camera, is_terminal, port_forward, peer_id, name, ip, authorized, keyboard, clipboard, audio, file, direct_file_receive_supported, restart, recording, block_input, from_switch, self.tx.clone());
                                    log::info!("[ClipboardFile] stage=cm.login.end pid={} conn={} elapsed_ms={}",
                                        std::process::id(), id, login_started.elapsed().as_millis());
                                    self.conn_id = id;
                                    #[cfg(target_os = "windows")]
                                    {
                                        self.file_transfer_enabled = _file_transfer_enabled;
                                    }
                                    self.running = true;
                                    break;
                                }
                                Data::Close => {
                                    log::info!("[ClipboardFile] stage=cm.close.received pid={} conn={}", std::process::id(), self.conn_id);
                                    log::info!("cm ipc connection closed from connection request");
                                    break;
                                }
                                Data::Disconnected => {
                                    self.close = false;
                                    log::info!("cm ipc connection disconnect");
                                    break;
                                }
                                Data::PrivacyModeState((_id, _, _)) => {
                                    #[cfg(windows)]
                                    cm_inner_send(_id, data);
                                }
                                Data::ClickTime(ms) => {
                                    CLICK_TIME.store(ms, Ordering::SeqCst);
                                }
                                Data::ChatMessage { text } => {
                                    self.cm.new_message(self.conn_id, text);
                                }
                                #[cfg(target_os = "windows")]
                                Data::OpenFileTransferFolder {
                                    path,
                                    selected_name,
                                    ..
                                } => {
                                    let result = open_file_transfer_folder(path, selected_name)
                                        .map(|_| String::new())
                                        .unwrap_or_else(|err| err);
                                    allow_err!(
                                        self.stream
                                            .send(&Data::OpenFileTransferFolder {
                                                path: String::new(),
                                                selected_name: None,
                                                result: Some(result)
                                            })
                                            .await
                                    );
                                }
                                #[cfg(target_os = "windows")]
                                Data::DirectFileTransfer { source_path, .. } => {
                                    let result = start_direct_file_transfer(source_path)
                                        .map(|_| String::new())
                                        .unwrap_or_else(|err| err);
                                    allow_err!(
                                        self.stream
                                            .send(&Data::DirectFileTransfer {
                                                source_path: String::new(),
                                                result: Some(result),
                                            })
                                            .await
                                    );
                                }
                                Data::FS(mut fs) => {
                                    let is_write_block = matches!(&fs, ipc::FS::WriteBlock { .. });
                                    if let ipc::FS::WriteBlock { id, file_num, data: _, compressed } = fs {
                                        if let Ok(bytes) = self.stream.next_raw().await {
                                            fs = ipc::FS::WriteBlock{id, file_num, data:bytes.into(), compressed};
                                            handle_fs(fs, &mut write_jobs, &self.tx, Some(&tx_log)).await;
                                        }
                                    } else {
                                        handle_fs(fs, &mut write_jobs, &self.tx, Some(&tx_log)).await;
                                    }
                                    if !is_write_block || last_file_progress_ui.elapsed() >= FILE_PROGRESS_UI_INTERVAL {
                                        let log = fs::serialize_transfer_jobs(&write_jobs);
                                        self.cm.ui_handler.file_transfer_log("transfer", &log);
                                        last_file_progress_ui = Instant::now();
                                    }
                                }
                                Data::FileTransferLog((action, log)) => {
                                    self.cm.ui_handler.file_transfer_log(&action, &log);
                                }
                                #[cfg(target_os = "windows")]
                                Data::ClipboardFile(_clip) => {
                                    let clip_summary = _clip.diagnostic_summary();
                                    let clip_started = Instant::now();
                                    if let Some(summary) = &clip_summary {
                                        log::info!("[ClipboardFile] stage=cm.received pid={} conn={} {}",
                                            std::process::id(), self.conn_id, summary);
                                    }
                                    let is_stopping_allowed = _clip.is_beginning_message();
                                    let is_clipboard_enabled = ContextSend::is_enabled();
                                    let file_transfer_enabled = self.file_transfer_enabled;
                                    let stop = (!is_stopping_allowed || matches!(&_clip, clipboard::ClipboardFile::FileStream(_)))
                                        && !(is_clipboard_enabled && file_transfer_enabled);
                                    log::debug!(
                                        "Process clipboard message from client peer, stop: {}, is_stopping_allowed: {}, is_clipboard_enabled: {}, file_transfer_enabled: {}",
                                        stop, is_stopping_allowed, is_clipboard_enabled, file_transfer_enabled);
                                    if stop {
                                        if let Some(summary) = &clip_summary {
                                            log::info!("[ClipboardFile] stage=cm.rejected conn={} context_enabled={} permission={} {}",
                                                self.conn_id, is_clipboard_enabled, file_transfer_enabled, summary);
                                        }
                                        clipboard::file_stream::disconnect(self.conn_id);
                                        clipboard::file_stream::reject(self.conn_id, &_clip);
                                    } else {
                                        if !is_authorized {
                                            log::debug!("Clipboard message from client peer, but not authorized");
                                            continue;
                                        }
                                        let conn_id = self.conn_id;
                                        let _ = ContextSend::proc(|context| -> ResultType<()> {
                                            context.server_clip_file(conn_id, _clip)
                                                .map_err(|e| e.into())
                                        });
                                    }
                                    if let Some(summary) = &clip_summary {
                                        log::info!("[ClipboardFile] stage=cm.processed conn={} elapsed_ms={} {}",
                                            self.conn_id, clip_started.elapsed().as_millis(), summary);
                                    }
                                }
                                Data::ClipboardFileEnabled(_enabled) => {
                                    #[cfg(target_os = "windows")]
                                    {
                                        self.file_transfer_enabled_peer = _enabled;
                                        self.cm.update_effective_file_transfer_permission(
                                            self.conn_id,
                                            _enabled,
                                        );
                                    }
                                }
                                Data::Theme(dark) => {
                                    self.cm.change_theme(dark);
                                }
                                Data::Language(_lang) => {
                                    LocalConfig::set_option("lang".to_owned(), "ko".to_owned());
                                    self.cm.change_language();
                                }
                                Data::DataPortableService(ipc::DataPortableService::CmShowElevation(show)) => {
                                    self.cm.show_elevation(show);
                                }
                                Data::StartVoiceCall => {
                                    self.cm.voice_call_started(self.conn_id);
                                }
                                Data::VoiceCallIncoming => {
                                    self.cm.voice_call_incoming(self.conn_id);
                                }
                                Data::CloseVoiceCall(reason) => {
                                    self.cm.voice_call_closed(self.conn_id, reason.as_str());
                                }
                                #[cfg(target_os = "windows")]
                                Data::ClipboardNonFile(_) => {
                                    let clipboard_read_started = Instant::now();
                                    log::info!("[ClipboardFile] stage=cm.nonfile_read.begin pid={} conn={}",
                                        std::process::id(), self.conn_id);
                                    let clipboard_result = crate::clipboard::check_clipboard_cm();
                                    log::info!("[ClipboardFile] stage=cm.nonfile_read.end pid={} conn={} ok={} elapsed_ms={}",
                                        std::process::id(), self.conn_id, clipboard_result.is_ok(), clipboard_read_started.elapsed().as_millis());
                                    match clipboard_result {
                                        Ok(multi_clipoards) => {
                                            // This process owns the interactive user session. Classify
                                            // the clipboard owner immediately after reading the final
                                            // snapshot, then send only the closed enum over IPC.
                                            let source_application = crate::clipboard_audit::current_clipboard_source_application();
                                            let mut raw_contents = bytes::BytesMut::new();
                                            let mut main_data = vec![];
                                            for c in multi_clipoards.clipboards.into_iter() {
                                                let content_len = c.content.len();
                                                let (content, next_raw) = {
                                                    // TODO: find out a better threshold
                                                    if content_len > 1024 * 3 {
                                                        raw_contents.extend(c.content);
                                                        (bytes::Bytes::new(), true)
                                                    } else {
                                                        (c.content, false)
                                                    }
                                                };
                                                main_data.push(ClipboardNonFile {
                                                    compress: c.compress,
                                                    content,
                                                    content_len,
                                                    next_raw,
                                                    width: c.width,
                                                    height: c.height,
                                                    format: c.format.value(),
                                                    special_name: c.special_name,
                                                    source_application,
                                                });
                                            }
                                            allow_err!(self.stream.send(&Data::ClipboardNonFile(Some(("".to_owned(), main_data)))).await);
                                            if !raw_contents.is_empty() {
                                                allow_err!(self.stream.send_raw(raw_contents.into()).await);
                                            }
                                        }
                                        Err(e) => {
                                            log::debug!("Failed to get clipboard content. {}", e);
                                            allow_err!(self.stream.send(&Data::ClipboardNonFile(Some((format!("{}", e), vec![])))).await);
                                        }
                                    }
                                }
                                _ => {

                                }
                            }
                        }
                        _ => {}
                    }
                }
                Some(data) = self.rx.recv() => {
                    if let Err(e) = self.stream.send(&data).await {
                        log::error!("error encountered in IPC task, quitting: {}", e);
                        break;
                    }
                    match &data {
                        Data::SwitchPermission{name: _name, enabled: _enabled} => {
                            #[cfg(target_os = "windows")]
                            if _name == "file" {
                                self.file_transfer_enabled = *_enabled;
                            }
                        }
                        Data::Authorize => {
                            self.running = true;
                            break;
                        }
                        _ => {
                        }
                    }
                },
                clip_file = rx_clip.recv() => match clip_file {
                    Some(mut _clip) => {
                        #[cfg(target_os = "windows")]
                        {
                            if let clipboard::ClipboardFile::Files { source_application, .. } = &mut _clip {
                                *source_application = crate::clipboard_audit::current_clipboard_source_application().to_proto() as i32;
                            }
                            let is_stopping_allowed = _clip.is_stopping_allowed();
                            let is_clipboard_enabled = ContextSend::is_enabled();
                            let file_transfer_enabled = self.file_transfer_enabled;
                            let file_transfer_enabled_peer = self.file_transfer_enabled_peer;
                            let stop = is_stopping_allowed && !(is_clipboard_enabled && file_transfer_enabled && file_transfer_enabled_peer);
                            log::debug!(
                                "Process clipboard message from clip, stop: {}, is_stopping_allowed: {}, is_clipboard_enabled: {}, file_transfer_enabled: {}, file_transfer_enabled_peer: {}",
                                stop, is_stopping_allowed, is_clipboard_enabled, file_transfer_enabled, file_transfer_enabled_peer);
                            if stop {
                                clipboard::file_stream::disconnect(self.conn_id);
                            } else {
                                if _clip.is_beginning_message()
                                    && !matches!(&_clip, clipboard::ClipboardFile::FileStream(_))
                                    && crate::get_builtin_option(OPTION_ONE_WAY_FILE_TRANSFER) == "Y" {
                                    // If one way file transfer is enabled, don't send clipboard file to client
                                    // Don't call `ContextSend::set_is_stopped()`, because it will stop bidirectional file copy&paste.
                                } else {
                                    allow_err!(self.tx.send(Data::ClipboardFile(_clip)));
                                }
                            }
                        }
                    }
                    None => {
                        //
                    }
                },
                Some(job_log) = rx_log.recv() => {
                    self.cm.ui_handler.file_transfer_log("transfer", &job_log);
                }
            }
        }
        for job in &write_jobs { crate::device_remote::cleanup(job); }
    }

    async fn ipc_task(stream: Connection, cm: ConnectionManager<T>) {
        log::debug!("ipc task begin");
        let (tx, rx) = mpsc::unbounded_channel::<Data>();
        let mut task_runner = Self {
            stream,
            cm,
            tx,
            rx,
            close: true,
            running: true,
            conn_id: 0,
            #[cfg(target_os = "windows")]
            file_transfer_enabled: false,
            #[cfg(target_os = "windows")]
            file_transfer_enabled_peer: false,
        };

        while task_runner.running {
            task_runner.run().await;
        }
        if task_runner.conn_id > 0 {
            #[cfg(target_os = "windows")]
            clipboard::file_stream::disconnect(task_runner.conn_id);
            task_runner
                .cm
                .remove_connection(task_runner.conn_id, task_runner.close);
        }
        log::debug!("ipc task end");
    }
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
#[tokio::main(flavor = "current_thread")]
pub async fn start_ipc<T: InvokeUiCM>(cm: ConnectionManager<T>) {
    // The CM uses a current-thread runtime. Report a stall after it recovers,
    // without emitting normal periodic traffic or changing clipboard behavior.
    tokio::spawn(async {
        let mut timer = tokio::time::interval(Duration::from_secs(1));
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut last_tick = Instant::now();
        loop {
            timer.tick().await;
            let now = Instant::now();
            let gap = now.duration_since(last_tick);
            if gap >= Duration::from_secs(3) {
                log::warn!("[ClipboardFile] stage=cm.runtime.delayed pid={} gap_ms={}",
                    std::process::id(), gap.as_millis());
            }
            last_tick = now;
        }
    });
    log::info!("[ClipboardFile] stage=cm.listener.start pid={}", std::process::id());
    #[cfg(target_os = "windows")]
    ContextSend::enable(crate::Connection::permission(OPTION_ENABLE_FILE_TRANSFER));
    #[cfg(target_os = "windows")]
    crate::platform::windows::unregister_explorer_send_to_controller_menu();
    match ipc::new_listener("_cm").await {
        Ok(mut incoming) => {
            log::info!("[ClipboardFile] stage=cm.listener.ready pid={}", std::process::id());
            while let Some(result) = incoming.next().await {
                match result {
                    Ok(stream) => {
                        log::debug!("Got new connection");
                        log::info!("[ClipboardFile] stage=cm.listener.accepted pid={}", std::process::id());
                        tokio::spawn(IpcTaskRunner::<T>::ipc_task(
                            Connection::new(stream),
                            cm.clone(),
                        ));
                    }
                    Err(err) => {
                        log::error!("Couldn't get cm client: {:?}", err);
                    }
                }
            }
        }
        Err(err) => {
            log::error!("Failed to start cm ipc server: {}", err);
        }
    }
    quit_cm();
}

#[cfg(target_os = "android")]
#[tokio::main(flavor = "current_thread")]
pub async fn start_listen<T: InvokeUiCM>(
    cm: ConnectionManager<T>,
    mut rx: mpsc::UnboundedReceiver<Data>,
    tx: mpsc::UnboundedSender<Data>,
) {
    let mut current_id = 0;
    let mut write_jobs: Vec<fs::TransferJob> = Vec::new();
    loop {
        match rx.recv().await {
            Some(Data::Login {
                id,
                is_file_transfer,
                is_view_camera,
                is_terminal,
                port_forward,
                peer_id,
                name,
                ip,
                authorized,
                keyboard,
                clipboard,
                audio,
                file,
                direct_file_receive_supported,
                restart,
                recording,
                block_input,
                from_switch,
                ..
            }) => {
                current_id = id;
                cm.add_connection(
                    id,
                    is_file_transfer,
                    is_view_camera,
                    is_terminal,
                    port_forward,
                    peer_id,
                    name,
                    ip,
                    authorized,
                    keyboard,
                    clipboard,
                    audio,
                    file,
                    direct_file_receive_supported,
                    restart,
                    recording,
                    block_input,
                    from_switch,
                    tx.clone(),
                );
            }
            Some(Data::ChatMessage { text }) => {
                cm.new_message(current_id, text);
            }
            Some(Data::FS(fs)) => {
                handle_fs(fs, &mut write_jobs, &tx, None).await;
            }
            Some(Data::Close) => {
                break;
            }
            Some(Data::StartVoiceCall) => {
                cm.voice_call_started(current_id);
            }
            Some(Data::VoiceCallIncoming) => {
                cm.voice_call_incoming(current_id);
            }
            Some(Data::CloseVoiceCall(reason)) => {
                cm.voice_call_closed(current_id, reason.as_str());
            }
            None => {
                break;
            }
            _ => {}
        }
    }
    for job in &write_jobs { crate::device_remote::cleanup(job); }
    cm.remove_connection(current_id, true);
}

#[cfg(not(any(target_os = "ios")))]
fn open_remote_drop_download_folder(folder: PathBuf) {
    if !folder.exists() {
        log::warn!("Remote drop download folder does not exist: {:?}", folder);
        return;
    }

    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
    std::thread::spawn(move || {
        #[cfg(target_os = "windows")]
        let result = Command::new("explorer.exe").arg(&folder).spawn();
        #[cfg(target_os = "macos")]
        let result = Command::new("open").arg(&folder).spawn();
        #[cfg(target_os = "linux")]
        let result = Command::new("xdg-open").arg(&folder).spawn();

        if let Err(err) = result {
            log::error!(
                "Failed to open remote drop download folder {:?}: {}",
                folder,
                err
            );
        }
    });

    #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
    log::debug!(
        "Opening remote drop download folder is not supported on this platform: {:?}",
        folder
    );
}

#[cfg(not(any(target_os = "ios")))]
async fn handle_fs(
    fs: ipc::FS,
    write_jobs: &mut Vec<fs::TransferJob>,
    tx: &UnboundedSender<Data>,
    tx_log: Option<&UnboundedSender<String>>,
) {
    use std::path::PathBuf;

    use hbb_common::fs::serialize_transfer_job;

    match fs {
        ipc::FS::ReadEmptyDirs {
            dir,
            include_hidden,
        } => {
            read_empty_dirs(&dir, include_hidden, tx).await;
        }
        ipc::FS::ReadDir {
            dir,
            include_hidden,
        } => {
            read_dir(&dir, include_hidden, tx).await;
        }
        ipc::FS::RemoveDir {
            path,
            id,
            recursive,
        } => {
            remove_dir(path, id, recursive, tx).await;
        }
        ipc::FS::RemoveFile { path, id, file_num } => {
            remove_file(path, id, file_num, tx).await;
        }
        ipc::FS::CreateDir { path, id } => {
            let path = match fs::resolve_remote_drop_downloads_path(&path) {
                Ok(Some(path)) => get_string(&path),
                Ok(None) => path,
                Err(err) => {
                    send_raw(fs::new_error(id, err, -1), tx);
                    return;
                }
            };
            create_dir(path, id, tx).await;
        }
        ipc::FS::NewWrite {
            path,
            id,
            file_num,
            mut files,
            overwrite_detection,
            total_size,
            conn_id,
        } => {
            let is_remote_drop_downloads = fs::is_remote_drop_downloads_path(&path);
            if path.starts_with(fs::DEVICE_REMOTE_PREFIX) {
                if write_jobs.iter().any(|job| job.id() == id || job.device_remote_launch) {
                    if let Some(job) = fs::remove_job(id, write_jobs) {
                        crate::device_remote::cleanup(&job);
                        job.remove_download_file();
                    }
                    send_raw(fs::new_error(id, "DeviceRemote upload is already in progress", file_num), tx);
                    return;
                }
                match crate::device_remote::prepare(&path, id, file_num, &files, total_size, conn_id) {
                    Ok(job) => write_jobs.push(job),
                    Err(error) => send_raw(fs::new_error(id, error, file_num), tx),
                }
                return;
            }
            let path = match fs::resolve_remote_drop_downloads_path(&path) {
                Ok(Some(path)) => path,
                Ok(None) => PathBuf::from(&path),
                Err(err) => {
                    send_raw(fs::new_error(id, err, file_num), tx);
                    return;
                }
            };
            let file_entries: Vec<FileEntry> = files
                .drain(..)
                .map(|f| FileEntry {
                    name: f.0,
                    modified_time: f.1,
                    ..Default::default()
                })
                .collect();
            // cm has no show_hidden context
            // dummy remote, show_hidden, is_remote
            let mut job = fs::TransferJob::new_write(
                id,
                fs::JobType::Generic,
                "".to_string(),
                fs::DataSource::FilePath(path.clone()),
                file_num,
                false,
                false,
                overwrite_detection,
            );
            if let Err(err) = job.set_files(file_entries) {
                log::warn!(
                    "Reject unsafe transfer file list for {}: {}",
                    path.display(),
                    err
                );
                send_raw(fs::new_error(id, err, file_num), tx);
                return;
            }
            if is_remote_drop_downloads {
                job.set_mtime_to_now(true);
                job.set_open_folder_on_done(true);
            }
            job.total_size = total_size;
            job.conn_id = conn_id;
            write_jobs.push(job);
        }
        ipc::FS::CancelWrite { id } => {
            if let Some(job) = fs::remove_job(id, write_jobs) {
                crate::device_remote::cleanup(&job);
                job.remove_download_file();
                tx_log.map(|tx: &UnboundedSender<String>| {
                    tx.send(serialize_transfer_job(&job, false, true, ""))
                });
            }
        }
        ipc::FS::WriteDone { id, file_num } => {
            if let Some(mut job) = fs::remove_job(id, write_jobs) {
                let outcome = if job.device_remote_launch {
                    crate::device_remote::finish(&mut job, crate::device_remote::launch).await
                } else {
                    job.finalize_write().await
                };
                crate::device_remote::cleanup(&job);
                match outcome {
                    Ok(()) => {
                        allow_err!(tx.send(ipc::Data::FileTransferAuditOutcome {
                            id,
                            succeeded: job.audit_error().is_none(),
                        }));
                        let folder_to_open = job.folder_to_open_on_done();
                        send_raw(fs::new_done(id, file_num), tx);
                        tx_log.map(|tx| tx.send(serialize_transfer_job(&job, true, false, "")));
                        if let Some(folder) = folder_to_open {
                            open_remote_drop_download_folder(folder);
                        }
                    }
                    Err(err) => {
                        let err = err.to_string();
                        allow_err!(tx.send(ipc::Data::FileTransferAuditOutcome {
                            id,
                            succeeded: false,
                        }));
                        tx_log.map(|tx| tx.send(serialize_transfer_job(&job, false, false, &err)));
                        send_raw(fs::new_error(id, err, file_num), tx);
                    }
                }
            }
        }
        ipc::FS::WriteError { id, file_num, err } => {
            if let Some(job) = fs::remove_job(id, write_jobs) {
                crate::device_remote::cleanup(&job);
                tx_log.map(|tx| tx.send(serialize_transfer_job(&job, false, false, &err)));
                send_raw(fs::new_error(job.id(), err, file_num), tx);
            }
        }
        ipc::FS::WriteBlock {
            id,
            file_num,
            data,
            compressed,
        } => {
            if let Some(job) = fs::get_job(id, write_jobs) {
                if let Err(err) = job
                    .write(FileTransferBlock {
                        id,
                        file_num,
                        data,
                        compressed,
                        ..Default::default()
                    })
                    .await
                {
                    send_raw(fs::new_error(id, err, file_num), &tx);
                    if job.device_remote_launch {
                        if let Some(job) = fs::remove_job(id, write_jobs) {
                            crate::device_remote::cleanup(&job);
                        }
                    }
                }
            }
        }
        ipc::FS::CheckDigest {
            id,
            file_num,
            file_size,
            last_modified,
            is_upload,
            is_resume,
        } => {
            if let Some(job) = fs::get_job(id, write_jobs) {
                let mut req = FileTransferSendConfirmRequest {
                    id,
                    file_num,
                    union: Some(file_transfer_send_confirm_request::Union::OffsetBlk(0)),
                    ..Default::default()
                };
                if job.device_remote_launch {
                    // Always restart at zero, even when an identical destination already exists.
                    if file_num != 0 || file_size != job.total_size || is_resume {
                        send_raw(fs::new_error(id, "Invalid DeviceRemote digest", file_num), tx);
                        if let Some(job) = fs::remove_job(id, write_jobs) {
                            crate::device_remote::cleanup(&job);
                        }
                    } else {
                        send_raw(new_send_confirm(req), tx);
                    }
                    return;
                }
                let digest = FileTransferDigest {
                    id,
                    file_num,
                    last_modified,
                    file_size,
                    ..Default::default()
                };
                if let Some(file) = job.files().get(file_num as usize) {
                    if let fs::DataSource::FilePath(p) = &job.data_source {
                        let path = get_string(&fs::TransferJob::join(p, &file.name));
                        match is_write_need_confirmation(is_resume, &path, &digest) {
                            Ok(digest_result) => {
                                job.set_digest(file_size, last_modified);
                                match digest_result {
                                    DigestCheckResult::IsSame => {
                                        job.mark_audit_file_skipped();
                                        req.set_skip(true);
                                        let msg_out = new_send_confirm(req);
                                        send_raw(msg_out, &tx);
                                    }
                                    DigestCheckResult::NeedConfirm(mut digest) => {
                                        // upload to server, but server has the same file, request
                                        digest.is_upload = is_upload;
                                        let mut msg_out = Message::new();
                                        let mut fr = FileResponse::new();
                                        fr.set_digest(digest);
                                        msg_out.set_file_response(fr);
                                        send_raw(msg_out, &tx);
                                    }
                                    DigestCheckResult::NoSuchFile => {
                                        let msg_out = new_send_confirm(req);
                                        send_raw(msg_out, &tx);
                                    }
                                }
                            }
                            Err(err) => {
                                send_raw(fs::new_error(id, err, file_num), &tx);
                            }
                        }
                    }
                }
            }
        }
        ipc::FS::SendConfirm(bytes) => {
            if let Ok(r) = FileTransferSendConfirmRequest::parse_from_bytes(&bytes) {
                if let Some(job) = fs::get_job(r.id, write_jobs) {
                    if matches!(
                        r.union,
                        Some(file_transfer_send_confirm_request::Union::Skip(true))
                    ) {
                        job.mark_audit_file_skipped();
                    }
                    job.confirm(&r).await;
                }
            }
        }
        ipc::FS::Rename { id, path, new_name } => {
            rename_file(path, new_name, id, tx).await;
        }
        _ => {}
    }
}

#[cfg(not(any(target_os = "ios")))]
async fn read_empty_dirs(dir: &str, include_hidden: bool, tx: &UnboundedSender<Data>) {
    let path = dir.to_owned();
    let path_clone = dir.to_owned();

    if let Ok(Ok(fds)) =
        spawn_blocking(move || fs::get_empty_dirs_recursive(&path, include_hidden)).await
    {
        let mut msg_out = Message::new();
        let mut file_response = FileResponse::new();
        file_response.set_empty_dirs(ReadEmptyDirsResponse {
            path: path_clone,
            empty_dirs: fds,
            ..Default::default()
        });
        msg_out.set_file_response(file_response);
        send_raw(msg_out, tx);
    }
}

#[cfg(not(any(target_os = "ios")))]
async fn read_dir(dir: &str, include_hidden: bool, tx: &UnboundedSender<Data>) {
    let path = {
        if dir.is_empty() {
            Config::get_home()
        } else {
            fs::get_path(dir)
        }
    };
    match spawn_blocking(move || fs::read_dir(&path, include_hidden)).await {
        Ok(Ok(fd)) => {
            let mut msg_out = Message::new();
            let mut file_response = FileResponse::new();
            file_response.set_dir(fd);
            msg_out.set_file_response(file_response);
            send_raw(msg_out, tx);
        }
        Ok(Err(err)) => {
            log::warn!("Failed to read remote directory: {}", err);
            send_raw(fs::new_error(0, err, -1), tx);
        }
        Err(err) => {
            log::warn!("Remote directory worker failed: {}", err);
            send_raw(fs::new_error(0, err, -1), tx);
        }
    }
}

#[cfg(not(any(target_os = "ios")))]
async fn handle_result<F: std::fmt::Display, S: std::fmt::Display>(
    res: std::result::Result<std::result::Result<(), F>, S>,
    id: i32,
    file_num: i32,
    tx: &UnboundedSender<Data>,
) {
    match res {
        Err(err) => {
            send_raw(fs::new_error(id, err, file_num), tx);
        }
        Ok(Err(err)) => {
            send_raw(fs::new_error(id, err, file_num), tx);
        }
        Ok(Ok(())) => {
            send_raw(fs::new_done(id, file_num), tx);
        }
    }
}

#[cfg(not(any(target_os = "ios")))]
async fn remove_file(path: String, id: i32, file_num: i32, tx: &UnboundedSender<Data>) {
    handle_result(
        spawn_blocking(move || fs::remove_file(&path)).await,
        id,
        file_num,
        tx,
    )
    .await;
}

#[cfg(not(any(target_os = "ios")))]
async fn create_dir(path: String, id: i32, tx: &UnboundedSender<Data>) {
    handle_result(
        spawn_blocking(move || fs::create_dir(&path)).await,
        id,
        0,
        tx,
    )
    .await;
}

#[cfg(not(any(target_os = "ios")))]
async fn rename_file(path: String, new_name: String, id: i32, tx: &UnboundedSender<Data>) {
    handle_result(
        spawn_blocking(move || fs::rename_file(&path, &new_name)).await,
        id,
        0,
        tx,
    )
    .await;
}

#[cfg(not(any(target_os = "ios")))]
async fn remove_dir(path: String, id: i32, recursive: bool, tx: &UnboundedSender<Data>) {
    let path = fs::get_path(&path);
    handle_result(
        spawn_blocking(move || {
            if recursive {
                fs::remove_all_empty_dir(&path)
            } else {
                std::fs::remove_dir(&path).map_err(|err| err.into())
            }
        })
        .await,
        id,
        0,
        tx,
    )
    .await;
}

#[cfg(not(any(target_os = "ios")))]
fn send_raw(msg: Message, tx: &UnboundedSender<Data>) {
    match msg.write_to_bytes() {
        Ok(bytes) => {
            allow_err!(tx.send(Data::RawMessage(bytes)));
        }
        err => allow_err!(err),
    }
}

#[cfg(windows)]
fn cm_inner_send(id: i32, data: Data) {
    let lock = CLIENTS.read().unwrap();
    if id != 0 {
        if let Some(s) = lock.get(&id) {
            allow_err!(s.tx.send(data));
        }
    } else {
        for s in lock.values() {
            allow_err!(s.tx.send(data.clone()));
        }
    }
}

pub fn can_elevate() -> bool {
    #[cfg(windows)]
    return !crate::platform::is_installed();
    #[cfg(not(windows))]
    return false;
}

pub fn elevate_portable(_id: i32) {
    #[cfg(windows)]
    {
        let lock = CLIENTS.read().unwrap();
        if let Some(s) = lock.get(&_id) {
            allow_err!(s.tx.send(ipc::Data::DataPortableService(
                ipc::DataPortableService::RequestStart
            )));
        }
    }
}

#[cfg(any(target_os = "android", target_os = "ios", feature = "flutter"))]
#[inline]
pub fn handle_incoming_voice_call(id: i32, accept: bool) {
    if let Some(client) = CLIENTS.read().unwrap().get(&id) {
        // Not handled in iOS yet.
        #[cfg(not(any(target_os = "ios")))]
        allow_err!(client.tx.send(Data::VoiceCallResponse(accept)));
    };
}

#[cfg(any(target_os = "android", target_os = "ios", feature = "flutter"))]
#[inline]
pub fn close_voice_call(id: i32) {
    if let Some(client) = CLIENTS.read().unwrap().get(&id) {
        // Not handled in iOS yet.
        #[cfg(not(any(target_os = "ios")))]
        allow_err!(client.tx.send(Data::CloseVoiceCall("".to_owned())));
    };
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub fn quit_cm() {
    // in case of std::process::exit not work
    log::info!("quit cm");
    CLIENTS.write().unwrap().clear();
    #[cfg(target_os = "windows")]
    refresh_explorer_send_to_controller_menu();
    crate::platform::quit_gui();
}

#[cfg(all(test, windows))]
mod mini_ipc_tests {
    use super::*;
    use hbb_common::tokio::time::timeout;

    #[derive(Clone)]
    struct NoUi;

    impl InvokeUiCM for NoUi {
        fn add_connection(&self, _: &Client) {}
        fn remove_connection(&self, _: i32, _: bool) {}
        fn new_message(&self, _: i32, _: String) {}
        fn change_theme(&self, _: String) {}
        fn change_language(&self) {}
        fn show_elevation(&self, _: bool) {}
        fn update_voice_call_state(&self, _: &Client) {}
        fn file_transfer_log(&self, _: &str, _: &str) {}
    }

    #[test]
    fn same_process_cm_returns_directory_and_clipboard_responses() {
        // Isolate global config, client/channel maps and the named pipe from
        // both the other tests and any installed MDesk session.
        const CHILD: &str = "MDESK_MINI_IPC_TEST_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let result = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "ui_cm_interface::mini_ipc_tests::same_process_cm_returns_directory_and_clipboard_responses",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .output()
                .unwrap();
            assert!(
                result.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&result.stdout),
                String::from_utf8_lossy(&result.stderr)
            );
            return;
        }
        *hbb_common::config::APP_NAME.write().unwrap() =
            format!("mini-ipc-test-{}", uuid::Uuid::new_v4());
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            let mut incoming = ipc::new_listener("_cm").await.unwrap();
            let cm = tokio::spawn(async move {
                let stream = incoming.next().await.unwrap().unwrap();
                IpcTaskRunner::ipc_task(
                    Connection::new(stream),
                    ConnectionManager { ui_handler: NoUi },
                )
                .await;
            });
            let mut client = ipc::connect(1_000, "_cm").await.unwrap();
            client
                .send(&Data::Login {
                    id: 1,
                    is_file_transfer: true,
                    is_view_camera: false,
                    is_terminal: false,
                    port_forward: String::new(),
                    peer_id: "controller".into(),
                    name: "controller".into(),
                    ip: "127.0.0.1".into(),
                    authorized: true,
                    keyboard: false,
                    clipboard: true,
                    audio: false,
                    file: true,
                    file_transfer_enabled: true,
                    direct_file_receive_supported: false,
                    restart: false,
                    recording: false,
                    block_input: false,
                    from_switch: false,
                })
                .await
                .unwrap();
            client
                .send(&Data::FS(ipc::FS::ReadDir {
                    dir: String::new(),
                    include_hidden: true,
                }))
                .await
                .unwrap();
            let Some(Data::RawMessage(bytes)) = client.next_timeout(5_000).await.unwrap() else {
                panic!("CM did not return a directory response");
            };
            let message = Message::parse_from_bytes(&bytes).unwrap();
            let Some(message::Union::FileResponse(response)) = message.union else {
                panic!("CM returned a non-file response");
            };
            let Some(file_response::Union::Dir(dir)) = response.union else {
                panic!("CM did not return a directory listing: {response:?}");
            };
            assert!(!dir.path.is_empty());
            client
                .send(&Data::FS(ipc::FS::ReadDir {
                    dir: std::env::temp_dir()
                        .join(uuid::Uuid::new_v4().to_string())
                        .to_string_lossy()
                        .into_owned(),
                    include_hidden: true,
                }))
                .await
                .unwrap();
            let Some(Data::RawMessage(bytes)) = client.next_timeout(5_000).await.unwrap() else {
                panic!("CM did not report the directory error");
            };
            let message = Message::parse_from_bytes(&bytes).unwrap();
            assert!(matches!(
                message.union,
                Some(message::Union::FileResponse(FileResponse {
                    union: Some(file_response::Union::Error(_)),
                    ..
                }))
            ));
            // Read only: do not replace the user's clipboard during validation.
            client.send(&Data::ClipboardNonFile(None)).await.unwrap();
            assert!(matches!(
                client.next_timeout(5_000).await.unwrap(),
                Some(Data::ClipboardNonFile(Some(_)))
            ));
            client.send(&Data::Close).await.unwrap();
            timeout(Duration::from_secs(5), cm).await.unwrap().unwrap();
        });
    }
}
