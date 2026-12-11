use super::password_attempts::{lockout_message, PasswordAttemptLimiter};
use super::{input_service::*, *};
#[cfg(feature = "unix-file-copy-paste")]
use crate::clipboard::try_empty_clipboard_files;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
use crate::clipboard::{update_clipboard, ClipboardSide};
#[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
use crate::clipboard_file::*;
#[cfg(target_os = "android")]
use crate::keyboard::client::map_key_to_control_key;
#[cfg(target_os = "linux")]
use crate::platform::linux_desktop_manager;
#[cfg(any(target_os = "windows", target_os = "linux"))]
use crate::platform::WallPaperRemover;
#[cfg(windows)]
use crate::portable_service::client as portable_client;
use crate::{
    client::{
        new_voice_call_request, new_voice_call_response, start_audio_thread, MediaData, MediaSender,
    },
    display_service, ipc, privacy_mode, video_service, VERSION,
};
#[cfg(any(target_os = "android", target_os = "ios"))]
use crate::{common::DEVICE_NAME, flutter::connection_manager::start_channel};
use cidr_utils::cidr::IpCidr;
#[cfg(target_os = "android")]
use hbb_common::protobuf::EnumOrUnknown;
use hbb_common::{
    anyhow::anyhow,
    config::{self, keys, Config, TrustedDevice},
    fs::{self, can_enable_overwrite_detection, JobType},
    futures::{SinkExt, StreamExt},
    get_time, get_version_number,
    message_proto::{option_message::BoolOption, permission_info::Permission},
    password_security as password,
    sleep, timeout,
    tokio::{
        net::TcpStream,
        sync::mpsc,
        time::{self, Duration, Instant},
    },
    tokio_util::codec::{BytesCodec, Framed},
};
#[cfg(any(target_os = "android", target_os = "ios"))]
use scrap::android::{call_main_service_key_event, call_main_service_pointer_input};
use scrap::camera;
use serde_derive::Serialize;
use serde_json::{json, value::Value};
#[cfg(not(any(target_os = "android", target_os = "ios")))]
use std::sync::atomic::Ordering;
use std::{
    net::Ipv6Addr,
    num::NonZeroI64,
    path::PathBuf,
    str::FromStr,
    sync::{atomic::AtomicI64, mpsc as std_mpsc},
};
#[cfg(not(any(target_os = "android", target_os = "ios")))]
use system_shutdown;
#[cfg(target_os = "windows")]
use windows::Win32::Foundation::{CloseHandle, HANDLE};

#[cfg(windows)]
use crate::virtual_display_manager;
#[cfg(not(any(target_os = "ios")))]
use std::collections::HashSet;
pub type Sender = mpsc::UnboundedSender<(Instant, Arc<Message>)>;

#[cfg(windows)]
static MINI_SESSION_OWNER: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// Scope the customer's approval to the PC that issued this Mini certificate.
#[cfg(windows)]
pub fn restrict_mini_session_to_owner(owner: String) {
    MINI_SESSION_OWNER.set(owner).expect("Mini session owner already set");
}

lazy_static::lazy_static! {
    static ref PASSWORD_FAILURES: Mutex<PasswordAttemptLimiter> = Default::default();
    static ref TWO_FACTOR_FAILURES: Mutex<HashMap<String, (i32, i32, i32)>> = Default::default();
    static ref SESSIONS: Arc::<Mutex<HashMap<SessionKey, Session>>> = Default::default();
    static ref ALIVE_CONNS: Arc::<Mutex<Vec<i32>>> = Default::default();
    pub static ref AUTHED_CONNS: Arc::<Mutex<Vec<AuthedConn>>> = Default::default();
    static ref SWITCH_SIDES_UUID: Arc::<Mutex<HashMap<String, (Instant, uuid::Uuid)>>> = Default::default();
    static ref WAKELOCK_SENDER: Arc::<Mutex<std::sync::mpsc::Sender<(usize, usize)>>> = Arc::new(Mutex::new(start_wakelock_thread()));
}

#[cfg(any(target_os = "windows", target_os = "linux"))]
lazy_static::lazy_static! {
    static ref WALLPAPER_REMOVER: Arc<Mutex<Option<WallPaperRemover>>> = Default::default();
}
pub static CLICK_TIME: AtomicI64 = AtomicI64::new(0);
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub static MOUSE_MOVE_TIME: AtomicI64 = AtomicI64::new(0);

const DEFAULT_AUTO_DISCONNECT_TIMEOUT_MINUTES: u64 = 10;

fn normalize_auto_disconnect_timeout(value: &str) -> u64 {
    value
        .parse::<u64>()
        .ok()
        .filter(|minute| (10..=60).contains(minute) && minute % 10 == 0)
        .unwrap_or(DEFAULT_AUTO_DISCONNECT_TIMEOUT_MINUTES)
}

#[cfg(test)]
mod auto_disconnect_timeout_tests {
    use super::{normalize_auto_disconnect_timeout, DEFAULT_AUTO_DISCONNECT_TIMEOUT_MINUTES};

    #[test]
    fn accepts_only_ten_minute_steps_up_to_one_hour() {
        for minute in [10, 20, 30, 40, 50, 60] {
            assert_eq!(
                normalize_auto_disconnect_timeout(&minute.to_string()),
                minute
            );
        }

        for invalid in ["", "0", "9", "11", "59", "61", "invalid"] {
            assert_eq!(
                normalize_auto_disconnect_timeout(invalid),
                DEFAULT_AUTO_DISCONNECT_TIMEOUT_MINUTES
            );
        }
    }
}

#[cfg(all(feature = "flutter", feature = "plugin_framework"))]
#[cfg(not(any(target_os = "android", target_os = "ios")))]
lazy_static::lazy_static! {
    static ref PLUGIN_BLOCK_INPUT_TXS: Arc<Mutex<HashMap<String, std_mpsc::Sender<MessageInput>>>> = Default::default();
    static ref PLUGIN_BLOCK_INPUT_TX_RX: (Arc<Mutex<std_mpsc::Sender<bool>>>, Arc<Mutex<std_mpsc::Receiver<bool>>>) = {
        let (tx, rx) = std_mpsc::channel();
        (Arc::new(Mutex::new(tx)), Arc::new(Mutex::new(rx)))
    };
}

// Block input is required for some special cases, such as privacy mode.
#[cfg(all(feature = "flutter", feature = "plugin_framework"))]
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub fn plugin_block_input(peer: &str, block: bool) -> bool {
    if let Some(tx) = PLUGIN_BLOCK_INPUT_TXS.lock().unwrap().get(peer) {
        let _ = tx.send(if block {
            MessageInput::BlockOnPlugin(peer.to_string())
        } else {
            MessageInput::BlockOffPlugin(peer.to_string())
        });
        match PLUGIN_BLOCK_INPUT_TX_RX
            .1
            .lock()
            .unwrap()
            .recv_timeout(std::time::Duration::from_millis(3_000))
        {
            Ok(b) => b == block,
            Err(..) => {
                log::error!("plugin_block_input timeout");
                false
            }
        }
    } else {
        false
    }
}

#[derive(Clone, Default)]
pub struct ConnInner {
    id: i32,
    tx: Option<Sender>,
    tx_video: Option<Sender>,
}

struct InputMouse {
    msg: MouseEvent,
    conn_id: i32,
    username: String,
    argb: u32,
    simulate: bool,
    show_cursor: bool,
}

enum MessageInput {
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    Mouse(InputMouse),
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    Key((KeyEvent, bool)),
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    Pointer((PointerDeviceEvent, i32)),
    BlockOn,
    BlockOff,
    #[cfg(all(feature = "flutter", feature = "plugin_framework"))]
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    BlockOnPlugin(String),
    #[cfg(all(feature = "flutter", feature = "plugin_framework"))]
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    BlockOffPlugin(String),
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PasteTriggerKey {
    V,
    Insert,
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
#[derive(Default)]
struct PasteTriggerEdgeState {
    v_down: bool,
    insert_down: bool,
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
impl PasteTriggerEdgeState {
    /// Returns true only for a new key edge. A `press` without a preceding
    /// `down` is a complete standalone edge and therefore does not latch the
    /// key. Repeated down/press messages remain suppressed until key-up.
    fn observe(&mut self, key: PasteTriggerKey, down: bool, press: bool) -> bool {
        let active = match key {
            PasteTriggerKey::V => &mut self.v_down,
            PasteTriggerKey::Insert => &mut self.insert_down,
        };

        if !down && !press {
            *active = false;
            return false;
        }
        if down {
            let is_new_edge = !*active;
            *active = true;
            return is_new_edge;
        }

        // Translate-mode standalone press: there is no matching key-up, so do
        // not latch it. If a real down is already active this is auto-repeat.
        !*active
    }
}

#[cfg(all(test, not(any(target_os = "android", target_os = "ios"))))]
mod paste_trigger_edge_state_tests {
    use super::{PasteTriggerEdgeState, PasteTriggerKey};

    #[test]
    fn suppresses_repeat_until_key_up_then_accepts_the_next_down() {
        let mut state = PasteTriggerEdgeState::default();

        assert!(state.observe(PasteTriggerKey::V, true, false));
        assert!(!state.observe(PasteTriggerKey::V, true, false));
        assert!(!state.observe(PasteTriggerKey::V, false, true));
        assert!(!state.observe(PasteTriggerKey::V, false, false));
        assert!(state.observe(PasteTriggerKey::V, true, false));
    }

    #[test]
    fn rapid_distinct_key_cycles_are_each_accepted_without_a_timer() {
        let mut state = PasteTriggerEdgeState::default();

        assert!(state.observe(PasteTriggerKey::V, true, false));
        assert!(!state.observe(PasteTriggerKey::V, false, false));
        assert!(state.observe(PasteTriggerKey::V, true, false));
    }

    #[test]
    fn standalone_press_is_accepted_without_latching_the_key() {
        let mut state = PasteTriggerEdgeState::default();

        assert!(state.observe(PasteTriggerKey::Insert, false, true));
        assert!(state.observe(PasteTriggerKey::Insert, false, true));
    }

    #[test]
    fn v_and_insert_edges_are_tracked_independently() {
        let mut state = PasteTriggerEdgeState::default();

        assert!(state.observe(PasteTriggerKey::V, true, false));
        assert!(state.observe(PasteTriggerKey::Insert, true, false));
        assert!(!state.observe(PasteTriggerKey::V, true, false));
        assert!(!state.observe(PasteTriggerKey::Insert, true, false));
    }
}

#[derive(Clone, Debug, Hash, Eq, PartialEq)]
pub struct SessionKey {
    peer_id: String,
    name: String,
    session_id: u64,
}

#[derive(Clone, Debug)]
struct Session {
    last_recv_time: Arc<Mutex<Instant>>,
    random_password: String,
    tfa: bool,
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
struct StartCmIpcPara {
    rx_to_cm: mpsc::UnboundedReceiver<ipc::Data>,
    tx_from_cm: mpsc::UnboundedSender<ipc::Data>,
    rx_desktop_ready: mpsc::Receiver<()>,
    tx_cm_stream_ready: mpsc::Sender<()>,
}

#[derive(Debug, Copy, Clone, Eq, PartialEq)]
pub enum AuthConnType {
    Remote,
    FileTransfer,
    PortForward,
    ViewCamera,
    Terminal,
}

impl AuthConnType {
    fn as_str(self) -> &'static str {
        match self {
            Self::Remote => "remote",
            Self::FileTransfer => "file_transfer",
            Self::PortForward => "port_forward",
            Self::ViewCamera => "view_camera",
            Self::Terminal => "terminal",
        }
    }
}

/// 피원격지(호스트) 관점 접속 인증 방식 — `[AccessAudit]` 로그용
#[derive(Debug, Clone, Copy)]
enum AccessAuthMethod {
    RegisteredRemoteUser,
    PermanentPassword,
    TemporaryPassword,
    RecentSession,
    TwoFactor,
}

enum PasswordValidationError {
    Invalid(String),
    RegistrationServiceUnavailable,
}

impl From<String> for PasswordValidationError {
    fn from(reason: String) -> Self {
        Self::Invalid(reason)
    }
}

impl AccessAuthMethod {
    fn as_audit_str(self) -> &'static str {
        match self {
            Self::RegisteredRemoteUser => "registered_remote_user",
            Self::PermanentPassword => "permanent_password",
            Self::TemporaryPassword => "temporary_password",
            Self::RecentSession => "recent_session",
            Self::TwoFactor => "2fa",
        }
    }
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
#[derive(Clone, Debug)]
enum TerminalUserToken {
    SelfUser,
    #[cfg(target_os = "windows")]
    CurrentLogonUser(crate::terminal_service::UserToken),
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
impl TerminalUserToken {
    fn to_terminal_service_token(&self) -> Option<crate::terminal_service::UserToken> {
        match self {
            TerminalUserToken::SelfUser => None,
            #[cfg(target_os = "windows")]
            TerminalUserToken::CurrentLogonUser(token) => Some(*token),
        }
    }
}
pub struct Connection {
    inner: ConnInner,
    display_idx: usize,
    stream: super::Stream,
    server: super::ServerPtrWeak,
    hash: Hash,
    credential_auth: Option<hbb_common::credential_auth::HostAuth>,
    read_jobs: Vec<fs::TransferJob>,
    // File-transfer audit state is kept on the controlled host because that is
    // where the connection ticket is available. The controller access token is
    // never forwarded to this process.
    pending_file_audits: HashMap<i32, PendingFileAudit>,
    timer: crate::RustDeskInterval,
    file_timer: crate::RustDeskInterval,
    last_file_progress_to_cm: Instant,
    file_transfer: Option<(String, bool)>,
    view_camera: bool,
    terminal: bool,
    port_forward_socket: Option<Framed<TcpStream, BytesCodec>>,
    port_forward_address: String,
    tx_to_cm: mpsc::UnboundedSender<ipc::Data>,
    authorized: bool,
    require_2fa: Option<totp_rs::TOTP>,
    keyboard: bool,
    clipboard: bool,
    audio: bool,
    file: bool,
    restart: bool,
    recording: bool,
    block_input: bool,
    last_test_delay: Option<Instant>,
    network_delay: u32,
    lock_after_session_end: bool,
    show_remote_cursor: bool,
    // by peer
    ip: String,
    // by peer
    disable_keyboard: bool,
    // by peer
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    show_my_cursor: bool,
    // by peer
    disable_clipboard: bool,
    // by peer
    disable_audio: bool,
    // by peer
    #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
    enable_file_transfer: bool,
    // by peer
    audio_sender: Option<MediaSender>,
    // audio by the remote peer/client
    tx_input: std_mpsc::Sender<MessageInput>,
    // handle input messages
    video_ack_required: bool,
    server_audit_conn: String,
    server_audit_file: String,
    server_audit_clipboard: String,
    // Last clipboard received from the controller (already summarized as a
    // client_to_host audit payload). Logged only when the operator actually
    // pastes on this host (Ctrl+V / Shift+Insert), so phantom records from
    // multi-session relay are avoided while real pastes are captured.
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    last_clipboard_audit_for_paste: Option<(Instant, Value)>,
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    paste_trigger_edge_state: PasteTriggerEdgeState,
    lr: LoginRequest,
    peer_argb: u32,
    session_last_recv_time: Option<Arc<Mutex<Instant>>>,
    chat_unanswered: bool,
    file_transferred: bool,
    device_remote_jobs: HashSet<i32>,
    // 드래그앤드롭으로 받은(client→host) 파일 transfer가 발생한 마지막 시점.
    // 직후 일정 시간 동안 호스트→클라이언트 방향 cliprdr file 메시지 송신을 잠시 미뤄
    // connection drop을 방지한다.
    #[cfg(target_os = "windows")]
    last_remote_drop_recv_at: Option<Instant>,
    #[cfg(windows)]
    portable: PortableState,
    from_switch: bool,
    voice_call_request_timestamp: Option<NonZeroI64>,
    voice_calling: bool,
    options_in_login: Option<OptionMessage>,
    #[cfg(not(any(target_os = "ios")))]
    pressed_modifiers: HashSet<rdev::Key>,
    #[cfg(target_os = "linux")]
    linux_headless_handle: LinuxHeadlessHandle,
    closed: bool,
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    start_cm_ipc_para: Option<StartCmIpcPara>,
    auto_disconnect_timer: Option<(Instant, u64)>,
    authed_conn_id: Option<self::raii::AuthedConnID>,
    file_remove_log_control: FileRemoveLogControl,
    last_supported_encoding: Option<SupportedEncoding>,
    services_subed: bool,
    delayed_read_dir: Option<(String, bool)>,
    #[cfg(target_os = "macos")]
    retina: Retina,
    follow_remote_cursor: bool,
    follow_remote_window: bool,
    multi_ui_session: bool,
    tx_from_authed: mpsc::UnboundedSender<ipc::Data>,
    printer_data: Vec<(Instant, String, Vec<u8>)>,
    // For post requests that need to be sent sequentially.
    // eg. post_conn_audit
    tx_post_seq: mpsc::UnboundedSender<(String, Value)>,
    terminal_service_id: String,
    terminal_persistent: bool,
    scope_violation_messages: HashSet<&'static str>,
    // The user token must be set when terminal is enabled.
    // 0 indicates SYSTEM user
    // other values indicate current user
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    terminal_user_token: Option<TerminalUserToken>,
    terminal_generic_service: Option<Box<GenericService>>,
}

impl ConnInner {
    pub fn new(id: i32, tx: Option<Sender>, tx_video: Option<Sender>) -> Self {
        Self { id, tx, tx_video }
    }
}

impl Subscriber for ConnInner {
    #[inline]
    fn id(&self) -> i32 {
        self.id
    }

    #[inline]
    fn send(&mut self, msg: Arc<Message>) {
        // Send SwitchDisplay on the same channel as VideoFrame to avoid send order problems.
        let tx_by_video = match &msg.union {
            Some(message::Union::VideoFrame(_)) => true,
            Some(message::Union::Misc(misc)) => match &misc.union {
                Some(misc::Union::SwitchDisplay(_)) => true,
                _ => false,
            },
            _ => false,
        };
        let tx = if tx_by_video {
            self.tx_video.as_mut()
        } else {
            self.tx.as_mut()
        };
        tx.map(|tx| {
            allow_err!(tx.send((Instant::now(), msg)));
        });
    }
}

const TEST_DELAY_TIMEOUT: Duration = Duration::from_secs(1);
const SEC30: Duration = Duration::from_secs(30);
const H1: Duration = Duration::from_secs(3600);
const MILLI1: Duration = Duration::from_millis(1);
const FILE_PROGRESS_UPDATE_INTERVAL: Duration = Duration::from_millis(500);
const SEND_TIMEOUT_VIDEO: u64 = 12_000;
const SEND_TIMEOUT_OTHER: u64 = SEND_TIMEOUT_VIDEO * 10;
const SESSION_TIMEOUT: Duration = Duration::from_secs(30);

impl Connection {
    pub async fn start(
        addr: SocketAddr,
        stream: super::Stream,
        id: i32,
        server: super::ServerPtrWeak,
    ) {
        let _diagnostic = crate::connection_diagnostics::Span::lifetime("host", &id.to_string(), "connection");
        let mut diagnostic_first_video = true;
        let mut diagnostic_sample = Instant::now();
        let _raii_id = raii::ConnectionID::new(id);
        // A failed migration must leave the previous password usable. Run the
        // memory-hard work off the network executor; the salt is never rotated.
        if let Ok(Err(err)) = tokio::task::spawn_blocking(Config::migrate_permanent_password).await {
            log::warn!("Permanent credential migration deferred; old credential retained: {err}");
        }
        let mut hash = Hash {
            salt: Config::get_salt(),
            challenge: Config::get_auto_password(6),
            approve_mode: password::approve_mode().as_str().to_owned(),
            ..Default::default()
        };
        let credential_auth = hbb_common::credential_auth::HostAuth::new(&mut hash, &Config::get_key_pair().0);
        let (tx_from_cm_holder, mut rx_from_cm) = mpsc::unbounded_channel::<ipc::Data>();
        // holding tx_from_cm_holder to avoid cpu burning of rx_from_cm.recv when all sender closed
        let tx_from_cm = tx_from_cm_holder.clone();
        let (tx_to_cm, rx_to_cm) = mpsc::unbounded_channel::<ipc::Data>();
        let (tx, mut rx) = mpsc::unbounded_channel::<(Instant, Arc<Message>)>();
        let (tx_video, mut rx_video) = mpsc::unbounded_channel::<(Instant, Arc<Message>)>();
        let (tx_input, _rx_input) = std_mpsc::channel();
        let (tx_from_authed, mut rx_from_authed) = mpsc::unbounded_channel::<ipc::Data>();
        let mut hbbs_rx = crate::hbbs_http::sync::signal_receiver();
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        let (tx_cm_stream_ready, _rx_cm_stream_ready) = mpsc::channel(1);
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        let (_tx_desktop_ready, rx_desktop_ready) = mpsc::channel(1);
        #[cfg(target_os = "linux")]
        let linux_headless_handle =
            LinuxHeadlessHandle::new(_rx_cm_stream_ready, _tx_desktop_ready);

        let (tx_post_seq, rx_post_seq) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            Self::post_seq_loop(rx_post_seq).await;
        });

        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        let tx_cloned = tx.clone();
        let mut conn = Self {
            inner: ConnInner {
                id,
                tx: Some(tx),
                tx_video: Some(tx_video),
            },
            require_2fa: crate::auth_2fa::get_2fa(None),
            display_idx: *display_service::PRIMARY_DISPLAY_IDX,
            stream,
            server,
            hash,
            credential_auth,
            read_jobs: Vec::new(),
            pending_file_audits: HashMap::new(),
            timer: crate::rustdesk_interval(time::interval(SEC30)),
            file_timer: crate::rustdesk_interval(time::interval(SEC30)),
            last_file_progress_to_cm: Instant::now(),
            file_transfer: None,
            view_camera: false,
            terminal: false,
            port_forward_socket: None,
            port_forward_address: "".to_owned(),
            tx_to_cm,
            authorized: false,
            keyboard: Connection::permission("enable-keyboard"),
            clipboard: Connection::permission("enable-clipboard"),
            audio: Connection::permission("enable-audio"),
            // to-do: make sure is the option correct here
            file: Connection::permission(keys::OPTION_ENABLE_FILE_TRANSFER),
            restart: Connection::permission("enable-remote-restart"),
            recording: Connection::permission("enable-record-session"),
            block_input: Connection::permission("enable-block-input"),
            last_test_delay: None,
            network_delay: 0,
            lock_after_session_end: false,
            show_remote_cursor: false,
            follow_remote_cursor: false,
            follow_remote_window: false,
            multi_ui_session: false,
            ip: "".to_owned(),
            disable_audio: false,
            #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
            enable_file_transfer: false,
            disable_clipboard: false,
            disable_keyboard: false,
            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            show_my_cursor: false,
            tx_input,
            video_ack_required: false,
            server_audit_conn: "".to_owned(),
            server_audit_file: "".to_owned(),
            server_audit_clipboard: "".to_owned(),
            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            last_clipboard_audit_for_paste: None,
            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            paste_trigger_edge_state: PasteTriggerEdgeState::default(),
            lr: Default::default(),
            peer_argb: 0u32,
            session_last_recv_time: None,
            chat_unanswered: false,
            file_transferred: false,
            device_remote_jobs: HashSet::new(),
            #[cfg(target_os = "windows")]
            last_remote_drop_recv_at: None,
            #[cfg(windows)]
            portable: Default::default(),
            from_switch: false,
            audio_sender: None,
            voice_call_request_timestamp: None,
            voice_calling: false,
            options_in_login: None,
            #[cfg(not(any(target_os = "ios")))]
            pressed_modifiers: Default::default(),
            #[cfg(target_os = "linux")]
            linux_headless_handle,
            closed: false,
            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            start_cm_ipc_para: Some(StartCmIpcPara {
                rx_to_cm,
                tx_from_cm,
                rx_desktop_ready,
                tx_cm_stream_ready,
            }),
            auto_disconnect_timer: None,
            authed_conn_id: None,
            file_remove_log_control: FileRemoveLogControl::new(id),
            last_supported_encoding: None,
            services_subed: false,
            delayed_read_dir: None,
            #[cfg(target_os = "macos")]
            retina: Retina::default(),
            tx_from_authed,
            printer_data: Vec::new(),
            tx_post_seq,
            terminal_service_id: "".to_owned(),
            terminal_persistent: false,
            scope_violation_messages: HashSet::new(),
            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            terminal_user_token: None,
            terminal_generic_service: None,
        };
        let addr = hbb_common::try_into_v4(addr);
        if !conn.on_open(addr).await {
            conn.closed = true;
            // sleep to ensure msg got received.
            sleep(1.).await;
            return;
        }
        #[cfg(target_os = "android")]
        start_channel(rx_to_cm, tx_from_cm);
        #[cfg(target_os = "android")]
        conn.send_permission(Permission::Keyboard, conn.keyboard)
            .await;
        #[cfg(not(target_os = "android"))]
        if !conn.keyboard {
            conn.send_permission(Permission::Keyboard, false).await;
        }
        if !conn.clipboard {
            conn.send_permission(Permission::Clipboard, false).await;
        }
        if !conn.audio {
            conn.send_permission(Permission::Audio, false).await;
        }
        if !conn.file {
            conn.send_permission(Permission::File, false).await;
        }
        if !conn.restart {
            conn.send_permission(Permission::Restart, false).await;
        }
        if !conn.recording {
            conn.send_permission(Permission::Recording, false).await;
        }
        if !conn.block_input {
            conn.send_permission(Permission::BlockInput, false).await;
        }
        let mut test_delay_timer =
            crate::rustdesk_interval(time::interval_at(Instant::now(), TEST_DELAY_TIMEOUT));
        let mut last_recv_time = Instant::now();

        conn.stream.set_send_timeout(
            if conn.file_transfer.is_some() || conn.port_forward_socket.is_some() || conn.terminal {
                SEND_TIMEOUT_OTHER
            } else {
                SEND_TIMEOUT_VIDEO
            },
        );

        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        std::thread::spawn(move || Self::handle_input(_rx_input, tx_cloned));
        let mut second_timer = crate::rustdesk_interval(time::interval(Duration::from_secs(1)));

        #[cfg(feature = "unix-file-copy-paste")]
        let rx_clip_holder;
        let mut rx_clip;
        let _tx_clip: mpsc::UnboundedSender<i32>;
        #[cfg(feature = "unix-file-copy-paste")]
        {
            rx_clip_holder = (
                clipboard::get_rx_cliprdr_server(id),
                crate::SimpleCallOnReturn {
                    b: true,
                    f: Box::new(move || {
                        clipboard::remove_channel_by_conn_id(id);
                    }),
                },
            );
            rx_clip = rx_clip_holder.0.lock().await;
        }
        #[cfg(not(feature = "unix-file-copy-paste"))]
        {
            (_tx_clip, rx_clip) = mpsc::unbounded_channel::<i32>();
        }

        loop {
            tokio::select! {
                // biased; // video has higher priority // causing test_delay_timer failed while transferring big file

                Some(data) = rx_from_cm.recv() => {
                    match data {
                        ipc::Data::Authorize => {
                            conn.require_2fa.take();
                            conn.send_logon_response().await;
                            if conn.port_forward_socket.is_some() {
                                break;
                            }
                        }
                        ipc::Data::Close => {
                            conn.chat_unanswered = false; // seen
                            conn.file_transferred = false; //seen
                            conn.send_close_reason_no_retry("").await;
                            conn.on_close("connection manager", true).await;
                            break;
                        }
                        ipc::Data::CmErr(e) => {
                            if e != "expected" {
                                // cm closed before connection
                                conn.on_close(&format!("connection manager error: {}", e), false).await;
                                break;
                            }
                        }
                        ipc::Data::ChatMessage{text} => {
                            let mut misc = Misc::new();
                            misc.set_chat_message(ChatMessage {
                                text,
                                ..Default::default()
                            });
                            let mut msg_out = Message::new();
                            msg_out.set_misc(misc);
                            conn.send(msg_out).await;
                            conn.chat_unanswered = false;
                        }
                        #[cfg(windows)]
                        ipc::Data::OpenFileTransferFolder {
                            path,
                            selected_name,
                            ..
                        } => {
                            let mut misc = Misc::new();
                            misc.set_open_file_transfer(OpenFileTransfer {
                                dir: path,
                                selected_name: selected_name.unwrap_or_default(),
                                ..Default::default()
                            });
                            let mut msg_out = Message::new();
                            msg_out.set_misc(misc);
                            conn.send(msg_out).await;
                        }
                        #[cfg(windows)]
                        ipc::Data::DirectFileTransfer {
                            source_path,
                            result: None,
                        } => {
                            if let Err(err) = conn.start_direct_file_transfer(source_path).await {
                                log::error!("Failed to start direct Downloads transfer: {err}");
                            }
                        }
                        ipc::Data::SwitchPermission{name, enabled} => {
                            log::info!("Change permission {} -> {}", name, enabled);
                            if &name == "keyboard" {
                                conn.keyboard = enabled;
                                conn.send_permission(Permission::Keyboard, enabled).await;
                                if let Some(s) = conn.server.upgrade() {
                                    s.write().unwrap().subscribe(
                                        super::clipboard_service::NAME,
                                        conn.inner.clone(), conn.can_sub_clipboard_service());
                                    #[cfg(feature = "unix-file-copy-paste")]
                                    s.write().unwrap().subscribe(
                                        super::clipboard_service::FILE_NAME,
                                        conn.inner.clone(),
                                        conn.can_sub_file_clipboard_service(),
                                    );
                                    s.write().unwrap().subscribe(
                                        NAME_CURSOR,
                                        conn.inner.clone(), enabled || conn.show_remote_cursor);
                                }
                            } else if &name == "clipboard" {
                                conn.clipboard = enabled;
                                conn.send_permission(Permission::Clipboard, enabled).await;
                                if let Some(s) = conn.server.upgrade() {
                                    s.write().unwrap().subscribe(
                                        super::clipboard_service::NAME,
                                        conn.inner.clone(), conn.can_sub_clipboard_service());
                                }
                            } else if &name == "audio" {
                                conn.audio = enabled;
                                conn.send_permission(Permission::Audio, enabled).await;
                                if conn.authorized {
                                    if let Some(s) = conn.server.upgrade() {
                                        if conn.is_authed_view_camera_conn() {
                                            if conn.voice_calling || !conn.audio_enabled() {
                                                s.write().unwrap().subscribe(
                                                    super::audio_service::NAME,
                                                    conn.inner.clone(), conn.audio_enabled());
                                            }
                                        } else {
                                            s.write().unwrap().subscribe(
                                                super::audio_service::NAME,
                                                conn.inner.clone(), conn.audio_enabled());
                                        }
                                    }
                                }
                            } else if &name == "file" {
                                conn.file = enabled;
                                conn.send_permission(Permission::File, enabled).await;
                                #[cfg(any(
                                    target_os = "windows",
                                    feature = "unix-file-copy-paste"
                                ))]
                                conn.send_to_cm(ipc::Data::ClipboardFileEnabled(
                                    conn.file_transfer_enabled(),
                                ));
                                #[cfg(feature = "unix-file-copy-paste")]
                                if !enabled {
                                    conn.try_empty_file_clipboard();
                                }
                                #[cfg(feature = "unix-file-copy-paste")]
                                if let Some(s) = conn.server.upgrade() {
                                    s.write().unwrap().subscribe(
                                        super::clipboard_service::FILE_NAME,
                                        conn.inner.clone(),
                                        conn.can_sub_file_clipboard_service(),
                                    );
                                }
                            } else if &name == "restart" {
                                conn.restart = enabled;
                                conn.send_permission(Permission::Restart, enabled).await;
                            } else if &name == "recording" {
                                conn.recording = enabled;
                                conn.send_permission(Permission::Recording, enabled).await;
                            } else if &name == "block_input" {
                                conn.block_input = enabled;
                                conn.send_permission(Permission::BlockInput, enabled).await;
                            }
                        }
                        ipc::Data::RawMessage(bytes) => {
                            // A write-side Done/Error from the host connection
                            // manager is the durable completion point for an
                            // UPLOAD (controller -> host).
                            conn.capture_enterprise_file_outcome_from_cm(&bytes);
                            allow_err!(conn.stream.send_raw(bytes).await);
                        }
                        ipc::Data::FileTransferAuditOutcome { id, succeeded } => {
                            if conn
                                .pending_file_audits
                                .get(&id)
                                .map(|pending| {
                                    pending.direction == EnterpriseFileDirection::Upload
                                })
                                .unwrap_or(false)
                            {
                                conn.post_enterprise_file_outcome(
                                    id,
                                    if succeeded { "COMPLETED" } else { "FAILED" },
                                );
                            }
                        }
                        #[cfg(target_os = "windows")]
                        ipc::Data::ClipboardFile(clip) => {
                            if !conn.is_remote() {
                                continue;
                            }
                            // 드래그앤드롭으로 호스트가 막 파일을 받은 직후에는, 호스트 탐색기에서
                            // 임의 파일을 잘라내기/복사/붙여넣기 할 때 cliprdr 메시지가 stream을
                            // 깨뜨리며 connection drop을 유발하는 사례가 있다.
                            // grace period(기본 60초) 안에 흘러나가는 file 관련 cliprdr 메시지는
                            // 모두 skip 하여 connection 안정성을 우선한다. (텍스트/이미지 클립보드는
                            // 별도 채널이므로 이 가드의 영향을 받지 않는다.)
                            const REMOTE_DROP_CLIPRDR_GRACE_MS: u64 = 60_000;
                            let in_drop_grace =
                                conn.last_remote_drop_recv_at.map_or(false, |t| {
                                    t.elapsed()
                                        < Duration::from_millis(REMOTE_DROP_CLIPRDR_GRACE_MS)
                                });
                            let is_file_related_clip = matches!(
                                &clip,
                                clipboard::ClipboardFile::Files { .. }
                                    | clipboard::ClipboardFile::FormatList { .. }
                                    | clipboard::ClipboardFile::FormatDataRequest { .. }
                                    | clipboard::ClipboardFile::FormatDataResponse { .. }
                                    | clipboard::ClipboardFile::FileContentsRequest { .. }
                                    | clipboard::ClipboardFile::FileContentsResponse { .. }
                            );
                            // Generation-bound streaming has its own request IDs,
                            // flow control and cancellation; only legacy traffic
                            // needs the historical drop workaround.
                            let streaming_advertisement = matches!(&clip,
                                clipboard::ClipboardFile::FormatList { format_list }
                                    if clipboard::file_stream::generation(format_list) != 0);
                            if in_drop_grace && is_file_related_clip && !streaming_advertisement {
                                log::info!(
                                    "Skip outbound cliprdr message within remote-drop grace period to avoid connection drop: {:?}",
                                    std::mem::discriminant(&clip)
                                );
                                continue;
                            }
                            let mut clipboard_audit_after_send: Option<Value> = None;
                            match &clip {
                                clipboard::ClipboardFile::Files {
                                    files,
                                    source_application,
                                } => {
                                    let files_audit: Vec<(String, i64)> = files.iter().map(|(f, s)| {
                                        (f.clone(), *s as i64)
                                    }).collect();
                                    clipboard_audit_after_send = Some(
                                        crate::clipboard_audit::summarize_files_with_source(
                                            crate::clipboard_audit::ClipboardAuditDirection::HostToClient,
                                            &files_audit,
                                            crate::clipboard_audit::ClipboardSourceApplication::from_proto_i32(*source_application),
                                            &conn.ip,
                                        ),
                                    );
                                    conn.post_file_audit(
                                        FileAuditType::RemoteSend,
                                        "",
                                        files_audit,
                                        json!({}),
                                    );
                                }
                                clipboard::ClipboardFile::FormatList { format_list } => {
                                    // 서버 → 클라이언트 클립보드 파일 전송 감지
                                    let has_file_format = format_list.iter().any(|(_, format)| {
                                        format.contains("FileGroupDescriptor") ||
                                        format.contains("FileContents")
                                    });
                                    if has_file_format {
                                        log::info!("Clipboard file transfer detected from server to client");
                                        conn.post_file_audit(
                                            FileAuditType::RemoteSend,
                                            "clipboard",
                                            vec![("clipboard file transfer".to_string(), 0i64)],
                                            json!({}),
                                        );
                                    }
                                }
                                _ => {}
                            }
                            // 모든 클립보드 메시지 전송
                            let clip_summary = clip.diagnostic_summary();
                            let clip_started = Instant::now();
                            if let Some(summary) = &clip_summary {
                                log::info!("[ClipboardFile] stage=network.send.begin conn={} {}", conn.inner.id(), summary);
                            }
                            if let Err(err) = conn.stream.send(&clip_2_msg(clip)).await {
                                log::error!("Failed to send clipboard file metadata: {}", err);
                                log::warn!("[ClipboardFile] stage=network.send.failed conn={} elapsed_ms={} summary={:?}",
                                    conn.inner.id(), clip_started.elapsed().as_millis(), clip_summary);
                            } else if let Some(info) = clipboard_audit_after_send {
                                conn.post_clipboard_audit(
                                    info,
                                    EnterpriseClipboardAction::Synced,
                                );
                            }
                            if let Some(summary) = &clip_summary {
                                log::info!("[ClipboardFile] stage=network.send.end conn={} elapsed_ms={} {}",
                                    conn.inner.id(), clip_started.elapsed().as_millis(), summary);
                            }
                        }
                        ipc::Data::PrivacyModeState((_, state, impl_key)) => {
                            let msg_out = match state {
                                privacy_mode::PrivacyModeState::OffSucceeded => {
                                    crate::common::make_privacy_mode_msg(
                                        back_notification::PrivacyModeState::PrvOffSucceeded,
                                        impl_key,
                                    )
                                }
                                privacy_mode::PrivacyModeState::OffByPeer => {
                                    crate::common::make_privacy_mode_msg(
                                        back_notification::PrivacyModeState::PrvOffByPeer,
                                        impl_key,
                                    )
                                }
                                privacy_mode::PrivacyModeState::OffUnknown => {
                                     crate::common::make_privacy_mode_msg(
                                        back_notification::PrivacyModeState::PrvOffUnknown,
                                        impl_key,
                                    )
                                }
                            };
                            conn.send(msg_out).await;
                        }
                        #[cfg(windows)]
                        ipc::Data::DataPortableService(ipc::DataPortableService::RequestStart) => {
                            if let Err(e) = portable_client::start_portable_service(portable_client::StartPara::Direct) {
                                log::error!("Failed to start portable service from cm: {:?}", e);
                            }
                        }
                        ipc::Data::SwitchSidesBack => {
                            let mut misc = Misc::new();
                            misc.set_switch_back(SwitchBack::default());
                            let mut msg = Message::new();
                            msg.set_misc(misc);
                            conn.send(msg).await;
                        }
                        ipc::Data::VoiceCallResponse(accepted) => {
                            conn.handle_voice_call(accepted).await;
                        }
                        ipc::Data::CloseVoiceCall(_reason) => {
                            log::debug!("Close the voice call from the ipc.");
                            conn.close_voice_call().await;
                            // Notify the peer that we closed the voice call.
                            let msg = new_voice_call_request(false);
                            conn.send(msg).await;
                        }
                        _ => {}
                    }
                },
                res = conn.stream.next() => {
                    if let Some(res) = res {
                        match res {
                            Err(err) => {
                                conn.on_close(&err.to_string(), true).await;
                                break;
                            },
                            Ok(bytes) => {
                                last_recv_time = Instant::now();
                                conn.session_last_recv_time.as_mut().map(|t| *t.lock().unwrap() = Instant::now());
                                if let Ok(msg_in) = Message::parse_from_bytes(&bytes) {
                                    if !conn.on_message(msg_in).await {
                                        break;
                                    }
                                    if conn.port_forward_socket.is_some() && conn.authorized {
                                        log::info!("Port forward, last_test_delay is none: {}", conn.last_test_delay.is_none());
                                        // Avoid TestDelay reply injection into rdp data stream
                                        if conn.last_test_delay.is_none() {
                                            break;
                                        }
                                    }
                                }
                            }
                        }
                    } else {
                        conn.on_close("Reset by the peer", true).await;
                        break;
                    }
                },
                _ = conn.file_timer.tick() => {
                    if !conn.read_jobs.is_empty() {
                        if conn.last_file_progress_to_cm.elapsed() >= FILE_PROGRESS_UPDATE_INTERVAL {
                            conn.send_to_cm(ipc::Data::FileTransferLog(("transfer".to_string(), fs::serialize_transfer_jobs(&conn.read_jobs))));
                            conn.last_file_progress_to_cm = Instant::now();
                        }
                        match fs::handle_read_jobs(&mut conn.read_jobs, &mut conn.stream).await {
                            Ok((log, outcomes)) => {
                                if !log.is_empty() {
                                    conn.send_to_cm(ipc::Data::FileTransferLog(("transfer".to_string(), log)));
                                }
                                for outcome in outcomes {
                                    let is_download = conn.pending_file_audits
                                        .get(&outcome.id)
                                        .map(|pending| pending.direction == EnterpriseFileDirection::Download)
                                        .unwrap_or(false);
                                    if is_download {
                                        if outcome.succeeded {
                                            if let Some(pending) = conn.pending_file_audits.get_mut(&outcome.id) {
                                                pending.source_finished = true;
                                            }
                                        } else {
                                            conn.post_enterprise_file_outcome(outcome.id, "FAILED");
                                        }
                                    }
                                }
                            }
                            Err(err) =>  {
                                conn.on_close(&err.to_string(), false).await;
                                break;
                            }
                        }
                    } else {
                        conn.file_timer = crate::rustdesk_interval(time::interval_at(Instant::now() + SEC30, SEC30));
                    }
                }
                Ok(conns) = hbbs_rx.recv() => {
                    if conns.contains(&id) {
                        conn.send_close_reason_no_retry("Closed manually by web console").await;
                        conn.on_close("web console", true).await;
                        break;
                    }
                }
                Some((instant, value)) = rx_video.recv() => {
                    let diagnostic_sending_first = diagnostic_first_video
                        && matches!(&value.union, Some(message::Union::VideoFrame(_)));
                    if diagnostic_sending_first {
                        diagnostic_first_video = false;
                        crate::connection_diagnostics::event("host", &conn.lr.session_id.to_string(), "video.first_queued", &[
                            ("duration_ms", &instant.elapsed().as_millis().to_string()),
                        ]);
                    }
                    if !conn.video_ack_required {
                        if let Some(message::Union::VideoFrame(vf)) = &value.union {
                            video_service::notify_video_frame_fetched(vf.display as usize, id, Some(instant.into()));
                        }
                    }
                    if let Err(err) = conn.stream.send(&value as &Message).await {
                        conn.on_close(&err.to_string(), false).await;
                        break;
                    }
                    if diagnostic_sending_first {
                        crate::connection_diagnostics::event("host", &conn.lr.session_id.to_string(), "video.first_sent", &[]);
                        if conn.view_camera {
                            crate::camera_diagnostics::checkpoint(conn.lr.session_id, "video.first_sent", format_args!(""));
                        }
                    }
                },
                Some((instant, value)) = rx.recv() => {
                    let latency = instant.elapsed().as_millis() as i64;
                    #[allow(unused_mut)]
                    let mut msg = value;
                    let mut clipboard_audit_after_send: Option<Value> = None;

                    if latency > 1000 {
                        match &msg.union {
                            Some(message::Union::AudioFrame(_)) => {
                                // log::info!("audio frame latency {}", instant.elapsed().as_secs_f32());
                                continue;
                            }
                            _ => {}
                        }
                    }
                    match &msg.union {
                        Some(message::Union::Misc(m)) => {
                            match &m.union {
                                Some(misc::Union::StopService(_)) => {
                                    conn.send_close_reason_no_retry("").await;
                                    conn.on_close("stop service", false).await;
                                    break;
                                }
                                _ => {},
                            }
                        }
                        Some(message::Union::PeerInfo(_pi)) => {
                            conn.refresh_video_display(None);
                            #[cfg(target_os = "macos")]
                            conn.retina.set_displays(&_pi.displays);
                        }
                        Some(message::Union::CursorPosition(pos)) => {
                            #[cfg(not(any(target_os = "android", target_os = "ios")))]
                            {
                                if conn.follow_remote_cursor {
                                    conn.handle_cursor_switch_display(pos.clone()).await;
                                }
                            }
                            #[cfg(target_os = "macos")]
                            if let Some(new_msg) = conn.retina.on_cursor_pos(&pos, conn.display_idx) {
                                msg = Arc::new(new_msg);
                            }
                        }
                        Some(message::Union::Clipboard(clipboard)) => {
                            clipboard_audit_after_send = Some(
                                crate::clipboard_audit::summarize_multi_clipboards(
                                    crate::clipboard_audit::ClipboardAuditDirection::HostToClient,
                                    std::slice::from_ref(clipboard),
                                    &conn.ip,
                                ),
                            );
                        }
                        Some(message::Union::MultiClipboards(_multi_clipboards)) => {
                            let audit_info =
                                crate::clipboard_audit::summarize_multi_clipboards(
                                    crate::clipboard_audit::ClipboardAuditDirection::HostToClient,
                                    &_multi_clipboards.clipboards,
                                    &conn.ip,
                                );
                            #[cfg(not(target_os = "ios"))]
                            if let Some(msg_out) = crate::clipboard::get_msg_if_not_support_multi_clip(&conn.lr.version, &conn.lr.my_platform, _multi_clipboards) {
                                let translated_audit = match msg_out.union.as_ref() {
                                    Some(message::Union::Clipboard(clipboard)) => Some(
                                        crate::clipboard_audit::summarize_multi_clipboards(
                                            crate::clipboard_audit::ClipboardAuditDirection::HostToClient,
                                            std::slice::from_ref(clipboard),
                                            &conn.ip,
                                        ),
                                    ),
                                    Some(message::Union::MultiClipboards(clipboards)) => Some(
                                        crate::clipboard_audit::summarize_multi_clipboards(
                                            crate::clipboard_audit::ClipboardAuditDirection::HostToClient,
                                            &clipboards.clipboards,
                                            &conn.ip,
                                        ),
                                    ),
                                    _ => None,
                                };
                                if let Err(err) = conn.stream.send(&msg_out).await {
                                    conn.on_close(&err.to_string(), false).await;
                                    break;
                                }
                                if let Some(info) = translated_audit {
                                    conn.post_clipboard_audit(
                                        info,
                                        EnterpriseClipboardAction::Synced,
                                    );
                                }
                                continue;
                            }
                            clipboard_audit_after_send = Some(audit_info);
                        }
                        _ => {}
                    }

                    let msg: &Message = &msg;
                    if let Err(err) = conn.stream.send(msg).await {
                        conn.on_close(&err.to_string(), false).await;
                        break;
                    }
                    if let Some(info) = clipboard_audit_after_send {
                        conn.post_clipboard_audit(info, EnterpriseClipboardAction::Synced);
                    }
                },
                Some(data) = rx_from_authed.recv() => {
                    match data {
                        #[cfg(all(target_os = "windows", feature = "flutter"))]
                        ipc::Data::PrinterData(data) => {
                            if config::Config::get_bool_option(config::keys::OPTION_ENABLE_REMOTE_PRINTER) {
                                conn.send_printer_request(data).await;
                            } else {
                                conn.send_remote_printing_disallowed().await;
                            }
                        }
                        _ => {}
                    }
                }
                _ = second_timer.tick() => {
                    #[cfg(windows)]
                    conn.portable_check();
                    conn.sync_auto_disconnect_timer();
                    conn.send_auto_disconnect_status().await;
                    if let Some((instant, minute)) = conn.auto_disconnect_timer.as_ref() {
                        if instant.elapsed().as_secs() >= minute * 60 {
                            conn.send_close_reason_no_retry("Connection failed due to inactivity").await;
                            conn.on_close("auto disconnect", true).await;
                            break;
                        }
                    }
                    conn.file_remove_log_control.on_timer().drain(..).map(|x| conn.send_to_cm(x)).count();
                    #[cfg(feature = "hwcodec")]
                    conn.update_supported_encoding();
                }
                _ = test_delay_timer.tick() => {
                    if diagnostic_sample.elapsed() >= Duration::from_secs(10) {
                        diagnostic_sample = Instant::now();
                        let qos = video_service::VIDEO_QOS.lock().unwrap();
                        crate::connection_diagnostics::event("host", &conn.lr.session_id.to_string(), "video.sample", &[
                            ("delay_ms", &conn.network_delay.to_string()),
                            ("fps", &qos.fps().to_string()), ("bitrate", &qos.bitrate().to_string()),
                            ("authorized", &conn.authorized.to_string()),
                        ]);
                    }
                    if last_recv_time.elapsed() >= SEC30 {
                        conn.on_close("Timeout", true).await;
                        break;
                    }
                    // The control end will jump out of the loop after receiving LoginResponse and will not reply to the TestDelay
                    if conn.last_test_delay.is_none() && !(conn.port_forward_socket.is_some() && conn.authorized) {
                        conn.last_test_delay = Some(Instant::now());
                        let mut msg_out = Message::new();
                        msg_out.set_test_delay(TestDelay{
                            last_delay: conn.network_delay,
                            target_bitrate: video_service::VIDEO_QOS.lock().unwrap().bitrate(),
                            ..Default::default()
                        });
                        conn.send(msg_out.into()).await;
                    }
                    if conn.is_authed_remote_conn() || conn.view_camera {
                        if let Some(last_test_delay) = conn.last_test_delay {
                            video_service::VIDEO_QOS.lock().unwrap().user_delay_response_elapsed(id, last_test_delay.elapsed().as_millis());
                        }
                    }
                }
                clip_file = rx_clip.recv() => match clip_file {
                    Some(_clip) => {
                        #[cfg(feature = "unix-file-copy-paste")]
                        if crate::is_support_file_copy_paste(&conn.lr.version)
                        {
                            conn.handle_file_clip(_clip).await;
                        }
                    }
                    None => {
                        //
                    }
                },
            }
        }

        #[cfg(feature = "unix-file-copy-paste")]
        {
            conn.try_empty_file_clipboard();
        }

        if let Some(video_privacy_conn_id) = privacy_mode::get_privacy_mode_conn_id() {
            if video_privacy_conn_id == id {
                let _ = Self::turn_off_privacy_to_msg(id);
            }
        }
        #[cfg(all(feature = "flutter", feature = "plugin_framework"))]
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        crate::plugin::handle_listen_event(
            crate::plugin::EVENT_ON_CONN_CLOSE_SERVER.to_owned(),
            conn.lr.my_id.clone(),
        );
        video_service::notify_video_frame_fetched_by_conn_id(id, None);
        if let Err(err) = conn.try_port_forward_loop(&mut rx_from_cm).await {
            conn.on_close(&err.to_string(), false).await;
            raii::AuthedConnID::check_remove_session(conn.inner.id(), conn.session_key());
        }

        if conn.authorized {
            // The peer may close immediately after its last upload block while
            // the host connection manager is still flushing/renaming the
            // destination file. Give that local terminal Done/Error a short
            // chance to win over cleanup so a successful upload is not audited
            // as CANCELLED merely because of channel scheduling.
            if conn
                .pending_file_audits
                .values()
                .any(|pending| pending.direction == EnterpriseFileDirection::Upload)
            {
                let drain_deadline = Instant::now() + Duration::from_millis(750);
                while conn
                    .pending_file_audits
                    .values()
                    .any(|pending| pending.direction == EnterpriseFileDirection::Upload)
                {
                    let remaining = drain_deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        break;
                    }
                    match time::timeout(remaining, rx_from_cm.recv()).await {
                        Ok(Some(ipc::Data::RawMessage(bytes))) => {
                            conn.capture_enterprise_file_outcome_from_cm(&bytes);
                        }
                        Ok(Some(ipc::Data::FileTransferAuditOutcome { id, succeeded })) => {
                            conn.post_enterprise_file_outcome(
                                id,
                                if succeeded { "COMPLETED" } else { "FAILED" },
                            );
                        }
                        Ok(Some(_)) => {}
                        Ok(None) | Err(_) => break,
                    }
                }
            }
            let unfinished_file_jobs: Vec<i32> = conn.pending_file_audits.keys().copied().collect();
            for job_id in unfinished_file_jobs {
                conn.post_enterprise_file_outcome(job_id, "CANCELLED");
            }
            conn.post_conn_audit(json!({
                "action": "close",
            }));
        }
        if let Some(s) = conn.server.upgrade() {
            let mut s = s.write().unwrap();
            s.remove_connection(&conn.inner);
            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            try_stop_record_cursor_pos();
        }
        conn.on_close("End", true).await;
        log::info!("#{} connection loop exited", id);
    }

    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    fn handle_input(receiver: std_mpsc::Receiver<MessageInput>, tx: Sender) {
        let mut block_input_mode = false;
        #[cfg(any(target_os = "windows", target_os = "macos"))]
        {
            rdev::set_mouse_extra_info(enigo::ENIGO_INPUT_EXTRA_VALUE);
            rdev::set_keyboard_extra_info(enigo::ENIGO_INPUT_EXTRA_VALUE);
        }
        #[cfg(target_os = "macos")]
        reset_input_ondisconn();
        loop {
            match receiver.recv_timeout(std::time::Duration::from_millis(500)) {
                Ok(v) => match v {
                    MessageInput::Mouse(mouse_input) => {
                        handle_mouse(
                            &mouse_input.msg,
                            mouse_input.conn_id,
                            mouse_input.username,
                            mouse_input.argb,
                            mouse_input.simulate,
                            mouse_input.show_cursor,
                        );
                    }
                    MessageInput::Key((mut msg, press)) => {
                        // Set the press state to false, use `down` only in `handle_key()`.
                        msg.press = false;
                        if press {
                            msg.down = true;
                        }
                        handle_key(&msg);
                        if press {
                            msg.down = false;
                            handle_key(&msg);
                        }
                    }
                    MessageInput::Pointer((msg, id)) => {
                        handle_pointer(&msg, id);
                    }
                    MessageInput::BlockOn => {
                        let (ok, msg) = crate::platform::block_input(true);
                        if ok {
                            block_input_mode = true;
                        } else {
                            Self::send_block_input_error(
                                &tx,
                                back_notification::BlockInputState::BlkOnFailed,
                                msg,
                            );
                        }
                    }
                    MessageInput::BlockOff => {
                        let (ok, msg) = crate::platform::block_input(false);
                        if ok {
                            block_input_mode = false;
                        } else {
                            Self::send_block_input_error(
                                &tx,
                                back_notification::BlockInputState::BlkOffFailed,
                                msg,
                            );
                        }
                    }
                    #[cfg(all(feature = "flutter", feature = "plugin_framework"))]
                    #[cfg(not(any(target_os = "android", target_os = "ios")))]
                    MessageInput::BlockOnPlugin(_peer) => {
                        let (ok, _msg) = crate::platform::block_input(true);
                        if ok {
                            block_input_mode = true;
                        }
                        let _r = PLUGIN_BLOCK_INPUT_TX_RX
                            .0
                            .lock()
                            .unwrap()
                            .send(block_input_mode);
                    }
                    #[cfg(all(feature = "flutter", feature = "plugin_framework"))]
                    #[cfg(not(any(target_os = "android", target_os = "ios")))]
                    MessageInput::BlockOffPlugin(_peer) => {
                        let (ok, _msg) = crate::platform::block_input(false);
                        if ok {
                            block_input_mode = false;
                        }
                        let _r = PLUGIN_BLOCK_INPUT_TX_RX
                            .0
                            .lock()
                            .unwrap()
                            .send(block_input_mode);
                    }
                },
                Err(err) => {
                    #[cfg(not(any(target_os = "android", target_os = "ios")))]
                    if block_input_mode {
                        let _ = crate::platform::block_input(true);
                    }
                    if std_mpsc::RecvTimeoutError::Disconnected == err {
                        break;
                    }
                }
            }
        }
        #[cfg(target_os = "linux")]
        clear_remapped_keycode();
        log::debug!("Input thread exited");
    }

    async fn post_seq_loop(mut rx: mpsc::UnboundedReceiver<(String, Value)>) {
        while let Some((url, v)) = rx.recv().await {
            log::info!("Posting audit to {}", url);
            let mut delivered = false;
            for attempt in 1..=4u32 {
                match Self::post_audit_async(url.clone(), v.clone()).await {
                    Ok(response) => {
                        log::info!("Audit response from {}: {}", url, response);
                        delivered = true;
                        break;
                    }
                    Err(e) if attempt < 4 => {
                        let delay_ms = 250u64 * (1u64 << (attempt - 1));
                        log::warn!(
                            "Failed to post audit to {} (attempt {}/4): {}; retrying in {}ms",
                            url,
                            attempt,
                            e,
                            delay_ms
                        );
                        time::sleep(Duration::from_millis(delay_ms)).await;
                    }
                    Err(e) => {
                        log::error!(
                            "Failed to post audit to {} after {} attempts: {}",
                            url,
                            attempt,
                            e
                        );
                    }
                }
            }
            if !delivered {
                log::error!("Audit event delivery exhausted for {}", url);
            }
        }
        log::debug!("post_seq_loop exited");
    }

    async fn try_port_forward_loop(
        &mut self,
        rx_from_cm: &mut mpsc::UnboundedReceiver<Data>,
    ) -> ResultType<()> {
        let mut last_recv_time = Instant::now();
        if let Some(mut forward) = self.port_forward_socket.take() {
            log::info!("Running port forwarding loop");
            self.stream.set_raw();
            let mut hbbs_rx = crate::hbbs_http::sync::signal_receiver();
            loop {
                tokio::select! {
                    Some(data) = rx_from_cm.recv() => {
                        match data {
                            ipc::Data::Close => {
                                bail!("Close requested from connection manager");
                            }
                            ipc::Data::CmErr(e) => {
                                log::error!("Connection manager error: {e}");
                                bail!("{e}");
                            }
                            _ => {}
                        }
                    }
                    res = forward.next() => {
                        if let Some(res) = res {
                            last_recv_time = Instant::now();
                            self.stream.send_bytes(res?.into()).await?;
                        } else {
                            bail!("Forward reset by the peer");
                        }
                    },
                    res = self.stream.next() => {
                        if let Some(res) = res {
                            last_recv_time = Instant::now();
                            timeout(SEND_TIMEOUT_OTHER, forward.send(res?)).await??;
                        } else {
                            bail!("Stream reset by the peer");
                        }
                    },
                    _ = self.timer.tick() => {
                        if last_recv_time.elapsed() >= H1 {
                            bail!("Timeout");
                        }
                    }
                    Ok(conns) = hbbs_rx.recv() => {
                        if conns.contains(&self.inner.id) {
                            // todo: check reconnect
                            bail!("Closed manually by the web console");
                        }
                    }
                }
            }
        }
        Ok(())
    }

    async fn send_permission(&mut self, permission: Permission, enabled: bool) {
        let mut misc = Misc::new();
        misc.set_permission_info(PermissionInfo {
            permission: permission.into(),
            enabled,
            ..Default::default()
        });
        let mut msg_out = Message::new();
        msg_out.set_misc(misc);
        self.send(msg_out).await;
    }

    async fn check_privacy_mode_on(&mut self) -> bool {
        if privacy_mode::is_in_privacy_mode() {
            self.send_login_error("Someone turns on privacy mode, exit")
                .await;
            false
        } else {
            true
        }
    }

    async fn check_whitelist(&mut self, addr: &SocketAddr) -> bool {
        let whitelist: Vec<String> = Config::get_option("whitelist")
            .split(",")
            .filter(|x| !x.is_empty())
            .map(|x| x.to_owned())
            .collect();
        if !whitelist.is_empty()
            && whitelist
                .iter()
                .filter(|x| x == &"0.0.0.0")
                .next()
                .is_none()
            && whitelist
                .iter()
                .filter(|x| IpCidr::from_str(x).map_or(false, |y| y.contains(addr.ip())))
                .next()
                .is_none()
        {
            self.send_login_error("Your ip is blocked by the peer")
                .await;
            Self::post_alarm_audit(
                AlarmAuditType::IpWhitelist, //"ip whitelist",
                json!({ "ip":addr.ip() }),
            );
            return false;
        }
        true
    }

    async fn on_open(&mut self, addr: SocketAddr) -> bool {
        log::debug!("#{} Connection opened from {}.", self.inner.id, addr);
        if !self.check_whitelist(&addr).await {
            return false;
        }
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        if crate::is_server() && Config::get_option("allow-only-conn-window-open") == "Y" {
            if !crate::check_process("", !crate::platform::is_root()) {
                self.send_login_error("The main window is not open").await;
                return false;
            }
        }
        self.ip = addr.ip().to_string();
        let mut msg_out = Message::new();
        msg_out.set_hash(self.hash.clone());
        self.send(msg_out).await;
        self.get_api_server();
        true
    }

    fn get_api_server(&mut self) {
        self.server_audit_conn = crate::get_audit_server(
            Config::get_option("api-server"),
            Config::get_option("custom-rendezvous-server"),
            "conn".to_owned(),
        );
        self.server_audit_file = crate::get_audit_server(
            Config::get_option("api-server"),
            Config::get_option("custom-rendezvous-server"),
            "file".to_owned(),
        );
        self.server_audit_clipboard = crate::get_audit_server(
            Config::get_option("api-server"),
            Config::get_option("custom-rendezvous-server"),
            "clipboard".to_owned(),
        );
        log::info!(
            "Audit server configured - conn: {}, file: {}, clipboard: {}",
            self.server_audit_conn,
            self.server_audit_file,
            self.server_audit_clipboard
        );
    }

    fn post_conn_audit(&self, v: Value) {
        if self.server_audit_conn.is_empty() {
            log::debug!("Audit URL is empty, skipping conn audit");
            return;
        }
        if let Some(context) = self.lr.audit_context.as_ref() {
            if !context.connection_ticket.is_empty() && !context.source_connection_id.is_empty() {
                self.post_enterprise_conn_audit(v, context);
                return;
            }
        }
        let url = self.server_audit_conn.clone();
        let mut v = v;

        // conn_id는 항상 포함
        v["conn_id"] = json!(self.inner.id);

        // close 액션일 때는 별도 태스크에서 직접 HTTP 요청 전송 (연결 종료 시에도 확실히 전송)
        if v["action"] == "close" {
            log::info!("Sending conn audit (close) to {}: {:?}", url, v);
            let url_clone = url.clone();
            tokio::spawn(async move {
                match Self::post_audit_async(url, v).await {
                    Ok(response) => {
                        log::info!("Conn close audit response from {}: {}", url_clone, response);
                    }
                    Err(e) => {
                        log::error!("Failed to post conn close audit to {}: {}", url_clone, e);
                    }
                }
            });
            return;
        }

        // new 및 기타 액션일 때는 전체 정보 전송
        v["id"] = json!(Config::get_id());
        v["uuid"] = json!(crate::encode64(hbb_common::get_uuid()));
        v["from_id"] = json!(self.lr.my_id.clone());
        v["session_id"] = json!(self.lr.session_id);

        log::info!("Sending conn audit to {}: {:?}", url, v);
        allow_err!(self.tx_post_seq.send((url, v)));
    }

    fn post_enterprise_conn_audit(&self, v: Value, context: &AuditContext) {
        let event = if v["action"] == "close" {
            "CLOSED"
        } else {
            "OPENED"
        };
        let connection_type = if self.file_transfer.is_some() {
            "FILE_TRANSFER"
        } else if self.port_forward_socket.is_some() {
            "PORT_FORWARD"
        } else if self.view_camera {
            "VIEW_CAMERA"
        } else if self.terminal {
            "TERMINAL"
        } else {
            "REMOTE"
        };
        let api_base = self
            .server_audit_conn
            .trim_end_matches("/api/audit/conn")
            .trim_end_matches('/');
        let url = format!("{api_base}/api/audit/v2/connection");
        let payload = json!({
            "ticket": context.connection_ticket,
            "source_connection_id": context.source_connection_id,
            "event": event,
            "reporter_rid": Config::get_id(),
            "reporter_uuid": crate::encode64(hbb_common::get_uuid()),
            "controller_rid": self.lr.my_id,
            "connection_type": connection_type,
            "session_id": self.lr.session_id.to_string(),
            "conn_id": self.inner.id.to_string(),
            "from_ip": self.ip,
        });
        log::info!(
            "Sending verified conn audit event={} source_connection_id={} to {}",
            event,
            context.source_connection_id,
            url
        );
        // OPENED and CLOSED share one queue so a short connection cannot race
        // its close event ahead of the open request. The API remains idempotent
        // for retries.
        allow_err!(self.tx_post_seq.send((url, payload)));
    }

    fn get_files_for_audit(job_type: fs::JobType, mut files: Vec<FileEntry>) -> Vec<(String, i64)> {
        files
            .drain(..)
            .map(|f| {
                (
                    if job_type == fs::JobType::Printer {
                        "Remote print".to_owned()
                    } else {
                        f.name
                    },
                    i64::try_from(f.size).unwrap_or(i64::MAX),
                )
            })
            .collect()
    }

    fn truncate_audit_text(value: &str, max_chars: usize) -> String {
        let mut utf16_units = 0usize;
        value
            .chars()
            .take_while(|character| {
                let next = utf16_units.saturating_add(character.len_utf16());
                if next > max_chars {
                    return false;
                }
                utf16_units = next;
                true
            })
            .collect()
    }

    fn normalized_audit_files(path: &str, files: Vec<(String, i64)>) -> Vec<(String, i64)> {
        let fallback_name = PathBuf::from(path)
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| !name.trim().is_empty())
            .unwrap_or("transferred-file")
            .to_owned();
        let mut normalized: Vec<(String, i64)> = files
            .into_iter()
            .map(|(name, size)| {
                let name = if name.trim().is_empty() {
                    fallback_name.clone()
                } else {
                    name
                };
                (Self::truncate_audit_text(&name, 255), size.max(0))
            })
            .collect();
        if normalized.is_empty() {
            normalized.push((Self::truncate_audit_text(&fallback_name, 255), 0));
        }
        normalized
    }

    fn direct_download_audit_basename(value: &str) -> Option<&str> {
        let basename = value
            .rsplit(|character| character == '/' || character == '\\')
            .next()?;
        if basename.trim().is_empty()
            || basename == "."
            || basename == ".."
            || basename.chars().any(|character| character.is_control())
        {
            None
        } else {
            Some(basename)
        }
    }

    fn normalized_direct_download_audit_files(
        root_name: &str,
        files: Vec<(String, i64)>,
    ) -> Vec<(String, i64)> {
        let fallback_name =
            Self::direct_download_audit_basename(root_name).unwrap_or("transferred-file");
        let mut normalized = files
            .into_iter()
            .map(|(relative_name, size)| {
                let basename = if relative_name.is_empty() {
                    fallback_name
                } else {
                    Self::direct_download_audit_basename(&relative_name)
                        .unwrap_or("transferred-file")
                };
                (Self::truncate_audit_text(basename, 255), size.max(0))
            })
            .collect::<Vec<_>>();
        if normalized.is_empty() {
            normalized.push((Self::truncate_audit_text(fallback_name, 255), 0));
        }
        normalized
    }

    fn enterprise_file_transfer_mode_for(
        is_file_transfer_connection: bool,
        is_remote_connection: bool,
        direction: EnterpriseFileDirection,
        path: &str,
    ) -> Option<EnterpriseFileTransferMode> {
        if is_file_transfer_connection {
            return Some(EnterpriseFileTransferMode::FileManager);
        }
        if is_remote_connection
            && direction == EnterpriseFileDirection::Upload
            && fs::is_remote_drop_downloads_path(path)
        {
            return Some(EnterpriseFileTransferMode::RemoteDrop);
        }
        None
    }

    fn enterprise_file_transfer_mode(
        &self,
        direction: EnterpriseFileDirection,
        path: &str,
    ) -> Option<EnterpriseFileTransferMode> {
        let context = self.lr.audit_context.as_ref()?;
        if context.connection_ticket.trim().is_empty()
            || context.source_connection_id.trim().is_empty()
        {
            return None;
        }
        Self::enterprise_file_transfer_mode_for(
            self.file_transfer.is_some(),
            self.is_remote(),
            direction,
            path,
        )
    }

    fn enterprise_file_audit_path(mode: EnterpriseFileTransferMode, path: &str) -> String {
        match mode {
            // The protocol sentinel can contain a controller-selected relative
            // name. It is needed to route the write, but must not leave the
            // controlled host in an audit payload.
            EnterpriseFileTransferMode::RemoteDrop
            | EnterpriseFileTransferMode::RemoteDirectDownload => "Downloads".to_owned(),
            EnterpriseFileTransferMode::FileManager => Self::truncate_audit_text(path, 2000),
        }
    }

    fn enterprise_file_normalization_path(mode: EnterpriseFileTransferMode, path: &str) -> String {
        match mode {
            EnterpriseFileTransferMode::FileManager => path.to_owned(),
            EnterpriseFileTransferMode::RemoteDrop => fs::resolve_remote_drop_downloads_path(path)
                .ok()
                .flatten()
                .and_then(|resolved| {
                    resolved
                        .file_name()
                        .and_then(|name| name.to_str())
                        .map(str::to_owned)
                })
                .unwrap_or_default(),
            EnterpriseFileTransferMode::RemoteDirectDownload => String::new(),
        }
    }

    fn remember_enterprise_file_transfer(
        &mut self,
        job_id: i32,
        direction: EnterpriseFileDirection,
        path: &str,
        files: Vec<(String, i64)>,
    ) {
        let Some(transfer_mode) = self.enterprise_file_transfer_mode(direction, path) else {
            return;
        };
        let normalized_file_path = Self::enterprise_file_normalization_path(transfer_mode, path);
        let pending = PendingFileAudit {
            transfer_id: uuid::Uuid::new_v4().to_string(),
            direction,
            transfer_mode,
            path: Self::enterprise_file_audit_path(transfer_mode, path),
            files: Self::normalized_audit_files(&normalized_file_path, files),
            source_finished: false,
        };
        if self.pending_file_audits.insert(job_id, pending).is_some() {
            log::warn!(
                "Replaced unfinished file audit state for reused transfer job id {}",
                job_id
            );
        }
    }

    fn remember_enterprise_direct_download(
        &mut self,
        job_id: i32,
        root_name: &str,
        files: Vec<(String, i64)>,
    ) {
        let Some(context) = self.lr.audit_context.as_ref() else {
            return;
        };
        if context.connection_ticket.trim().is_empty()
            || context.source_connection_id.trim().is_empty()
        {
            return;
        }
        let pending = PendingFileAudit {
            transfer_id: uuid::Uuid::new_v4().to_string(),
            direction: EnterpriseFileDirection::Download,
            transfer_mode: EnterpriseFileTransferMode::RemoteDirectDownload,
            path: "Downloads".to_owned(),
            files: Self::normalized_direct_download_audit_files(root_name, files),
            source_finished: false,
        };
        if self.pending_file_audits.insert(job_id, pending).is_some() {
            log::warn!(
                "Replaced unfinished direct file audit state for reused transfer job id {}",
                job_id
            );
        }
    }

    fn post_enterprise_file_outcome(&mut self, job_id: i32, status: &'static str) {
        let Some(pending) = self.pending_file_audits.remove(&job_id) else {
            return;
        };
        let Some(context) = self.lr.audit_context.as_ref() else {
            return;
        };
        if context.connection_ticket.trim().is_empty()
            || context.source_connection_id.trim().is_empty()
        {
            return;
        }

        let audit_base = if self.server_audit_file.trim().is_empty() {
            self.server_audit_conn
                .trim_end_matches("/api/audit/conn")
                .trim_end_matches('/')
        } else {
            self.server_audit_file
                .trim_end_matches("/api/audit/file")
                .trim_end_matches('/')
        };
        if audit_base.is_empty() {
            log::warn!("Audit URL is empty, dropping verified file outcome");
            return;
        }
        let url = format!("{audit_base}/api/audit/v2/file");
        let occurred_at = chrono::Utc::now().to_rfc3339();
        let is_batched = pending.files.len() > 100;
        for (batch_index, file_batch) in pending.files.chunks(100).enumerate() {
            let files: Vec<Value> = file_batch
                .iter()
                .map(|(name, size)| json!({ "name": name, "size": size }))
                .collect();
            let event_id = uuid::Uuid::new_v4().to_string();
            // The API treats (source_connection_id, transfer_id) as one
            // terminal event. Large directory transfers therefore use a
            // stable per-batch suffix instead of conflicting on the second
            // batch while still keeping all files auditable.
            let transfer_id = if is_batched {
                format!("{}:{}", pending.transfer_id, batch_index + 1)
            } else {
                pending.transfer_id.clone()
            };
            let payload = json!({
                "ticket": context.connection_ticket,
                "source_connection_id": context.source_connection_id,
                "event_id": event_id,
                "transfer_id": transfer_id,
                "event": status,
                "reporter_rid": Config::get_id(),
                "reporter_uuid": crate::encode64(hbb_common::get_uuid()),
                "controller_rid": self.lr.my_id,
                "direction": pending.direction.as_api_str(),
                "transfer_mode": pending.transfer_mode.as_api_str(),
                "path": pending.path,
                "files": files,
                "occurred_at": occurred_at,
            });
            log::info!(
                "Queue verified file audit event={} direction={} job_id={} file_count={} source_connection_id={}",
                status,
                pending.direction.as_api_str(),
                job_id,
                file_batch.len(),
                context.source_connection_id
            );
            allow_err!(self.tx_post_seq.send((url.clone(), payload)));
        }
    }

    fn capture_enterprise_file_outcome_from_cm(&mut self, bytes: &[u8]) {
        let Some((job_id, status)) = Self::enterprise_file_terminal_outcome(bytes) else {
            return;
        };
        self.device_remote_jobs.remove(&job_id);
        if self
            .pending_file_audits
            .get(&job_id)
            .map(|pending| pending.direction == EnterpriseFileDirection::Upload)
            .unwrap_or(false)
        {
            self.post_enterprise_file_outcome(job_id, status);
        }
    }

    fn enterprise_file_terminal_outcome(bytes: &[u8]) -> Option<(i32, &'static str)> {
        let Ok(message) = Message::parse_from_bytes(bytes) else {
            return None;
        };
        let Some(message::Union::FileResponse(response)) = message.union else {
            return None;
        };
        match response.union {
            Some(file_response::Union::Done(done)) => Some((done.id, "COMPLETED")),
            Some(file_response::Union::Error(error)) => Some((error.id, "FAILED")),
            _ => None,
        }
    }

    fn post_file_audit(
        &self,
        r#type: FileAuditType,
        path: &str,
        files: Vec<(String, i64)>,
        _info: Value,
    ) {
        if self.server_audit_file.is_empty() {
            log::debug!("Audit URL is empty, skipping file audit");
            return;
        }
        let direction = match r#type {
            FileAuditType::RemoteReceive => EnterpriseFileDirection::Upload,
            FileAuditType::RemoteSend => EnterpriseFileDirection::Download,
        };
        if self
            .enterprise_file_transfer_mode(direction, path)
            .is_some()
        {
            // V2 records only a terminal transfer outcome. The legacy call is
            // made at request/clipboard-detection time and would create false
            // positives or duplicate the verified completion event.
            log::debug!("Verified file audit is active; skip legacy start-time audit");
            return;
        }
        let url = self.server_audit_file.clone();
        let mut files = files;
        files.sort_by(|a, b| b.1.cmp(&a.1));
        files.truncate(10);

        // files를 [[filename, size], ...] 형식으로 변환
        let files_array: Vec<Value> = files
            .iter()
            .map(|(name, size)| json!([name, size]))
            .collect();

        // info 필드 구성: {"files": [[...]], "ip": "..."}
        let info = json!({
            "files": files_array,
            "ip": self.ip.clone()
        });

        // 사용자 요청 형식에 맞춤:
        // id = 연결하는 클라이언트 ID (from_id)
        // peer_id = 서버(자신)의 ID
        let v = json!({
            "id": json!(self.lr.my_id.clone()),
            "peer_id": json!(Config::get_id()),
            "path": path,
            "type": r#type as i8,
            "info": info.to_string(),
        });
        log::info!("Sending file audit to {}: {:?}", url, v);
        let url_clone = url.clone();
        tokio::spawn(async move {
            match Self::post_audit_async(url, v).await {
                Ok(response) => {
                    log::info!("File audit response from {}: {}", url_clone, response);
                }
                Err(e) => {
                    log::error!("Failed to post file audit to {}: {}", url_clone, e);
                }
            }
        });
    }

    // 클립보드 전송 내역(메타데이터 전용)을 audit 서버로 전송한다.
    // Verified V2에는 텍스트/이미지/파일명 등 실제 내용이 들어가지 않는다.
    fn post_clipboard_audit(&self, info: Value, action: EnterpriseClipboardAction) {
        if let Some(context) = self.lr.audit_context.as_ref() {
            if !context.connection_ticket.trim().is_empty()
                && !context.source_connection_id.trim().is_empty()
                && self.file_transfer.is_none()
                && self.port_forward_socket.is_none()
                && !self.view_camera
                && !self.terminal
            {
                self.post_enterprise_clipboard_audit(&info, action, context);
                return;
            }
        }
        if self.server_audit_clipboard.is_empty() {
            log::debug!("Clipboard audit URL is empty, skipping clipboard audit");
            return;
        }
        let url = self.server_audit_clipboard.clone();
        // id = 연결하는 클라이언트 ID (from_id), peer_id = 서버(자신)의 ID
        let v = json!({
            "id": json!(self.lr.my_id.clone()),
            "peer_id": json!(Config::get_id()),
            "type": 0,
            "info": info.to_string(),
        });
        log::info!("Sending legacy metadata-only clipboard audit to {}", url);
        let url_clone = url.clone();
        tokio::spawn(async move {
            match Self::post_audit_async(url, v).await {
                Ok(response) => {
                    log::info!("Clipboard audit response from {}: {}", url_clone, response);
                }
                Err(e) => {
                    log::error!("Failed to post clipboard audit to {}: {}", url_clone, e);
                }
            }
        });
    }

    fn post_enterprise_clipboard_audit(
        &self,
        info: &Value,
        action: EnterpriseClipboardAction,
        context: &AuditContext,
    ) {
        let audit_base = if self.server_audit_clipboard.trim().is_empty() {
            self.server_audit_conn
                .trim_end_matches("/api/audit/conn")
                .trim_end_matches('/')
        } else {
            self.server_audit_clipboard
                .trim_end_matches("/api/audit/clipboard")
                .trim_end_matches('/')
        };
        if audit_base.is_empty() {
            log::warn!("Audit URL is empty, dropping verified clipboard event");
            return;
        }

        let Some(direction) = Self::enterprise_clipboard_direction(info) else {
            log::warn!("Unknown clipboard audit direction; verified event was not queued");
            return;
        };
        let event_id = uuid::Uuid::new_v4().to_string();
        let classification = Self::enterprise_clipboard_classification(info);
        let size_bytes = info
            .get("size_bytes")
            .and_then(Value::as_u64)
            .or_else(|| info.get("total_size").and_then(Value::as_u64))
            .unwrap_or(0);
        let item_count = info
            .get("item_count")
            .and_then(Value::as_u64)
            .or_else(|| info.get("items").and_then(Value::as_u64))
            .or_else(|| info.get("file_count").and_then(Value::as_u64))
            .unwrap_or(0)
            .min(100_000);
        let url = format!("{audit_base}/api/audit/v2/clipboard");
        let payload = json!({
            "ticket": context.connection_ticket,
            "source_connection_id": context.source_connection_id,
            "event_id": event_id,
            "operation_id": format!("clipboard:{event_id}"),
            "action": action.as_api_str(),
            "status": "OBSERVED",
            "reporter_rid": Config::get_id(),
            "reporter_uuid": crate::encode64(hbb_common::get_uuid()),
            "controller_rid": self.lr.my_id,
            "direction": direction,
            "content_type": classification.content_type,
            "source_application": classification.source_application,
            "size_bytes": size_bytes,
            "item_count": item_count,
            "occurred_at": chrono::Utc::now().to_rfc3339(),
        });
        log::info!(
            "Queue verified clipboard audit action={} direction={} type={} source_connection_id={}",
            action.as_api_str(),
            direction,
            classification.content_type,
            context.source_connection_id
        );
        allow_err!(self.tx_post_seq.send((url, payload)));
    }

    fn enterprise_clipboard_direction(info: &Value) -> Option<&'static str> {
        match info.get("direction").and_then(Value::as_str) {
            Some("host_to_client") => Some("HOST_TO_CONTROLLER"),
            Some("client_to_host") => Some("CONTROLLER_TO_HOST"),
            _ => None,
        }
    }

    fn enterprise_clipboard_content_type(info: &Value) -> &'static str {
        match info.get("kind").and_then(Value::as_str) {
            Some("mixed") => "MIXED",
            Some("image") => "IMAGE",
            Some("file") => "FILES",
            Some("text") => {
                let formats = info.get("formats").and_then(Value::as_array);
                if formats.map_or(false, |values| {
                    values.iter().any(|value| value.as_str() == Some("html"))
                }) {
                    "HTML"
                } else if formats.map_or(false, |values| {
                    values.iter().any(|value| value.as_str() == Some("rtf"))
                }) {
                    "RTF"
                } else {
                    "TEXT"
                }
            }
            _ => "OTHER",
        }
    }

    fn enterprise_clipboard_source_application(info: &Value) -> &'static str {
        match info.get("source_application").and_then(Value::as_str) {
            Some("EXCEL") => "EXCEL",
            Some("POWERPOINT") => "POWERPOINT",
            Some("WORD") => "WORD",
            Some("BROWSER") => "BROWSER",
            Some("FILE_MANAGER") => "FILE_MANAGER",
            Some("IMAGE_EDITOR") => "IMAGE_EDITOR",
            Some("PDF_VIEWER") => "PDF_VIEWER",
            Some("OTHER") => "OTHER",
            _ => "UNKNOWN",
        }
    }

    fn enterprise_clipboard_classification(info: &Value) -> EnterpriseClipboardClassification {
        EnterpriseClipboardClassification {
            content_type: Self::enterprise_clipboard_content_type(info),
            source_application: Self::enterprise_clipboard_source_application(info),
        }
    }

    // 호스트에 붙여넣기 키(Ctrl+V / Shift+Insert)가 요청됐는지 감지해,
    // 직전에 컨트롤러로부터 받은 클립보드를 PASTE_REQUESTED audit으로 기록한다.
    // 멀티세션 자동 중계로 받은 클립보드는 붙여넣기 전에는 기록되지 않으므로 유령
    // 기록을 막으면서, 실제 붙여넣기는 정확히 캡처한다.
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    fn key_event_rdev_key(me: &KeyEvent) -> Option<rdev::Key> {
        match me.mode.enum_value() {
            Ok(KeyboardMode::Map) => Some(crate::keyboard::keycode_to_rdev_key(me.chr())),
            Ok(KeyboardMode::Translate) => {
                if let Some(key_event::Union::Chr(code)) = &me.union {
                    Some(crate::keyboard::keycode_to_rdev_key(*code & 0x0000FFFF))
                } else {
                    None
                }
            }
            _ => None,
        }
    }

    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    fn detect_and_audit_paste(&mut self, me: &KeyEvent) {
        let rdev_key = Self::key_event_rdev_key(me);
        let is_v = match me.mode.enum_value() {
            Ok(KeyboardMode::Legacy) => matches!(
                &me.union,
                Some(key_event::Union::Chr(c)) if {
                    let c = *c as u32;
                    c == 'v' as u32 || c == 'V' as u32
                }
            ),
            _ => matches!(rdev_key, Some(rdev::Key::KeyV)),
        };
        let is_insert = match me.mode.enum_value() {
            Ok(KeyboardMode::Legacy) => matches!(
                &me.union,
                Some(key_event::Union::ControlKey(ck)) if ck.value() == ControlKey::Insert.value()
            ),
            _ => {
                matches!(rdev_key, Some(rdev::Key::Insert))
                    || matches!(
                        &me.union,
                        Some(key_event::Union::ControlKey(ck))
                            if ck.value() == ControlKey::Insert.value()
                    )
            }
        };

        let trigger_key = if is_v {
            Some(PasteTriggerKey::V)
        } else if is_insert {
            Some(PasteTriggerKey::Insert)
        } else {
            None
        };
        let Some(trigger_key) = trigger_key else {
            return;
        };

        // Update the edge state before clipboard/cache checks. A key-up must
        // always clear a latched V/Insert even while clipboard sync is disabled
        // or no auditable clipboard metadata is cached.
        if !self
            .paste_trigger_edge_state
            .observe(trigger_key, me.down, me.press)
        {
            return;
        }

        if !self.clipboard || self.last_clipboard_audit_for_paste.is_none() {
            return;
        }
        // Do not attribute a much later paste request to stale clipboard
        // metadata from this connection. Cross-session clipboard provenance
        // requires a future host-wide generation marker, so fail closed once
        // this short observation window expires.
        const CLIPBOARD_PASTE_AUDIT_TTL: Duration = Duration::from_secs(120);
        if self
            .last_clipboard_audit_for_paste
            .as_ref()
            .map(|(observed_at, _)| observed_at.elapsed() > CLIPBOARD_PASTE_AUDIT_TTL)
            .unwrap_or(true)
        {
            self.last_clipboard_audit_for_paste = None;
            return;
        }

        let ctrl_held = self
            .pressed_modifiers
            .iter()
            .any(|k| matches!(k, rdev::Key::ControlLeft | rdev::Key::ControlRight))
            || me.modifiers.iter().any(|m| {
                m.value() == ControlKey::Control.value()
                    || m.value() == ControlKey::RControl.value()
            });
        let shift_held = self
            .pressed_modifiers
            .iter()
            .any(|k| matches!(k, rdev::Key::ShiftLeft | rdev::Key::ShiftRight))
            || me.modifiers.iter().any(|m| {
                m.value() == ControlKey::Shift.value() || m.value() == ControlKey::RShift.value()
            });
        let meta_held = self
            .pressed_modifiers
            .iter()
            .any(|k| matches!(k, rdev::Key::MetaLeft | rdev::Key::MetaRight))
            || me.modifiers.iter().any(|m| {
                m.value() == ControlKey::Meta.value() || m.value() == ControlKey::RWin.value()
            });

        let is_paste = (ctrl_held && is_v) || (meta_held && is_v) || (shift_held && is_insert);
        if !is_paste {
            return;
        }

        if let Some((_, info)) = self.last_clipboard_audit_for_paste.clone() {
            self.post_clipboard_audit(info, EnterpriseClipboardAction::Pasted);
        }
    }

    pub fn post_alarm_audit(typ: AlarmAuditType, info: Value) {
        let url = crate::get_audit_server(
            Config::get_option("api-server"),
            Config::get_option("custom-rendezvous-server"),
            "alarm".to_owned(),
        );
        if url.is_empty() {
            log::debug!("Audit URL is empty, skipping alarm audit");
            return;
        }
        let mut v = Value::default();
        v["id"] = json!(Config::get_id());
        v["uuid"] = json!(crate::encode64(hbb_common::get_uuid()));
        v["typ"] = json!(typ as i8);
        v["info"] = serde_json::Value::String(info.to_string());
        log::info!("Sending alarm audit to {}: {:?}", url, v);
        let url_clone = url.clone();
        tokio::spawn(async move {
            match Self::post_audit_async(url, v).await {
                Ok(response) => {
                    log::info!("Alarm audit response from {}: {}", url_clone, response);
                }
                Err(e) => {
                    log::error!("Failed to post alarm audit to {}: {}", url_clone, e);
                }
            }
        });
    }

    #[inline]
    async fn post_audit_async(url: String, v: Value) -> ResultType<String> {
        if url.ends_with("/api/audit/v2/connection")
            || url.ends_with("/api/audit/v2/file")
            || url.ends_with("/api/audit/v2/clipboard")
        {
            return crate::common::post_request_checked(url, v.to_string(), "").await;
        }
        let access_token = crate::get_local_option("access_token");
        if access_token.trim().is_empty() {
            bail!("Audit access token is missing; sign in on this device again");
        }
        let authorization = format!("Authorization: Bearer {}", access_token.trim());
        crate::common::post_request_checked(url, v.to_string(), &authorization).await
    }

    async fn send_logon_response(&mut self) {
        let _diagnostic = crate::connection_diagnostics::Span::lifetime("host", &self.lr.session_id.to_string(), "login.response");
        if self.authorized {
            return;
        }
        #[cfg(windows)]
        if MINI_SESSION_OWNER.get().is_some_and(|owner| owner != &self.lr.my_id) {
            self.port_forward_socket = None;
            self.send_login_error("Connection not approved").await;
            return;
        }
        if self.require_2fa.is_some() && !self.is_recent_session(true).await && !self.from_switch {
            self.require_2fa.as_ref().map(|totp| {
                let bot = crate::auth_2fa::TelegramBot::get();
                let bot = match bot {
                    Ok(Some(bot)) => bot,
                    Err(err) => {
                        log::error!("Failed to get telegram bot: {}", err);
                        return;
                    }
                    _ => return,
                };
                let code = totp.generate_current();
                if let Ok(code) = code {
                    let text = format!(
                        "2FA code: {}\n\nA new connection has been established to your device with ID {}. The source IP address is {}.",
                        code,
                        Config::get_id(),
                        self.ip,
                    );
                    tokio::spawn(async move {
                        if let Err(err) =
                            crate::auth_2fa::send_2fa_code_to_telegram(&text, bot).await
                        {
                            log::error!("Failed to send 2fa code to telegram bot: {}", err);
                        }
                    });
                }
            });
            self.log_access_audit(
                "PENDING",
                None,
                "비밀번호 등 1차 인증 통과, 2FA(TOTP) 코드 입력 대기",
            );
            self.send_login_error(crate::client::REQUIRE_2FA).await;
            return;
        }
        self.authorized = true;
        // Rotate only after authorization (including 2FA). Reconnects and
        // auxiliary connections keep using the password cached in SESSIONS.
        password::update_temporary_password();
        if self.view_camera {
            crate::camera_diagnostics::checkpoint(self.lr.session_id, "login.authorized", format_args!("connection={}", self.inner.id()));
        }
        crate::connection_diagnostics::event("host", &self.lr.session_id.to_string(), "login.authorized", &[("peer", &self.lr.my_id)]);
        let (conn_type, auth_conn_type) = if self.file_transfer.is_some() {
            (1, AuthConnType::FileTransfer)
        } else if self.port_forward_socket.is_some() {
            (2, AuthConnType::PortForward)
        } else if self.view_camera {
            (3, AuthConnType::ViewCamera)
        } else if self.terminal {
            (4, AuthConnType::Terminal)
        } else {
            (0, AuthConnType::Remote)
        };
        self.authed_conn_id = Some(self::raii::AuthedConnID::new(
            self.inner.id(),
            auth_conn_type,
            self.session_key(),
            self.tx_from_authed.clone(),
            self.lr.clone(),
            crate::common::overlay_remote_peer_ip(&self.lr, &self.ip),
        ));
        self.session_last_recv_time = SESSIONS
            .lock()
            .unwrap()
            .get(&self.session_key())
            .map(|s| s.last_recv_time.clone());
        if self.lr.audit_context.as_ref().map_or(true, |context| {
            context.connection_ticket.is_empty() || context.source_connection_id.is_empty()
        }) {
            self.post_conn_audit(json!({
                "ip": self.ip,
                "action": "new",
            }));
        }
        self.post_conn_audit(
            json!({"peer": ((&self.lr.my_id, &self.lr.my_name)), "type": conn_type}),
        );

        // 포터블 모드에서 원격 연결 시 agentclose API 호출
        #[cfg(windows)]
        {
            let agent_id = Config::get_option("custom-agentid");
            let custom_id = Config::get_option("custom-id");
            if !agent_id.is_empty() && conn_type == 0 {
                // Remote 연결일 때만 (conn_type == 0)
                let user_id = if custom_id.is_empty() {
                    "admin".to_string()
                } else {
                    custom_id
                };
                let url = format!(
                    "https://787.kr/api/agentclose/{}/{}?mdeskid={}",
                    user_id,
                    agent_id,
                    Config::get_id()
                );
                log::info!("[MDesk] Client authorized! Calling agentclose API: {}", url);
                crate::common::get_request_fire_and_forget(url);
            }
        }

        #[allow(unused_mut)]
        let mut username = crate::platform::get_active_username();
        let mut res = LoginResponse::new();
        let auto_disconnect_timeout_seconds =
            Self::get_auto_disconnect_timeout().unwrap_or_default() * 60;
        let mut pi = PeerInfo {
            username: username.clone(),
            version: VERSION.to_owned(),
            local_ip: crate::common::client_local_ip_for_login_request(),
            auto_disconnect_enabled: auto_disconnect_timeout_seconds > 0,
            auto_disconnect_timeout_seconds,
            ..Default::default()
        };

        #[cfg(not(target_os = "android"))]
        {
            pi.hostname = crate::whoami_hostname();
            pi.platform = hbb_common::whoami::platform().to_string();
        }
        #[cfg(target_os = "android")]
        {
            pi.hostname = DEVICE_NAME.lock().unwrap().clone();
            pi.platform = "Android".into();
        }
        #[cfg(all(target_os = "macos", not(feature = "unix-file-copy-paste")))]
        let platform_additions = serde_json::Map::new();
        #[cfg(any(
            target_os = "windows",
            target_os = "linux",
            all(target_os = "macos", feature = "unix-file-copy-paste")
        ))]
        let mut platform_additions = serde_json::Map::new();
        #[cfg(target_os = "linux")]
        {
            if crate::platform::current_is_wayland() {
                platform_additions.insert("is_wayland".into(), json!(true));
            }
            #[cfg(target_os = "linux")]
            if crate::platform::is_headless_allowed() {
                if linux_desktop_manager::is_headless() {
                    platform_additions.insert("headless".into(), json!(true));
                }
            }
        }
        #[cfg(target_os = "windows")]
        {
            platform_additions.insert("log_analysis_v1".into(), json!(true));
            platform_additions.insert("desktop_region_updates".into(), json!(true));
            platform_additions.insert("log_analysis_events_v1".into(), json!(true));
            platform_additions.insert("device_remote_launch_v1".into(), json!(true));
            platform_additions.insert(
                "is_installed".into(),
                json!(crate::platform::is_installed()),
            );
            if crate::platform::is_installed() {
                platform_additions.extend(virtual_display_manager::get_platform_additions());
            }
            platform_additions.insert(
                "supported_privacy_mode_impl".into(),
                json!(privacy_mode::get_supported_privacy_mode_impl()),
            );
        }

        #[cfg(any(target_os = "windows", feature = "unix-file-copy-paste"))]
        {
            let is_both_windows = cfg!(target_os = "windows")
                && self.lr.my_platform == hbb_common::whoami::Platform::Windows.to_string();
            #[cfg(feature = "unix-file-copy-paste")]
            let is_unix_and_peer_supported = crate::is_support_file_copy_paste(&self.lr.version);
            #[cfg(not(feature = "unix-file-copy-paste"))]
            let is_unix_and_peer_supported = false;
            let is_both_macos = cfg!(target_os = "macos")
                && self.lr.my_platform == hbb_common::whoami::Platform::MacOS.to_string();
            let is_peer_support_paste_if_macos =
                crate::is_support_file_paste_if_macos(&self.lr.version);
            let has_file_clipboard = is_both_windows
                || (is_unix_and_peer_supported
                    && (!is_both_macos || is_peer_support_paste_if_macos));
            platform_additions.insert("has_file_clipboard".into(), json!(has_file_clipboard));
        }

        #[cfg(any(target_os = "windows", target_os = "linux"))]
        {
            platform_additions.insert("support_view_camera".into(), json!(true));
        }

        #[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
        if !platform_additions.is_empty() {
            pi.platform_additions = serde_json::to_string(&platform_additions).unwrap_or("".into());
        }

        if self.port_forward_socket.is_some() {
            let mut msg_out = Message::new();
            res.set_peer_info(pi);
            msg_out.set_login_response(res);
            self.send(msg_out).await;
            return;
        }
        #[cfg(target_os = "linux")]
        if self.is_remote() {
            let mut msg = "".to_string();
            if crate::platform::linux::is_login_screen_wayland() {
                msg = crate::client::LOGIN_SCREEN_WAYLAND.to_owned()
            } else {
                let dtype = crate::platform::linux::get_display_server();
                if dtype != crate::platform::linux::DISPLAY_SERVER_X11
                    && dtype != crate::platform::linux::DISPLAY_SERVER_WAYLAND
                {
                    msg = format!(
                        "Unsupported display server type \"{}\", x11 or wayland expected",
                        dtype
                    );
                }
            }
            if !msg.is_empty() {
                res.set_error(msg);
                let mut msg_out = Message::new();
                msg_out.set_login_response(res);
                self.send(msg_out).await;
                return;
            }
        }
        #[allow(unused_mut)]
        let mut sas_enabled = false;
        #[cfg(windows)]
        if crate::platform::is_root() {
            sas_enabled = true;
        }
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        if self.file_transfer.is_some() {
            if crate::platform::is_prelogin() {
                // }|| self.tx_to_cm.send(ipc::Data::Test).is_err() {
                username = "".to_owned();
            }
        }
        #[cfg(all(feature = "flutter", feature = "plugin_framework"))]
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        PLUGIN_BLOCK_INPUT_TXS
            .lock()
            .unwrap()
            .insert(self.lr.my_id.clone(), self.tx_input.clone());

        // Terminal feature is supported on desktop only
        #[allow(unused_mut)]
        let mut terminal = cfg!(not(any(target_os = "android", target_os = "ios")));
        #[cfg(target_os = "windows")]
        {
            terminal = terminal && portable_pty::win::check_support().is_ok();
        }
        pi.username = username;
        pi.sas_enabled = sas_enabled;
        pi.features = Some(Features {
            privacy_mode: privacy_mode::is_privacy_mode_supported(),
            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            terminal,
            ..Default::default()
        })
        .into();

        let mut sub_service = false;
        #[allow(unused_mut)]
        let mut wait_session_id_confirm = false;
        #[cfg(windows)]
        if !self.terminal {
            self.handle_windows_specific_session(&mut pi, &mut wait_session_id_confirm);
        }
        if self.file_transfer.is_some() || self.terminal {
            res.set_peer_info(pi);
        } else if self.view_camera {
            crate::camera_diagnostics::checkpoint(self.lr.session_id, "peer_info.begin", format_args!(""));
            let supported_encoding = scrap::codec::Encoder::supported_encoding();
            self.last_supported_encoding = Some(supported_encoding.clone());
            log::info!("peer info supported_encoding: {:?}", supported_encoding);
            pi.encoding = Some(supported_encoding).into();

            pi.displays = camera::Cameras::all_info().unwrap_or(Vec::new());
            pi.current_display = camera::PRIMARY_CAMERA_IDX as _;
            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            {
                pi.resolutions = Some(SupportedResolutions {
                    resolutions: camera::Cameras::get_camera_resolution(
                        pi.current_display as usize,
                    )
                    .ok()
                    .into_iter()
                    .collect(),
                    ..Default::default()
                })
                .into();
            }
            crate::camera_diagnostics::checkpoint(self.lr.session_id, "peer_info.ready", format_args!("cameras={}", pi.displays.len()));
            res.set_peer_info(pi);
            self.update_codec_on_login();
        } else {
            let supported_encoding = scrap::codec::Encoder::supported_encoding();
            self.last_supported_encoding = Some(supported_encoding.clone());
            log::info!("peer info supported_encoding: {:?}", supported_encoding);
            pi.encoding = Some(supported_encoding).into();
            if let Some(msg_out) = super::display_service::is_inited_msg() {
                self.send(msg_out).await;
            }

            try_activate_screen();

            match super::display_service::update_get_sync_displays_on_login().await {
                Err(err) => {
                    res.set_error(format!("{}", err));
                }
                Ok(displays) => {
                    // For compatibility with old versions, we need to send the displays to the peer.
                    // But the displays may be updated later, before creating the video capturer.
                    #[cfg(target_os = "macos")]
                    {
                        self.retina.set_displays(&displays);
                    }
                    pi.displays = displays;
                    pi.current_display = self.display_idx as _;
                    #[cfg(not(any(target_os = "android", target_os = "ios")))]
                    {
                        pi.resolutions = Some(SupportedResolutions {
                            resolutions: pi
                                .displays
                                .get(self.display_idx)
                                .map(|d| crate::platform::resolutions(&d.name))
                                .unwrap_or(vec![]),
                            ..Default::default()
                        })
                        .into();
                    }
                    res.set_peer_info(pi);
                    sub_service = true;

                    #[cfg(target_os = "linux")]
                    {
                        // use rdp_input when uinput is not available in wayland. Ex: flatpak
                        if input_service::wayland_use_rdp_input() {
                            let _ = setup_rdp_input().await;
                        }
                    }
                }
            }
            self.on_remote_authorized();
        }
        let mut msg_out = Message::new();
        msg_out.set_login_response(res);
        self.send(msg_out).await;
        self.update_scoped_login_options().await;
        if self.view_camera {
            crate::camera_diagnostics::checkpoint(self.lr.session_id, "login.response.queued", format_args!(""));
        }
        if let Some((dir, show_hidden)) = self.file_transfer.clone() {
            self.keyboard = false;
            let dir = if !dir.is_empty() && std::path::Path::new(&dir).is_dir() {
                &dir
            } else {
                ""
            };
            if !wait_session_id_confirm {
                self.read_dir(dir, show_hidden);
            } else {
                self.delayed_read_dir = Some((dir.to_owned(), show_hidden));
            }
        } else if self.terminal {
            self.keyboard = false;
            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            self.init_terminal_service().await;
        } else if self.view_camera {
            if !wait_session_id_confirm {
                self.try_sub_camera_displays();
            }
            self.keyboard = false;
            self.send_permission(Permission::Keyboard, false).await;
        } else if sub_service {
            if !wait_session_id_confirm {
                self.try_sub_monitor_services();
            }
        }
    }

    fn try_sub_camera_displays(&mut self) {
        if let Some(s) = self.server.upgrade() {
            let mut s = s.write().unwrap();

            s.try_add_primary_camera_service();
            s.add_camera_connection(self.inner.clone());
        }
    }

    #[inline]
    fn is_remote(&self) -> bool {
        self.file_transfer.is_none()
            && self.port_forward_socket.is_none()
            && !self.view_camera
            && !self.terminal
    }

    #[cfg(windows)]
    fn ensure_direct_file_transfer_allowed(&self) -> ResultType<()> {
        if !self.authorized || !self.is_remote() {
            bail!("direct transfer requires an authorized REMOTE connection");
        }
        if !self.file_transfer_enabled() {
            bail!("file transfer permission is disabled");
        }
        if crate::get_builtin_option(keys::OPTION_ONE_WAY_FILE_TRANSFER) == "Y" {
            bail!("host-to-controller file transfer is disabled by one-way policy");
        }
        if !self.lr.supports_direct_file_receive {
            bail!("controller does not advertise direct file receive capability");
        }
        let context = self
            .lr
            .audit_context
            .as_ref()
            .ok_or_else(|| anyhow!("verified audit context is required"))?;
        if context.protocol_version == 0
            || context.connection_ticket.trim().is_empty()
            || context.source_connection_id.trim().is_empty()
        {
            bail!("verified audit context is incomplete");
        }
        Ok(())
    }

    #[cfg(windows)]
    async fn start_direct_file_transfer(&mut self, source_path: String) -> ResultType<()> {
        self.ensure_direct_file_transfer_allowed()?;
        let source = PathBuf::from(source_path);
        if !source.is_absolute() {
            bail!("direct transfer source must be absolute");
        }

        let walk_source = source.clone();
        let manifest = hbb_common::tokio::task::spawn_blocking(move || {
            fs::get_direct_transfer_manifest(&walk_source)
        })
        .await
        .map_err(|err| anyhow!("direct transfer manifest worker failed: {err}"))??;
        let id = fs::get_next_direct_job_id();
        if self.read_jobs.iter().any(|job| job.id() == id)
            || self.pending_file_audits.contains_key(&id)
        {
            bail!("direct transfer job id collision");
        }

        let job = fs::TransferJob::new_direct_read(id, source, &manifest)?;
        let request = fs::new_direct_receive(id, &manifest);
        self.stream.send(&request).await?;

        let audit_files = manifest
            .files
            .iter()
            .map(|file| {
                let name = if file.name.is_empty() {
                    manifest.root_name.clone()
                } else {
                    file.name.clone()
                };
                (name, i64::try_from(file.size).unwrap_or(i64::MAX))
            })
            .collect::<Vec<_>>();
        self.remember_enterprise_direct_download(id, &manifest.root_name, audit_files);
        self.read_jobs.push(job);
        self.file_timer = crate::rustdesk_interval(time::interval(MILLI1));
        self.file_transferred = true;
        log::info!(
            "Started direct host-to-controller Downloads transfer job {} root={} files={} bytes={}",
            id,
            manifest.root_name,
            manifest.files.len(),
            manifest.total_size
        );
        Ok(())
    }

    fn try_sub_monitor_services(&mut self) {
        let is_remote = self.is_remote();
        if is_remote && !self.services_subed {
            self.services_subed = true;
            if let Some(s) = self.server.upgrade() {
                let mut noperms = Vec::new();
                if !self.peer_keyboard_enabled() && !self.show_remote_cursor {
                    noperms.push(NAME_CURSOR);
                }
                if !self.show_remote_cursor {
                    noperms.push(NAME_POS);
                }
                if !self.follow_remote_window {
                    noperms.push(NAME_WINDOW_FOCUS);
                }
                if !self.can_sub_clipboard_service() {
                    noperms.push(super::clipboard_service::NAME);
                }
                #[cfg(feature = "unix-file-copy-paste")]
                if !self.can_sub_file_clipboard_service() {
                    noperms.push(super::clipboard_service::FILE_NAME);
                }
                if !self.audio_enabled() {
                    noperms.push(super::audio_service::NAME);
                }
                let mut s = s.write().unwrap();
                #[cfg(not(any(target_os = "android", target_os = "ios")))]
                let _h = try_start_record_cursor_pos();
                self.auto_disconnect_timer = Self::get_auto_disconnect_timer();
                s.try_add_primay_video_service();
                s.add_connection(self.inner.clone(), &noperms);
            }
            #[cfg(windows)]
            self.auto_refresh_login_screen_if_needed();
        }
    }

    #[cfg(windows)]
    fn handle_windows_specific_session(
        &mut self,
        pi: &mut PeerInfo,
        wait_session_id_confirm: &mut bool,
    ) {
        let sessions = crate::platform::get_available_sessions(true);
        if let Some(current_sid) = crate::platform::get_current_process_session_id() {
            if crate::platform::is_installed()
                && crate::platform::is_share_rdp()
                && raii::AuthedConnID::non_port_forward_conn_count() == 1
                && sessions.len() > 1
                && sessions.iter().any(|e| e.sid == current_sid)
                && get_version_number(&self.lr.version) >= get_version_number("1.2.4")
            {
                pi.windows_sessions = Some(WindowsSessions {
                    sessions,
                    current_sid,
                    ..Default::default()
                })
                .into();
                *wait_session_id_confirm = true;
            }
        }
    }

    fn on_remote_authorized(&self) {
        self.update_codec_on_login();
        #[cfg(any(target_os = "windows", target_os = "linux"))]
        if config::option2bool(
            "allow-remove-wallpaper",
            &Config::get_option("allow-remove-wallpaper"),
        ) {
            // multi connections set once
            let mut wallpaper = WALLPAPER_REMOVER.lock().unwrap();
            if wallpaper.is_none() {
                match crate::platform::WallPaperRemover::new() {
                    Ok(remover) => {
                        *wallpaper = Some(remover);
                    }
                    Err(e) => {
                        log::info!("create wallpaper remover failed: {:?}", e);
                    }
                }
            }
        }
    }

    #[cfg(windows)]
    fn auto_refresh_login_screen_if_needed(&self) {
        let is_remote_session = self.file_transfer.is_none()
            && !self.view_camera
            && self.port_forward_socket.is_none()
            && !self.terminal;
        let is_login_screen = crate::platform::is_prelogin() || crate::platform::is_locked();
        if !is_remote_session || !is_login_screen {
            return;
        }

        log::info!(
            "[Display] Windows logon/locked screen detected; refreshing video after subscription"
        );
        self.refresh_video_display(None);

        let server = self.server.clone();
        tokio::spawn(async move {
            time::sleep(Duration::from_millis(1200)).await;
            log::info!("[Display] Retry refresh for Windows logon/locked screen");
            video_service::refresh();
            server.upgrade().map(|s| {
                s.read().unwrap().set_video_service_opt(
                    None,
                    video_service::OPTION_REFRESH,
                    super::service::SERVICE_OPTION_VALUE_TRUE,
                );
            });
        });
    }

    fn peer_keyboard_enabled(&self) -> bool {
        self.keyboard && !self.disable_keyboard
    }

    fn clipboard_enabled(&self) -> bool {
        self.clipboard && !self.disable_clipboard
    }

    #[inline]
    fn can_sub_clipboard_service(&self) -> bool {
        self.clipboard_enabled()
            && self.peer_keyboard_enabled()
            && crate::get_builtin_option(keys::OPTION_ONE_WAY_CLIPBOARD_REDIRECTION) != "Y"
    }

    fn audio_enabled(&self) -> bool {
        self.audio && !self.disable_audio
    }

    #[cfg(any(target_os = "windows", feature = "unix-file-copy-paste"))]
    fn file_transfer_enabled(&self) -> bool {
        self.file && self.enable_file_transfer
    }

    #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
    fn remote_drop_file_transfer_enabled(&self) -> bool {
        self.file && self.enable_file_transfer
    }

    #[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
    fn remote_drop_file_transfer_enabled(&self) -> bool {
        false
    }

    #[cfg(feature = "unix-file-copy-paste")]
    fn can_sub_file_clipboard_service(&self) -> bool {
        self.clipboard_enabled()
            && self.file_transfer_enabled()
            && crate::get_builtin_option(keys::OPTION_ONE_WAY_FILE_TRANSFER) != "Y"
    }

    fn direct_file_receive_ready_for_cm(
        peer_capability: bool,
        authorized: bool,
        is_remote: bool,
        one_way_policy_allows: bool,
        audit_context: Option<&AuditContext>,
    ) -> bool {
        cfg!(windows)
            && peer_capability
            && authorized
            && is_remote
            && one_way_policy_allows
            && audit_context.map_or(false, |context| {
                context.protocol_version > 0
                    && !context.connection_ticket.trim().is_empty()
                    && !context.source_connection_id.trim().is_empty()
            })
    }

    fn try_start_cm(&mut self, peer_id: String, name: String, authorized: bool) {
        let direct_file_receive_supported = Self::direct_file_receive_ready_for_cm(
            self.lr.supports_direct_file_receive,
            authorized,
            self.is_remote(),
            crate::get_builtin_option(keys::OPTION_ONE_WAY_FILE_TRANSFER) != "Y",
            self.lr.audit_context.as_ref(),
        );
        self.send_to_cm(ipc::Data::Login {
            id: self.inner.id(),
            is_file_transfer: self.file_transfer.is_some(),
            is_view_camera: self.view_camera,
            is_terminal: self.terminal,
            port_forward: self.port_forward_address.clone(),
            peer_id,
            name,
            ip: self.ip.clone(),
            authorized,
            keyboard: self.keyboard,
            clipboard: self.clipboard,
            audio: self.audio,
            file: self.file,
            file_transfer_enabled: self.file,
            direct_file_receive_supported,
            restart: self.restart,
            recording: self.recording,
            block_input: self.block_input,
            from_switch: self.from_switch,
        });
        #[cfg(windows)]
        self.send_to_cm(ipc::Data::ClipboardFileEnabled(
            self.file_transfer_enabled(),
        ));
    }

    #[inline]
    fn send_to_cm(&mut self, data: ipc::Data) {
        self.tx_to_cm.send(data).ok();
    }

    #[inline]
    fn send_fs(&mut self, data: ipc::FS) {
        self.send_to_cm(ipc::Data::FS(data));
    }

    async fn send_login_error<T: std::string::ToString>(&mut self, err: T) {
        if self.view_camera || matches!(self.lr.union, Some(login_request::Union::ViewCamera(_))) {
            crate::camera_diagnostics::checkpoint(self.lr.session_id, "login.rejected", format_args!(
                "reason={}", crate::camera_diagnostics::login_error_reason(&err.to_string())));
        }
        crate::connection_diagnostics::event("host", &self.lr.session_id.to_string(), "login.rejected", &[("reason", crate::connection_diagnostics::error_kind(&err.to_string()))]);
        let mut msg_out = Message::new();
        let mut res = LoginResponse::new();
        res.set_error(err.to_string());
        if err.to_string() == crate::client::REQUIRE_2FA {
            res.enable_trusted_devices = Self::enable_trusted_devices();
        }
        msg_out.set_login_response(res);
        self.send(msg_out).await;
    }

    #[inline]
    pub fn send_block_input_error(
        s: &Sender,
        state: back_notification::BlockInputState,
        details: String,
    ) {
        let mut misc = Misc::new();
        let mut back_notification = BackNotification {
            details,
            ..Default::default()
        };
        back_notification.set_block_input_state(state);
        misc.set_back_notification(back_notification);
        let mut msg_out = Message::new();
        msg_out.set_misc(misc);
        s.send((Instant::now(), Arc::new(msg_out))).ok();
    }

    #[inline]
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    fn input_mouse(
        &self,
        msg: MouseEvent,
        conn_id: i32,
        username: String,
        argb: u32,
        simulate: bool,
        show_cursor: bool,
    ) {
        self.tx_input
            .send(MessageInput::Mouse(InputMouse {
                msg,
                conn_id,
                username,
                argb,
                simulate,
                show_cursor,
            }))
            .ok();
    }

    #[inline]
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    fn input_pointer(&self, msg: PointerDeviceEvent, conn_id: i32) {
        self.tx_input
            .send(MessageInput::Pointer((msg, conn_id)))
            .ok();
    }

    #[inline]
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    fn input_key(&self, msg: KeyEvent, press: bool) {
        // to-do: if is the legacy mode, and the key is function key "LockScreen".
        // Switch to the primary display.
        #[cfg(target_os = "windows")]
        let msg = super::input_service::mark_android_hangul_input(msg, &self.lr.my_platform);
        self.tx_input.send(MessageInput::Key((msg, press))).ok();
    }

    /// 피원격지에서 원격 접속 시도를 감사 로그로 남김. 로그 검색: `[AccessAudit]`
    ///
    /// - `outcome`: SUCCESS | FAIL | PENDING
    /// - `auth_method`: 인증에 성공한 경우에만 Some
    /// - `detail`: 사람이 읽을 수 있는 사유(실패·대기 시 중요)
    fn log_access_audit(&self, outcome: &str, auth_method: Option<AccessAuthMethod>, detail: &str) {
        let method_str = auth_method.map(|m| m.as_audit_str()).unwrap_or("-");
        let detail_trim = detail.trim();
        let detail_out = if detail_trim.is_empty() {
            "-"
        } else {
            detail_trim
        };
        log::info!(
            "[AccessAudit] outcome={} auth_method={} detail={} remote_peer_id={} remote_peer_name={} remote_platform={} source_ip={} local_device_id={} conn_inner_id={}",
            outcome,
            method_str,
            detail_out,
            self.lr.my_id,
            self.lr.my_name,
            self.lr.my_platform,
            self.ip,
            Config::get_id(),
            self.inner.id(),
        );
    }

    async fn validate_one_password(&self, password: String) -> bool {
        if !self.lr.credential_proof.is_empty() {
            // Open only while validating, so approval waits and early returns
            // never retain the plaintext for the lifetime of the connection.
            let Some(proof) = self.credential_auth.as_ref()
                .and_then(|auth| auth.open(&self.lr.credential_proof).ok()) else { return false; };
            return tokio::task::spawn_blocking(move ||
                hbb_common::credentials::verify_password(&password, &proof.0)
            ).await.unwrap_or(false);
        }
        hbb_common::credentials::verify_challenge(&password, &self.hash.salt,
            &self.hash.challenge, &self.lr.password)
    }

    async fn validate_password(&mut self) -> Result<AccessAuthMethod, PasswordValidationError> {
        log::info!("========== 암호 검증 시작 ==========");
        log::info!("접속 시도 피어: {}", self.lr.my_id);

        log::info!("[1단계] 등록된 원격자 암호로 인증 시도...");
        let registration_unavailable = match self.validate_registered_remote_user().await {
            Ok(()) => {
                log::info!("★★★ 등록된 원격자로 인증 성공: {} ★★★", self.lr.my_id);
                return Ok(AccessAuthMethod::RegisteredRemoteUser);
            }
            Err(PasswordValidationError::Invalid(e)) => {
                log::info!("[1단계] 등록된 원격자 인증 실패: {}", e);
                false
            }
            Err(PasswordValidationError::RegistrationServiceUnavailable) => true,
        };

        // Other enabled credentials may still succeed. A service failure must
        // not be reported as an incorrect registered-user password.
        self.validate_builtin_password().await.map_err(|reason| {
            if registration_unavailable {
                PasswordValidationError::RegistrationServiceUnavailable
            } else {
                reason.into()
            }
        })
    }

    async fn validate_builtin_password(&self) -> Result<AccessAuthMethod, String> {
        let is_portable = crate::is_running_portable();
        log::info!("포터블 모드: {}", is_portable);

        if is_portable {
            log::info!("[2단계-포터블] 고정 비밀번호 확인...");
            if password::permanent_enabled() {
                let permanent_password = Config::get_permanent_password();
                log::info!("고정 비밀번호 설정됨: {}", !permanent_password.is_empty());
                if !permanent_password.is_empty() && self.validate_one_password(permanent_password).await
                {
                    log::info!("★★★ 고정 비밀번호로 인증 성공 ★★★");
                    return Ok(AccessAuthMethod::PermanentPassword);
                }
            }
            log::info!("[2단계-포터블] 일회용 비밀번호 확인...");
            if password::temporary_enabled() {
                let password = password::temporary_password();
                log::info!("일회용 비밀번호 길이: {}", password.len());
                if self.validate_one_password(password.clone()).await {
                    log::info!("★★★ 일회용 비밀번호로 인증 성공 ★★★");
                    raii::AuthedConnID::update_or_insert_session(
                        self.session_key(),
                        Some(password),
                        Some(false),
                    );
                    return Ok(AccessAuthMethod::TemporaryPassword);
                }
            }
            log::info!("========== 암호 검증 실패 (포터블 모드) ==========");
            return Err(
                "포터블 모드: 등록 원격자·고정·일회용 비밀번호 모두 실패(또는 해당 방식 미설정)"
                    .to_string(),
            );
        }

        log::info!("[2단계-설치] 일회용 비밀번호 확인...");
        if password::temporary_enabled() {
            let password = password::temporary_password();
            log::info!("일회용 비밀번호 활성화됨, 길이: {}", password.len());
            if self.validate_one_password(password.clone()).await {
                log::info!("★★★ 일회용 비밀번호로 인증 성공 ★★★");
                raii::AuthedConnID::update_or_insert_session(
                    self.session_key(),
                    Some(password),
                    Some(false),
                );
                return Ok(AccessAuthMethod::TemporaryPassword);
            }
            log::info!("========== 암호 검증 실패 (일회용 모드) ==========");
            return Err(
                "설치형+일회용 표시 ON: 제출한 비밀번호가 현재 일회용과 불일치".to_string(),
            );
        }

        log::info!("[2단계-설치] 고정 비밀번호 확인...");
        if password::permanent_enabled() {
            let permanent_password = Config::get_permanent_password();
            log::info!("고정 비밀번호 설정됨: {}", !permanent_password.is_empty());
            if self.validate_one_password(permanent_password).await {
                log::info!("★★★ 고정 비밀번호로 인증 성공 ★★★");
                return Ok(AccessAuthMethod::PermanentPassword);
            }
            log::info!("========== 암호 검증 실패 ==========");
            return Err("설치형: 고정 비밀번호가 켜져 있으나 제출한 비밀번호와 불일치".to_string());
        }
        log::info!("========== 암호 검증 실패 ==========");
        Err(
            "설치형: 일회용 표시 OFF·고정 비밀번호 미사용 — 위 등록 원격자 단계만으로는 인증 불가"
                .to_string(),
        )
    }

    /// 등록된 원격자의 연결 암호로 인증 확인
    async fn validate_registered_remote_user(&mut self) -> Result<(), PasswordValidationError> {
        #[cfg(not(target_os = "linux"))]
        use hbb_common::config::{Config, LocalConfig};

        log::info!("[RemoteUser] ========== 원격자 인증 시작 ==========");
        log::info!("[RemoteUser] 접속 시도 피어 ID: {}", self.lr.my_id);
        log::info!("[RemoteUser] 포터블 모드: {}", crate::is_running_portable());

        #[cfg(not(target_os = "linux"))]
        {
            let config_path = Config::path(format!("{}_local.toml", crate::get_app_name()));
            log::info!("[RemoteUser] 설정 파일 경로: {:?}", config_path);
            log::info!("[RemoteUser] 파일 존재 여부: {}", config_path.exists());
        }
        #[cfg(target_os = "linux")]
        log::info!("[RemoteUser] Linux 서비스의 등록 원격자 정보 조회");

        #[cfg(target_os = "linux")]
        let registered_users_json = crate::registered_remote_users::load()
            .await
            .map_err(|error| {
                log::error!("[RemoteUser] Registration service lookup failed: {error:#}");
                PasswordValidationError::RegistrationServiceUnavailable
            })?;
        #[cfg(not(target_os = "linux"))]
        let registered_users_json = LocalConfig::get_option_from_file("registered_remote_users");
        let original = registered_users_json.clone();
        let migration_salt = self.hash.salt.clone();
        let registered_users_json = match tokio::task::spawn_blocking(move || {
            if !Config::has_persisted_salt(&migration_salt) {
                hbb_common::bail!("host salt has not been persisted");
            }
            hbb_common::credentials::migrate_registered(&original, &migration_salt)
        }).await {
            Ok(Ok(updated)) if updated != registered_users_json => {
                #[cfg(target_os = "linux")]
                let committed = crate::registered_remote_users::commit_credentials(&registered_users_json, &updated).await;
                #[cfg(not(target_os = "linux"))]
                let committed = LocalConfig::commit_registered_users(&registered_users_json, &updated);
                match committed {
                    Ok(()) => updated,
                    Err(err) => {
                        log::warn!("Registered credential migration deferred; existing data retained: {err}");
                        registered_users_json
                    }
                }
            }
            Ok(Err(err)) => {
                log::warn!("Registered credential migration deferred; existing data retained: {err}");
                registered_users_json
            }
            _ => registered_users_json,
        };
        log::info!(
            "[RemoteUser] registered_remote_users 값 길이: {}",
            registered_users_json.len()
        );

        if registered_users_json.is_empty() {
            log::info!("[RemoteUser] 등록된 원격자 없음 (registered_remote_users 비어있음)");
            return Err("registered_remote_users 등록 목록 없음".to_string().into());
        }

        log::info!(
            "[RemoteUser] 등록된 원격자 JSON 길이: {}",
            registered_users_json.len()
        );

        let users: Vec<serde_json::Value> = match serde_json::from_str(&registered_users_json) {
            Ok(v) => v,
            Err(e) => {
                log::error!("[RemoteUser] JSON 파싱 실패: {}", e);
                return Err(format!("registered_remote_users JSON 파싱 실패: {}", e).into());
            }
        };

        log::info!("[RemoteUser] 등록된 원격자 수: {}", users.len());
        let requester_account_id = self.lr.my_name.trim().to_lowercase();
        let registered_ids = users
            .iter()
            .map(|user| user.get("id").and_then(|v| v.as_str()).unwrap_or(""))
            .collect::<Vec<_>>();
        log::info!(
            "[RemoteUser] 등록된 원격자 ID 목록: {:?}, 접속 시도 기기 ID: {}, 접속 시도 이름: {}, 비교용 계정 ID: {}, source_ip: {}",
            registered_ids,
            self.lr.my_id,
            self.lr.my_name,
            requester_account_id,
            self.ip
        );

        // 접속 시도 이름(my_name)을 정규화한 계정 ID와 일치하는 등록 원격자의 연결 암호만 인증 시도
        let mut matched_user_id = false;
        for (idx, user) in users.iter().enumerate() {
            let user_id = user.get("id").and_then(|v| v.as_str()).unwrap_or("");
            let normalized_user_id = user_id.trim().to_lowercase();
            let user_name = user.get("name").and_then(|v| v.as_str()).unwrap_or("");

            // 암호화된 연결 암호 가져오기
            let encrypted_password = user
                .get("connectionPassword")
                .and_then(|v| v.as_str())
                .unwrap_or("");

            log::info!(
                "[RemoteUser] [{}/{}] 인증 시도 - 사용자: {} ({}), 저장된 암호 길이: {}",
                idx + 1,
                users.len(),
                user_name,
                user_id,
                encrypted_password.len()
            );

            if normalized_user_id != requester_account_id {
                log::info!(
                    "[RemoteUser] [{}/{}] 계정 ID 불일치로 건너뜀 - 비교용 계정 ID: {}, 등록 ID: {}, 접속 기기 ID: {}",
                    idx + 1,
                    users.len(),
                    requester_account_id,
                    user_id,
                    self.lr.my_id
                );
                continue;
            }

            matched_user_id = true;
            log::info!(
                "[RemoteUser] [{}/{}] 계정 ID 일치 확인 - 비교용 계정 ID: {}, 등록 이름: {}, 요청자 이름: {}, 접속 기기 ID: {}",
                idx + 1,
                users.len(),
                requester_account_id,
                user_name,
                self.lr.my_name,
                self.lr.my_id
            );

            if encrypted_password.is_empty() {
                log::info!(
                    "[RemoteUser] [{}/{}] 암호가 비어있어 건너뜀",
                    idx + 1,
                    users.len()
                );
                continue;
            }

            // 암호 복호화 및 검증 (암호화된 암호와 평문 암호 모두 시도)
            let decrypted_password = self.decrypt_connection_password(encrypted_password);
            log::info!(
                "[RemoteUser] [{}/{}] 복호화된 암호 길이: {}",
                idx + 1,
                users.len(),
                decrypted_password.len()
            );

            // 1. 복호화된 암호로 시도
            log::info!(
                "[RemoteUser] [{}/{}] 복호화된 암호로 검증 시도...",
                idx + 1,
                users.len()
            );
            if self.validate_one_password(decrypted_password.clone()).await {
                log::info!(
                    "[RemoteUser] ★★★ 인증 성공 (복호화된 암호) - 사용자: {} ({}) ★★★",
                    user_name,
                    user_id
                );
                return Ok(());
            }
            log::info!(
                "[RemoteUser] [{}/{}] 복호화된 암호 검증 실패",
                idx + 1,
                users.len()
            );

            // 2. 복호화된 암호와 원본이 다르면, 원본(평문)으로도 시도
            if decrypted_password != encrypted_password {
                log::info!(
                    "[RemoteUser] [{}/{}] 평문 암호로 검증 시도...",
                    idx + 1,
                    users.len()
                );
                if self.validate_one_password(encrypted_password.to_string()).await {
                    log::info!(
                        "[RemoteUser] ★★★ 인증 성공 (평문 암호) - 사용자: {} ({}) ★★★",
                        user_name,
                        user_id
                    );
                    return Ok(());
                }
                log::info!(
                    "[RemoteUser] [{}/{}] 평문 암호 검증 실패",
                    idx + 1,
                    users.len()
                );
            }
        }

        if !matched_user_id {
            log::warn!(
                "[RemoteUser] 비교용 계정 ID와 일치하는 등록 원격자 없음 - 비교용 계정 ID: {}, 접속 시도 이름: {}, 접속 기기 ID: {}, 등록 ID 목록: {:?}",
                requester_account_id,
                self.lr.my_name,
                self.lr.my_id,
                registered_ids
            );
            return Err(format!(
                "요청 계정 ID('{}', 이름='{}')가 등록 목록과 불일치. 등록 ID: {:?}",
                requester_account_id, self.lr.my_name, registered_ids
            ).into());
        }

        log::info!("[RemoteUser] 일치하는 ID의 등록 원격자 암호 검증 실패");
        log::info!("[RemoteUser] ========== 원격자 인증 종료 ==========");
        Err("등록 원격자 ID는 일치했으나 연결 암호가 틀림".to_string().into())
    }

    /// 연결 암호 복호화
    /// 1차: XSalsa20-Poly1305 (password_security) 복호화 시도 (신규 방식)
    /// 2차: 레거시 XOR + Base64 복호화 시도 (하위호환)
    /// 3차: 평문으로 간주
    fn decrypt_connection_password(&self, encrypted: &str) -> String {
        if hbb_common::credentials::is_record(encrypted) { return encrypted.to_owned(); }
        use hbb_common::password_security::decrypt_str_or_original;

        if encrypted.is_empty() {
            log::info!("[RemoteUser] 복호화: 빈 암호");
            return String::new();
        }

        // 1차: XSalsa20-Poly1305 복호화 시도 (신규 방식, "00" 버전 프리픽스)
        if encrypted.len() > 2 && encrypted.starts_with("00") {
            let (decrypted, success, _) = decrypt_str_or_original(encrypted, "00");
            if success {
                log::info!("[RemoteUser] 복호화: XSalsa20-Poly1305 복호화 성공 (보안 암호화)");
                return decrypted;
            }
            log::info!("[RemoteUser] 복호화: XSalsa20-Poly1305 복호화 실패, 레거시 시도");
        }

        // 2차: 레거시 XOR + Base64 복호화 시도 (하위호환)
        {
            use hbb_common::base64::{engine::general_purpose::STANDARD, Engine as _};
            const LEGACY_KEY: &[u8] = b"MDesk2024SecureKey!@#";

            if let Ok(bytes) = STANDARD.decode(encrypted) {
                let decrypted: Vec<u8> = bytes
                    .iter()
                    .enumerate()
                    .map(|(i, &b)| b ^ LEGACY_KEY[i % LEGACY_KEY.len()])
                    .collect();

                if let Ok(s) = String::from_utf8(decrypted) {
                    if s.chars()
                        .all(|c| c.is_ascii_graphic() || c.is_ascii_whitespace())
                    {
                        log::info!(
                            "[RemoteUser] 복호화: 레거시 XOR 복호화 성공 (마이그레이션 필요)"
                        );
                        return s;
                    }
                }
            }
        }

        // 3차: 평문 암호로 간주
        log::info!("[RemoteUser] 복호화: 평문 암호로 사용");
        encrypted.to_string()
    }

    async fn is_recent_session(&mut self, tfa: bool) -> bool {
        SESSIONS
            .lock()
            .unwrap()
            .retain(|_, s| s.last_recv_time.lock().unwrap().elapsed() < SESSION_TIMEOUT);
        let session = SESSIONS
            .lock()
            .unwrap()
            .get(&self.session_key())
            .map(|s| s.to_owned());
        // last_recv_time is a mutex variable shared with connection, can be updated lively.
        if let Some(session) = session {
            if !self.lr.password.is_empty()
                && (tfa && session.tfa
                    || !tfa && self.validate_one_password(session.random_password.clone()).await)
            {
                log::info!("is recent session");
                return true;
            }
        }
        false
    }

    pub fn permission(enable_prefix_option: &str) -> bool {
        #[cfg(feature = "flutter")]
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        {
            let access_mode = Config::get_option("access-mode");
            if access_mode == "full" {
                return true;
            } else if access_mode == "view" {
                return false;
            }
        }
        config::option2bool(
            enable_prefix_option,
            &Config::get_option(enable_prefix_option),
        )
    }

    fn update_codec_on_login(&self) {
        use scrap::codec::{Encoder, EncodingUpdate::*};
        if let Some(o) = self.lr.clone().option.as_ref() {
            if let Some(q) = o.supported_decoding.clone().take() {
                Encoder::update(Update(self.inner.id(), q));
            } else {
                Encoder::update(NewOnlyVP9(self.inner.id()));
            }
        } else {
            Encoder::update(NewOnlyVP9(self.inner.id()));
        }
    }

    #[inline]
    fn enable_trusted_devices() -> bool {
        config::option2bool(
            keys::OPTION_ENABLE_TRUSTED_DEVICES,
            &Config::get_option(keys::OPTION_ENABLE_TRUSTED_DEVICES),
        )
    }

    fn reset_session_scope_for_login(&mut self) {
        self.file_transfer = None;
        self.port_forward_socket = None;
        self.port_forward_address.clear();
        self.view_camera = false;
        self.terminal = false;
        self.terminal_persistent = false;
        self.terminal_service_id.clear();
        self.options_in_login = None;
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        { self.terminal_user_token = None; }
    }

    async fn handle_login_request_without_validation(&mut self, lr: &LoginRequest) {
        if matches!(lr.union, Some(login_request::Union::ViewCamera(_))) {
            crate::camera_diagnostics::checkpoint(lr.session_id, "login.received", format_args!("connection={}", self.inner.id()));
        }
        self.lr = lr.clone();
        log::info!(
            "[LoginRequest] 원격 요청 수신 - source_ip={}, my_id={}, my_name={}, my_platform={}, username={}, session_id={}, version={}, password_bytes={}",
            self.ip,
            lr.my_id,
            lr.my_name,
            lr.my_platform,
            lr.username,
            lr.session_id,
            lr.version,
            lr.password.len()
        );
        self.peer_argb = crate::str2color(&format!("{}{}", &lr.my_id, &lr.my_platform), 0xff);
        if let Some(o) = lr.option.as_ref() {
            self.options_in_login = Some(o.clone());
        }
        if self.require_2fa.is_some() && !lr.hwid.is_empty() && Self::enable_trusted_devices() {
            let devices = Config::get_trusted_devices();
            if let Some(device) = devices.iter().find(|d| d.hwid == lr.hwid) {
                if !device.outdate()
                    && device.id == lr.my_id
                    && device.name == lr.my_name
                    && device.platform == lr.my_platform
                {
                    log::info!("2FA bypassed by trusted devices");
                    self.require_2fa = None;
                }
            }
        }
        self.video_ack_required = lr.video_ack_required;
    }

    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    fn try_start_cm_ipc(&mut self) {
        if let Some(p) = self.start_cm_ipc_para.take() {
            let conn_id = self.inner.id();
            tokio::spawn(async move {
                let bridge_started = Instant::now();
                #[cfg(windows)]
                let tx_from_cm_clone = p.tx_from_cm.clone();
                if let Err(err) = start_ipc(
                    conn_id,
                    p.rx_to_cm,
                    p.tx_from_cm,
                    p.rx_desktop_ready,
                    p.tx_cm_stream_ready,
                )
                .await
                {
                    log::warn!("[ClipboardFile] stage=cm.bridge.exit pid={} conn={} elapsed_ms={} reason={}",
                        std::process::id(), conn_id, bridge_started.elapsed().as_millis(), crate::connection_diagnostics::error_kind(&err.to_string()));
                    log::warn!("ipc to connection manager exit: {}", err);
                    // https://github.com/rustdesk/rustdesk-server-pro/discussions/382#discussioncomment-10525725, cm may start failed
                    #[cfg(windows)]
                    if !crate::platform::is_prelogin()
                        && !err.to_string().contains(crate::platform::EXPLORER_EXE)
                        && !crate::hbbs_http::sync::is_pro()
                    {
                        allow_err!(tx_from_cm_clone.send(Data::CmErr(err.to_string())));
                    }
                }
            });
            #[cfg(all(windows, feature = "flutter"))]
            std::thread::spawn(move || {
                if crate::is_server() && !crate::check_process("--tray", false) {
                    crate::platform::run_as_user(vec!["--tray"]).ok();
                }
            });
        }
    }

    async fn on_message(&mut self, msg: Message) -> bool {
        if let Some(message::Union::Misc(misc)) = &msg.union {
            // Move the CloseReason forward, as this message needs to be received when unauthorized, especially for kcp.
            if let Some(misc::Union::CloseReason(s)) = &misc.union {
                log::info!("receive close reason: {}", s);
                self.on_close("Peer close", true).await;
                raii::AuthedConnID::check_remove_session(self.inner.id(), self.session_key());
                return false;
            }
        }
        if self.authorized {
            if matches!(msg.union.as_ref(), Some(message::Union::LoginRequest(_) | message::Union::SwitchSidesResponse(_))) {
                return true;
            }
            if let Some(message) = self.authorized_scope_violation(&msg) {
                return self.handle_authorized_scope_violation(message).await;
            }
        }
        // After handling CloseReason messages, proceed to process other message types
        #[cfg(windows)]
        if let Some(owner) = MINI_SESSION_OWNER.get() {
            let login = match msg.union.as_ref() {
                Some(message::Union::LoginRequest(login)) => Some(login),
                Some(message::Union::SwitchSidesResponse(switch)) => switch.lr.as_ref(),
                _ => None,
            };
            if login.is_some_and(|login| login.my_id != *owner) {
                self.port_forward_socket = None;
                self.send_login_error("Connection not approved").await;
                return false;
            }
        }
        if let Some(message::Union::LoginRequest(lr)) = msg.union {
            crate::connection_diagnostics::event("host", &lr.session_id.to_string(), "login.received", &[
                ("peer", &lr.my_id), ("local_id", &self.inner.id().to_string()),
            ]);
            self.reset_session_scope_for_login();
            self.handle_login_request_without_validation(&lr).await;
            if self.authorized {
                return true;
            }
            if !self.check_password_lockout().await {
                return true;
            }
            match lr.union {
                Some(login_request::Union::FileTransfer(ft)) => {
                    if !Connection::permission(keys::OPTION_ENABLE_FILE_TRANSFER) {
                        self.send_login_error("No permission of file transfer")
                            .await;
                        sleep(1.).await;
                        return false;
                    }
                    self.file_transfer = Some((ft.dir, ft.show_hidden));
                }
                Some(login_request::Union::ViewCamera(_vc)) => {
                    if !Connection::permission(keys::OPTION_ENABLE_CAMERA) {
                        self.send_login_error("No permission of viewing camera")
                            .await;
                        sleep(1.).await;
                        return false;
                    }
                    self.view_camera = true;
                }
                Some(login_request::Union::Terminal(terminal)) => {
                    if !Connection::permission(keys::OPTION_ENABLE_TERMINAL) {
                        self.send_login_error("No permission of terminal").await;
                        sleep(1.).await;
                        return false;
                    }
                    #[cfg(target_os = "windows")]
                    if !lr.os_login.username.is_empty() && !crate::platform::is_installed() {
                        self.send_login_error("Supported only in the installed version.")
                            .await;
                        sleep(1.).await;
                        return false;
                    }

                    self.terminal = true;
                    if let Some(o) = self.options_in_login.as_ref() {
                        self.terminal_persistent =
                            o.terminal_persistent.enum_value() == Ok(BoolOption::Yes);
                    }
                    self.terminal_service_id = terminal.service_id;
                    #[cfg(not(any(target_os = "android", target_os = "ios")))]
                    if let Some(msg) =
                        self.fill_terminal_user_token(&lr.os_login.username, &lr.os_login.password)
                    {
                        self.send_login_error(msg).await;
                        sleep(1.).await;
                        return false;
                    }

                    #[cfg(not(any(target_os = "android", target_os = "ios")))]
                    if let Some(is_user) =
                        terminal_service::is_service_specified_user(&self.terminal_service_id)
                    {
                        if let Some(user_token) = &self.terminal_user_token {
                            let has_service_token =
                                user_token.to_terminal_service_token().is_some();
                            if is_user != has_service_token {
                                // This occurs when the service id (in the configuration) is manually changed by the user, causing a mismatch in validation.
                                log::error!("Terminal service user mismatch detected. The service ID may have been manually changed in the configuration, causing validation to fail.");
                                // No need to translate the following message, because it is in an abnormal case.
                                self.send_login_error("Terminal service user mismatch detected.")
                                    .await;
                                sleep(1.).await;
                                return false;
                            }
                        }
                    }
                }
                Some(login_request::Union::PortForward(mut pf)) => {
                    if !Connection::permission("enable-tunnel") {
                        self.send_login_error("No permission of IP tunneling").await;
                        sleep(1.).await;
                        return false;
                    }
                    let mut is_rdp = false;
                    if pf.host == "RDP" && pf.port == 0 {
                        pf.host = "localhost".to_owned();
                        pf.port = 3389;
                        is_rdp = true;
                    }
                    if pf.host.is_empty() {
                        pf.host = "localhost".to_owned();
                    }
                    let mut addr = format!("{}:{}", pf.host, pf.port);
                    self.port_forward_address = addr.clone();
                    match timeout(3000, TcpStream::connect(&addr)).await {
                        Ok(Ok(sock)) => {
                            self.port_forward_socket = Some(Framed::new(sock, BytesCodec::new()));
                        }
                        _ => {
                            if is_rdp {
                                addr = "RDP".to_owned();
                            }
                            self.send_login_error(format!(
                                "Failed to access remote {}, please make sure if it is open",
                                addr
                            ))
                            .await;
                            return false;
                        }
                    }
                }
                _ => {
                    if !self.check_privacy_mode_on().await {
                        return false;
                    }
                }
            }

            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            self.try_start_cm_ipc();

            #[cfg(not(target_os = "linux"))]
            let err_msg = "".to_owned();
            #[cfg(target_os = "linux")]
            let err_msg = self
                .linux_headless_handle
                .try_start_desktop(lr.os_login.as_ref());

            // If err is LOGIN_MSG_DESKTOP_SESSION_NOT_READY, just keep this msg and go on checking password.
            if !err_msg.is_empty() && err_msg != crate::client::LOGIN_MSG_DESKTOP_SESSION_NOT_READY
            {
                self.log_access_audit(
                    "FAIL",
                    None,
                    &format!("데스크톱/세션 준비 실패(로그인 단계 전): {}", err_msg),
                );
                self.send_login_error(err_msg).await;
                return true;
            }

            if !hbb_common::is_ip_str(&lr.username)
                && !hbb_common::is_domain_port_str(&lr.username)
                && lr.username != Config::get_id()
            {
                self.log_access_audit(
                    "FAIL",
                    None,
                    &format!(
                        "연결 대상 ID 불일치: 요청 username='{}', 이 PC ID='{}'. (원격 peer {} / {})",
                        lr.username,
                        Config::get_id(),
                        lr.my_id,
                        lr.my_name
                    ),
                );
                self.send_login_error(crate::client::LOGIN_MSG_OFFLINE)
                    .await;
                return false;
            } else if password::requires_manual_approval(
                password::approve_mode(),
                password::has_valid_password(),
            ) {
                let approve = password::approve_mode().as_str();
                self.log_access_audit(
                    "PENDING",
                    None,
                    &format!(
                        "수동 승인 모드: UI에서 승인 필요 (approve_mode={})",
                        approve
                    ),
                );
                self.try_start_cm(lr.my_id, lr.my_name, false);
                if hbb_common::get_version_number(&lr.version)
                    >= hbb_common::get_version_number("1.2.0")
                {
                    self.send_login_error(crate::client::LOGIN_MSG_NO_PASSWORD_ACCESS)
                        .await;
                }
                return true;
            } else if self.is_recent_session(false).await {
                if err_msg.is_empty() {
                    self.log_access_audit(
                        "SUCCESS",
                        Some(AccessAuthMethod::RecentSession),
                        "이미 인증된 세션(최근 세션) 재사용",
                    );
                    #[cfg(target_os = "linux")]
                    self.linux_headless_handle.wait_desktop_cm_ready().await;
                    self.send_logon_response().await;
                    self.try_start_cm(lr.my_id.clone(), lr.my_name.clone(), self.authorized);
                } else {
                    self.log_access_audit(
                        "FAIL",
                        Some(AccessAuthMethod::RecentSession),
                        &format!("최근 세션은 유효하나 데스크톱 준비 오류: {}", err_msg),
                    );
                    self.send_login_error(err_msg).await;
                }
            } else if lr.password.is_empty() {
                if err_msg.is_empty() {
                    #[cfg(feature = "headless")]
                    {
                        self.log_access_audit(
                            "PENDING",
                            None,
                            "비밀번호 미전송: headless 모드 — 클라이언트에 비밀번호 입력 요청",
                        );
                        self.send_login_error(crate::client::LOGIN_MSG_PASSWORD_EMPTY)
                            .await;
                        return true;
                    }
                    #[cfg(not(feature = "headless"))]
                    {
                        self.log_access_audit(
                            "PENDING",
                            None,
                            "비밀번호 미전송: 연결 관리자(UI) 승인·입력 대기",
                        );
                        self.try_start_cm(lr.my_id, lr.my_name, false);
                    }
                } else {
                    self.log_access_audit(
                        "FAIL",
                        None,
                        &format!("비밀번호 비어 있음 + 데스크톱 세션 미준비: {}", err_msg),
                    );
                    self.send_login_error(
                        crate::client::LOGIN_MSG_DESKTOP_SESSION_NOT_READY_PASSWORD_EMPTY,
                    )
                    .await;
                }
            } else {
                let validation = self.validate_password().await;
                match validation {
                    Ok(method) => {
                        if let Some(remaining) = self.update_password_failure(true) {
                            self.send_password_lockout(remaining).await;
                            return true;
                        }
                        self.log_access_audit("SUCCESS", Some(method), "비밀번호 검증 성공");
                        if err_msg.is_empty() {
                            #[cfg(target_os = "linux")]
                            self.linux_headless_handle.wait_desktop_cm_ready().await;
                            self.send_logon_response().await;
                            self.try_start_cm(lr.my_id, lr.my_name, self.authorized);
                        } else {
                            self.log_access_audit(
                                "FAIL",
                                Some(method),
                                &format!("비밀번호는 성공했으나 이후 단계 실패: {}", err_msg),
                            );
                            self.send_login_error(err_msg).await;
                        }
                    }
                    Err(PasswordValidationError::RegistrationServiceUnavailable) => {
                        self.log_access_audit("FAIL", None, "registered-user service unavailable");
                        // Built-in credentials were also attempted. Preserve
                        // throttling even while registration IPC is unavailable.
                        if let Some(remaining) = self.update_password_failure(false) {
                            self.send_password_lockout(remaining).await;
                        } else {
                            self.send_login_error("Registered-user authentication service is unavailable. Please restart the MDesk service on the remote computer.").await;
                        }
                    }
                    Err(PasswordValidationError::Invalid(reason)) => {
                        self.log_access_audit("FAIL", None, &reason);
                        if let Some(remaining) = self.update_password_failure(false) {
                            self.send_password_lockout(remaining).await;
                            return true;
                        }
                        if err_msg.is_empty() {
                            self.send_login_error(crate::client::LOGIN_MSG_PASSWORD_WRONG)
                                .await;
                            self.try_start_cm(lr.my_id, lr.my_name, false);
                        } else {
                            self.send_login_error(
                                crate::client::LOGIN_MSG_DESKTOP_SESSION_NOT_READY_PASSWORD_WRONG,
                            )
                            .await;
                        }
                    }
                }
            }
        } else if let Some(message::Union::Auth2fa(tfa)) = msg.union {
            if !self.check_password_lockout().await {
                return true;
            }
            let (failure, res) = self.check_2fa_failure().await;
            if !res {
                self.log_access_audit(
                    "FAIL",
                    None,
                    "2FA 단계: 동일 IP 로그인 실패 횟수 제한으로 차단",
                );
                return true;
            }
            if let Some(totp) = self.require_2fa.as_ref() {
                if let Ok(res) = totp.check_current(&tfa.code) {
                    if res {
                        self.log_access_audit(
                            "SUCCESS",
                            Some(AccessAuthMethod::TwoFactor),
                            "2FA(TOTP) 검증 성공",
                        );
                        self.update_2fa_failure(failure, true);
                        self.require_2fa.take();
                        raii::AuthedConnID::set_session_2fa(self.session_key());
                        self.send_logon_response().await;
                        self.try_start_cm(
                            self.lr.my_id.to_owned(),
                            self.lr.my_name.to_owned(),
                            self.authorized,
                        );
                        if !tfa.hwid.is_empty() && Self::enable_trusted_devices() {
                            Config::add_trusted_device(TrustedDevice {
                                hwid: tfa.hwid,
                                time: hbb_common::get_time(),
                                id: self.lr.my_id.clone(),
                                name: self.lr.my_name.clone(),
                                platform: self.lr.my_platform.clone(),
                            });
                        }
                    } else {
                        self.log_access_audit(
                            "FAIL",
                            Some(AccessAuthMethod::TwoFactor),
                            "2FA(TOTP) 코드 불일치",
                        );
                        self.update_2fa_failure(failure, false);
                        self.send_login_error(crate::client::LOGIN_MSG_2FA_WRONG)
                            .await;
                    }
                } else {
                    self.log_access_audit(
                        "FAIL",
                        Some(AccessAuthMethod::TwoFactor),
                        "2FA(TOTP) 코드 검증 처리 오류(check_current 실패)",
                    );
                }
            }
        } else if let Some(message::Union::TestDelay(t)) = msg.union {
            if t.from_client {
                let mut msg_out = Message::new();
                msg_out.set_test_delay(t);
                self.inner.send(msg_out.into());
            } else {
                if let Some(tm) = self.last_test_delay {
                    self.last_test_delay = None;
                    let new_delay = tm.elapsed().as_millis() as u32;
                    video_service::VIDEO_QOS
                        .lock()
                        .unwrap()
                        .user_network_delay(self.inner.id(), new_delay);
                    self.network_delay = new_delay;
                }
            }
        } else if let Some(message::Union::SwitchSidesResponse(_s)) = msg.union {
            #[cfg(feature = "flutter")]
            if let Some(lr) = _s.lr.clone().take() {
                self.handle_login_request_without_validation(&lr).await;
                SWITCH_SIDES_UUID
                    .lock()
                    .unwrap()
                    .retain(|_, v| v.0.elapsed() < Duration::from_secs(10));
                let uuid_old = SWITCH_SIDES_UUID.lock().unwrap().remove(&lr.my_id);
                if let Ok(uuid) = uuid::Uuid::from_slice(_s.uuid.to_vec().as_ref()) {
                    if let Some((_instant, uuid_old)) = uuid_old {
                        if uuid == uuid_old {
                            self.from_switch = true;
                            self.send_logon_response().await;
                            self.try_start_cm(
                                lr.my_id.clone(),
                                lr.my_name.clone(),
                                self.authorized,
                            );
                            #[cfg(not(any(target_os = "android", target_os = "ios")))]
                            self.try_start_cm_ipc();
                        }
                    }
                }
            }
        } else if self.authorized {
            if self.port_forward_socket.is_some() {
                return true;
            }
            match msg.union {
                #[allow(unused_mut)]
                Some(message::Union::MouseEvent(mut me)) => {
                    if self.is_authed_view_camera_conn() {
                        return true;
                    }
                    #[cfg(any(target_os = "android", target_os = "ios"))]
                    if self.peer_keyboard_enabled() {
                        if let Err(e) =
                            call_main_service_pointer_input("mouse", me.mask, me.x, me.y)
                        {
                            log::debug!("call_main_service_pointer_input fail:{}", e);
                        }
                    }
                    #[cfg(not(any(target_os = "android", target_os = "ios")))]
                    if self.peer_keyboard_enabled() {
                        if is_left_up(&me) {
                            CLICK_TIME.store(get_time(), Ordering::SeqCst);
                        } else {
                            MOUSE_MOVE_TIME.store(get_time(), Ordering::SeqCst);
                        }
                        #[cfg(target_os = "macos")]
                        self.retina.on_mouse_event(&mut me, self.display_idx);
                        self.input_mouse(
                            me,
                            self.inner.id(),
                            self.lr.my_name.clone(),
                            self.peer_argb,
                            true,
                            self.show_my_cursor,
                        );
                    } else if self.show_my_cursor {
                        #[cfg(target_os = "macos")]
                        self.retina.on_mouse_event(&mut me, self.display_idx);
                        self.input_mouse(
                            me,
                            self.inner.id(),
                            self.lr.my_name.clone(),
                            self.peer_argb,
                            false,
                            true,
                        );
                    }
                    self.update_auto_disconnect_timer();
                }
                Some(message::Union::PointerDeviceEvent(pde)) => {
                    if self.is_authed_view_camera_conn() {
                        return true;
                    }
                    #[cfg(any(target_os = "android", target_os = "ios"))]
                    if self.peer_keyboard_enabled() {
                        if let Err(e) = match pde.union {
                            Some(pointer_device_event::Union::TouchEvent(touch)) => {
                                match touch.union {
                                    Some(touch_event::Union::PanStart(pan_start)) => {
                                        call_main_service_pointer_input(
                                            "touch",
                                            4,
                                            pan_start.x,
                                            pan_start.y,
                                        )
                                    }
                                    Some(touch_event::Union::PanUpdate(pan_update)) => {
                                        call_main_service_pointer_input(
                                            "touch",
                                            5,
                                            pan_update.x,
                                            pan_update.y,
                                        )
                                    }
                                    Some(touch_event::Union::PanEnd(pan_end)) => {
                                        call_main_service_pointer_input(
                                            "touch", 6, pan_end.x, pan_end.y,
                                        )
                                    }
                                    _ => Ok(()),
                                }
                            }
                            _ => Ok(()),
                        } {
                            log::debug!("call_main_service_pointer_input fail:{}", e);
                        }
                    }
                    #[cfg(not(any(target_os = "android", target_os = "ios")))]
                    if self.peer_keyboard_enabled() {
                        MOUSE_MOVE_TIME.store(get_time(), Ordering::SeqCst);
                        self.input_pointer(pde, self.inner.id());
                    }
                    self.update_auto_disconnect_timer();
                }
                #[cfg(any(target_os = "ios"))]
                Some(message::Union::KeyEvent(..)) => {}
                #[cfg(any(target_os = "android"))]
                Some(message::Union::KeyEvent(mut me)) => {
                    if self.is_authed_view_camera_conn() {
                        return true;
                    }
                    if !self.peer_keyboard_enabled() {
                        self.update_auto_disconnect_timer();
                        return true;
                    }
                    let key = match me.mode.enum_value() {
                        Ok(KeyboardMode::Map) => {
                            Some(crate::keyboard::keycode_to_rdev_key(me.chr()))
                        }
                        Ok(KeyboardMode::Translate) => {
                            if let Some(key_event::Union::Chr(code)) = me.union {
                                Some(crate::keyboard::keycode_to_rdev_key(code & 0x0000FFFF))
                            } else {
                                None
                            }
                        }
                        _ => None,
                    }
                    .filter(crate::keyboard::is_modifier);

                    let is_press =
                        (me.press || me.down) && !(crate::is_modifier(&me) || key.is_some());

                    if let Some(key) = key {
                        if is_press {
                            self.pressed_modifiers.insert(key);
                        } else {
                            self.pressed_modifiers.remove(&key);
                        }
                    }

                    let mut modifiers = vec![];

                    for key in self.pressed_modifiers.iter() {
                        if let Some(control_key) = map_key_to_control_key(key) {
                            modifiers.push(EnumOrUnknown::new(control_key));
                        }
                    }

                    me.modifiers = modifiers;

                    let encode_result = me.write_to_bytes();

                    match encode_result {
                        Ok(data) => {
                            let result = call_main_service_key_event(&data);
                            if let Err(e) = result {
                                log::debug!("call_main_service_key_event fail: {}", e);
                            }
                        }
                        Err(e) => {
                            log::debug!("encode key event fail: {}", e);
                        }
                    }
                }
                #[cfg(not(any(target_os = "android", target_os = "ios")))]
                Some(message::Union::KeyEvent(me)) => {
                    if self.is_authed_view_camera_conn() {
                        return true;
                    }
                    if self.peer_keyboard_enabled() {
                        if is_enter(&me) {
                            CLICK_TIME.store(get_time(), Ordering::SeqCst);
                        }
                        // https://github.com/rustdesk/rustdesk/issues/8633
                        MOUSE_MOVE_TIME.store(get_time(), Ordering::SeqCst);

                        let key = match me.mode.enum_value() {
                            Ok(KeyboardMode::Map) => {
                                Some(crate::keyboard::keycode_to_rdev_key(me.chr()))
                            }
                            Ok(KeyboardMode::Translate) => {
                                if let Some(key_event::Union::Chr(code)) = me.union {
                                    Some(crate::keyboard::keycode_to_rdev_key(code & 0x0000FFFF))
                                } else {
                                    None
                                }
                            }
                            _ => None,
                        }
                        .filter(crate::keyboard::is_modifier);

                        // handle all down as press
                        // fix unexpected repeating key on remote linux, seems also fix abnormal alt/shift, which
                        // make sure all key are released
                        // https://github.com/rustdesk/rustdesk/issues/6793
                        let is_press = if cfg!(target_os = "linux") {
                            (me.press || me.down) && !(crate::is_modifier(&me) || key.is_some())
                        } else {
                            me.press
                        };

                        // Map/Legacy 모드는 press 없이 down만 사용하므로 down 기준으로 수정키 추적.
                        if let Some(key) = key {
                            if me.down || me.press {
                                self.pressed_modifiers.insert(key);
                            } else {
                                self.pressed_modifiers.remove(&key);
                            }
                        }

                        // 호스트 붙여넣기 요청(Ctrl/⌘+V, Shift+Insert) 감지 후 audit.
                        self.detect_and_audit_paste(&me);

                        if is_press {
                            match me.union {
                                Some(key_event::Union::Unicode(_))
                                | Some(key_event::Union::Seq(_)) => {
                                    self.input_key(me, false);
                                }
                                _ => {
                                    self.input_key(me, true);
                                }
                            }
                        } else {
                            self.input_key(me, false);
                        }
                    }
                    self.update_auto_disconnect_timer();
                }
                Some(message::Union::Clipboard(cb)) => {
                    if self.should_handle_text_clipboard_message() && self.clipboard_enabled() {
                        // Don't audit on receipt: a clipboard arriving here (direct or
                        // relayed via multi-session sync) does not mean the operator
                        // pasted on this host. Cache it and log only on real paste.
                        #[cfg(not(any(target_os = "android", target_os = "ios")))]
                        {
                            self.last_clipboard_audit_for_paste = Some((
                                Instant::now(),
                                crate::clipboard_audit::summarize_multi_clipboards(
                                    crate::clipboard_audit::ClipboardAuditDirection::ClientToHost,
                                    std::slice::from_ref(&cb),
                                    &self.ip,
                                ),
                            ));
                        }
                        #[cfg(not(any(target_os = "android", target_os = "ios")))]
                        update_clipboard(vec![cb], ClipboardSide::Host);
                        // ios as the controlled side is actually not supported for now.
                        // The following code is only used to preserve the logic of handling text clipboard on mobile.
                        #[cfg(target_os = "ios")]
                        {
                            let content = if cb.compress {
                                hbb_common::compress::decompress(&cb.content)
                            } else {
                                cb.content.into()
                            };
                            if let Ok(content) = String::from_utf8(content) {
                                let data =
                                    HashMap::from([("name", "clipboard"), ("content", &content)]);
                                if let Ok(data) = serde_json::to_string(&data) {
                                    let _ = crate::flutter::push_global_event(
                                        crate::flutter::APP_TYPE_MAIN,
                                        data,
                                    );
                                }
                            }
                        }
                        #[cfg(target_os = "android")]
                        crate::clipboard::handle_msg_clipboard(cb);
                    }
                }
                Some(message::Union::MultiClipboards(_mcb)) => {
                    if !self.should_handle_text_clipboard_message() || !self.clipboard_enabled() {
                        return true;
                    }
                    // Cache only; logged on real paste. See Clipboard branch above.
                    #[cfg(not(any(target_os = "android", target_os = "ios")))]
                    if self.clipboard {
                        self.last_clipboard_audit_for_paste = Some((
                            Instant::now(),
                            crate::clipboard_audit::summarize_multi_clipboards(
                                crate::clipboard_audit::ClipboardAuditDirection::ClientToHost,
                                &_mcb.clipboards,
                                &self.ip,
                            ),
                        ));
                    }
                    #[cfg(not(any(target_os = "android", target_os = "ios")))]
                    if self.clipboard {
                        update_clipboard(_mcb.clipboards, ClipboardSide::Host);
                    }
                    #[cfg(target_os = "android")]
                    crate::clipboard::handle_msg_multi_clipboards(_mcb);
                }
                #[cfg(any(target_os = "windows", feature = "unix-file-copy-paste"))]
                Some(message::Union::Cliprdr(clip)) => {
                    #[cfg(target_os = "windows")]
                    if let Some(cliprdr::Union::FileStream(f)) = &clip.union {
                        if matches!(f.kind, clipboard::file_stream::REQUEST | clipboard::file_stream::DESCRIPTORS_REQUEST)
                            && (!self.file_transfer_enabled() || !self.clipboard_enabled()
                                || crate::get_builtin_option(keys::OPTION_ONE_WAY_FILE_TRANSFER) == "Y")
                        {
                            let mut failure = f.clone();
                            failure.kind = clipboard::file_stream::ERROR;
                            failure.data.clear();
                            failure.compressed = false;
                            let mut response = Cliprdr::new();
                            response.set_file_stream(failure);
                            let mut message = Message::new();
                            message.set_cliprdr(response);
                            self.send(message).await;
                            return true;
                        }
                    }
                    // 드래그앤드롭으로 호스트가 막 파일을 받은 직후의 grace 기간 동안에는
                    // 클라이언트→호스트 방향으로 들어오는 cliprdr 메시지도 무시해 connection
                    // 안정성을 보장한다. (호스트 paste 시 OS가 wf_cliprdr를 통해 발생시키는
                    // 응답 메시지가 stream을 흔드는 사례가 있다.)
                    #[cfg(target_os = "windows")]
                    {
                        const REMOTE_DROP_CLIPRDR_GRACE_MS: u64 = 60_000;
                        let in_drop_grace = self.last_remote_drop_recv_at.map_or(false, |t| {
                            t.elapsed() < Duration::from_millis(REMOTE_DROP_CLIPRDR_GRACE_MS)
                        });
                        let streaming_message = match &clip.union {
                            Some(cliprdr::Union::FileStream(_)) => true,
                            Some(cliprdr::Union::FormatList(list)) => list.formats.iter().any(|f|
                                f.format.starts_with(clipboard::file_stream::FORMAT_PREFIX)),
                            _ => false,
                        };
                        if in_drop_grace && !streaming_message {
                            log::info!(
                                "Skip inbound cliprdr message within remote-drop grace period to avoid connection drop"
                            );
                            return true;
                        }
                    }
                    // Windows 클립보드 파일 전송 감지: FormatList에 파일 형식이 있으면 audit 기록
                    #[cfg(target_os = "windows")]
                    if let Some(cliprdr::Union::FormatList(format_list)) = &clip.union {
                        let has_file_format = format_list.formats.iter().any(|f| {
                            f.format.contains("FileGroupDescriptor")
                                || f.format.contains("FileContents")
                        });
                        if has_file_format {
                            log::info!("Clipboard file transfer detected from client");
                            self.post_file_audit(
                                FileAuditType::RemoteReceive,
                                "clipboard",
                                vec![("clipboard file transfer".to_string(), 0i64)],
                                json!({}),
                            );
                        }
                    }

                    if let Some(cliprdr::Union::Files(files)) = &clip.union {
                        let files_audit = files
                            .files
                            .iter()
                            .map(|f| (f.name.clone(), f.size as i64))
                            .collect::<Vec<(String, i64)>>();
                        self.post_clipboard_audit(
                            crate::clipboard_audit::summarize_files_with_source(
                                crate::clipboard_audit::ClipboardAuditDirection::ClientToHost,
                                &files_audit,
                                files
                                    .source_application
                                    .enum_value()
                                    .ok()
                                    .map(crate::clipboard_audit::ClipboardSourceApplication::from_proto)
                                    .unwrap_or(crate::clipboard_audit::ClipboardSourceApplication::Unknown),
                                &self.ip,
                            ),
                            EnterpriseClipboardAction::Pasted,
                        );
                        self.post_file_audit(
                            FileAuditType::RemoteReceive,
                            "",
                            files_audit,
                            json!({}),
                        );
                    } else if let Some(clip) = msg_2_clip(clip) {
                        #[cfg(target_os = "windows")]
                        {
                            if let Some(summary) = clip.diagnostic_summary() {
                                log::info!("[ClipboardFile] stage=network.received conn={} {}", self.inner.id(), summary);
                            }
                            self.send_to_cm(ipc::Data::ClipboardFile(clip));
                        }
                        #[cfg(feature = "unix-file-copy-paste")]
                        if crate::is_support_file_copy_paste(&self.lr.version) {
                            let mut out_msgs = vec![];

                            #[cfg(target_os = "macos")]
                            if clipboard::platform::unix::macos::should_handle_msg(&clip) {
                                if let Err(e) = clipboard::ContextSend::make_sure_enabled() {
                                    log::error!("failed to restart clipboard context: {}", e);
                                } else {
                                    let _ =
                                        clipboard::ContextSend::proc(|context| -> ResultType<()> {
                                            context
                                                .server_clip_file(self.inner.id(), clip)
                                                .map_err(|e| e.into())
                                        });
                                }
                            } else {
                                out_msgs = unix_file_clip::serve_clip_messages(
                                    ClipboardSide::Host,
                                    clip,
                                    self.inner.id(),
                                );
                            }

                            #[cfg(not(target_os = "macos"))]
                            {
                                out_msgs = unix_file_clip::serve_clip_messages(
                                    ClipboardSide::Host,
                                    clip,
                                    self.inner.id(),
                                );
                            }

                            let mut clipboard_audit_after_send: Option<Value> = None;
                            let mut sent_clipboard_response = false;
                            for msg in out_msgs.into_iter() {
                                if let Some(message::Union::Cliprdr(cliprdr)) = msg.union.as_ref() {
                                    if let Some(cliprdr::Union::Files(files)) =
                                        cliprdr.union.as_ref()
                                    {
                                        let files_audit = files
                                            .files
                                            .iter()
                                            .map(|f| (f.name.clone(), f.size as i64))
                                            .collect::<Vec<(String, i64)>>();
                                        clipboard_audit_after_send = Some(
                                            crate::clipboard_audit::summarize_files(
                                                crate::clipboard_audit::ClipboardAuditDirection::HostToClient,
                                                &files_audit,
                                                &self.ip,
                                            ),
                                        );
                                        self.post_file_audit(
                                            FileAuditType::RemoteSend,
                                            "",
                                            files_audit,
                                            json!({}),
                                        );
                                        continue;
                                    }
                                }
                                if let Err(err) = self.stream.send(&msg).await {
                                    log::error!("Failed to send Unix clipboard response: {}", err);
                                } else {
                                    sent_clipboard_response = true;
                                }
                            }
                            if sent_clipboard_response {
                                if let Some(info) = clipboard_audit_after_send {
                                    self.post_clipboard_audit(
                                        info,
                                        EnterpriseClipboardAction::Synced,
                                    );
                                }
                            }
                        }
                    }
                }
                Some(message::Union::FileAction(fa)) => {
                    if let Some(file_action::Union::Create(request)) = fa.union.as_ref() {
                        if request.path.starts_with(fs::DEVICE_REMOTE_PREFIX) {
                            self.send(fs::new_error(request.id, "DeviceRemote does not support directory creation", -1)).await;
                            return true;
                        }
                    }
                    if let Some(file_action::Union::Receive(request)) = fa.union.as_ref() {
                        if request.path.starts_with(fs::DEVICE_REMOTE_PREFIX)
                            && (!cfg!(windows) || !self.authorized || !self.is_remote()
                                || !self.remote_drop_file_transfer_enabled() || !self.peer_keyboard_enabled()
                                || request.path != fs::DEVICE_REMOTE_TARGET || request.file_num != 0
                                || request.files.len() != 1 || !request.files[0].name.is_empty()
                                || request.total_size == 0 || request.total_size > 64 * 1024 * 1024) {
                            self.send(fs::new_error(request.id, "DeviceRemote requires an authorized remote-control session and a valid single executable", request.file_num)).await;
                            return true;
                        }
                    }
                    let mut handle_fa = self.file_transfer.is_some();
                    if !handle_fa {
                        if let Some(file_action::Union::Send(s)) = fa.union.as_ref() {
                            if JobType::from_proto(s.file_type) == JobType::Printer {
                                handle_fa = true;
                            }
                        }
                    }
                    if !handle_fa {
                        let remote_drop_job = match fa.union.as_ref() {
                            Some(file_action::Union::Receive(r))
                                if fs::is_remote_drop_downloads_path(&r.path) =>
                            {
                                Some((r.id, r.file_num))
                            }
                            Some(file_action::Union::Create(c))
                                if fs::is_remote_drop_downloads_path(&c.path) =>
                            {
                                Some((c.id, -1))
                            }
                            _ => None,
                        };
                        if let Some((id, file_num)) = remote_drop_job {
                            if self.remote_drop_file_transfer_enabled() {
                                handle_fa = true;
                            } else {
                                self.send(fs::new_error(
                                    id,
                                    "No permission of file transfer",
                                    file_num,
                                ))
                                .await;
                                return true;
                            }
                        }
                    }
                    if handle_fa {
                        if self.delayed_read_dir.is_some() {
                            if let Some(file_action::Union::ReadDir(rd)) = fa.union {
                                self.delayed_read_dir = Some((rd.path, rd.include_hidden));
                            }
                            return true;
                        }
                        if crate::get_builtin_option(keys::OPTION_ONE_WAY_FILE_TRANSFER) == "Y" {
                            let mut job_id = None;
                            match &fa.union {
                                Some(file_action::Union::Send(s)) => {
                                    job_id = Some(s.id);
                                }
                                Some(file_action::Union::RemoveFile(rf)) => {
                                    job_id = Some(rf.id);
                                }
                                Some(file_action::Union::Rename(r)) => {
                                    job_id = Some(r.id);
                                }
                                Some(file_action::Union::Create(c)) => {
                                    job_id = Some(c.id);
                                }
                                Some(file_action::Union::RemoveDir(rd)) => {
                                    job_id = Some(rd.id);
                                }
                                _ => {}
                            }
                            if let Some(job_id) = job_id {
                                self.send(fs::new_error(job_id, "one-way-file-transfer-tip", 0))
                                    .await;
                                return true;
                            }
                        }
                        match fa.union {
                            Some(file_action::Union::ReadEmptyDirs(rd)) => {
                                self.read_empty_dirs(&rd.path, rd.include_hidden);
                            }
                            Some(file_action::Union::ReadDir(rd)) => {
                                self.read_dir(&rd.path, rd.include_hidden);
                            }
                            Some(file_action::Union::AllFiles(f)) => {
                                match fs::get_recursive_files(&f.path, f.include_hidden) {
                                    Err(err) => {
                                        self.send(fs::new_error(f.id, err, -1)).await;
                                    }
                                    Ok(files) => {
                                        self.send(fs::new_dir(f.id, f.path, files)).await;
                                    }
                                }
                            }
                            Some(file_action::Union::Send(s)) => {
                                // server to client
                                let id = s.id;
                                let od = can_enable_overwrite_detection(get_version_number(
                                    &self.lr.version,
                                ));
                                let path = s.path.clone();
                                let r#type = JobType::from_proto(s.file_type);
                                let data_source;
                                match r#type {
                                    JobType::Generic => {
                                        data_source =
                                            fs::DataSource::FilePath(PathBuf::from(&path));
                                    }
                                    JobType::Printer => {
                                        if let Some((_, _, data)) = self
                                            .printer_data
                                            .iter()
                                            .position(|(_, p, _)| *p == path)
                                            .map(|index| self.printer_data.remove(index))
                                        {
                                            data_source = fs::DataSource::MemoryCursor(
                                                std::io::Cursor::new(data),
                                            );
                                        } else {
                                            // Ignore this message if the printer data is not found
                                            return true;
                                        }
                                    }
                                };
                                match fs::TransferJob::new_read(
                                    id,
                                    r#type,
                                    "".to_string(),
                                    data_source,
                                    s.file_num,
                                    s.include_hidden,
                                    false,
                                    od,
                                ) {
                                    Err(err) => {
                                        self.send(fs::new_error(id, err, 0)).await;
                                    }
                                    Ok(mut job) => {
                                        self.send(fs::new_dir(id, path, job.files().to_vec()))
                                            .await;
                                        let files = job.files().to_owned();
                                        job.is_remote = true;
                                        job.conn_id = self.inner.id();
                                        let job_type = job.r#type;
                                        self.read_jobs.push(job);
                                        self.file_timer =
                                            crate::rustdesk_interval(time::interval(MILLI1));
                                        let audit_path = if job_type == fs::JobType::Printer {
                                            "Remote print"
                                        } else {
                                            &s.path
                                        };
                                        let audit_files =
                                            Self::get_files_for_audit(job_type, files);
                                        self.remember_enterprise_file_transfer(
                                            id,
                                            EnterpriseFileDirection::Download,
                                            audit_path,
                                            audit_files.clone(),
                                        );
                                        self.post_file_audit(
                                            FileAuditType::RemoteSend,
                                            audit_path,
                                            audit_files,
                                            json!({}),
                                        );
                                    }
                                }
                                self.file_transferred = true;
                            }
                            Some(file_action::Union::Receive(r)) => {
                                // client to server
                                // note: 1.1.10 introduced identical file detection, which breaks original logic of send/recv files
                                // whenever got send/recv request, check peer version to ensure old version of rustdesk
                                let od = can_enable_overwrite_detection(get_version_number(
                                    &self.lr.version,
                                ));
                                #[cfg(target_os = "windows")]
                                let _is_remote_drop_recv =
                                    fs::is_remote_drop_downloads_path(&r.path);
                                if r.path == fs::DEVICE_REMOTE_TARGET {
                                    self.device_remote_jobs.insert(r.id);
                                }
                                self.send_fs(ipc::FS::NewWrite {
                                    path: r.path.clone(),
                                    id: r.id,
                                    file_num: r.file_num,
                                    files: r
                                        .files
                                        .to_vec()
                                        .drain(..)
                                        .map(|f| (f.name, f.modified_time))
                                        .collect(),
                                    overwrite_detection: od,
                                    total_size: r.total_size,
                                    conn_id: self.inner.id(),
                                });
                                let audit_files = Self::get_files_for_audit(
                                    fs::JobType::Generic,
                                    r.files.clone(),
                                );
                                self.remember_enterprise_file_transfer(
                                    r.id,
                                    EnterpriseFileDirection::Upload,
                                    &r.path,
                                    audit_files.clone(),
                                );
                                self.post_file_audit(
                                    FileAuditType::RemoteReceive,
                                    &r.path,
                                    audit_files,
                                    json!({}),
                                );
                                self.file_transferred = true;
                                #[cfg(target_os = "windows")]
                                if _is_remote_drop_recv {
                                    self.last_remote_drop_recv_at = Some(Instant::now());
                                }
                            }
                            Some(file_action::Union::RemoveDir(d)) => {
                                self.send_fs(ipc::FS::RemoveDir {
                                    path: d.path.clone(),
                                    id: d.id,
                                    recursive: d.recursive,
                                });
                                self.file_remove_log_control.on_remove_dir(d);
                            }
                            Some(file_action::Union::RemoveFile(f)) => {
                                self.send_fs(ipc::FS::RemoveFile {
                                    path: f.path.clone(),
                                    id: f.id,
                                    file_num: f.file_num,
                                });
                                self.file_remove_log_control.on_remove_file(f);
                            }
                            Some(file_action::Union::Create(c)) => {
                                #[cfg(target_os = "windows")]
                                let _is_remote_drop_create =
                                    fs::is_remote_drop_downloads_path(&c.path);
                                self.send_fs(ipc::FS::CreateDir {
                                    path: c.path.clone(),
                                    id: c.id,
                                });
                                self.send_to_cm(ipc::Data::FileTransferLog((
                                    "create_dir".to_string(),
                                    serde_json::to_string(&FileActionLog {
                                        id: c.id,
                                        conn_id: self.inner.id(),
                                        path: c.path,
                                        dir: true,
                                    })
                                    .unwrap_or_default(),
                                )));
                                #[cfg(target_os = "windows")]
                                if _is_remote_drop_create {
                                    self.last_remote_drop_recv_at = Some(Instant::now());
                                }
                            }
                            Some(file_action::Union::Cancel(c)) => {
                                self.device_remote_jobs.remove(&c.id);
                                self.send_fs(ipc::FS::CancelWrite { id: c.id });
                                if let Some(job) = fs::remove_job(c.id, &mut self.read_jobs) {
                                    self.send_to_cm(ipc::Data::FileTransferLog((
                                        "transfer".to_string(),
                                        fs::serialize_transfer_job(&job, false, true, ""),
                                    )));
                                }
                                self.post_enterprise_file_outcome(c.id, "CANCELLED");
                            }
                            Some(file_action::Union::SendConfirm(r)) => {
                                if let Some(job) = fs::get_job(r.id, &mut self.read_jobs) {
                                    job.confirm(&r).await;
                                } else {
                                    if let Ok(sc) = r.write_to_bytes() {
                                        self.send_fs(ipc::FS::SendConfirm(sc));
                                    }
                                }
                            }
                            Some(file_action::Union::Rename(r)) => {
                                self.send_fs(ipc::FS::Rename {
                                    id: r.id,
                                    path: r.path.clone(),
                                    new_name: r.new_name.clone(),
                                });
                                self.send_to_cm(ipc::Data::FileTransferLog((
                                    "rename".to_string(),
                                    serde_json::to_string(&FileRenameLog {
                                        conn_id: self.inner.id(),
                                        path: r.path,
                                        new_name: r.new_name,
                                    })
                                    .unwrap_or_default(),
                                )));
                            }
                            _ => {}
                        }
                    }
                }
                Some(message::Union::FileResponse(fr)) => match fr.union {
                    Some(file_response::Union::Block(block)) => {
                        self.send_fs(ipc::FS::WriteBlock {
                            id: block.id,
                            file_num: block.file_num,
                            data: block.data,
                            compressed: block.compressed,
                        });
                    }
                    Some(file_response::Union::Done(d)) => {
                        if self.device_remote_jobs.remove(&d.id)
                            && (!self.authorized || !self.is_remote()
                                || !self.remote_drop_file_transfer_enabled() || !self.peer_keyboard_enabled()) {
                            self.send_fs(ipc::FS::CancelWrite { id: d.id });
                            self.send(fs::new_error(d.id, "DeviceRemote execution permission was revoked", d.file_num)).await;
                            self.post_enterprise_file_outcome(d.id, "FAILED");
                            return true;
                        }
                        let is_download_ack = self
                            .pending_file_audits
                            .get(&d.id)
                            .map(|pending| {
                                pending.direction == EnterpriseFileDirection::Download
                                    && pending.source_finished
                            })
                            .unwrap_or(false);
                        if is_download_ack {
                            self.post_enterprise_file_outcome(d.id, "COMPLETED");
                        } else if self
                            .pending_file_audits
                            .get(&d.id)
                            .map(|pending| pending.direction == EnterpriseFileDirection::Download)
                            .unwrap_or(false)
                        {
                            log::warn!(
                                "Ignore premature download completion acknowledgement for job {}",
                                d.id
                            );
                        } else {
                            self.send_fs(ipc::FS::WriteDone {
                                id: d.id,
                                file_num: d.file_num,
                            });
                        }
                    }
                    Some(file_response::Union::Digest(d)) => self.send_fs(ipc::FS::CheckDigest {
                        id: d.id,
                        file_num: d.file_num,
                        file_size: d.file_size,
                        last_modified: d.last_modified,
                        is_upload: true,
                        is_resume: d.is_resume,
                    }),
                    Some(file_response::Union::Error(e)) => {
                        self.device_remote_jobs.remove(&e.id);
                        let is_download_ack = self
                            .pending_file_audits
                            .get(&e.id)
                            .map(|pending| pending.direction == EnterpriseFileDirection::Download)
                            .unwrap_or(false);
                        if is_download_ack {
                            let _ = fs::remove_job(e.id, &mut self.read_jobs);
                            self.post_enterprise_file_outcome(e.id, "FAILED");
                        } else {
                            self.send_fs(ipc::FS::WriteError {
                                id: e.id,
                                file_num: e.file_num,
                                err: e.error,
                            });
                        }
                    }
                    _ => {}
                },
                Some(message::Union::Misc(misc)) => match misc.union {
                    Some(misc::Union::SwitchDisplay(s)) => {
                        self.handle_switch_display(s).await;
                    }
                    Some(misc::Union::CaptureDisplays(displays)) => {
                        let add = displays.add.iter().map(|d| *d as usize).collect::<Vec<_>>();
                        let sub = displays.sub.iter().map(|d| *d as usize).collect::<Vec<_>>();
                        let set = displays.set.iter().map(|d| *d as usize).collect::<Vec<_>>();
                        self.capture_displays(&add, &sub, &set).await;
                    }
                    #[cfg(windows)]
                    Some(misc::Union::ToggleVirtualDisplay(t)) => {
                        if !self.view_camera { self.toggle_virtual_display(t).await; }
                    }
                    Some(misc::Union::TogglePrivacyMode(t)) => {
                        if !self.view_camera { self.toggle_privacy_mode(t).await; }
                    }
                    Some(misc::Union::ChatMessage(c)) => {
                        if c.text.starts_with("##MDESK_LOG_ANALYSIS_V1##") {
                            // Log collection uses API-scoped grants independently of file transfer permissions.
                            #[cfg(windows)]
                            if self.authed_conn_type() == Some(AuthConnType::Remote)
                            {
                                crate::log_analysis_collector::start(&c.text, crate::common::get_api_server(
                                    Config::get_option("api-server"), Config::get_option("custom-rendezvous-server")),
                                    Config::get_id(), self.lr.my_id.clone());
                            }
                            return true;
                        }
                        // 화이트보드 메시지 처리
                        if c.text.starts_with("##WB##") {
                            if self.authed_conn_type() == Some(AuthConnType::Remote) {
                                self.handle_whiteboard_message(&c.text);
                            }
                        } else {
                            self.send_to_cm(ipc::Data::ChatMessage { text: c.text });
                            self.chat_unanswered = true;
                        }
                        self.update_auto_disconnect_timer();
                    }
                    Some(misc::Union::Option(o)) => {
                        if self.authed_conn_type() == Some(AuthConnType::Remote) {
                            self.update_options(&o).await;
                        } else if let Some(option) = self.scoped_update_option_message(&o) {
                            self.update_options(&option).await;
                        }
                    }
                    Some(misc::Union::RefreshVideo(r)) => {
                        if r && self.should_handle_render_broadcast_message() {
                            // Refresh all videos.
                            // Compatibility with old versions and sciter(remote).
                            self.refresh_video_display(None);
                        }
                    }
                    Some(misc::Union::RefreshVideoDisplay(display)) => {
                        if self.should_handle_render_broadcast_message() {
                            self.refresh_video_display(Some(display as usize));
                        }
                    }
                    Some(misc::Union::VideoReceived(_)) => {
                        video_service::notify_video_frame_fetched_by_conn_id(
                            self.inner.id,
                            Some(Instant::now().into()),
                        );
                    }
                    Some(misc::Union::RestartRemoteDevice(_)) => {
                        #[cfg(not(any(target_os = "android", target_os = "ios")))]
                        if self.restart {
                            // force_reboot, not work on linux vm and macos 14
                            #[cfg(any(target_os = "linux", target_os = "windows"))]
                            match system_shutdown::force_reboot() {
                                Ok(_) => log::info!("Restart by the peer"),
                                Err(e) => log::error!("Failed to restart: {}", e),
                            }
                            #[cfg(any(target_os = "linux", target_os = "macos"))]
                            match system_shutdown::reboot() {
                                Ok(_) => log::info!("Restart by the peer"),
                                Err(e) => log::error!("Failed to restart: {}", e),
                            }
                        }
                    }
                    #[cfg(windows)]
                    Some(misc::Union::ElevationRequest(r)) => match r.union {
                        Some(elevation_request::Union::Direct(_)) => {
                            self.handle_elevation_request(portable_client::StartPara::Direct)
                                .await;
                        }
                        Some(elevation_request::Union::Logon(r)) => {
                            self.handle_elevation_request(portable_client::StartPara::Logon(
                                r.username, r.password,
                            ))
                            .await;
                        }
                        _ => {}
                    },
                    Some(misc::Union::AudioFormat(format)) => {
                        if !self.disable_audio {
                            // Drop the audio sender previously.
                            drop(std::mem::replace(&mut self.audio_sender, None));
                            self.audio_sender = Some(start_audio_thread());
                            self.audio_sender
                                .as_ref()
                                .map(|a| allow_err!(a.send(MediaData::AudioFormat(format))));
                        }
                    }
                    #[cfg(feature = "flutter")]
                    Some(misc::Union::SwitchSidesRequest(s)) => {
                        if let Ok(uuid) = uuid::Uuid::from_slice(&s.uuid.to_vec()[..]) {
                            crate::run_me(vec![
                                "--connect",
                                &self.lr.my_id,
                                "--switch_uuid",
                                uuid.to_string().as_ref(),
                            ])
                            .ok();
                            self.on_close("switch sides", false).await;
                            return false;
                        }
                    }
                    #[cfg(not(any(target_os = "android", target_os = "ios")))]
                    Some(misc::Union::ChangeResolution(r)) => {
                        if !self.view_camera {
                            self.change_resolution(None, &r);
                        }
                    }
                    #[cfg(not(any(target_os = "android", target_os = "ios")))]
                    Some(misc::Union::ChangeDisplayResolution(dr)) => {
                        if !self.view_camera {
                            self.change_resolution(Some(dr.display as _), &dr.resolution);
                        }
                    }
                    #[cfg(all(feature = "flutter", feature = "plugin_framework"))]
                    #[cfg(not(any(target_os = "android", target_os = "ios")))]
                    Some(misc::Union::PluginRequest(p)) => {
                        let msg =
                            crate::plugin::handle_client_event(&p.id, &self.lr.my_id, &p.content);
                        self.send(msg).await;
                    }
                    Some(misc::Union::AutoAdjustFps(fps)) => video_service::VIDEO_QOS
                        .lock()
                        .unwrap()
                        .user_auto_adjust_fps(self.inner.id(), fps),
                    Some(misc::Union::ClientRecordStatus(status)) => video_service::VIDEO_QOS
                        .lock()
                        .unwrap()
                        .user_record(self.inner.id(), status),
                    #[cfg(windows)]
                    Some(misc::Union::SelectedSid(sid)) => {
                        if let Some(current_process_sid) =
                            crate::platform::get_current_process_session_id()
                        {
                            let sessions = crate::platform::get_available_sessions(false);
                            if crate::platform::is_installed()
                                && crate::platform::is_share_rdp()
                                && raii::AuthedConnID::non_port_forward_conn_count() == 1
                                && sessions.len() > 1
                                && current_process_sid != sid
                                && sessions.iter().any(|e| e.sid == sid)
                            {
                                log::info!(
                                    "Windows session handoff requested: {} -> {}",
                                    current_process_sid,
                                    sid
                                );
                                if let Err(err) = ipc::connect_to_user_session(sid).await {
                                    log::warn!("Windows session handoff failed: {}", err);
                                    self.send_close_reason_no_retry(ipc::WINDOWS_SESSION_SWITCH_FAILED)
                                        .await;
                                }
                                return false;
                            }
                            if self.file_transfer.is_some() {
                                if let Some((dir, show_hidden)) = self.delayed_read_dir.take() {
                                    self.read_dir(&dir, show_hidden);
                                }
                            } else if self.view_camera {
                                self.try_sub_camera_displays();
                            } else if !self.terminal {
                                self.try_sub_monitor_services();
                            }
                        }
                    }
                    Some(misc::Union::MessageQuery(mq)) => {
                        if let Some(msg_out) = video_service::make_display_changed_msg(
                            mq.switch_display as _,
                            None,
                            self.video_source(),
                        ) {
                            self.send(msg_out).await;
                        }
                    }
                    _ => {}
                },
                Some(message::Union::AudioFrame(frame)) => {
                    if !self.disable_audio {
                        if let Some(sender) = &self.audio_sender {
                            allow_err!(sender.send(MediaData::AudioFrame(Box::new(frame))));
                        } else {
                            log::warn!(
                                "Processing audio frame without the voice call audio sender."
                            );
                        }
                    }
                }
                Some(message::Union::VoiceCallRequest(request)) => {
                    if request.is_connect {
                        self.voice_call_request_timestamp = Some(
                            NonZeroI64::new(request.req_timestamp)
                                .unwrap_or(NonZeroI64::new(get_time()).unwrap()),
                        );
                        // Notify the connection manager.
                        self.send_to_cm(Data::VoiceCallIncoming);
                    } else {
                        self.close_voice_call().await;
                    }
                }
                Some(message::Union::VoiceCallResponse(_response)) => {
                    // TODO: Maybe we can do a voice call from cm directly.
                }
                Some(message::Union::ScreenshotRequest(request)) => {
                    if let Some(tx) = self.inner.tx.clone() {
                        crate::video_service::set_take_screenshot(
                            self.video_source(),
                            request.display as _,
                            request.sid.clone(),
                            tx,
                        );
                        self.refresh_video_display(Some(request.display as usize));
                    }
                }
                Some(message::Union::TerminalAction(action)) => {
                    #[cfg(not(any(target_os = "android", target_os = "ios")))]
                    allow_err!(self.handle_terminal_action(action).await);
                    #[cfg(any(target_os = "android", target_os = "ios"))]
                    log::warn!("Terminal action received but not supported on this platform");
                }
                _ => {}
            }
        }
        true
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn fill_terminal_user_token(
        &mut self,
        _username: &str,
        _password: &str,
    ) -> Option<&'static str> {
        self.terminal_user_token = Some(TerminalUserToken::SelfUser);
        None
    }

    // Try to fill user token for terminal connection.
    // If username is empty, use the user token of the current session.
    // If username is not empty, try to logon and check if the user is an administrator.
    //    If the user is an administrator, use the user token of current process (SYSTEM).
    //    If the user is not an administrator, return an error message.
    // Note: Only local and domain users are supported, Microsoft account (online account) not supported for now.
    #[cfg(target_os = "windows")]
    fn fill_terminal_user_token(&mut self, username: &str, password: &str) -> Option<&'static str> {
        // No need to check if the password is empty.
        if !username.is_empty() {
            return self.handle_administrator_check(username, password);
        }

        if crate::platform::is_prelogin() {
            self.terminal_user_token = None;
            return Some("No active console user logged on, please connect and logon first.");
        }

        if crate::platform::is_installed() {
            return self.handle_installed_user();
        }

        self.terminal_user_token = Some(TerminalUserToken::SelfUser);
        None
    }

    #[cfg(target_os = "windows")]
    fn handle_administrator_check(
        &mut self,
        username: &str,
        password: &str,
    ) -> Option<&'static str> {
        let check_admin_res =
            crate::platform::get_logon_user_token(username, password).map(|token| {
                let is_token_admin = crate::platform::is_user_token_admin(token);
                unsafe {
                    hbb_common::allow_err!(CloseHandle(HANDLE(token as _)));
                };
                is_token_admin
            });
        match check_admin_res {
            Ok(Ok(b)) => {
                if b {
                    self.terminal_user_token = Some(TerminalUserToken::SelfUser);
                    None
                } else {
                    Some("The user is not an administrator.")
                }
            }
            Ok(Err(e)) => {
                log::error!("Failed to check if the user is an administrator: {}", e);
                Some("Failed to check if the user is an administrator.")
            }
            Err(e) => {
                log::error!("Failed to get logon user token: {}", e);
                Some("Incorrect username or password.")
            }
        }
    }

    #[cfg(target_os = "windows")]
    fn handle_installed_user(&mut self) -> Option<&'static str> {
        let session_id = crate::platform::get_current_session_id(true);
        if session_id == 0xFFFFFFFF {
            return Some("Failed to get current session id.");
        }
        let token = crate::platform::get_user_token(session_id, true);
        if !token.is_null() {
            match crate::platform::ensure_primary_token(token) {
                Ok(t) => {
                    self.terminal_user_token = Some(TerminalUserToken::CurrentLogonUser(t as _));
                }
                Err(e) => {
                    log::error!("Failed to ensure primary token: {}", e);
                    self.terminal_user_token =
                        Some(TerminalUserToken::CurrentLogonUser(token as _));
                }
            }
            None
        } else {
            log::error!(
                "Failed to get user token for terminal action, {}",
                std::io::Error::last_os_error()
            );
            Some("Failed to get user token.")
        }
    }

    // Try to parse connection IP as IPv6 address, returning /64, /56, and /48 prefixes.
    // Parsing an IPv4 address just returns None.
    // note: we specifically don't use hbb_common::is_ipv6_str to avoid divergence issues
    // between its regex and the system std::net::Ipv6Addr implementation.
    fn get_ipv6_prefixes(&self) -> Option<(String, String, String)> {
        fn mask_u128(addr: u128, prefix: u8) -> u128 {
            let mask = if prefix == 0 || prefix > 128 {
                0
            } else {
                (!0u128) << (128 - prefix)
            };
            addr & mask
        }
        // eliminate zone-ids like "fe80::1%eth0"
        let ip_only = self.ip.split('%').next().unwrap_or(&self.ip).trim();
        let ip = Ipv6Addr::from_str(ip_only).ok()?;

        let as_u128 = u128::from_be_bytes(ip.octets());

        let p64 = Ipv6Addr::from(mask_u128(as_u128, 64).to_be_bytes()).to_string() + "/64";
        let p56 = Ipv6Addr::from(mask_u128(as_u128, 56).to_be_bytes()).to_string() + "/56";
        let p48 = Ipv6Addr::from(mask_u128(as_u128, 48).to_be_bytes()).to_string() + "/48";

        Some((p64, p56, p48))
    }

    async fn check_password_lockout(&mut self) -> bool {
        let remaining = PASSWORD_FAILURES.lock().unwrap().blocked_for(
            &self.ip,
            &self.lr.my_id,
            std::time::Instant::now(),
        );
        if let Some(remaining) = remaining {
            self.send_password_lockout(remaining).await;
            false
        } else {
            true
        }
    }

    fn update_password_failure(&self, success: bool) -> Option<Duration> {
        let mut limiter = PASSWORD_FAILURES.lock().unwrap();
        let now = std::time::Instant::now();
        if success {
            limiter.record_success(&self.ip, &self.lr.my_id, now)
        } else {
            limiter.record_failure(&self.ip, &self.lr.my_id, now)
        }
    }

    async fn send_password_lockout(&mut self, remaining: Duration) {
        let message = lockout_message(remaining);
        self.log_access_audit("FAIL", None, &message);
        self.send_login_error(message).await;
        Self::post_alarm_audit(
            AlarmAuditType::PasswordAttemptsLocked,
            json!({
                "ip": self.ip,
                "id": self.lr.my_id,
                "name": self.lr.my_name,
                "retry_after_seconds": remaining.as_secs()
                    + u64::from(remaining.subsec_nanos() != 0),
            }),
        );
    }

    fn update_2fa_failure(&self, (failure, time): ((i32, i32, i32), i32), remove: bool) {
        fn bump(mut cur: (i32, i32, i32), time: i32) -> (i32, i32, i32) {
            if cur.0 == time {
                cur.1 += 1;
                cur.2 += 1;
            } else {
                cur.0 = time;
                cur.1 = 1;
                cur.2 += 1;
            }
            cur
        }
        let map_mutex = &TWO_FACTOR_FAILURES;
        if remove {
            if failure.0 != 0 {
                if let Some((p64, p56, p48)) = self.get_ipv6_prefixes() {
                    let mut m = map_mutex.lock().unwrap();
                    m.remove(&p64);
                    m.remove(&p56);
                    m.remove(&p48);
                    m.remove(&self.ip);
                } else {
                    map_mutex.lock().unwrap().remove(&self.ip);
                }
            }
            return;
        }
        // Bump the prefixes, fetching existing values
        if let Some((p64, p56, p48)) = self.get_ipv6_prefixes() {
            let mut m = map_mutex.lock().unwrap();
            for key in [p64, p56, p48] {
                let cur = m.get(&key).copied().unwrap_or((0, 0, 0));
                m.insert(key, bump(cur, time));
            }
            // Update full IP: bump from the *original* passed-in failure
            m.insert(self.ip.clone(), bump(failure, time));
        } else {
            // Update full IP: bump from the *original* passed-in failure
            let mut m = map_mutex.lock().unwrap();
            m.insert(self.ip.clone(), bump(failure, time));
        }
    }

    async fn check_2fa_failure_ipv6_prefix(
        &mut self,
        time: i32,
        prefix: &str,
        prefix_num: i8,
        thresh: i32,
    ) -> Option<(((i32, i32, i32), i32), bool)> {
        let failure_prefix = TWO_FACTOR_FAILURES
            .lock()
            .unwrap()
            .get(prefix)
            .copied()
            .unwrap_or((0, 0, 0));

        if failure_prefix.2 > thresh {
            self.send_login_error(format!(
                "Too many wrong attempts for IPv6 prefix /{}",
                prefix_num
            ))
            .await;
            Self::post_alarm_audit(
                AlarmAuditType::ExceedIPv6PrefixAttempts,
                json!({
                            "ip": self.ip,
                            "id": self.lr.my_id.clone(),
                            "name": self.lr.my_name.clone(),
                }),
            );
            Some(((failure_prefix, time), false))
        } else {
            None
        }
    }

    async fn check_2fa_failure(&mut self) -> (((i32, i32, i32), i32), bool) {
        let time = (get_time() / 60_000) as i32;

        // IPv6 addresses are cheap to make so we check prefix/netblock as well
        if let Some((p64, p56, p48)) = self.get_ipv6_prefixes() {
            if let Some(res) = self
                .check_2fa_failure_ipv6_prefix(time, &p64, 64, 60)
                .await
            {
                return res;
            }
            if let Some(res) = self
                .check_2fa_failure_ipv6_prefix(time, &p56, 56, 80)
                .await
            {
                return res;
            }
            if let Some(res) = self
                .check_2fa_failure_ipv6_prefix(time, &p48, 48, 100)
                .await
            {
                return res;
            }
        }

        // checks IPv6 and IPv4 direct addresses
        let failure = TWO_FACTOR_FAILURES
            .lock()
            .unwrap()
            .get(&self.ip)
            .copied()
            .unwrap_or((0, 0, 0));

        let res = if failure.2 > 30 {
            self.send_login_error("Too many wrong attempts").await;
            Self::post_alarm_audit(
                AlarmAuditType::ExceedThirtyAttempts,
                json!({
                            "ip": self.ip,
                            "id": self.lr.my_id.clone(),
                            "name": self.lr.my_name.clone(),
                }),
            );
            false
        } else if time == failure.0 && failure.1 > 6 {
            self.send_login_error("Please try 1 minute later").await;
            Self::post_alarm_audit(
                AlarmAuditType::SixAttemptsWithinOneMinute,
                json!({
                            "ip": self.ip,
                            "id": self.lr.my_id.clone(),
                            "name": self.lr.my_name.clone(),
                }),
            );
            false
        } else {
            true
        };
        ((failure, time), res)
    }

    fn refresh_video_display(&self, display: Option<usize>) {
        video_service::refresh();
        self.server.upgrade().map(|s| {
            s.read().unwrap().set_video_service_opt(
                display.map(|d| (self.video_source(), d)),
                video_service::OPTION_REFRESH,
                super::service::SERVICE_OPTION_VALUE_TRUE,
            );
        });
    }

    async fn handle_switch_display(&mut self, s: SwitchDisplay) {
        let display_idx = s.display as usize;
        if self.display_idx != display_idx {
            if let Some(server) = self.server.upgrade() {
                self.switch_display_to(display_idx, server.clone());

                #[cfg(not(any(target_os = "android", target_os = "ios")))]
                if !self.view_camera && s.width != 0 && s.height != 0 {
                    self.change_resolution(
                        None,
                        &Resolution {
                            width: s.width,
                            height: s.height,
                            ..Default::default()
                        },
                    );
                }
            }

            // Send display changed message.
            // 1. For compatibility with old versions ( < 1.2.4 ).
            // 2. Sciter version.
            // 3. Update `SupportedResolutions`.
            if let Some(msg_out) =
                video_service::make_display_changed_msg(self.display_idx, None, self.video_source())
            {
                self.send(msg_out).await;
            }
        }
    }

    fn video_source(&self) -> VideoSource {
        if self.view_camera {
            VideoSource::Camera
        } else {
            VideoSource::Monitor
        }
    }

    fn switch_display_to(&mut self, display_idx: usize, server: Arc<RwLock<Server>>) {
        let new_service_name = video_service::get_service_name(self.video_source(), display_idx);
        let old_service_name =
            video_service::get_service_name(self.video_source(), self.display_idx);
        let mut lock = server.write().unwrap();
        if display_idx != *display_service::PRIMARY_DISPLAY_IDX {
            if !lock.contains(&new_service_name) {
                lock.add_service(Box::new(video_service::new(
                    self.video_source(),
                    display_idx,
                )));
            }
        }
        // For versions greater than 1.2.4, a `CaptureDisplays` message will be sent immediately.
        // Unnecessary capturers will be removed then.
        if !crate::common::is_support_multi_ui_session(&self.lr.version) {
            lock.subscribe(&old_service_name, self.inner.clone(), false);
        }
        lock.subscribe(&new_service_name, self.inner.clone(), true);
        self.display_idx = display_idx;
    }

    #[cfg(windows)]
    async fn handle_elevation_request(&mut self, para: portable_client::StartPara) {
        let mut err;
        if !self.keyboard {
            err = "No permission".to_string();
        } else {
            err = "No need to elevate".to_string();
            if !crate::platform::is_installed() && !portable_client::running() {
                err = portable_client::start_portable_service(para)
                    .err()
                    .map_or("".to_string(), |e| e.to_string());
            }
        }

        let mut misc = Misc::new();
        misc.set_elevation_response(err);
        let mut msg = Message::new();
        msg.set_misc(misc);
        self.send(msg).await;
        self.update_auto_disconnect_timer();
    }

    async fn capture_displays(&mut self, add: &[usize], sub: &[usize], set: &[usize]) {
        let video_source = self.video_source();
        if let Some(sever) = self.server.upgrade() {
            let mut lock = sever.write().unwrap();
            for display in add.iter() {
                let service_name = video_service::get_service_name(video_source, *display);
                if !lock.contains(&service_name) {
                    lock.add_service(Box::new(video_service::new(video_source, *display)));
                }
            }
            for display in set.iter() {
                let service_name = video_service::get_service_name(video_source, *display);
                if !lock.contains(&service_name) {
                    lock.add_service(Box::new(video_service::new(video_source, *display)));
                }
            }
            if !add.is_empty() {
                lock.capture_displays(self.inner.clone(), video_source, add, true, false);
            } else if !sub.is_empty() {
                lock.capture_displays(self.inner.clone(), video_source, sub, false, true);
            } else {
                lock.capture_displays(self.inner.clone(), video_source, set, true, true);
            }
            self.multi_ui_session = lock.get_subbed_displays_count(self.inner.id()) > 1;
            if self.follow_remote_window {
                lock.subscribe(
                    NAME_WINDOW_FOCUS,
                    self.inner.clone(),
                    !self.multi_ui_session,
                );
            }
            drop(lock);
        }
    }

    #[cfg(windows)]
    async fn toggle_virtual_display(&mut self, t: ToggleVirtualDisplay) {
        let make_msg = |text: String| {
            let mut msg_out = Message::new();
            let res = MessageBox {
                msgtype: "nook-nocancel-hasclose".to_owned(),
                title: "Virtual display".to_owned(),
                text,
                link: "".to_owned(),
                ..Default::default()
            };
            msg_out.set_message_box(res);
            msg_out
        };

        if t.on {
            if !virtual_display_manager::is_virtual_display_supported() {
                self.send(make_msg("idd_not_support_under_win10_2004_tip".to_string()))
                    .await;
            } else {
                if let Err(e) = virtual_display_manager::plug_in_monitor(t.display as _, Vec::new())
                {
                    log::error!("Failed to plug in virtual display: {}", e);
                    self.send(make_msg(format!(
                        "Failed to plug in virtual display: {}",
                        e
                    )))
                    .await;
                }
            }
        } else {
            if let Err(e) = virtual_display_manager::plug_out_monitor(t.display, false, true) {
                log::error!("Failed to plug out virtual display {}: {}", t.display, e);
                self.send(make_msg(format!(
                    "Failed to plug out virtual displays: {}",
                    e
                )))
                .await;
            }
        }
    }

    /// 화이트보드 메시지 처리
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    fn handle_whiteboard_message(&mut self, text: &str) {
        use crate::whiteboard;

        const WB_PREFIX: &str = "##WB##";
        let json_str = &text[WB_PREFIX.len()..];

        if let Ok(data) = serde_json::from_str::<serde_json::Value>(json_str) {
            let msg_type = data.get("type").and_then(|v| v.as_str()).unwrap_or("");

            match msg_type {
                "state" => {
                    let enabled = data
                        .get("enabled")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    if enabled {
                        // 화이트보드 활성화
                        whiteboard::register_whiteboard(whiteboard::get_key_draw(self.inner.id));
                        log::info!("Whiteboard enabled for conn_id: {}", self.inner.id);
                    } else {
                        // 화이트보드 비활성화
                        whiteboard::unregister_whiteboard(whiteboard::get_key_draw(self.inner.id));
                        log::info!("Whiteboard disabled for conn_id: {}", self.inner.id);
                    }
                }
                "stroke" => {
                    // 드로잉 스트로크 처리
                    if let (Some(points), Some(color), Some(stroke_width), Some(tool)) = (
                        data.get("points").and_then(|v| v.as_array()),
                        data.get("color").and_then(|v| v.as_u64()),
                        data.get("strokeWidth").and_then(|v| v.as_f64()),
                        data.get("tool").and_then(|v| v.as_u64()),
                    ) {
                        let mut draw_points: Vec<(f32, f32)> = points
                            .iter()
                            .filter_map(|p| {
                                let x = p.get("x").and_then(|v| v.as_f64())?;
                                let y = p.get("y").and_then(|v| v.as_f64())?;
                                Some((x as f32, y as f32))
                            })
                            .collect();

                        fn parse_rect(
                            value: Option<&serde_json::Value>,
                        ) -> Option<(f32, f32, f32, f32)> {
                            let rect = value?;
                            let x = rect.get("x")?.as_f64()? as f32;
                            let y = rect.get("y")?.as_f64()? as f32;
                            let w = rect.get("w")?.as_f64()? as f32;
                            let h = rect.get("h")?.as_f64()? as f32;
                            Some((x, y, w, h))
                        }

                        let coord_space = data.get("coordSpace").and_then(|v| v.as_str());
                        let mut display_rect = None;
                        let mut virtual_rect = None;

                        if coord_space == Some("display-local-v1") {
                            display_rect = parse_rect(data.get("displayRect"));
                            virtual_rect = parse_rect(data.get("virtualRect"));
                        }

                        // Backward compatibility:
                        // old controller builds don't send coordSpace/displayRect/virtualRect.
                        // In that case, treat incoming points as "current display local" and
                        // convert them to virtual-desktop normalized coordinates on host side.
                        if (display_rect.is_none() || virtual_rect.is_none())
                            && coord_space.is_none()
                        {
                            let displays = display_service::get_sync_displays();
                            if !displays.is_empty() {
                                let mut min_x = i32::MAX;
                                let mut min_y = i32::MAX;
                                let mut max_x = i32::MIN;
                                let mut max_y = i32::MIN;
                                for d in &displays {
                                    min_x = min_x.min(d.x);
                                    min_y = min_y.min(d.y);
                                    max_x = max_x.max(d.x + d.width);
                                    max_y = max_y.max(d.y + d.height);
                                }

                                let current = displays.get(self.display_idx).or_else(|| {
                                    displays.get(*display_service::PRIMARY_DISPLAY_IDX)
                                });
                                if let Some(d) = current {
                                    display_rect = Some((
                                        d.x as f32,
                                        d.y as f32,
                                        d.width as f32,
                                        d.height as f32,
                                    ));
                                    virtual_rect = Some((
                                        min_x as f32,
                                        min_y as f32,
                                        (max_x - min_x) as f32,
                                        (max_y - min_y) as f32,
                                    ));
                                }
                            }
                        }

                        if let (Some((dx, dy, dw, dh)), Some((vx, vy, vw, vh))) =
                            (display_rect, virtual_rect)
                        {
                            if dw > 0.0 && dh > 0.0 && vw > 0.0 && vh > 0.0 {
                                draw_points = draw_points
                                    .into_iter()
                                    .map(|(x, y)| {
                                        let abs_x = dx + x * dw;
                                        let abs_y = dy + y * dh;
                                        let gx = ((abs_x - vx) / vw).clamp(0.0, 1.0);
                                        let gy = ((abs_y - vy) / vh).clamp(0.0, 1.0);
                                        (gx, gy)
                                    })
                                    .collect();
                            }
                        }

                        whiteboard::send_draw_stroke(
                            self.inner.id,
                            draw_points,
                            color as u32,
                            stroke_width as f32,
                            tool as u8,
                        );
                    }
                }
                "clear" => {
                    whiteboard::clear_draw(self.inner.id);
                }
                "undo" => {
                    whiteboard::undo_draw(self.inner.id);
                }
                _ => {
                    log::warn!("Unknown whiteboard message type: {}", msg_type);
                }
            }
        } else {
            log::error!("Failed to parse whiteboard message: {}", json_str);
        }
    }

    #[cfg(any(target_os = "android", target_os = "ios"))]
    fn handle_whiteboard_message(&mut self, _text: &str) {
        // 모바일에서는 화이트보드 미지원
    }

    async fn toggle_privacy_mode(&mut self, t: TogglePrivacyMode) {
        if t.on {
            self.turn_on_privacy(t.impl_key).await;
        } else {
            self.turn_off_privacy(t.impl_key).await;
        }
    }

    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    fn change_resolution(&mut self, d: Option<usize>, r: &Resolution) {
        if self.keyboard {
            if let Ok(displays) = display_service::try_get_displays() {
                let display_idx = d.unwrap_or(self.display_idx);
                if let Some(display) = displays.get(display_idx) {
                    let name = display.name();
                    #[cfg(windows)]
                    if let Some(_ok) =
                        virtual_display_manager::rustdesk_idd::change_resolution_if_is_virtual_display(
                            &name,
                            r.width as _,
                            r.height as _,
                        )
                    {
                        return;
                    }
                    #[allow(unused_mut)]
                    let mut record_changed = true;
                    #[cfg(windows)]
                    if virtual_display_manager::amyuni_idd::is_my_display(&name) {
                        record_changed = false;
                    }
                    #[cfg(not(target_os = "macos"))]
                    let scale = 1.0;
                    #[cfg(target_os = "macos")]
                    let scale = display.scale();
                    let original = (
                        ((display.width() as f64) / scale).round() as _,
                        (display.height() as f64 / scale).round() as _,
                    );
                    if record_changed {
                        display_service::set_last_changed_resolution(
                            &name,
                            original,
                            (r.width, r.height),
                        );
                    }
                    if let Err(e) =
                        crate::platform::change_resolution(&name, r.width as _, r.height as _)
                    {
                        log::error!(
                            "Failed to change resolution '{}' to ({},{}): {:?}",
                            &name,
                            r.width,
                            r.height,
                            e
                        );
                    }
                }
            }
        }
    }

    pub async fn handle_voice_call(&mut self, accepted: bool) {
        if let Some(ts) = self.voice_call_request_timestamp.take() {
            let msg = new_voice_call_response(ts.get(), accepted);
            if accepted {
                crate::audio_service::set_voice_call_input_device(
                    crate::get_default_sound_input(),
                    false,
                );
                self.send_to_cm(Data::StartVoiceCall);
            } else {
                self.send_to_cm(Data::CloseVoiceCall("".to_owned()));
            }
            self.send(msg).await;
            self.voice_calling = accepted;
            if self.is_authed_view_camera_conn() {
                if let Some(s) = self.server.upgrade() {
                    s.write().unwrap().subscribe(
                        super::audio_service::NAME,
                        self.inner.clone(),
                        self.audio_enabled() && accepted,
                    );
                }
            }
        } else {
            log::warn!("Possible a voice call attack.");
        }
    }

    pub async fn close_voice_call(&mut self) {
        crate::audio_service::set_voice_call_input_device(None, true);
        // Notify the connection manager that the voice call has been closed.
        self.send_to_cm(Data::CloseVoiceCall("".to_owned()));
        self.voice_calling = false;
        if self.is_authed_view_camera_conn() {
            if let Some(s) = self.server.upgrade() {
                s.write()
                    .unwrap()
                    .subscribe(super::audio_service::NAME, self.inner.clone(), false);
            }
        }
    }

    async fn update_options(&mut self, o: &OptionMessage) {
        log::info!("Option update: {:?}", o);
        if let Ok(q) = o.image_quality.enum_value() {
            let image_quality;
            if let ImageQuality::NotSet = q {
                if o.custom_image_quality > 0 {
                    image_quality = o.custom_image_quality;
                } else {
                    image_quality = -1;
                }
            } else {
                image_quality = q.value();
            }
            if image_quality > 0 {
                video_service::VIDEO_QOS
                    .lock()
                    .unwrap()
                    .user_image_quality(self.inner.id(), image_quality);
            }
        }
        if o.custom_fps > 0 {
            video_service::VIDEO_QOS
                .lock()
                .unwrap()
                .user_custom_fps(self.inner.id(), o.custom_fps as _);
        }
        if let Some(q) = o.supported_decoding.clone().take() {
            scrap::codec::Encoder::update(scrap::codec::EncodingUpdate::Update(self.inner.id(), q));
        }
        if let Ok(q) = o.lock_after_session_end.enum_value() {
            if q != BoolOption::NotSet {
                self.lock_after_session_end = q == BoolOption::Yes;
            }
        }
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        if let Ok(q) = o.show_remote_cursor.enum_value() {
            if q != BoolOption::NotSet {
                self.show_remote_cursor = q == BoolOption::Yes;
                if let Some(s) = self.server.upgrade() {
                    s.write().unwrap().subscribe(
                        NAME_CURSOR,
                        self.inner.clone(),
                        self.peer_keyboard_enabled() || self.show_remote_cursor,
                    );
                    s.write().unwrap().subscribe(
                        NAME_POS,
                        self.inner.clone(),
                        self.show_remote_cursor,
                    );
                }
            }
        }
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        if let Ok(q) = o.follow_remote_cursor.enum_value() {
            if q != BoolOption::NotSet {
                self.follow_remote_cursor = q == BoolOption::Yes;
            }
        }
        if let Ok(q) = o.follow_remote_window.enum_value() {
            if q != BoolOption::NotSet {
                self.follow_remote_window = q == BoolOption::Yes;
                if let Some(s) = self.server.upgrade() {
                    s.write().unwrap().subscribe(
                        NAME_WINDOW_FOCUS,
                        self.inner.clone(),
                        self.follow_remote_window,
                    );
                }
            }
        }
        if let Ok(q) = o.disable_audio.enum_value() {
            if q != BoolOption::NotSet {
                self.disable_audio = q == BoolOption::Yes;
                if let Some(s) = self.server.upgrade() {
                    if self.is_authed_view_camera_conn() {
                        if self.voice_calling || !self.audio_enabled() {
                            s.write().unwrap().subscribe(
                                super::audio_service::NAME,
                                self.inner.clone(),
                                self.audio_enabled(),
                            );
                        }
                    } else {
                        s.write().unwrap().subscribe(
                            super::audio_service::NAME,
                            self.inner.clone(),
                            self.audio_enabled(),
                        );
                    }
                }
            }
        }
        #[cfg(any(target_os = "windows", feature = "unix-file-copy-paste"))]
        if let Ok(q) = o.enable_file_transfer.enum_value() {
            if q != BoolOption::NotSet {
                self.enable_file_transfer = q == BoolOption::Yes;
                #[cfg(target_os = "windows")]
                self.send_to_cm(ipc::Data::ClipboardFileEnabled(
                    self.file_transfer_enabled(),
                ));
                #[cfg(feature = "unix-file-copy-paste")]
                if !self.enable_file_transfer {
                    self.try_empty_file_clipboard();
                }
                #[cfg(feature = "unix-file-copy-paste")]
                if let Some(s) = self.server.upgrade() {
                    s.write().unwrap().subscribe(
                        super::clipboard_service::FILE_NAME,
                        self.inner.clone(),
                        self.can_sub_file_clipboard_service(),
                    );
                }
            }
        }
        if let Ok(q) = o.disable_clipboard.enum_value() {
            if q != BoolOption::NotSet {
                self.disable_clipboard = q == BoolOption::Yes;
                if let Some(s) = self.server.upgrade() {
                    s.write().unwrap().subscribe(
                        super::clipboard_service::NAME,
                        self.inner.clone(),
                        self.can_sub_clipboard_service(),
                    );
                }
            }
        }
        if let Ok(q) = o.disable_keyboard.enum_value() {
            if q != BoolOption::NotSet {
                self.disable_keyboard = q == BoolOption::Yes;
                if let Some(s) = self.server.upgrade() {
                    s.write().unwrap().subscribe(
                        super::clipboard_service::NAME,
                        self.inner.clone(),
                        self.can_sub_clipboard_service(),
                    );
                    #[cfg(feature = "unix-file-copy-paste")]
                    s.write().unwrap().subscribe(
                        super::clipboard_service::FILE_NAME,
                        self.inner.clone(),
                        self.can_sub_file_clipboard_service(),
                    );
                    s.write().unwrap().subscribe(
                        NAME_CURSOR,
                        self.inner.clone(),
                        self.peer_keyboard_enabled() || self.show_remote_cursor,
                    );
                }
            }
        }
        // For compatibility with old versions ( < 1.2.4 ).
        if hbb_common::get_version_number(&self.lr.version)
            < hbb_common::get_version_number("1.2.4")
        {
            if let Ok(q) = o.privacy_mode.enum_value() {
                if self.keyboard {
                    match q {
                        BoolOption::Yes => {
                            self.turn_on_privacy("".to_owned()).await;
                        }
                        BoolOption::No => {
                            self.turn_off_privacy("".to_owned()).await;
                        }
                        _ => {}
                    }
                }
            }
        }
        if let Ok(q) = o.block_input.enum_value() {
            if self.keyboard && self.block_input {
                match q {
                    BoolOption::Yes => {
                        self.tx_input.send(MessageInput::BlockOn).ok();
                    }
                    BoolOption::No => {
                        self.tx_input.send(MessageInput::BlockOff).ok();
                    }
                    _ => {}
                }
            } else {
                if q != BoolOption::NotSet {
                    let state = if q == BoolOption::Yes {
                        back_notification::BlockInputState::BlkOnFailed
                    } else {
                        back_notification::BlockInputState::BlkOffFailed
                    };
                    if let Some(tx) = &self.inner.tx {
                        Self::send_block_input_error(tx, state, "No permission".to_string());
                    }
                }
            }
        }
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        if let Ok(q) = o.terminal_persistent.enum_value() {
            if q != BoolOption::NotSet {
                self.update_terminal_persistence(q == BoolOption::Yes).await;
            }
        }
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        if let Ok(q) = o.show_my_cursor.enum_value() {
            if q != BoolOption::NotSet {
                use crate::whiteboard;
                self.show_my_cursor = q == BoolOption::Yes;
                #[cfg(target_os = "windows")]
                let is_lower_win10 = !crate::platform::windows::is_win_10_or_greater();
                #[cfg(not(target_os = "windows"))]
                let is_lower_win10 = false;
                #[cfg(target_os = "linux")]
                let is_linux_supported = crate::whiteboard::is_supported();
                #[cfg(not(target_os = "linux"))]
                let is_linux_supported = false;
                let not_support_msg = if is_lower_win10 {
                    "Windows 10 or greater is required."
                } else if cfg!(target_os = "linux") && !is_linux_supported {
                    "This feature is not supported on native Wayland, please install XWayland or switch to X11."
                } else {
                    ""
                };
                if q == BoolOption::Yes {
                    if not_support_msg.is_empty() {
                        whiteboard::register_whiteboard(whiteboard::get_key_cursor(self.inner.id));
                    } else {
                        let mut msg_out = Message::new();
                        let res = MessageBox {
                            msgtype: "nook-nocancel-hasclose".to_owned(),
                            title: "Show my cursor".to_owned(),
                            text: not_support_msg.to_owned(),
                            link: "".to_owned(),
                            ..Default::default()
                        };
                        msg_out.set_message_box(res);
                        self.send(msg_out).await;
                    }
                } else {
                    if not_support_msg.is_empty() {
                        whiteboard::unregister_whiteboard(whiteboard::get_key_cursor(
                            self.inner.id,
                        ));
                    }
                }
            }
        }
    }

    async fn turn_on_privacy(&mut self, impl_key: String) {
        let msg_out = if !privacy_mode::is_privacy_mode_supported() {
            crate::common::make_privacy_mode_msg_with_details(
                back_notification::PrivacyModeState::PrvNotSupported,
                "Unsupported. 1 Multi-screen is not supported. 2 Please confirm the license is activated.".to_string(),
                impl_key,
            )
        } else {
            let is_pre_privacy_on = privacy_mode::is_in_privacy_mode();
            let pre_impl_key = privacy_mode::get_cur_impl_key();

            if is_pre_privacy_on {
                if let Some(pre_impl_key) = pre_impl_key {
                    if !privacy_mode::is_current_privacy_mode_impl(&pre_impl_key) {
                        let off_msg = crate::common::make_privacy_mode_msg(
                            back_notification::PrivacyModeState::PrvOffSucceeded,
                            pre_impl_key,
                        );
                        self.send(off_msg).await;
                    }
                }
            }

            let turn_on_res = privacy_mode::turn_on_privacy(&impl_key, self.inner.id).await;
            match turn_on_res {
                Some(Ok(res)) => {
                    if res {
                        let err_msg = privacy_mode::check_privacy_mode_err(
                            self.inner.id,
                            self.display_idx,
                            5_000,
                        );
                        if err_msg.is_empty() {
                            crate::common::make_privacy_mode_msg(
                                back_notification::PrivacyModeState::PrvOnSucceeded,
                                impl_key,
                            )
                        } else {
                            log::error!(
                                "Check privacy mode failed: {}, turn off privacy mode.",
                                &err_msg
                            );
                            let _ = Self::turn_off_privacy_to_msg(self.inner.id);
                            crate::common::make_privacy_mode_msg_with_details(
                                back_notification::PrivacyModeState::PrvOnFailed,
                                err_msg,
                                impl_key,
                            )
                        }
                    } else {
                        crate::common::make_privacy_mode_msg(
                            back_notification::PrivacyModeState::PrvOnFailedPlugin,
                            impl_key,
                        )
                    }
                }
                Some(Err(e)) => {
                    log::error!("Failed to turn on privacy mode. {}", e);
                    if privacy_mode::is_in_privacy_mode() {
                        let _ = Self::turn_off_privacy_to_msg(
                            privacy_mode::INVALID_PRIVACY_MODE_CONN_ID,
                        );
                    }
                    crate::common::make_privacy_mode_msg_with_details(
                        back_notification::PrivacyModeState::PrvOnFailed,
                        e.to_string(),
                        impl_key,
                    )
                }
                None => crate::common::make_privacy_mode_msg_with_details(
                    back_notification::PrivacyModeState::PrvOffFailed,
                    "Not supported".to_string(),
                    impl_key,
                ),
            }
        };
        self.send(msg_out).await;
    }

    async fn turn_off_privacy(&mut self, impl_key: String) {
        let msg_out = if !privacy_mode::is_privacy_mode_supported() {
            crate::common::make_privacy_mode_msg_with_details(
                back_notification::PrivacyModeState::PrvNotSupported,
                // This error message is used for magnifier. It is ok to use it here.
                "Unsupported. 1 Multi-screen is not supported. 2 Please confirm the license is activated.".to_string(),
                impl_key,
            )
        } else {
            Self::turn_off_privacy_to_msg(self.inner.id)
        };
        self.send(msg_out).await;
    }

    pub fn turn_off_privacy_to_msg(_conn_id: i32) -> Message {
        let impl_key = "".to_owned();
        match privacy_mode::turn_off_privacy(_conn_id, None) {
            Some(Ok(_)) => crate::common::make_privacy_mode_msg(
                back_notification::PrivacyModeState::PrvOffSucceeded,
                impl_key,
            ),
            Some(Err(e)) => {
                log::error!("Failed to turn off privacy mode {}", e);
                crate::common::make_privacy_mode_msg_with_details(
                    back_notification::PrivacyModeState::PrvOffFailed,
                    e.to_string(),
                    impl_key,
                )
            }
            None => crate::common::make_privacy_mode_msg_with_details(
                back_notification::PrivacyModeState::PrvOffFailed,
                "Not supported".to_string(),
                impl_key,
            ),
        }
    }

    async fn on_close(&mut self, reason: &str, lock: bool) {
        if self.closed {
            return;
        }
        self.closed = true;
        if self.view_camera {
            crate::camera_diagnostics::checkpoint(self.lr.session_id, "connection.closed", format_args!(
                "authorized={} reason={}", self.authorized,
                if reason == "Peer close" { "peer_close" } else { crate::connection_diagnostics::error_kind(reason) }));
        }
        crate::connection_diagnostics::event("host", &self.lr.session_id.to_string(), "connection.closed", &[
            ("authorized", &self.authorized.to_string()),
            ("reason", if reason == "Timeout" { "timeout" } else if reason == "Peer close" { "peer_close" } else { "other" }),
        ]);
        // If voice A,B -> C, and A,B has voice call
        // B disconnects, C will reset the voice call input.
        //
        // It may be acceptable, because it's not a common case,
        // and it's immediately known when the input device changes.
        // C can change the input device manually in cm interface.
        //
        // We can add a (Vec<conn_id>, input device) to avoid this.
        // But it's not necessary now and we have to consider two audio services(client, server).
        crate::audio_service::set_voice_call_input_device(None, true);
        log::info!("#{} Connection closed: {}", self.inner.id(), reason);
        if lock && self.lock_after_session_end && self.keyboard {
            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            lock_screen().await;
        }
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        let data = if self.chat_unanswered || self.file_transferred && cfg!(feature = "flutter") {
            ipc::Data::Disconnected
        } else {
            ipc::Data::Close
        };
        #[cfg(any(target_os = "android", target_os = "ios"))]
        let data = ipc::Data::Close;
        self.tx_to_cm.send(data).ok();
        self.port_forward_socket.take();
    }

    // The `reason` should be consistent with `check_if_retry` if not empty
    async fn send_close_reason_no_retry(&mut self, reason: &str) {
        let mut misc = Misc::new();
        if reason.is_empty() {
            misc.set_close_reason("Closed manually by the peer".to_string());
        } else {
            misc.set_close_reason(reason.to_string());
        }
        let mut msg_out = Message::new();
        msg_out.set_misc(misc);
        self.send(msg_out).await;
        raii::AuthedConnID::check_remove_session(self.inner.id(), self.session_key());
    }

    fn read_empty_dirs(&mut self, dir: &str, include_hidden: bool) {
        let dir = dir.to_string();
        self.send_fs(ipc::FS::ReadEmptyDirs {
            dir,
            include_hidden,
        });
    }

    fn read_dir(&mut self, dir: &str, include_hidden: bool) {
        let dir = dir.to_string();
        self.send_fs(ipc::FS::ReadDir {
            dir,
            include_hidden,
        });
    }

    #[inline]
    async fn send(&mut self, msg: Message) {
        allow_err!(self.stream.send(&msg).await);
    }

    pub fn alive_conns() -> Vec<i32> {
        ALIVE_CONNS.lock().unwrap().clone()
    }

    #[cfg(windows)]
    fn portable_check(&mut self) {
        if self.portable.is_installed || !self.is_remote() || !self.keyboard {
            return;
        }
        let running = portable_client::running();
        let show_elevation = !running;
        self.send_to_cm(ipc::Data::DataPortableService(
            ipc::DataPortableService::CmShowElevation(show_elevation),
        ));
        if self.authorized {
            let p = &mut self.portable;
            if Some(running) != p.last_running {
                p.last_running = Some(running);
                let mut misc = Misc::new();
                misc.set_portable_service_running(running);
                let mut msg = Message::new();
                msg.set_misc(misc);
                self.inner.send(msg.into());
            }
            let uac = crate::video_service::IS_UAC_RUNNING.lock().unwrap().clone();
            if p.last_uac != uac {
                p.last_uac = uac;
                if !uac || !running {
                    let mut misc = Misc::new();
                    misc.set_uac(uac);
                    let mut msg = Message::new();
                    msg.set_misc(misc);
                    self.inner.send(msg.into());
                }
            }
            let foreground_window_elevated = crate::video_service::IS_FOREGROUND_WINDOW_ELEVATED
                .lock()
                .unwrap()
                .clone();
            if p.last_foreground_window_elevated != foreground_window_elevated {
                p.last_foreground_window_elevated = foreground_window_elevated;
                if !foreground_window_elevated || !running {
                    let mut misc = Misc::new();
                    misc.set_foreground_window_elevated(foreground_window_elevated);
                    let mut msg = Message::new();
                    msg.set_misc(misc);
                    self.inner.send(msg.into());
                }
            }
        }
    }

    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    fn release_pressed_modifiers(&mut self) {
        for modifier in self.pressed_modifiers.iter() {
            rdev::simulate(&rdev::EventType::KeyRelease(*modifier)).ok();
        }
        self.pressed_modifiers.clear();
    }

    fn get_auto_disconnect_timeout() -> Option<u64> {
        if Config::get_option(keys::OPTION_ALLOW_AUTO_DISCONNECT) == "Y" {
            Some(normalize_auto_disconnect_timeout(&Config::get_option(
                keys::OPTION_AUTO_DISCONNECT_TIMEOUT,
            )))
        } else {
            None
        }
    }

    fn get_auto_disconnect_timer() -> Option<(Instant, u64)> {
        Self::get_auto_disconnect_timeout().map(|minute| (Instant::now(), minute))
    }

    fn sync_auto_disconnect_timer(&mut self) {
        match (
            self.auto_disconnect_timer.as_mut(),
            Self::get_auto_disconnect_timeout(),
        ) {
            (Some(timer), Some(minute)) => timer.1 = minute,
            (None, Some(minute)) => {
                self.auto_disconnect_timer = Some((Instant::now(), minute));
            }
            (Some(_), None) => self.auto_disconnect_timer = None,
            (None, None) => {}
        }
    }

    fn update_auto_disconnect_timer(&mut self) {
        self.auto_disconnect_timer
            .as_mut()
            .map(|t| t.0 = Instant::now());
    }

    async fn send_auto_disconnect_status(&mut self) {
        let (enabled, remaining_seconds, timeout_seconds) =
            if let Some((started_at, minute)) = self.auto_disconnect_timer.as_ref() {
                let timeout_seconds = minute * 60;
                (
                    true,
                    timeout_seconds.saturating_sub(started_at.elapsed().as_secs()),
                    timeout_seconds,
                )
            } else {
                (false, 0, 0)
            };

        let status = AutoDisconnectStatus {
            enabled,
            remaining_seconds,
            timeout_seconds,
            ..Default::default()
        };
        let mut misc = Misc::new();
        misc.set_auto_disconnect_status(status);
        let mut msg = Message::new();
        msg.set_misc(misc);
        self.send(msg).await;
    }

    #[cfg(feature = "hwcodec")]
    fn update_supported_encoding(&mut self) {
        let Some(last) = &self.last_supported_encoding else {
            return;
        };
        let usable = scrap::codec::Encoder::usable_encoding();
        let Some(usable) = usable else {
            return;
        };
        if usable.vp8 != last.vp8
            || usable.av1 != last.av1
            || usable.pyrowave != last.pyrowave
            || usable.h264 != last.h264
            || usable.h265 != last.h265
        {
            let mut misc: Misc = Misc::new();
            let supported_encoding = SupportedEncoding {
                vp8: usable.vp8,
                av1: usable.av1,
                pyrowave: usable.pyrowave,
                h264: usable.h264,
                h265: usable.h265,
                ..last.clone()
            };
            log::info!("update supported encoding: {:?}", supported_encoding);
            self.last_supported_encoding = Some(supported_encoding.clone());
            misc.set_supported_encoding(supported_encoding);
            let mut msg = Message::new();
            msg.set_misc(misc);
            self.inner.send(msg.into());
        };
    }

    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    async fn handle_cursor_switch_display(&mut self, pos: CursorPosition) {
        if self.multi_ui_session {
            return;
        }
        let displays = super::display_service::get_sync_displays();
        let d_index = displays.iter().position(|d| {
            let scale = d.scale;
            pos.x >= d.x
                && pos.y >= d.y
                && (pos.x - d.x) as f64 * scale < d.width as f64
                && (pos.y - d.y) as f64 * scale < d.height as f64
        });
        if let Some(d_index) = d_index {
            if self.display_idx != d_index {
                let mut misc = Misc::new();
                misc.set_follow_current_display(d_index as i32);
                let mut msg_out = Message::new();
                msg_out.set_misc(misc);
                self.send(msg_out).await;
            }
        }
    }

    #[inline]
    fn session_key(&self) -> SessionKey {
        SessionKey {
            peer_id: self.lr.my_id.clone(),
            name: self.lr.my_name.clone(),
            session_id: self.lr.session_id,
        }
    }

    fn is_authed_remote_conn(&self) -> bool {
        if let Some(id) = self.authed_conn_id.as_ref() {
            return id.conn_type() == AuthConnType::Remote;
        }
        false
    }

    fn is_authed_view_camera_conn(&self) -> bool {
        if let Some(id) = self.authed_conn_id.as_ref() {
            return id.conn_type() == AuthConnType::ViewCamera;
        }
        false
    }

    fn should_handle_render_broadcast_message(&self) -> bool {
        matches!(
            self.authed_conn_type(),
            Some(AuthConnType::Remote | AuthConnType::ViewCamera)
        )
    }

    fn should_handle_text_clipboard_message(&self) -> bool {
        matches!(self.authed_conn_type(), Some(AuthConnType::Remote))
    }

    fn scoped_update_option_message(&self, option: &OptionMessage) -> Option<OptionMessage> {
        match self.authed_conn_type() {
            Some(AuthConnType::ViewCamera) => Self::scoped_view_camera_option(option).0,
            Some(AuthConnType::Terminal) => Self::scoped_terminal_login_option(option).0,
            Some(AuthConnType::Remote | AuthConnType::FileTransfer | AuthConnType::PortForward)
            | None => None,
        }
    }

    fn authed_conn_type(&self) -> Option<AuthConnType> {
        self.authed_conn_id.as_ref().map(|id| id.conn_type())
    }

    async fn handle_authorized_scope_violation(&mut self, message: &'static str) -> bool {
        let conn_type = self
            .authed_conn_type()
            .map(AuthConnType::as_str)
            .unwrap_or("unknown");
        let is_first = self.scope_violation_messages.insert(message);
        if is_first {
            log::warn!(
                "Received out-of-scope message in {} session: {}",
                conn_type,
                message
            );
        } else {
            log::debug!(
                "Received repeated out-of-scope message in {} session: {}",
                conn_type,
                message
            );
        }
        // Ignore denied messages without disconnecting legacy broadcast senders.
        true
    }

    fn authorized_scope_violation(&self, msg: &Message) -> Option<&'static str> {
        let Some(conn_type) = self.authed_conn_type() else {
            return (!Self::is_connection_housekeeping_message(msg)).then_some("session.auth_type");
        };
        Self::authorized_message_scope_violation(conn_type, msg)
    }

    async fn update_scoped_login_options(&mut self) {
        let Some(option) = self.options_in_login.take() else {
            return;
        };
        let Some(conn_type) = self.authed_conn_type() else {
            // Unreachable, but just in case, we drop the options if the connection type is unknown.
            log::warn!(
                "Dropping scoped login options because authorized connection type is unknown"
            );
            return;
        };
        let (scoped, violation) = Self::scoped_login_option(conn_type, &option);
        if let Some(message) = violation {
            log::debug!(
                "Filtering {} session login options outside scope: {}",
                conn_type.as_str(),
                message
            );
        }
        if let Some(option) = scoped {
            self.update_options(&option).await;
        }
    }

    fn scoped_login_option(
        conn_type: AuthConnType,
        option: &OptionMessage,
    ) -> (Option<OptionMessage>, Option<&'static str>) {
        match conn_type {
            AuthConnType::Remote => (Some(option.clone()), None),
            AuthConnType::ViewCamera => Self::scoped_view_camera_option(option),
            AuthConnType::Terminal => Self::scoped_terminal_login_option(option),
            AuthConnType::FileTransfer | AuthConnType::PortForward => {
                let violation = Self::option_has_any_field(option).then_some("login.option");
                (None, violation)
            }
        }
    }

    fn scoped_terminal_login_option(
        option: &OptionMessage,
    ) -> (Option<OptionMessage>, Option<&'static str>) {
        let mut scoped = OptionMessage::new();
        let mut violation = false;
        match option.terminal_persistent.enum_value() {
            Ok(value) => scoped.terminal_persistent = value.into(),
            Err(_) => violation = true,
        }
        if Self::option_has_non_terminal_login_field(option) {
            violation = true;
        }
        let scoped = Self::option_has_any_field(&scoped).then_some(scoped);
        (scoped, violation.then_some("login.option"))
    }

    fn authorized_message_scope_violation(
        conn_type: AuthConnType,
        msg: &Message,
    ) -> Option<&'static str> {
        if Self::is_connection_housekeeping_message(msg) {
            return None;
        }
        // Legacy clients can broadcast render-refresh messages to all opened sessions.
        // Clipboard messages may also be broadcast to FileTransfer/Terminal sessions while
        // the client still considers text clipboard sync required, and handlers ignore them.
        let noop_compat = match conn_type {
            AuthConnType::FileTransfer | AuthConnType::Terminal => {
                Self::is_render_broadcast_noop_compat_message(msg)
                    || Self::is_text_clipboard_noop_compat_message(msg)
            }
            AuthConnType::PortForward => Self::is_render_broadcast_noop_compat_message(msg),
            AuthConnType::ViewCamera => Self::is_text_clipboard_noop_compat_message(msg),
            _ => false,
        };
        if noop_compat {
            return None;
        }
        let allowed = match conn_type {
            AuthConnType::Remote => true,
            AuthConnType::FileTransfer => Self::is_file_transfer_scoped_message(msg),
            AuthConnType::PortForward => false,
            AuthConnType::ViewCamera => Self::is_view_camera_scoped_message(msg),
            AuthConnType::Terminal => Self::is_terminal_scoped_message(msg),
        };
        (!allowed).then(|| Self::message_family(msg))
    }

    fn is_render_broadcast_noop_compat_message(msg: &Message) -> bool {
        let Some(message::Union::Misc(misc)) = msg.union.as_ref() else {
            return false;
        };
        match misc.union.as_ref() {
            Some(misc::Union::RefreshVideo(_)) | Some(misc::Union::RefreshVideoDisplay(_)) => true,
            Some(misc::Union::Option(option)) => Self::is_supported_decoding_only_option(option),
            _ => false,
        }
    }

    fn is_text_clipboard_noop_compat_message(msg: &Message) -> bool {
        matches!(
            msg.union.as_ref(),
            Some(message::Union::Clipboard(_)) | Some(message::Union::MultiClipboards(_))
        )
    }

    fn is_supported_decoding_only_option(option: &OptionMessage) -> bool {
        option.supported_decoding.is_some()
            && option.image_quality.enum_value() == Ok(ImageQuality::NotSet)
            && option.custom_image_quality == 0
            && option.custom_fps == 0
            && Self::is_bool_option_not_set(option.lock_after_session_end)
            && Self::is_bool_option_not_set(option.show_remote_cursor)
            && Self::is_bool_option_not_set(option.privacy_mode)
            && Self::is_bool_option_not_set(option.block_input)
            && Self::is_bool_option_not_set(option.disable_audio)
            && Self::is_bool_option_not_set(option.disable_clipboard)
            && Self::is_bool_option_not_set(option.enable_file_transfer)
            && Self::is_bool_option_not_set(option.disable_keyboard)
            && Self::is_bool_option_not_set(option.follow_remote_cursor)
            && Self::is_bool_option_not_set(option.follow_remote_window)
            && Self::is_bool_option_not_set(option.disable_camera)
            && Self::is_bool_option_not_set(option.terminal_persistent)
            && Self::is_bool_option_not_set(option.show_my_cursor)
    }

    fn is_connection_housekeeping_message(msg: &Message) -> bool {
        match msg.union.as_ref() {
            Some(message::Union::LoginRequest(_)) => true,
            Some(message::Union::TestDelay(_)) => true,
            Some(message::Union::Misc(misc)) => {
                matches!(misc.union.as_ref(), Some(misc::Union::CloseReason(_)))
            }
            _ => false,
        }
    }

    fn is_file_transfer_scoped_message(msg: &Message) -> bool {
        match msg.union.as_ref() {
            Some(message::Union::FileAction(_)) | Some(message::Union::FileResponse(_)) => true,
            Some(message::Union::Misc(misc)) => Self::is_file_transfer_scoped_misc(misc),
            _ => false,
        }
    }

    fn is_file_transfer_scoped_misc(misc: &Misc) -> bool {
        #[cfg(windows)]
        if matches!(misc.union.as_ref(), Some(misc::Union::SelectedSid(_))) {
            return true;
        }
        #[cfg(not(windows))]
        let _ = misc;
        false
    }

    fn is_terminal_scoped_message(msg: &Message) -> bool {
        match msg.union.as_ref() {
            Some(message::Union::TerminalAction(_)) => true,
            Some(message::Union::Misc(misc)) => Self::is_terminal_scoped_misc(misc),
            _ => false,
        }
    }

    fn is_terminal_scoped_misc(misc: &Misc) -> bool {
        match misc.union.as_ref() {
            Some(misc::Union::ChatMessage(_)) => true,
            Some(misc::Union::Option(option)) => Self::is_terminal_scoped_option(option),
            _ => false,
        }
    }

    fn is_terminal_scoped_option(option: &OptionMessage) -> bool {
        Self::scoped_terminal_login_option(option).1.is_none()
    }

    fn is_view_camera_scoped_message(msg: &Message) -> bool {
        match msg.union.as_ref() {
            Some(message::Union::ScreenshotRequest(_)) => true,
            Some(message::Union::Misc(misc)) => Self::is_view_camera_scoped_misc(misc),
            // Legacy clients may send auto-login input during view-camera connect.
            // The handlers intentionally ignore these messages for view-camera sessions.
            Some(message::Union::MouseEvent(_))
            | Some(message::Union::PointerDeviceEvent(_))
            | Some(message::Union::KeyEvent(_)) => true,
            Some(message::Union::AudioFrame(_))
            | Some(message::Union::VoiceCallRequest(_))
            | Some(message::Union::VoiceCallResponse(_)) => true,
            _ => false,
        }
    }

    fn is_view_camera_scoped_misc(misc: &Misc) -> bool {
        match misc.union.as_ref() {
            Some(misc::Union::SwitchDisplay(_))
            | Some(misc::Union::CaptureDisplays(_))
            | Some(misc::Union::RefreshVideo(_))
            | Some(misc::Union::RefreshVideoDisplay(_))
            | Some(misc::Union::VideoReceived(_))
            | Some(misc::Union::ChatMessage(_))
            | Some(misc::Union::AudioFormat(_))
            | Some(misc::Union::ClientRecordStatus(_))
            // Though these messages are not expected in normal view-camera sessions,
            // keep them allowed to avoid breaking existing clients that may send them.
            | Some(misc::Union::MessageQuery(_))
            | Some(misc::Union::TogglePrivacyMode(_))
            | Some(misc::Union::ToggleVirtualDisplay(_))
            | Some(misc::Union::ChangeResolution(_))
            | Some(misc::Union::ChangeDisplayResolution(_)) => true,
            Some(misc::Union::Option(option)) => Self::is_view_camera_scoped_option(option),
            #[cfg(windows)]
            Some(misc::Union::SelectedSid(_)) => true,
            _ => false,
        }
    }

    fn is_view_camera_scoped_option(option: &OptionMessage) -> bool {
        Self::scoped_view_camera_option(option).1.is_none()
    }

    // Keep these OptionMessage field lists in sync with message.proto and update_options().
    // New fields must be classified here before limited session types can receive them.
    fn scoped_view_camera_option(
        option: &OptionMessage,
    ) -> (Option<OptionMessage>, Option<&'static str>) {
        let mut scoped = OptionMessage::new();
        let mut violation = false;
        if option.image_quality.enum_value().is_ok() {
            scoped.image_quality = option.image_quality;
        }
        if option.custom_image_quality >= 0 {
            scoped.custom_image_quality = option.custom_image_quality;
        }
        if option.custom_fps >= 0 {
            scoped.custom_fps = option.custom_fps;
        }
        scoped.supported_decoding = option.supported_decoding.clone();
        if let Ok(value) = option.disable_audio.enum_value() {
            scoped.disable_audio = value.into();
        }
        if Self::option_has_non_view_camera_login_field(option) {
            violation = true;
        }
        let scoped = Self::option_has_any_field(&scoped).then_some(scoped);
        (scoped, violation.then_some("login.option"))
    }

    fn option_has_non_view_camera_login_field(option: &OptionMessage) -> bool {
        !(Self::is_bool_option_not_set(option.lock_after_session_end)
            && Self::is_bool_option_not_set(option.show_remote_cursor)
            && Self::is_bool_option_not_set(option.privacy_mode)
            && Self::is_bool_option_not_set(option.block_input)
            && Self::is_bool_option_not_set(option.disable_clipboard)
            && Self::is_bool_option_not_set(option.enable_file_transfer)
            && Self::is_bool_option_not_set(option.disable_keyboard)
            && Self::is_bool_option_not_set(option.follow_remote_cursor)
            && Self::is_bool_option_not_set(option.follow_remote_window)
            && Self::is_bool_option_not_set(option.disable_camera)
            && Self::is_bool_option_not_set(option.terminal_persistent)
            && Self::is_bool_option_not_set(option.show_my_cursor))
    }

    fn option_has_non_terminal_login_field(option: &OptionMessage) -> bool {
        option.image_quality.enum_value() != Ok(ImageQuality::NotSet)
            || option.custom_image_quality != 0
            || option.custom_fps != 0
            || option.supported_decoding.is_some()
            || !Self::is_bool_option_not_set(option.lock_after_session_end)
            || !Self::is_bool_option_not_set(option.show_remote_cursor)
            || !Self::is_bool_option_not_set(option.privacy_mode)
            || !Self::is_bool_option_not_set(option.block_input)
            || !Self::is_bool_option_not_set(option.disable_audio)
            || !Self::is_bool_option_not_set(option.disable_clipboard)
            || !Self::is_bool_option_not_set(option.enable_file_transfer)
            || !Self::is_bool_option_not_set(option.disable_keyboard)
            || !Self::is_bool_option_not_set(option.follow_remote_cursor)
            || !Self::is_bool_option_not_set(option.follow_remote_window)
            || !Self::is_bool_option_not_set(option.disable_camera)
            || !Self::is_bool_option_not_set(option.show_my_cursor)
    }

    fn option_has_any_field(option: &OptionMessage) -> bool {
        Self::option_has_non_terminal_login_field(option)
            || !Self::is_bool_option_not_set(option.terminal_persistent)
    }

    fn is_bool_option_not_set(option: hbb_common::protobuf::EnumOrUnknown<BoolOption>) -> bool {
        option.enum_value() == Ok(BoolOption::NotSet)
    }

    fn message_family(msg: &Message) -> &'static str {
        match msg.union.as_ref() {
            Some(message::Union::MouseEvent(_)) => "mouse_event",
            Some(message::Union::AudioFrame(_)) => "audio_frame",
            Some(message::Union::PointerDeviceEvent(_)) => "pointer_device_event",
            Some(message::Union::KeyEvent(_)) => "key_event",
            Some(message::Union::Clipboard(_)) => "clipboard",
            Some(message::Union::FileAction(_)) => "file_action",
            Some(message::Union::FileResponse(_)) => "file_response",
            Some(message::Union::VoiceCallRequest(_)) => "voice_call_request",
            Some(message::Union::VoiceCallResponse(_)) => "voice_call_response",
            Some(message::Union::MultiClipboards(_)) => "multi_clipboards",
            Some(message::Union::ScreenshotRequest(_)) => "screenshot_request",
            Some(message::Union::ScreenshotResponse(_)) => "screenshot_response",
            Some(message::Union::TerminalAction(_)) => "terminal_action",
            Some(message::Union::TerminalResponse(_)) => "terminal_response",
            Some(message::Union::Misc(misc)) => Self::misc_message_family(misc),
            Some(_) => "message.other",
            None => "empty",
        }
    }

    fn misc_message_family(misc: &Misc) -> &'static str {
        match misc.union.as_ref() {
            Some(misc::Union::ChatMessage(_)) => "misc.chat_message",
            Some(misc::Union::SwitchDisplay(_)) => "misc.switch_display",
            Some(misc::Union::Option(_)) => "misc.option",
            Some(misc::Union::AudioFormat(_)) => "misc.audio_format",
            Some(misc::Union::CaptureDisplays(_)) => "misc.capture_displays",
            Some(misc::Union::ClientRecordStatus(_)) => "misc.client_record_status",
            Some(misc::Union::TogglePrivacyMode(_)) => "misc.toggle_privacy_mode",
            Some(misc::Union::ToggleVirtualDisplay(_)) => "misc.toggle_virtual_display",
            Some(misc::Union::SelectedSid(_)) => "misc.selected_sid",
            Some(misc::Union::ChangeResolution(_)) => "misc.change_resolution",
            Some(misc::Union::ChangeDisplayResolution(_)) => "misc.change_display_resolution",
            Some(misc::Union::MessageQuery(_)) => "misc.message_query",
            Some(misc::Union::FollowCurrentDisplay(_)) => "misc.follow_current_display",
            Some(_) => "misc.other",
            None => "misc.empty",
        }
    }

    #[cfg(feature = "unix-file-copy-paste")]
    async fn handle_file_clip(&mut self, clip: clipboard::ClipboardFile) {
        let is_stopping_allowed = clip.is_stopping_allowed();
        let file_transfer_enabled = self.file_transfer_enabled();
        let stop = is_stopping_allowed && !file_transfer_enabled;
        log::debug!(
            "Process clipboard message from clip, stop: {}, is_stopping_allowed: {}, file_transfer_enabled: {}",
            stop, is_stopping_allowed, file_transfer_enabled);
        if !stop {
            use hbb_common::config::keys::OPTION_ONE_WAY_FILE_TRANSFER;
            // Note: Code will not reach here if `crate::get_builtin_option(OPTION_ONE_WAY_FILE_TRANSFER) == "Y"` is true.
            // Because `file-clipboard` service will not be subscribed.
            // But we still check it here to keep the same logic to windows version in `ui_cm_interface.rs`.
            if clip.is_beginning_message()
                && crate::get_builtin_option(OPTION_ONE_WAY_FILE_TRANSFER) == "Y"
            {
                // If one way file transfer is enabled, don't send clipboard file to client
            } else {
                // Maybe we should end the connection, because copy&paste files causes everything to wait.
                allow_err!(
                    self.stream
                        .send(&crate::clipboard_file::clip_2_msg(clip))
                        .await
                );
            }
        }
    }

    #[inline]
    #[cfg(feature = "unix-file-copy-paste")]
    fn try_empty_file_clipboard(&mut self) {
        try_empty_clipboard_files(ClipboardSide::Host, self.inner.id());
    }

    #[cfg(all(target_os = "windows", feature = "flutter"))]
    async fn send_printer_request(&mut self, data: Vec<u8>) {
        // This path is only used to identify the printer job.
        let path = format!("RustDesk://FsJob//Printer/{}", get_time());

        let msg = fs::new_send(0, fs::JobType::Printer, path.clone(), 1, false);
        self.send(msg).await;
        self.printer_data
            .retain(|(t, _, _)| t.elapsed().as_secs() < 60);
        self.printer_data.push((Instant::now(), path, data));
    }

    #[cfg(all(target_os = "windows", feature = "flutter"))]
    async fn send_remote_printing_disallowed(&mut self) {
        let mut msg_out = Message::new();
        let res = MessageBox {
            msgtype: "custom-nook-nocancel-hasclose".to_owned(),
            title: "remote-printing-disallowed-tile-tip".to_owned(),
            text: "remote-printing-disallowed-text-tip".to_owned(),
            link: "".to_owned(),
            ..Default::default()
        };
        msg_out.set_message_box(res);
        self.send(msg_out).await;
    }

    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    async fn update_terminal_persistence(&mut self, persistent: bool) {
        self.terminal_persistent = persistent;
        terminal_service::set_persistent(&self.terminal_service_id, persistent).ok();
    }

    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    async fn init_terminal_service(&mut self) {
        debug_assert!(self.terminal_user_token.is_some());
        let Some(user_token) = self.terminal_user_token.clone() else {
            // unreachable, but keep it for safety
            log::error!("Terminal user token is not set.");
            return;
        };
        if self.terminal_service_id.is_empty() {
            self.terminal_service_id = terminal_service::generate_service_id();
        }
        let s = Box::new(terminal_service::new(
            self.terminal_service_id.clone(),
            self.terminal_persistent,
            user_token.to_terminal_service_token(),
        ));
        s.on_subscribe(self.inner.clone());
        self.terminal_generic_service = Some(s);
    }

    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    async fn handle_terminal_action(&mut self, action: TerminalAction) -> ResultType<()> {
        debug_assert!(self.terminal_user_token.is_some());
        let Some(user_token) = self.terminal_user_token.clone() else {
            // unreacheable, but keep it for safety
            bail!("Terminal user token is not set.");
        };
        let mut proxy = terminal_service::TerminalServiceProxy::new(
            self.terminal_service_id.clone(),
            Some(self.terminal_persistent),
            user_token.to_terminal_service_token(),
        );

        match proxy.handle_action(&action) {
            Ok(Some(response)) => {
                let mut msg_out = Message::new();
                msg_out.set_terminal_response(response);
                self.send(msg_out).await;
            }
            Ok(None) => {
                // No response needed
            }
            Err(err) => {
                let mut response = TerminalResponse::new();
                let mut error = TerminalError::new();
                error.message = format!("Failed to handle action: {}", err);
                response.set_error(error);
                let mut msg_out = Message::new();
                msg_out.set_terminal_response(response);
                self.send(msg_out).await;
            }
        }

        Ok(())
    }
}

pub fn insert_switch_sides_uuid(id: String, uuid: uuid::Uuid) {
    SWITCH_SIDES_UUID
        .lock()
        .unwrap()
        .insert(id, (tokio::time::Instant::now(), uuid));
}

#[cfg(not(any(windows, target_os = "android", target_os = "ios")))]
async fn connect_cm_unix(
    conn_id: i32,
    mut _rx_desktop_ready: mpsc::Receiver<()>,
    bridge_started: Instant,
) -> ResultType<ipc::ConnectionTmpl<parity_tokio_ipc::ConnectionClient>> {
    #[cfg(target_os = "linux")]
    let headless_cm = crate::is_server()
        && crate::platform::is_headless_allowed()
        && linux_desktop_manager::is_headless();
    #[cfg(not(target_os = "linux"))]
    let headless_cm = false;
    let mut stream = None;
    if !headless_cm {
        log::info!("[ClipboardFile] stage=cm.pipe.connect.begin conn={}", conn_id);
        if let Ok(s) = crate::ipc::connect(1000, "_cm").await {
            stream = Some(s);
        }
        log::info!("[ClipboardFile] stage=cm.pipe.connect.end conn={} connected={} elapsed_ms={}",
            conn_id, stream.is_some(), bridge_started.elapsed().as_millis());
    }
    if stream.is_none() {
        #[allow(unused_mut)]
        #[allow(unused_assignments)]
        let mut args = vec!["--cm"];
        #[allow(unused_mut)]
        #[cfg(target_os = "linux")]
        let mut user = None;

        // Cm run as user, wait until desktop session is ready.
        #[cfg(target_os = "linux")]
        if headless_cm {
            let mut username = linux_desktop_manager::get_username();
            loop {
                if !username.is_empty() {
                    break;
                }
                // `_rx_desktop_ready` is used as a wake-up signal from desktop/session state changes
                // (for example wait_desktop_cm_ready paths). It is not itself a proof of CM readiness.
                // TODO:
                // When `_rx_desktop_ready` is closed, `recv()` returns
                // `None` immediately and this loop may spin if `username` remains empty.
                // Keep behavior unchanged for now; if field reports appear, handle `Ok(None)` by
                // breaking/returning to avoid hot-looping.
                let _res = timeout(1_000, _rx_desktop_ready.recv()).await;
                username = linux_desktop_manager::get_username();
            }
            let uid = {
                let username_for_cmd = username.clone();
                let mut uid_cmd = hbb_common::tokio::process::Command::new("id");
                // TODO:
                // Keep current behavior for now to minimize change risk.
                // If usernames starting with '-' are observed in the field, prefer:
                // `id -u -- <username>` to avoid option-parsing ambiguity.
                // Already verified that `id -u -- <username>` works as expected on macOS and Ubuntu 24.04.
                uid_cmd.arg("-u").arg(&username_for_cmd).kill_on_drop(true);
                let output = timeout(10_000, uid_cmd.output())
                    .await
                    .map_err(|_| anyhow!("Timed out querying uid for {}", username))?
                    .map_err(|e| anyhow!("Failed to run `id -u {}`: {}", username, e))?;
                if !output.status.success() {
                    bail!("Failed to query uid for {}", username);
                }
                let output = String::from_utf8_lossy(&output.stdout);
                let output = output.trim();
                if output.parse::<u32>().is_err() {
                    bail!("Invalid uid {}", output);
                }
                output.to_string()
            };
            user = Some((uid, username));
            args = vec!["--cm-no-ui"];
        }
        #[cfg(target_os = "linux")]
        let cm_uid: Option<u32> = match &user {
            Some((uid, _)) => Some(
                uid.parse::<u32>()
                    .map_err(|_| anyhow!("Invalid uid {}", uid))?,
            ),
            None => None,
        };
        #[cfg(target_os = "linux")]
        if let Some(uid) = cm_uid {
            if let Ok(s) = crate::ipc::connect_for_uid(1000, uid, "_cm").await {
                stream = Some(s);
            }
        }
        if stream.is_none() {
            log::info!("[ClipboardFile] stage=cm.launch.begin conn={} elapsed_ms={}",
                conn_id, bridge_started.elapsed().as_millis());
            let run_done;
            if crate::platform::is_root() {
                let mut res = Ok(None);
                for _ in 0..10 {
                    #[cfg(not(any(target_os = "linux")))]
                    {
                        log::debug!("Start cm");
                        res = crate::platform::run_as_user(args.clone());
                    }
                    #[cfg(target_os = "linux")]
                    {
                        log::debug!("Start cm");
                        res = crate::platform::run_as_user(
                            args.clone(),
                            user.clone(),
                            None::<(&str, &str)>,
                        );
                    }
                    if res.is_ok() {
                        break;
                    }
                    log::error!("Failed to run cm: {res:?}");
                    sleep(1.).await;
                }
                if let Some(task) = res? {
                    super::CHILD_PROCESS.lock().unwrap().push(task);
                }
                run_done = true;
            } else {
                run_done = false;
            }
            if !run_done {
                log::debug!("Start cm");
                super::CHILD_PROCESS
                    .lock()
                    .unwrap()
                    .push(crate::run_me(args)?);
            }
            log::info!("[ClipboardFile] stage=cm.launch.end conn={} elapsed_ms={}",
                conn_id, bridge_started.elapsed().as_millis());
            for attempt in 0..20 {
                log::info!("[ClipboardFile] stage=cm.pipe.retry conn={} attempt={} elapsed_ms={}",
                    conn_id, attempt + 1, bridge_started.elapsed().as_millis());
                sleep(0.3).await;
                #[cfg(target_os = "linux")]
                {
                    if let Some(uid) = cm_uid {
                        if let Ok(s) = crate::ipc::connect_for_uid(1000, uid, "_cm").await {
                            stream = Some(s);
                            break;
                        }
                        continue;
                    }
                }
                if let Ok(s) = crate::ipc::connect(1000, "_cm").await {
                    stream = Some(s);
                    break;
                }
            }
        }
    }
    if stream.is_none() {
        log::warn!("[ClipboardFile] stage=cm.pipe.failed conn={} elapsed_ms={}",
            conn_id, bridge_started.elapsed().as_millis());
        bail!("Failed to connect to connection manager");
    }

    stream.ok_or_else(|| anyhow!("none stream"))
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
async fn start_ipc(
    conn_id: i32,
    mut rx_to_cm: mpsc::UnboundedReceiver<ipc::Data>,
    tx_from_cm: mpsc::UnboundedSender<ipc::Data>,
    _rx_desktop_ready: mpsc::Receiver<()>,
    tx_stream_ready: mpsc::Sender<()>,
) -> ResultType<()> {
    let bridge_started = Instant::now();
    log::info!("[ClipboardFile] stage=cm.bridge.begin pid={} conn={}", std::process::id(), conn_id);
    loop {
        if !crate::platform::is_prelogin() {
            break;
        }
        tokio::select! {
            _ = tx_from_cm.closed() => return Ok(()),
            _ = sleep(1.) => {}
        }
    }
    log::info!("[ClipboardFile] stage=cm.bridge.desktop_ready pid={} conn={} elapsed_ms={}",
        std::process::id(), conn_id, bridge_started.elapsed().as_millis());
    #[cfg(windows)]
    let mut stream = tokio::select! {
        biased;
        _ = tx_from_cm.closed() => return Ok(()),
        result = super::cm_startup::connect(conn_id) => result?,
    };
    #[cfg(not(windows))]
    let mut stream = connect_cm_unix(conn_id, _rx_desktop_ready, bridge_started).await?;
    log::info!("[ClipboardFile] stage=cm.pipe.connected conn={} elapsed_ms={}",
        conn_id, bridge_started.elapsed().as_millis());
    let _res = tx_stream_ready.send(()).await;
    loop {
        tokio::select! {
            res = stream.next() => {
                match res {
                    Err(err) => {
                        return Err(err.into());
                    }
                    Ok(Some(data)) => {
                        match data {
                            ipc::Data::ClickTime(_)=> {
                                let ct = CLICK_TIME.load(Ordering::SeqCst);
                                let data = ipc::Data::ClickTime(ct);
                                stream.send(&data).await?;
                            }
                            _ => {
                                tx_from_cm.send(data)?;
                            }
                        }
                    }
                    _ => {}
                }
            }
            res = rx_to_cm.recv() => {
                match res {
                    Some(data) => {
                        if let Data::FS(ipc::FS::WriteBlock{id,
                            file_num,
                            data,
                            compressed}) = data {
                                stream.send(&Data::FS(ipc::FS::WriteBlock{id, file_num, data: Bytes::new(), compressed})).await?;
                                stream.send_raw(data).await?;
                        } else {
                            stream.send(&data).await?;
                        }
                    }
                    None => {
                        bail!("expected");
                    }
                }
            }
        }
    }
}

// in case screen is sleep and blank, here to activate it
fn try_activate_screen() {
    #[cfg(windows)]
    std::thread::spawn(|| {
        mouse_move_relative(-6, -6);
        std::thread::sleep(std::time::Duration::from_millis(30));
        mouse_move_relative(6, 6);
    });
}

pub enum AlarmAuditType {
    IpWhitelist = 0,
    ExceedThirtyAttempts = 1,
    SixAttemptsWithinOneMinute = 2,
    // ExceedThirtyLoginAttempts = 3,
    // MultipleLoginsAttemptsWithinOneMinute = 4,
    // MultipleLoginsAttemptsWithinOneHour = 5,
    ExceedIPv6PrefixAttempts = 6,
    PasswordAttemptsLocked = 7,
}

pub enum FileAuditType {
    RemoteSend = 0,
    RemoteReceive = 1,
}

#[derive(Debug, Serialize)]
struct EnterpriseClipboardClassification {
    content_type: &'static str,
    source_application: &'static str,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum EnterpriseClipboardAction {
    /// Clipboard metadata was written to the remote session transport. The
    /// receiving OS does not provide an application acknowledgement.
    Synced,
    /// A controller-to-host clipboard was followed by a paste input request.
    Pasted,
}

impl EnterpriseClipboardAction {
    fn as_api_str(self) -> &'static str {
        match self {
            Self::Synced => "SYNC_SENT",
            Self::Pasted => "PASTE_REQUESTED",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum EnterpriseFileDirection {
    /// The logged-in controller sends a file to the controlled host.
    Upload,
    /// The logged-in controller receives a file from the controlled host.
    Download,
}

impl EnterpriseFileDirection {
    fn as_api_str(self) -> &'static str {
        match self {
            Self::Upload => "UPLOAD",
            Self::Download => "DOWNLOAD",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum EnterpriseFileTransferMode {
    /// A dedicated file-manager connection.
    FileManager,
    /// A controller-to-host drop embedded in a remote-control connection.
    RemoteDrop,
    /// A controlled-host initiated push into the controller's Downloads.
    RemoteDirectDownload,
}

impl EnterpriseFileTransferMode {
    fn as_api_str(self) -> &'static str {
        match self {
            Self::FileManager => "FILE_MANAGER",
            Self::RemoteDrop => "REMOTE_DROP",
            Self::RemoteDirectDownload => "REMOTE_DIRECT_DOWNLOAD",
        }
    }
}

#[derive(Clone, Debug)]
struct PendingFileAudit {
    transfer_id: String,
    direction: EnterpriseFileDirection,
    transfer_mode: EnterpriseFileTransferMode,
    path: String,
    files: Vec<(String, i64)>,
    source_finished: bool,
}

#[cfg(test)]
mod enterprise_file_audit_tests {
    use super::{Connection, EnterpriseFileDirection, EnterpriseFileTransferMode};
    use hbb_common::{fs, message_proto::AuditContext, protobuf::Message as _};

    #[test]
    fn cm_direct_receive_capability_requires_verified_remote_audit_context() {
        let valid = AuditContext {
            protocol_version: 1,
            source_connection_id: "source-connection".to_owned(),
            connection_ticket: "opaque-ticket".to_owned(),
            ..Default::default()
        };
        assert_eq!(
            Connection::direct_file_receive_ready_for_cm(true, true, true, true, Some(&valid)),
            cfg!(windows)
        );

        let invalid_contexts = [
            None,
            Some(AuditContext {
                protocol_version: 0,
                ..valid.clone()
            }),
            Some(AuditContext {
                connection_ticket: " ".to_owned(),
                ..valid.clone()
            }),
            Some(AuditContext {
                source_connection_id: String::new(),
                ..valid.clone()
            }),
        ];
        for context in &invalid_contexts {
            assert!(!Connection::direct_file_receive_ready_for_cm(
                true,
                true,
                true,
                true,
                context.as_ref()
            ));
        }
        assert!(!Connection::direct_file_receive_ready_for_cm(
            false,
            true,
            true,
            true,
            Some(&valid)
        ));
        assert!(!Connection::direct_file_receive_ready_for_cm(
            true,
            false,
            true,
            true,
            Some(&valid)
        ));
        assert!(!Connection::direct_file_receive_ready_for_cm(
            true,
            true,
            false,
            true,
            Some(&valid)
        ));
        assert!(!Connection::direct_file_receive_ready_for_cm(
            true,
            true,
            true,
            false,
            Some(&valid)
        ));
    }

    #[test]
    fn normalizes_empty_name_and_negative_size() {
        let files = Connection::normalized_audit_files(
            r"C:\Users\operator\Downloads\report.pdf",
            vec![(String::new(), -10)],
        );

        assert_eq!(files, vec![("report.pdf".to_owned(), 0)]);
    }

    #[test]
    fn creates_a_nonempty_fallback_for_empty_file_lists() {
        let files = Connection::normalized_audit_files("", Vec::new());

        assert_eq!(files, vec![("transferred-file".to_owned(), 0)]);

        let empty_folder = Connection::normalized_audit_files("selected-empty-folder", Vec::new());
        assert_eq!(empty_folder, vec![("selected-empty-folder".to_owned(), 0)]);
    }

    #[test]
    fn direct_download_audit_keeps_only_utf16_bounded_basenames() {
        let long_emoji_name = format!("{}.xlsx", "📊".repeat(140));
        let files = Connection::normalized_direct_download_audit_files(
            "selected-folder",
            vec![(format!("private/deep/{long_emoji_name}"), 42)],
        );

        assert_eq!(files.len(), 1);
        assert!(!files[0].0.contains('/'));
        assert!(!files[0].0.contains('\\'));
        assert!(files[0].0.encode_utf16().count() <= 255);
        assert_eq!(files[0].1, 42);

        let empty_folder =
            Connection::normalized_direct_download_audit_files("selected-empty-folder", Vec::new());
        assert_eq!(empty_folder, vec![("selected-empty-folder".to_owned(), 0)]);
    }

    #[test]
    fn api_direction_is_from_the_logged_in_controller_perspective() {
        assert_eq!(EnterpriseFileDirection::Upload.as_api_str(), "UPLOAD");
        assert_eq!(EnterpriseFileDirection::Download.as_api_str(), "DOWNLOAD");
    }

    #[test]
    fn permits_only_file_manager_or_controller_to_host_remote_drop() {
        let file_manager_upload = Connection::enterprise_file_transfer_mode_for(
            true,
            false,
            EnterpriseFileDirection::Upload,
            r"C:\remote\destination",
        );
        let file_manager_download = Connection::enterprise_file_transfer_mode_for(
            true,
            false,
            EnterpriseFileDirection::Download,
            r"C:\remote\source",
        );
        let remote_drop_upload = Connection::enterprise_file_transfer_mode_for(
            false,
            true,
            EnterpriseFileDirection::Upload,
            "mdesk-drop-downloads:report.xlsx",
        );

        assert_eq!(
            file_manager_upload,
            Some(EnterpriseFileTransferMode::FileManager)
        );
        assert_eq!(
            file_manager_download,
            Some(EnterpriseFileTransferMode::FileManager)
        );
        assert_eq!(
            remote_drop_upload,
            Some(EnterpriseFileTransferMode::RemoteDrop)
        );

        for (is_remote, direction, path) in [
            (true, EnterpriseFileDirection::Upload, r"C:\remote\folder"),
            (
                true,
                EnterpriseFileDirection::Download,
                "mdesk-drop-downloads:report.xlsx",
            ),
            (
                false,
                EnterpriseFileDirection::Upload,
                "mdesk-drop-downloads:report.xlsx",
            ),
        ] {
            assert_eq!(
                Connection::enterprise_file_transfer_mode_for(false, is_remote, direction, path),
                None
            );
        }
    }

    #[test]
    fn remote_drop_uses_a_privacy_safe_audit_path() {
        assert_eq!(
            Connection::enterprise_file_audit_path(
                EnterpriseFileTransferMode::RemoteDrop,
                "mdesk-drop-downloads:private%20report.xlsx",
            ),
            "Downloads"
        );
        assert_eq!(
            Connection::enterprise_file_audit_path(
                EnterpriseFileTransferMode::FileManager,
                r"C:\remote\destination",
            ),
            r"C:\remote\destination"
        );
        assert_eq!(
            EnterpriseFileTransferMode::FileManager.as_api_str(),
            "FILE_MANAGER"
        );
        assert_eq!(
            EnterpriseFileTransferMode::RemoteDrop.as_api_str(),
            "REMOTE_DROP"
        );
        assert_eq!(
            Connection::enterprise_file_audit_path(
                EnterpriseFileTransferMode::RemoteDirectDownload,
                r"C:\must-not-leak\private.txt",
            ),
            "Downloads"
        );
        assert_eq!(
            EnterpriseFileTransferMode::RemoteDirectDownload.as_api_str(),
            "REMOTE_DIRECT_DOWNLOAD"
        );
    }

    #[test]
    fn remote_drop_recovers_only_a_valid_decoded_fallback_file_name() {
        let sentinel = "mdesk-drop-downloads:%ED%95%9C%EA%B8%80%20report%20final.xlsx";
        let fallback_path = Connection::enterprise_file_normalization_path(
            EnterpriseFileTransferMode::RemoteDrop,
            sentinel,
        );
        let files =
            Connection::normalized_audit_files(&fallback_path, vec![(String::new(), 1_024)]);

        assert_eq!(fallback_path, "한글 report final.xlsx");
        assert_eq!(files, vec![("한글 report final.xlsx".to_owned(), 1_024)]);
        assert!(!fallback_path.contains("mdesk-drop-downloads:"));
        assert!(!fallback_path.contains(r"C:\Users"));
    }

    #[test]
    fn invalid_remote_drop_fallback_never_exposes_a_sentinel_or_absolute_path() {
        for invalid in [
            "mdesk-drop-downloads:",
            r"mdesk-drop-downloads:C:\Users\operator\secret.xlsx",
            "mdesk-drop-downloads:folder/%5Csecret.xlsx",
        ] {
            let fallback_path = Connection::enterprise_file_normalization_path(
                EnterpriseFileTransferMode::RemoteDrop,
                invalid,
            );
            let files =
                Connection::normalized_audit_files(&fallback_path, vec![(String::new(), 7)]);

            assert!(fallback_path.is_empty());
            assert_eq!(files, vec![("transferred-file".to_owned(), 7)]);
            assert!(!files[0].0.contains("mdesk-drop-downloads:"));
            assert!(!files[0].0.contains(r"C:\Users"));
        }
    }

    #[test]
    fn recognizes_only_terminal_file_responses() {
        let done = fs::new_done(41, 0).write_to_bytes().unwrap();
        let failed = fs::new_error(42, "disk full", 0).write_to_bytes().unwrap();
        let unrelated = hbb_common::message_proto::Message::new()
            .write_to_bytes()
            .unwrap();

        assert_eq!(
            Connection::enterprise_file_terminal_outcome(&done),
            Some((41, "COMPLETED"))
        );
        assert_eq!(
            Connection::enterprise_file_terminal_outcome(&failed),
            Some((42, "FAILED"))
        );
        assert_eq!(
            Connection::enterprise_file_terminal_outcome(&unrelated),
            None
        );
        assert_eq!(
            Connection::enterprise_file_terminal_outcome(b"not protobuf"),
            None
        );
    }
}

#[cfg(test)]
mod enterprise_clipboard_audit_tests {
    use super::{Connection, EnterpriseClipboardAction};
    use serde_json::json;

    #[test]
    fn maps_legacy_directions_to_controller_perspective() {
        assert_eq!(
            Connection::enterprise_clipboard_direction(&json!({
                "direction": "host_to_client"
            })),
            Some("HOST_TO_CONTROLLER")
        );
        assert_eq!(
            Connection::enterprise_clipboard_direction(&json!({
                "direction": "client_to_host"
            })),
            Some("CONTROLLER_TO_HOST")
        );
    }

    #[test]
    fn maps_content_without_exposing_payload_fields() {
        assert_eq!(
            Connection::enterprise_clipboard_content_type(&json!({
                "kind": "text",
                "formats": ["text", "html"]
            })),
            "HTML"
        );
        assert_eq!(
            Connection::enterprise_clipboard_content_type(&json!({ "kind": "image" })),
            "IMAGE"
        );
        assert_eq!(
            Connection::enterprise_clipboard_content_type(&json!({ "kind": "file" })),
            "FILES"
        );
        assert_eq!(
            Connection::enterprise_clipboard_content_type(&json!({ "kind": "mixed" })),
            "MIXED"
        );
    }

    #[test]
    fn serializes_source_application_separately_from_content_type() {
        let classification = Connection::enterprise_clipboard_classification(&json!({
            "kind": "mixed",
            "source_application": "EXCEL"
        }));
        let serialized = serde_json::to_value(classification).unwrap();

        assert_eq!(serialized["content_type"], "MIXED");
        assert_eq!(serialized["source_application"], "EXCEL");
        assert_eq!(serialized.as_object().unwrap().len(), 2);

        let untrusted = Connection::enterprise_clipboard_classification(&json!({
            "kind": "text",
            "source_application": "excel.exe"
        }));
        assert_eq!(untrusted.source_application, "UNKNOWN");
    }

    #[test]
    fn action_names_describe_only_what_the_host_observed() {
        assert_eq!(EnterpriseClipboardAction::Synced.as_api_str(), "SYNC_SENT");
        assert_eq!(
            EnterpriseClipboardAction::Pasted.as_api_str(),
            "PASTE_REQUESTED"
        );
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct FileActionLog {
    id: i32,
    conn_id: i32,
    path: String,
    dir: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct FileRenameLog {
    conn_id: i32,
    path: String,
    new_name: String,
}

struct FileRemoveLogControl {
    conn_id: i32,
    instant: Instant,
    removed_files: Vec<FileRemoveFile>,
    removed_dirs: Vec<FileRemoveDir>,
}

impl FileRemoveLogControl {
    fn new(conn_id: i32) -> Self {
        FileRemoveLogControl {
            conn_id,
            instant: Instant::now(),
            removed_files: vec![],
            removed_dirs: vec![],
        }
    }

    fn on_remove_file(&mut self, f: FileRemoveFile) -> Option<ipc::Data> {
        self.instant = Instant::now();
        self.removed_files.push(f.clone());
        Some(ipc::Data::FileTransferLog((
            "remove".to_string(),
            serde_json::to_string(&FileActionLog {
                id: f.id,
                conn_id: self.conn_id,
                path: f.path,
                dir: false,
            })
            .unwrap_or_default(),
        )))
    }

    fn on_remove_dir(&mut self, d: FileRemoveDir) -> Option<ipc::Data> {
        self.instant = Instant::now();
        let direct_child = |parent: &str, child: &str| {
            PathBuf::from(child).parent().map(|x| x.to_path_buf()) == Some(PathBuf::from(parent))
        };
        self.removed_files
            .retain(|f| !direct_child(&f.path, &d.path));
        self.removed_dirs
            .retain(|x| !direct_child(&d.path, &x.path));
        if !self
            .removed_dirs
            .iter()
            .any(|x| direct_child(&x.path, &d.path))
        {
            self.removed_dirs.push(d.clone());
        }
        Some(ipc::Data::FileTransferLog((
            "remove".to_string(),
            serde_json::to_string(&FileActionLog {
                id: d.id,
                conn_id: self.conn_id,
                path: d.path,
                dir: true,
            })
            .unwrap_or_default(),
        )))
    }

    fn on_timer(&mut self) -> Vec<ipc::Data> {
        if self.instant.elapsed().as_secs() < 1 {
            return vec![];
        }
        let mut v: Vec<ipc::Data> = vec![];
        self.removed_files
            .drain(..)
            .map(|f| {
                v.push(ipc::Data::FileTransferLog((
                    "remove".to_string(),
                    serde_json::to_string(&FileActionLog {
                        id: f.id,
                        conn_id: self.conn_id,
                        path: f.path,
                        dir: false,
                    })
                    .unwrap_or_default(),
                )));
            })
            .count();
        self.removed_dirs
            .drain(..)
            .map(|d| {
                v.push(ipc::Data::FileTransferLog((
                    "remove".to_string(),
                    serde_json::to_string(&FileActionLog {
                        id: d.id,
                        conn_id: self.conn_id,
                        path: d.path,
                        dir: true,
                    })
                    .unwrap_or_default(),
                )));
            })
            .count();
        v
    }
}

fn start_wakelock_thread() -> std::sync::mpsc::Sender<(usize, usize)> {
    use crate::platform::{get_wakelock, WakeLock};
    let (tx, rx) = std::sync::mpsc::channel::<(usize, usize)>();
    std::thread::spawn(move || {
        let mut wakelock: Option<WakeLock> = None;
        let mut last_display = false;
        loop {
            match rx.recv() {
                Ok((conn_count, remote_count)) => {
                    if conn_count == 0 {
                        wakelock = None;
                        log::info!("drop wakelock");
                    } else {
                        let mut display = remote_count > 0;
                        if let Some(_w) = wakelock.as_mut() {
                            if display != last_display {
                                #[cfg(any(target_os = "windows", target_os = "macos"))]
                                {
                                    log::info!("set wakelock display to {display}");
                                    if let Err(e) = _w.set_display(display) {
                                        log::error!(
                                            "failed to set wakelock display to {display}: {e:?}"
                                        );
                                    }
                                }
                            }
                        } else {
                            if cfg!(target_os = "linux") {
                                display = true;
                            }
                            wakelock = Some(get_wakelock(display));
                        }
                        last_display = display;
                    }
                }
                Err(e) => {
                    log::error!("wakelock receive error: {e:?}");
                    break;
                }
            }
        }
    });
    tx
}

#[cfg(all(target_os = "windows", feature = "flutter"))]
pub fn on_printer_data(data: Vec<u8>) {
    crate::server::AUTHED_CONNS
        .lock()
        .unwrap()
        .iter()
        .filter(|c| c.printer)
        .next()
        .map(|c| {
            c.sender.send(Data::PrinterData(data)).ok();
        });
}

#[cfg(windows)]
pub struct PortableState {
    pub last_uac: bool,
    pub last_foreground_window_elevated: bool,
    pub last_running: Option<bool>,
    pub is_installed: bool,
}

#[cfg(windows)]
impl Default for PortableState {
    fn default() -> Self {
        Self {
            is_installed: crate::platform::is_installed(),
            last_uac: Default::default(),
            last_foreground_window_elevated: Default::default(),
            last_running: Default::default(),
        }
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        self.release_pressed_modifiers();

        if let Some(s) = self.terminal_generic_service.as_ref() {
            s.join();
        }

        #[cfg(target_os = "windows")]
        if let Some(TerminalUserToken::CurrentLogonUser(token)) = self.terminal_user_token.take() {
            if token != 0 {
                unsafe {
                    hbb_common::allow_err!(CloseHandle(HANDLE(token as _)));
                };
            }
        }
    }
}

#[cfg(target_os = "linux")]
struct LinuxHeadlessHandle {
    pub is_headless_allowed: bool,
    pub is_headless: bool,
    pub wait_ipc_timeout: u64,
    pub rx_cm_stream_ready: mpsc::Receiver<()>,
    pub tx_desktop_ready: mpsc::Sender<()>,
}

#[cfg(target_os = "linux")]
impl LinuxHeadlessHandle {
    pub fn new(rx_cm_stream_ready: mpsc::Receiver<()>, tx_desktop_ready: mpsc::Sender<()>) -> Self {
        let is_headless_allowed = crate::is_server() && crate::platform::is_headless_allowed();
        let is_headless = is_headless_allowed && linux_desktop_manager::is_headless();
        Self {
            is_headless_allowed,
            is_headless,
            wait_ipc_timeout: 10_000,
            rx_cm_stream_ready,
            tx_desktop_ready,
        }
    }

    pub fn try_start_desktop(&mut self, os_login: Option<&OSLogin>) -> String {
        if self.is_headless_allowed {
            match os_login {
                Some(os_login) => {
                    linux_desktop_manager::try_start_desktop(&os_login.username, &os_login.password)
                }
                None => linux_desktop_manager::try_start_desktop("", ""),
            }
        } else {
            "".to_string()
        }
    }

    pub async fn wait_desktop_cm_ready(&mut self) {
        if self.is_headless {
            self.tx_desktop_ready.send(()).await.ok();
            let _res = timeout(self.wait_ipc_timeout, self.rx_cm_stream_ready.recv()).await;
        }
    }
}

extern "C" fn connection_shutdown_hook() {
    // https://stackoverflow.com/questions/35980148/why-does-an-atexit-handler-panic-when-it-accesses-stdout
    // Please make sure there is no print in the call stack
    #[cfg(any(target_os = "windows", target_os = "linux"))]
    {
        *WALLPAPER_REMOVER.lock().unwrap() = None;
    }
}

#[cfg(target_os = "macos")]
#[derive(Debug, Default)]
struct Retina {
    displays: Vec<DisplayInfo>,
}

#[cfg(target_os = "macos")]
impl Retina {
    #[inline]
    fn set_displays(&mut self, displays: &Vec<DisplayInfo>) {
        self.displays = displays.clone();
    }

    #[inline]
    fn on_mouse_event(&mut self, e: &mut MouseEvent, current: usize) {
        let evt_type = e.mask & 0x7;
        if evt_type == crate::input::MOUSE_TYPE_WHEEL {
            // x and y are always 0, +1 or -1
            return;
        }
        let Some(d) = self.displays.get(current) else {
            return;
        };
        let s = d.scale;
        if s > 1.0 && e.x >= d.x && e.y >= d.y && e.x < d.x + d.width && e.y < d.y + d.height {
            e.x = d.x + ((e.x - d.x) as f64 / s) as i32;
            e.y = d.y + ((e.y - d.y) as f64 / s) as i32;
        }
    }

    #[inline]
    fn on_cursor_pos(&mut self, pos: &CursorPosition, current: usize) -> Option<Message> {
        let Some(d) = self.displays.get(current) else {
            return None;
        };
        let s = d.scale;
        if s > 1.0
            && pos.x >= d.x
            && pos.y >= d.y
            && (pos.x - d.x) as f64 * s < d.width as f64
            && (pos.y - d.y) as f64 * s < d.height as f64
        {
            let mut pos = pos.clone();
            pos.x = d.x + ((pos.x - d.x) as f64 * s) as i32;
            pos.y = d.y + ((pos.y - d.y) as f64 * s) as i32;
            let mut msg = Message::new();
            msg.set_cursor_position(pos);
            return Some(msg);
        }
        None
    }
}

pub struct AuthedConn {
    pub conn_id: i32,
    pub conn_type: AuthConnType,
    pub session_key: SessionKey,
    pub sender: mpsc::UnboundedSender<Data>,
    pub printer: bool,
}

mod raii {
    // ALIVE_CONNS: all connections, including unauthorized connections
    // AUTHED_CONNS: all authorized connections

    use super::*;
    pub struct ConnectionID(i32);

    impl ConnectionID {
        pub fn new(id: i32) -> Self {
            ALIVE_CONNS.lock().unwrap().push(id);
            Self(id)
        }
    }

    impl Drop for ConnectionID {
        fn drop(&mut self) {
            let mut active_conns_lock = ALIVE_CONNS.lock().unwrap();
            active_conns_lock.retain(|&c| c != self.0);
        }
    }

    pub struct AuthedConnID(i32, AuthConnType);

    impl AuthedConnID {
        pub fn new(
            conn_id: i32,
            conn_type: AuthConnType,
            session_key: SessionKey,
            sender: mpsc::UnboundedSender<Data>,
            lr: LoginRequest,
            peer_ip: String,
        ) -> Self {
            let printer = conn_type == crate::server::AuthConnType::Remote
                && crate::is_support_remote_print(&lr.version)
                && lr.my_platform == hbb_common::whoami::Platform::Windows.to_string();
            AUTHED_CONNS.lock().unwrap().push(AuthedConn {
                conn_id,
                conn_type,
                session_key,
                sender,
                printer,
            });
            Self::check_wake_lock();
            use std::sync::Once;
            static _ONCE: Once = Once::new();
            _ONCE.call_once(|| {
                shutdown_hooks::add_shutdown_hook(connection_shutdown_hook);
            });
            if conn_type == AuthConnType::Remote || conn_type == AuthConnType::ViewCamera {
                video_service::VIDEO_QOS
                    .lock()
                    .unwrap()
                    .on_connection_open(conn_id);
            }
            #[cfg(target_os = "windows")]
            {
                if conn_type == AuthConnType::Remote {
                    crate::platform::windows::remote_overlay::show_remote_indicator(
                        conn_id, peer_ip,
                    );
                } else {
                    drop(peer_ip);
                }
            }
            #[cfg(not(target_os = "windows"))]
            drop(peer_ip);
            Self(conn_id, conn_type)
        }

        fn check_wake_lock() {
            let conn_count = AUTHED_CONNS.lock().unwrap().len();
            let remote_count = AUTHED_CONNS
                .lock()
                .unwrap()
                .iter()
                .filter(|c| c.conn_type == AuthConnType::Remote)
                .count();
            allow_err!(WAKELOCK_SENDER
                .lock()
                .unwrap()
                .send((conn_count, remote_count)));
        }

        #[cfg(windows)]
        pub fn non_port_forward_conn_count() -> usize {
            AUTHED_CONNS
                .lock()
                .unwrap()
                .iter()
                .filter(|c| c.conn_type != AuthConnType::PortForward)
                .count()
        }

        pub fn check_remove_session(conn_id: i32, key: SessionKey) {
            let mut lock = SESSIONS.lock().unwrap();
            let contains = lock.contains_key(&key);
            if contains {
                // No two remote connections with the same session key, just for ensure.
                let is_remote = AUTHED_CONNS
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|c| c.conn_id == conn_id && c.conn_type == AuthConnType::Remote);
                // If there are 2 connections with the same peer_id and session_id, a remote connection and a file transfer or port forward connection,
                // If any of the connections is closed allowing retry, this will not be called;
                // If the file transfer/port forward connection is closed with no retry, the session should be kept for remote control menu action;
                // If the remote connection is closed with no retry, keep the session is not reasonable in case there is a retry button in the remote side, and ignore network fluctuations.
                let another_remote = AUTHED_CONNS.lock().unwrap().iter().any(|c| {
                    c.conn_id != conn_id
                        && c.session_key == key
                        && c.conn_type == AuthConnType::Remote
                });
                if is_remote || !another_remote {
                    lock.remove(&key);
                    log::info!("remove session");
                } else {
                    // Keep the session if there is another remote connection with same peer_id and session_id.
                    log::info!("skip remove session");
                }
            }
        }

        pub fn update_or_insert_session(
            key: SessionKey,
            password: Option<String>,
            tfa: Option<bool>,
        ) {
            let mut lock = SESSIONS.lock().unwrap();
            let session = lock.get_mut(&key);
            if let Some(session) = session {
                if let Some(password) = password {
                    session.random_password = password;
                }
                if let Some(tfa) = tfa {
                    session.tfa = tfa;
                }
            } else {
                lock.insert(
                    key,
                    Session {
                        random_password: password.unwrap_or_default(),
                        tfa: tfa.unwrap_or_default(),
                        last_recv_time: Arc::new(Mutex::new(Instant::now())),
                    },
                );
            }
        }

        pub fn set_session_2fa(key: SessionKey) {
            let mut lock = SESSIONS.lock().unwrap();
            let session = lock.get_mut(&key);
            if let Some(session) = session {
                session.tfa = true;
            } else {
                lock.insert(
                    key,
                    Session {
                        last_recv_time: Arc::new(Mutex::new(Instant::now())),
                        random_password: "".to_owned(),
                        tfa: true,
                    },
                );
            }
        }

        pub fn conn_type(&self) -> AuthConnType {
            self.1
        }
    }

    impl Drop for AuthedConnID {
        fn drop(&mut self) {
            // Hide remote overlay indicator on Windows
            #[cfg(target_os = "windows")]
            if self.1 == AuthConnType::Remote {
                crate::platform::windows::remote_overlay::hide_remote_indicator(self.0);
            }
            if self.1 == AuthConnType::Remote || self.1 == AuthConnType::ViewCamera {
                scrap::codec::Encoder::update(scrap::codec::EncodingUpdate::Remove(self.0));
                video_service::VIDEO_QOS
                    .lock()
                    .unwrap()
                    .on_connection_close(self.0);
            }
            AUTHED_CONNS.lock().unwrap().retain(|c| c.conn_id != self.0);
            let remote_count = AUTHED_CONNS
                .lock()
                .unwrap()
                .iter()
                .filter(|c| c.conn_type == AuthConnType::Remote)
                .count();
            if remote_count == 0 {
                #[cfg(any(target_os = "windows", target_os = "linux"))]
                {
                    *WALLPAPER_REMOVER.lock().unwrap() = None;
                }
                #[cfg(not(any(target_os = "android", target_os = "ios")))]
                display_service::restore_resolutions();
                #[cfg(windows)]
                let _ = virtual_display_manager::reset_all();
                #[cfg(target_os = "linux")]
                scrap::wayland::pipewire::try_close_session();
            }
            Self::check_wake_lock();
            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            {
                use crate::whiteboard;
                whiteboard::unregister_whiteboard(whiteboard::get_key_cursor(self.0));
            }
        }
    }
}

#[cfg(test)]
mod test {
    #[allow(unused)]
    use super::*;

    #[test]
    fn temporary_password_rotation_preserves_session_credentials() {
        // Config and password state are process-wide. Use a separate test
        // process/profile so this test cannot change a running user's settings.
        const CHILD: &str = "MDESK_PASSWORD_ROTATION_TEST_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let result = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "server::connection::test::temporary_password_rotation_preserves_session_credentials",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .output()
                .unwrap();
            assert!(
                result.status.success()
                    && String::from_utf8_lossy(&result.stdout).contains("1 passed"),
                "{}\n{}",
                String::from_utf8_lossy(&result.stdout),
                String::from_utf8_lossy(&result.stderr)
            );
            return;
        }
        *config::APP_NAME.write().unwrap() = format!(
            "mdesk-password-rotation-test-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        );
        config::HARD_SETTINGS
            .write()
            .unwrap()
            .insert("password".into(), "permanent-test-password".into());
        config::OVERWRITE_SETTINGS
            .write()
            .unwrap()
            .insert("approve-mode".into(), "password".into());
        let key = SessionKey {
            peer_id: "test-peer".into(),
            name: "test-controller".into(),
            session_id: 42,
        };
        // Longer than any generated OTP, so the change assertion is deterministic.
        let original = "previously-authenticated-temporary-password".to_owned();
        *password::TEMPORARY_PASSWORD.write().unwrap() = original.clone();
        raii::AuthedConnID::update_or_insert_session(
            key.clone(),
            Some(original.clone()),
            Some(false),
        );
        raii::AuthedConnID::set_session_2fa(key.clone());
        let last_recv_time = SESSIONS.lock().unwrap()[&key].last_recv_time.clone();

        for method in [
            "use-temporary-password",
            "use-permanent-password",
            "use-both-passwords",
        ] {
            config::OVERWRITE_SETTINGS
                .write()
                .unwrap()
                .insert("verification-method".into(), method.into());
            password::update_temporary_password();
            assert_ne!(password::temporary_password(), original);
            let session = SESSIONS.lock().unwrap()[&key].clone();
            assert_eq!(session.random_password, original);
            assert!(session.tfa, "rotation must preserve completed 2FA");
            assert!(Arc::ptr_eq(&session.last_recv_time, &last_recv_time));
            let mut different_session = key.clone();
            different_session.session_id += 1;
            assert!(!SESSIONS.lock().unwrap().contains_key(&different_session));
            assert_eq!(Config::get_permanent_password(), "permanent-test-password");
            assert_eq!(Config::get_option("verification-method"), method);
            assert_eq!(password::approve_mode(), password::ApproveMode::Password);
            assert!(!password::requires_manual_approval(
                password::approve_mode(),
                password::has_valid_password()
            ));
        }
        SESSIONS.lock().unwrap().remove(&key);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn retina() {
        let mut retina = Retina {
            displays: vec![DisplayInfo {
                x: 10,
                y: 10,
                width: 1000,
                height: 1000,
                scale: 2.0,
                ..Default::default()
            }],
        };
        let mut mouse: MouseEvent = MouseEvent {
            x: 510,
            y: 510,
            ..Default::default()
        };
        retina.on_mouse_event(&mut mouse, 0);
        assert_eq!(mouse.x, 260);
        assert_eq!(mouse.y, 260);
        let pos = CursorPosition {
            x: 260,
            y: 260,
            ..Default::default()
        };
        let msg = retina.on_cursor_pos(&pos, 0).unwrap();
        let pos = msg.cursor_position();
        assert_eq!(pos.x, 510);
        assert_eq!(pos.y, 510);
    }

    #[test]
    fn ipv6() {
        assert!(Ipv6Addr::from_str("::1").is_ok());
        assert!(Ipv6Addr::from_str("127.0.0.1").is_err());
        assert!(Ipv6Addr::from_str("0").is_err());
    }

    fn msg(set: impl FnOnce(&mut Message)) -> Message {
        let mut msg = Message::new();
        set(&mut msg);
        msg
    }

    fn misc_msg(set: impl FnOnce(&mut Misc)) -> Message {
        msg(|msg| {
            let mut misc = Misc::new();
            set(&mut misc);
            msg.set_misc(misc);
        })
    }

    fn option_msg(set: impl FnOnce(&mut OptionMessage)) -> Message {
        misc_msg(|misc| {
            let mut option = OptionMessage::new();
            set(&mut option);
            misc.set_option(option);
        })
    }

    fn set_supported_decoding(option: &mut OptionMessage) {
        option.supported_decoding = hbb_common::protobuf::MessageField::some(Default::default());
    }

    fn assert_scopes(
        conn_type: AuthConnType,
        cases: impl IntoIterator<Item = (Message, Option<&'static str>)>,
    ) {
        for (msg, expected) in cases {
            assert_eq!(
                Connection::authorized_message_scope_violation(conn_type, &msg),
                expected
            );
        }
    }

    #[test]
    fn session_scope_allows_only_messages_for_authenticated_session_type() {
        let cases = [
            (
                AuthConnType::FileTransfer,
                vec![
                    (msg(|m| m.set_file_action(FileAction::new())), None),
                    (msg(|m| m.set_file_response(FileResponse::new())), None),
                    (msg(|m| m.set_login_request(LoginRequest::new())), None),
                    (
                        msg(|m| m.set_screenshot_request(ScreenshotRequest::new())),
                        Some("screenshot_request"),
                    ),
                    (
                        misc_msg(|m| m.set_capture_displays(CaptureDisplays::new())),
                        Some("misc.capture_displays"),
                    ),
                    (msg(|m| m.set_clipboard(Clipboard::new())), None),
                    (
                        msg(|m| m.set_multi_clipboards(MultiClipboards::new())),
                        None,
                    ),
                    (misc_msg(|m| m.set_refresh_video(true)), None),
                    (misc_msg(|m| m.set_refresh_video_display(0)), None),
                    (
                        option_msg(|o| {
                            o.supported_decoding =
                                hbb_common::protobuf::MessageField::some(Default::default())
                        }),
                        None,
                    ),
                    (
                        option_msg(|o| {
                            o.supported_decoding =
                                hbb_common::protobuf::MessageField::some(Default::default());
                            o.disable_audio = BoolOption::Yes.into();
                        }),
                        Some("misc.option"),
                    ),
                ],
            ),
            (
                AuthConnType::Terminal,
                vec![
                    (msg(|m| m.set_terminal_action(TerminalAction::new())), None),
                    (
                        option_msg(|o| o.terminal_persistent = BoolOption::Yes.into()),
                        None,
                    ),
                    (
                        msg(|m| m.set_screenshot_request(ScreenshotRequest::new())),
                        Some("screenshot_request"),
                    ),
                    (
                        msg(|m| m.set_file_action(FileAction::new())),
                        Some("file_action"),
                    ),
                    (
                        misc_msg(|m| m.set_toggle_privacy_mode(TogglePrivacyMode::new())),
                        Some("misc.toggle_privacy_mode"),
                    ),
                    (misc_msg(|m| m.set_chat_message(ChatMessage::new())), None),
                    (msg(|m| m.set_clipboard(Clipboard::new())), None),
                    (
                        msg(|m| m.set_multi_clipboards(MultiClipboards::new())),
                        None,
                    ),
                    (
                        misc_msg(|m| m.set_toggle_virtual_display(ToggleVirtualDisplay::new())),
                        Some("misc.toggle_virtual_display"),
                    ),
                    (
                        misc_msg(|m| m.set_change_resolution(Resolution::new())),
                        Some("misc.change_resolution"),
                    ),
                    (
                        misc_msg(|m| m.set_change_display_resolution(DisplayResolution::new())),
                        Some("misc.change_display_resolution"),
                    ),
                    (misc_msg(|m| m.set_refresh_video(true)), None),
                    (misc_msg(|m| m.set_refresh_video_display(0)), None),
                    (
                        option_msg(|o| {
                            o.supported_decoding =
                                hbb_common::protobuf::MessageField::some(Default::default())
                        }),
                        None,
                    ),
                    (
                        option_msg(|o| {
                            o.supported_decoding =
                                hbb_common::protobuf::MessageField::some(Default::default());
                            o.disable_audio = BoolOption::Yes.into();
                        }),
                        Some("misc.option"),
                    ),
                ],
            ),
            (
                AuthConnType::ViewCamera,
                vec![
                    (
                        misc_msg(|m| m.set_switch_display(SwitchDisplay::new())),
                        None,
                    ),
                    (misc_msg(|m| m.set_chat_message(ChatMessage::new())), None),
                    (
                        msg(|m| m.set_voice_call_request(VoiceCallRequest::new())),
                        None,
                    ),
                    (msg(|m| m.set_audio_frame(AudioFrame::new())), None),
                    (
                        option_msg(|o| o.image_quality = ImageQuality::Balanced.into()),
                        None,
                    ),
                    (
                        misc_msg(|m| m.set_toggle_privacy_mode(TogglePrivacyMode::new())),
                        None,
                    ),
                    (
                        misc_msg(|m| m.set_toggle_virtual_display(ToggleVirtualDisplay::new())),
                        None,
                    ),
                    (
                        misc_msg(|m| m.set_change_resolution(Resolution::new())),
                        None,
                    ),
                    (
                        misc_msg(|m| m.set_change_display_resolution(DisplayResolution::new())),
                        None,
                    ),
                    (msg(|m| m.set_mouse_event(MouseEvent::new())), None),
                    (
                        msg(|m| m.set_pointer_device_event(PointerDeviceEvent::new())),
                        None,
                    ),
                    (msg(|m| m.set_key_event(KeyEvent::new())), None),
                    (misc_msg(|m| m.set_client_record_status(true)), None),
                    (
                        msg(|m| m.set_file_response(FileResponse::new())),
                        Some("file_response"),
                    ),
                    (
                        msg(|m| m.set_terminal_action(TerminalAction::new())),
                        Some("terminal_action"),
                    ),
                ],
            ),
            (
                AuthConnType::Remote,
                vec![
                    (
                        msg(|m| m.set_screenshot_request(ScreenshotRequest::new())),
                        None,
                    ),
                    (msg(|m| m.set_terminal_action(TerminalAction::new())), None),
                ],
            ),
            (
                AuthConnType::PortForward,
                vec![
                    (msg(|m| m.set_test_delay(TestDelay::new())), None),
                    (misc_msg(|m| m.set_close_reason("closed".to_owned())), None),
                    (
                        msg(|m| m.set_file_action(FileAction::new())),
                        Some("file_action"),
                    ),
                    (
                        msg(|m| m.set_terminal_action(TerminalAction::new())),
                        Some("terminal_action"),
                    ),
                    (
                        msg(|m| m.set_screenshot_request(ScreenshotRequest::new())),
                        Some("screenshot_request"),
                    ),
                    (misc_msg(|m| m.set_refresh_video(true)), None),
                    (misc_msg(|m| m.set_refresh_video_display(0)), None),
                    (
                        option_msg(|o| {
                            o.supported_decoding =
                                hbb_common::protobuf::MessageField::some(Default::default())
                        }),
                        None,
                    ),
                ],
            ),
        ];

        for (conn_type, messages) in cases {
            assert_scopes(conn_type, messages);
        }
    }

    #[test]
    fn session_scope_login_options_are_limited_to_authenticated_session_type() {
        let mut option = OptionMessage::new();
        option.image_quality = ImageQuality::Balanced.into();
        option.disable_audio = BoolOption::Yes.into();
        option.block_input = BoolOption::Yes.into();
        option.privacy_mode = BoolOption::Yes.into();

        let (scoped, violation) =
            Connection::scoped_login_option(AuthConnType::ViewCamera, &option);
        let scoped = scoped.unwrap();
        assert_eq!(violation, Some("login.option"));
        assert_eq!(
            scoped.image_quality.enum_value(),
            Ok(ImageQuality::Balanced)
        );
        assert_eq!(scoped.disable_audio.enum_value(), Ok(BoolOption::Yes));
        assert_eq!(scoped.block_input.enum_value(), Ok(BoolOption::NotSet));
        assert_eq!(scoped.privacy_mode.enum_value(), Ok(BoolOption::NotSet));

        let (scoped, violation) =
            Connection::scoped_login_option(AuthConnType::FileTransfer, &option);
        assert!(scoped.is_none());
        assert_eq!(violation, Some("login.option"));
    }

    #[test]
    fn session_scope_limited_render_noop_options_reject_mixed_fields() {
        for conn_type in [
            AuthConnType::FileTransfer,
            AuthConnType::Terminal,
            AuthConnType::PortForward,
        ] {
            let supported_decoding_only = option_msg(set_supported_decoding);
            assert_eq!(
                Connection::authorized_message_scope_violation(conn_type, &supported_decoding_only),
                None
            );

            let mixed_option = option_msg(|o| {
                set_supported_decoding(o);
                o.disable_audio = BoolOption::Yes.into();
            });
            assert_eq!(
                Connection::authorized_message_scope_violation(conn_type, &mixed_option),
                Some("misc.option")
            );
        }
    }

    #[test]
    fn session_scope_view_camera_options_keep_only_camera_fields() {
        let mut option = OptionMessage::new();
        option.image_quality = ImageQuality::Balanced.into();
        option.custom_image_quality = 80;
        option.custom_fps = 24;
        set_supported_decoding(&mut option);
        option.disable_audio = BoolOption::Yes.into();
        option.block_input = BoolOption::Yes.into();
        option.disable_clipboard = BoolOption::Yes.into();
        option.enable_file_transfer = BoolOption::Yes.into();
        option.terminal_persistent = BoolOption::Yes.into();

        let (scoped, violation) =
            Connection::scoped_login_option(AuthConnType::ViewCamera, &option);
        let scoped = scoped.unwrap();
        assert_eq!(violation, Some("login.option"));
        assert_eq!(
            scoped.image_quality.enum_value(),
            Ok(ImageQuality::Balanced)
        );
        assert_eq!(scoped.custom_image_quality, 80);
        assert_eq!(scoped.custom_fps, 24);
        assert!(scoped.supported_decoding.is_some());
        assert_eq!(scoped.disable_audio.enum_value(), Ok(BoolOption::Yes));
        assert_eq!(scoped.block_input.enum_value(), Ok(BoolOption::NotSet));
        assert_eq!(
            scoped.disable_clipboard.enum_value(),
            Ok(BoolOption::NotSet)
        );
        assert_eq!(
            scoped.enable_file_transfer.enum_value(),
            Ok(BoolOption::NotSet)
        );
        assert_eq!(
            scoped.terminal_persistent.enum_value(),
            Ok(BoolOption::NotSet)
        );
    }
}
