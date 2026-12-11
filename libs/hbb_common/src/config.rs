use std::{
    collections::{HashMap, HashSet},
    fs,
    io::{Read, Write},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    ops::{Deref, DerefMut},
    path::{Path, PathBuf},
    sync::{Mutex, RwLock},
    time::{Duration, Instant, SystemTime},
};

use anyhow::Result;
use bytes::Bytes;
use rand::Rng;
use regex::Regex;
use serde as de;
use serde_derive::{Deserialize, Serialize};
use serde_json;
use sodiumoxide::base64;
use sodiumoxide::crypto::sign;

use crate::{
    compress::{compress, decompress},
    log,
    password_security::{
        decrypt_str_or_original, decrypt_vec_or_original, encrypt_str_or_original,
        encrypt_vec_or_original, symmetric_crypt,
    },
};

pub const RENDEZVOUS_TIMEOUT: u64 = 12_000;
pub const CONNECT_TIMEOUT: u64 = 18_000;
pub const DIRECT_CONNECT_TIMEOUT: u64 = 3_000;
pub const READ_TIMEOUT: u64 = 18_000;
// https://github.com/quic-go/quic-go/issues/525#issuecomment-294531351
// https://datatracker.ietf.org/doc/html/draft-hamilton-early-deployment-quic-00#section-6.10
// 15 seconds is recommended by quic, though oneSIP recommend 25 seconds,
// https://www.onsip.com/voip-resources/voip-fundamentals/what-is-nat-keepalive
pub const REG_INTERVAL: i64 = 15_000;
pub const COMPRESS_LEVEL: i32 = 3;
pub const FORCED_LANGUAGE: &str = "ko";
const SERIAL: i32 = 3;
const PASSWORD_ENC_VERSION: &str = "00";
pub const ENCRYPT_MAX_LEN: usize = 128; // used for password, pin, etc, not for all

#[cfg(target_os = "macos")]
lazy_static::lazy_static! {
    pub static ref ORG: RwLock<String> = RwLock::new("com.carriez".to_owned());
}

type Size = (i32, i32, i32, i32);
type KeyPair = (Vec<u8>, Vec<u8>);

// Selected explicitly by the Mini executable at every entry point, including
// SYSTEM helpers. Never trust an environment variable to redirect privileged IO.
#[cfg(windows)]
static MINI_PROFILE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

#[cfg(windows)]
pub fn enable_mini_profile() {
    MINI_PROFILE.store(true, std::sync::atomic::Ordering::SeqCst);
}

pub fn runtime_namespace() -> String {
    let name = APP_NAME.read().unwrap().clone();
    #[cfg(windows)]
    if MINI_PROFILE.load(std::sync::atomic::Ordering::SeqCst) {
        return format!("{name}Mini");
    }
    name
}

lazy_static::lazy_static! {
    static ref CONFIG: RwLock<Config> = RwLock::new(Config::load());
    static ref CONFIG2: RwLock<Config2> = RwLock::new(Config2::load());
    static ref LOCAL_CONFIG: RwLock<LocalConfig> = RwLock::new(LocalConfig::load());
    static ref STATUS: RwLock<Status> = RwLock::new(Status::load());
    static ref TRUSTED_DEVICES: RwLock<(Vec<TrustedDevice>, bool)> = Default::default();
    static ref ONLINE: Mutex<HashMap<String, i64>> = Default::default();
    pub static ref PROD_RENDEZVOUS_SERVER: RwLock<String> = RwLock::new("".to_owned());
    pub static ref EXE_RENDEZVOUS_SERVER: RwLock<String> = Default::default();
    pub static ref APP_NAME: RwLock<String> = RwLock::new("MDesk".to_owned());
    static ref KEY_PAIR: Mutex<Option<KeyPair>> = Default::default();
    static ref USER_DEFAULT_CONFIG: RwLock<(UserDefaultConfig, Instant)> = RwLock::new((UserDefaultConfig::load(), Instant::now()));
    pub static ref NEW_STORED_PEER_CONFIG: Mutex<HashSet<String>> = Default::default();
    pub static ref DEFAULT_SETTINGS: RwLock<HashMap<String, String>> = Default::default();
    pub static ref OVERWRITE_SETTINGS: RwLock<HashMap<String, String>> = Default::default();
    pub static ref DEFAULT_DISPLAY_SETTINGS: RwLock<HashMap<String, String>> = Default::default();
    pub static ref OVERWRITE_DISPLAY_SETTINGS: RwLock<HashMap<String, String>> = Default::default();
    pub static ref DEFAULT_LOCAL_SETTINGS: RwLock<HashMap<String, String>> = Default::default();
    pub static ref OVERWRITE_LOCAL_SETTINGS: RwLock<HashMap<String, String>> = Default::default();
    pub static ref HARD_SETTINGS: RwLock<HashMap<String, String>> = Default::default();
    pub static ref BUILTIN_SETTINGS: RwLock<HashMap<String, String>> = Default::default();
}

#[cfg(target_os = "android")]
lazy_static::lazy_static! {
    pub static ref ANDROID_RUSTLS_PLATFORM_VERIFIER_INITIALIZED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
}

lazy_static::lazy_static! {
    pub static ref APP_DIR: RwLock<String> = Default::default();
}

// Unit tests exercise persistent setters and startup migrations. Keep every
// config file in a process-specific test profile, never the installed app's.
#[cfg(test)]
lazy_static::lazy_static! {
    static ref TEST_CONFIG_ROOT: PathBuf = std::env::temp_dir()
        .join(format!("mdesk-config-tests-{}", uuid::Uuid::new_v4()));
}

#[cfg(any(target_os = "android", target_os = "ios"))]
lazy_static::lazy_static! {
    pub static ref APP_HOME_DIR: RwLock<String> = Default::default();
}

pub const LINK_DOCS_HOME: &str = "https://rustdesk.com/docs/en/";
pub const LINK_DOCS_X11_REQUIRED: &str = "https://rustdesk.com/docs/en/manual/linux/#x11-required";
pub const LINK_HEADLESS_LINUX_SUPPORT: &str =
    "https://github.com/rustdesk/rustdesk/wiki/Headless-Linux-Support";

lazy_static::lazy_static! {
    pub static ref HELPER_URL: HashMap<&'static str, &'static str> = HashMap::from([
        ("rustdesk docs home", LINK_DOCS_HOME),
        ("rustdesk docs x11-required", LINK_DOCS_X11_REQUIRED),
        ("rustdesk x11 headless", LINK_HEADLESS_LINUX_SUPPORT),
        ]);
}

const NUM_CHARS: &[char] = &['0', '1', '2', '3', '4', '5', '6', '7', '8', '9'];

const CHARS: &[char] = &[
    '2', '3', '4', '5', '6', '7', '8', '9', 'a', 'b', 'c', 'd', 'e', 'f', 'g', 'h', 'i', 'j', 'k',
    'm', 'n', 'p', 'q', 'r', 's', 't', 'u', 'v', 'w', 'x', 'y', 'z',
];

pub const RENDEZVOUS_SERVERS: &[&str] = &[crate::mdesk_endpoints::SERVER_HOST];
pub const RS_PUB_KEY: &str = "trXi2YcqXDxjxREeM6y0qwu1lBzBC07LX1eisYNqR18=";

pub const RENDEZVOUS_PORT: i32 = 21116;
pub const RELAY_PORT: i32 = 21117;
pub const WS_RENDEZVOUS_PORT: i32 = 21118;
pub const WS_RELAY_PORT: i32 = 21119;

#[inline]
pub fn is_service_ipc_postfix(postfix: &str) -> bool {
    // `_service` is a protected cross-user IPC channel used by the root service.
    //
    // On Linux Wayland, input injection is implemented via uinput in the root service process.
    // The user `--server` process must be able to connect to these uinput IPC channels, so they
    // must share the same IPC parent directory as `_service`.
    postfix == "_service" || postfix.starts_with("_uinput_")
}

// Keep Linux/macOS IPC parent directory rules in one place to avoid drift between
// `ipc_path()` and Linux-only `ipc_path_for_uid()`.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[inline]
fn ipc_parent_dir_for_uid(uid: u32, postfix: &str) -> String {
    let app_name = APP_NAME.read().unwrap().clone();
    if is_service_ipc_postfix(postfix) {
        format!("/tmp/{app_name}-service")
    } else {
        format!("/tmp/{app_name}-{uid}")
    }
}

macro_rules! serde_field_string {
    ($default_func:ident, $de_func:ident, $default_expr:expr) => {
        fn $default_func() -> String {
            $default_expr
        }

        fn $de_func<'de, D>(deserializer: D) -> Result<String, D::Error>
        where
            D: de::Deserializer<'de>,
        {
            let s: String =
                de::Deserialize::deserialize(deserializer).unwrap_or(Self::$default_func());
            if s.is_empty() {
                return Ok(Self::$default_func());
            }
            Ok(s)
        }
    };
}

macro_rules! serde_field_bool {
    ($struct_name: ident, $field_name: literal, $func: ident, $default: literal) => {
        #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
        pub struct $struct_name {
            #[serde(default = $default, rename = $field_name, deserialize_with = "deserialize_bool")]
            pub v: bool,
        }
        impl Default for $struct_name {
            fn default() -> Self {
                Self { v: Self::$func() }
            }
        }
        impl $struct_name {
            pub fn $func() -> bool {
                UserDefaultConfig::read($field_name) == "Y"
            }
        }
        impl Deref for $struct_name {
            type Target = bool;

            fn deref(&self) -> &Self::Target {
                &self.v
            }
        }
        impl DerefMut for $struct_name {
            fn deref_mut(&mut self) -> &mut Self::Target {
                &mut self.v
            }
        }
    };
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum NetworkType {
    Direct,
    ProxySocks,
}

#[derive(Debug, Default, Serialize, Deserialize, Clone, PartialEq)]
pub struct Config {
    #[serde(
        default,
        skip_serializing_if = "String::is_empty",
        deserialize_with = "deserialize_string"
    )]
    pub id: String, // use
    #[serde(default, deserialize_with = "deserialize_string")]
    enc_id: String, // store
    #[serde(default, deserialize_with = "deserialize_string")]
    password: String,
    #[serde(default, deserialize_with = "deserialize_string")]
    salt: String,
    #[serde(default, deserialize_with = "deserialize_keypair")]
    key_pair: KeyPair, // sk, pk
    #[serde(default, deserialize_with = "deserialize_bool")]
    key_confirmed: bool,
    #[serde(default, deserialize_with = "deserialize_hashmap_string_bool")]
    keys_confirmed: HashMap<String, bool>,
}

#[derive(Debug, Default, PartialEq, Serialize, Deserialize, Clone)]
pub struct Socks5Server {
    #[serde(default, deserialize_with = "deserialize_string")]
    pub proxy: String,
    #[serde(default, deserialize_with = "deserialize_string")]
    pub username: String,
    #[serde(default, deserialize_with = "deserialize_string")]
    pub password: String,
}

/// 원격자 등록 정보
#[derive(Debug, Default, PartialEq, Serialize, Deserialize, Clone)]
pub struct RemoteUser {
    #[serde(default, deserialize_with = "deserialize_string")]
    pub id: String,
    #[serde(default, deserialize_with = "deserialize_string")]
    pub name: String,
    #[serde(default, deserialize_with = "deserialize_string")]
    pub connection_password: String,
}

// more variable configs
#[derive(Debug, Default, Serialize, Deserialize, Clone, PartialEq)]
pub struct Config2 {
    #[serde(default, deserialize_with = "deserialize_string")]
    rendezvous_server: String,
    #[serde(default, deserialize_with = "deserialize_i32")]
    nat_type: i32,
    #[serde(default, deserialize_with = "deserialize_i32")]
    serial: i32,
    #[serde(default, deserialize_with = "deserialize_string")]
    unlock_pin: String,
    #[serde(default, deserialize_with = "deserialize_string")]
    trusted_devices: String,

    #[serde(default)]
    socks: Option<Socks5Server>,

    /// 등록된 원격자 목록
    #[serde(default)]
    pub remote_users: Vec<RemoteUser>,

    // the other scalar value must before this
    #[serde(default, deserialize_with = "deserialize_hashmap_string_string")]
    pub options: HashMap<String, String>,
}

#[derive(Debug, Default, Serialize, Deserialize, Clone, PartialEq)]
pub struct Resolution {
    pub w: i32,
    pub h: i32,
}

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq)]
pub struct PeerConfig {
    #[serde(default, deserialize_with = "deserialize_vec_u8")]
    pub password: Vec<u8>,
    #[serde(default, deserialize_with = "deserialize_size")]
    pub size: Size,
    #[serde(default, deserialize_with = "deserialize_size")]
    pub size_ft: Size,
    #[serde(default, deserialize_with = "deserialize_size")]
    pub size_pf: Size,
    #[serde(
        default = "PeerConfig::default_view_style",
        deserialize_with = "PeerConfig::deserialize_view_style",
        skip_serializing_if = "String::is_empty"
    )]
    pub view_style: String,
    // Image scroll style, scrolledge, scrollbar or scroll auto
    #[serde(
        default = "PeerConfig::default_scroll_style",
        deserialize_with = "PeerConfig::deserialize_scroll_style",
        skip_serializing_if = "String::is_empty"
    )]
    pub scroll_style: String,
    #[serde(
        default = "PeerConfig::default_edge_scroll_edge_thickness",
        deserialize_with = "PeerConfig::deserialize_edge_scroll_edge_thickness"
    )]
    pub edge_scroll_edge_thickness: i32,
    #[serde(
        default = "PeerConfig::default_image_quality",
        deserialize_with = "PeerConfig::deserialize_image_quality",
        skip_serializing_if = "String::is_empty"
    )]
    pub image_quality: String,
    #[serde(
        default = "PeerConfig::default_custom_image_quality",
        deserialize_with = "PeerConfig::deserialize_custom_image_quality",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub custom_image_quality: Vec<i32>,
    #[serde(flatten)]
    pub show_remote_cursor: ShowRemoteCursor,
    #[serde(flatten)]
    pub lock_after_session_end: LockAfterSessionEnd,
    #[serde(flatten)]
    pub terminal_persistent: TerminalPersistent,
    #[serde(flatten)]
    pub privacy_mode: PrivacyMode,
    #[serde(flatten)]
    pub allow_swap_key: AllowSwapKey,
    #[serde(default, deserialize_with = "deserialize_vec_i32_string_i32")]
    pub port_forwards: Vec<(i32, String, i32)>,
    #[serde(default, deserialize_with = "deserialize_i32")]
    pub direct_failures: i32,
    #[serde(flatten)]
    pub disable_audio: DisableAudio,
    #[serde(flatten)]
    pub disable_clipboard: DisableClipboard,
    #[serde(flatten)]
    pub enable_file_copy_paste: EnableFileCopyPaste,
    #[serde(flatten)]
    pub show_quality_monitor: ShowQualityMonitor,
    #[serde(flatten)]
    pub follow_remote_cursor: FollowRemoteCursor,
    #[serde(flatten)]
    pub follow_remote_window: FollowRemoteWindow,
    #[serde(
        default,
        deserialize_with = "deserialize_string",
        skip_serializing_if = "String::is_empty"
    )]
    pub keyboard_mode: String,
    #[serde(flatten)]
    pub view_only: ViewOnly,
    #[serde(flatten)]
    pub show_my_cursor: ShowMyCursor,
    #[serde(flatten)]
    pub sync_init_clipboard: SyncInitClipboard,
    // Mouse wheel or touchpad scroll mode
    #[serde(
        default = "PeerConfig::default_reverse_mouse_wheel",
        deserialize_with = "PeerConfig::deserialize_reverse_mouse_wheel",
        skip_serializing_if = "String::is_empty"
    )]
    pub reverse_mouse_wheel: String,
    #[serde(
        default = "PeerConfig::default_displays_as_individual_windows",
        deserialize_with = "PeerConfig::deserialize_displays_as_individual_windows",
        skip_serializing_if = "String::is_empty"
    )]
    pub displays_as_individual_windows: String,
    #[serde(
        default = "PeerConfig::default_use_all_my_displays_for_the_remote_session",
        deserialize_with = "PeerConfig::deserialize_use_all_my_displays_for_the_remote_session",
        skip_serializing_if = "String::is_empty"
    )]
    pub use_all_my_displays_for_the_remote_session: String,
    #[serde(
        rename = "trackpad-speed",
        default = "PeerConfig::default_trackpad_speed",
        deserialize_with = "PeerConfig::deserialize_trackpad_speed"
    )]
    pub trackpad_speed: i32,

    #[serde(
        default,
        deserialize_with = "deserialize_hashmap_resolutions",
        skip_serializing_if = "HashMap::is_empty"
    )]
    pub custom_resolutions: HashMap<String, Resolution>,

    // The other scalar value must before this
    #[serde(
        default,
        deserialize_with = "deserialize_hashmap_string_string",
        skip_serializing_if = "HashMap::is_empty"
    )]
    pub options: HashMap<String, String>, // not use delete to represent default values
    // Various data for flutter ui
    #[serde(default, deserialize_with = "deserialize_hashmap_string_string")]
    pub ui_flutter: HashMap<String, String>,
    #[serde(default)]
    pub info: PeerInfoSerde,
    #[serde(default)]
    pub transfer: TransferSerde,
}

impl Default for PeerConfig {
    fn default() -> Self {
        Self {
            password: Default::default(),
            size: Default::default(),
            size_ft: Default::default(),
            size_pf: Default::default(),
            view_style: Self::default_view_style(),
            scroll_style: Self::default_scroll_style(),
            edge_scroll_edge_thickness: Self::default_edge_scroll_edge_thickness(),
            image_quality: Self::default_image_quality(),
            custom_image_quality: Self::default_custom_image_quality(),
            show_remote_cursor: Default::default(),
            lock_after_session_end: Default::default(),
            terminal_persistent: Default::default(),
            privacy_mode: Default::default(),
            allow_swap_key: Default::default(),
            port_forwards: Default::default(),
            direct_failures: Default::default(),
            disable_audio: Default::default(),
            disable_clipboard: Default::default(),
            enable_file_copy_paste: Default::default(),
            show_quality_monitor: Default::default(),
            follow_remote_cursor: Default::default(),
            follow_remote_window: Default::default(),
            keyboard_mode: Default::default(),
            view_only: Default::default(),
            show_my_cursor: Default::default(),
            reverse_mouse_wheel: Self::default_reverse_mouse_wheel(),
            displays_as_individual_windows: Self::default_displays_as_individual_windows(),
            use_all_my_displays_for_the_remote_session:
                Self::default_use_all_my_displays_for_the_remote_session(),
            trackpad_speed: Self::default_trackpad_speed(),
            custom_resolutions: Default::default(),
            options: Self::default_options(),
            ui_flutter: Default::default(),
            info: Default::default(),
            transfer: Default::default(),
            sync_init_clipboard: Default::default(),
        }
    }
}

#[derive(Debug, PartialEq, Default, Serialize, Deserialize, Clone)]
pub struct PeerInfoSerde {
    #[serde(default, deserialize_with = "deserialize_string")]
    pub username: String,
    #[serde(default, deserialize_with = "deserialize_string")]
    pub hostname: String,
    #[serde(default, deserialize_with = "deserialize_string")]
    pub platform: String,
}

#[derive(Debug, Default, Serialize, Deserialize, Clone, PartialEq)]
pub struct TransferSerde {
    #[serde(default, deserialize_with = "deserialize_vec_string")]
    pub write_jobs: Vec<String>,
    #[serde(default, deserialize_with = "deserialize_vec_string")]
    pub read_jobs: Vec<String>,
}

#[inline]
pub fn get_online_state() -> i64 {
    *ONLINE.lock().unwrap().values().max().unwrap_or(&0)
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
fn patch(path: PathBuf) -> PathBuf {
    if let Some(_tmp) = path.to_str() {
        #[cfg(windows)]
        {
            // SYSTEM 계정(서비스)에서 실행 중인지 확인
            // ServiceProfiles 또는 system32\config\systemprofile 경로가 포함되면 서비스 실행 중
            let is_system_account = _tmp
                .to_lowercase()
                .contains("system32\\config\\systemprofile")
                || _tmp.to_lowercase().contains("serviceprofiles");

            if is_system_account {
                // 현재 콘솔에 로그인한 사용자의 프로필 경로 가져오기
                if let Some(user_profile) = get_console_user_profile_path() {
                    let app_name = runtime_namespace();
                    let user_config_path =
                        format!("{}\\AppData\\Roaming\\{}\\config", user_profile, app_name);
                    log::info!(
                        "[Config] SYSTEM 계정에서 사용자 config 경로 사용: {}",
                        user_config_path
                    );
                    return user_config_path.into();
                }
            }
            return _tmp.into();
        }
        #[cfg(target_os = "macos")]
        return _tmp.replace("Application Support", "Preferences").into();
        #[cfg(target_os = "linux")]
        {
            if _tmp == "/root" {
                if let Ok(user) = crate::platform::linux::run_cmds_trim_newline("whoami") {
                    if user != "root" {
                        let cmd = format!("getent passwd '{}' | awk -F':' '{{print $6}}'", user);
                        if let Ok(output) = crate::platform::linux::run_cmds_trim_newline(&cmd) {
                            return output.into();
                        }
                        return format!("/home/{user}").into();
                    }
                }
            }
        }
    }
    path
}

/// Windows에서 서비스(SYSTEM)가 사용할 “콘솔 사용자” 프로필 루트 경로
/// (예: `C:\Users\OPD12`). Flutter/UI가 쓰는 `...\Roaming\<앱>\config`와 동일해야 함.
#[cfg(windows)]
fn get_console_user_profile_path() -> Option<String> {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use std::ptr::null_mut;
    use winapi::shared::sddl::ConvertSidToStringSidW;
    use winapi::shared::winerror::{ERROR_INSUFFICIENT_BUFFER, ERROR_NO_MORE_ITEMS};
    use winapi::um::errhandlingapi::GetLastError;
    use winapi::um::processenv::ExpandEnvironmentStringsW;
    use winapi::um::winbase::{LocalFree, LookupAccountNameW};
    use winapi::um::winnt::KEY_READ;
    use winapi::um::winnt::{SidTypeUser, PSID, REG_EXPAND_SZ, REG_SZ, SID_NAME_USE};
    use winapi::um::winreg::{
        RegCloseKey, RegEnumKeyExW, RegOpenKeyExW, RegQueryValueExW, HKEY_LOCAL_MACHINE,
    };

    /// LogonUI 키에 있는 SZ 값 읽기
    unsafe fn read_logon_ui_value(value_name: &str) -> Option<String> {
        let key_path: Vec<u16> =
            "SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\Authentication\\LogonUI\0"
                .encode_utf16()
                .collect();
        let vn: Vec<u16> = OsStr::new(value_name)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let mut hkey = null_mut();
        if RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            key_path.as_ptr(),
            0,
            KEY_READ,
            &mut hkey,
        ) != 0
        {
            return None;
        }
        let mut data_type: u32 = 0;
        let mut data_size: u32 = 0;
        let r = RegQueryValueExW(
            hkey,
            vn.as_ptr(),
            null_mut(),
            &mut data_type,
            null_mut(),
            &mut data_size,
        );
        if r != 0 || (data_type != REG_SZ && data_type != REG_EXPAND_SZ) {
            RegCloseKey(hkey);
            return None;
        }
        let mut buf = vec![0u8; data_size as usize];
        let r2 = RegQueryValueExW(
            hkey,
            vn.as_ptr(),
            null_mut(),
            &mut data_type,
            buf.as_mut_ptr() as *mut u8,
            &mut data_size,
        );
        RegCloseKey(hkey);
        if r2 != 0 {
            return None;
        }
        let n_wchars = (data_size as usize / 2).saturating_sub(1);
        let s = String::from_utf16_lossy(std::slice::from_raw_parts(
            buf.as_ptr() as *const u16,
            n_wchars,
        ));
        let s = s.trim_end_matches('\0').trim().to_string();
        if s.is_empty() {
            return None;
        }
        Some(s)
    }

    unsafe fn expand_reg_path(raw: &str) -> String {
        let wide_in: Vec<u16> = OsStr::new(raw)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let mut out = vec![0u16; 32767];
        let n = ExpandEnvironmentStringsW(wide_in.as_ptr(), out.as_mut_ptr(), out.len() as u32);
        if n == 0 || (n as usize) > out.len() {
            return raw.to_string();
        }
        String::from_utf16_lossy(&out[..(n as usize).saturating_sub(1)])
    }

    unsafe fn profile_path_from_sid(sid: &str) -> Option<String> {
        let sid = sid.trim();
        if sid.is_empty() {
            return None;
        }
        let sub = format!(
            r"SOFTWARE\Microsoft\Windows NT\CurrentVersion\ProfileList\{}",
            sid
        );
        let sub_w: Vec<u16> = OsStr::new(&sub)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let mut hkey = null_mut();
        if RegOpenKeyExW(HKEY_LOCAL_MACHINE, sub_w.as_ptr(), 0, KEY_READ, &mut hkey) != 0 {
            return None;
        }
        let val: Vec<u16> = OsStr::new("ProfileImagePath")
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let mut dt = 0u32;
        let mut sz = 0u32;
        if RegQueryValueExW(hkey, val.as_ptr(), null_mut(), &mut dt, null_mut(), &mut sz) != 0 {
            RegCloseKey(hkey);
            return None;
        }
        if dt != REG_SZ && dt != REG_EXPAND_SZ {
            RegCloseKey(hkey);
            return None;
        }
        let mut buf = vec![0u8; sz as usize];
        if RegQueryValueExW(
            hkey,
            val.as_ptr(),
            null_mut(),
            &mut dt,
            buf.as_mut_ptr() as *mut u8,
            &mut sz,
        ) != 0
        {
            RegCloseKey(hkey);
            return None;
        }
        RegCloseKey(hkey);
        let n_wchars = (sz as usize / 2).saturating_sub(1);
        let raw = String::from_utf16_lossy(std::slice::from_raw_parts(
            buf.as_ptr() as *const u16,
            n_wchars,
        ));
        let raw = raw.trim_end_matches('\0').trim().to_string();
        if raw.is_empty() {
            return None;
        }
        let out = if dt == REG_EXPAND_SZ {
            expand_reg_path(&raw)
        } else {
            raw
        };
        let path = std::path::Path::new(&out);
        if path.exists() {
            Some(out)
        } else {
            log::debug!("[Config] ProfileImagePath does not exist: {}", out);
            None
        }
    }

    unsafe fn lookup_sid_string(account: &str) -> Option<String> {
        use winapi::um::winnt::LPWSTR;
        let acc: Vec<u16> = OsStr::new(account)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let mut sid = vec![0u8; 256];
        let mut cb_sid = sid.len() as u32;
        let mut domain = vec![0u16; 256];
        let mut cch_domain = domain.len() as u32;
        let mut sid_use: SID_NAME_USE = SidTypeUser;
        let mut ok = LookupAccountNameW(
            null_mut(),
            acc.as_ptr(),
            sid.as_mut_ptr() as PSID,
            &mut cb_sid,
            domain.as_mut_ptr(),
            &mut cch_domain,
            &mut sid_use,
        );
        if ok == 0 {
            let e = GetLastError();
            if e != ERROR_INSUFFICIENT_BUFFER {
                return None;
            }
            sid.resize(cb_sid as usize, 0);
            domain.resize(std::cmp::max(cch_domain as usize, 2), 0);
            cb_sid = sid.len() as u32;
            cch_domain = domain.len() as u32;
            ok = LookupAccountNameW(
                null_mut(),
                acc.as_ptr(),
                sid.as_mut_ptr() as PSID,
                &mut cb_sid,
                domain.as_mut_ptr(),
                &mut cch_domain,
                &mut sid_use,
            );
            if ok == 0 {
                return None;
            }
        }
        let mut str_sid: LPWSTR = null_mut();
        if ConvertSidToStringSidW(sid.as_ptr() as PSID, &mut str_sid) == 0 {
            return None;
        }
        if str_sid.is_null() {
            return None;
        }
        let mut len = 0usize;
        while *str_sid.add(len) != 0 {
            len += 1;
        }
        let s = String::from_utf16_lossy(std::slice::from_raw_parts(str_sid, len));
        LocalFree(str_sid as *mut _);
        Some(s)
    }

    fn username_tail(full: &str) -> String {
        if let Some(p) = full.rfind('\\') {
            full[p + 1..].to_string()
        } else {
            full.to_string()
        }
    }

    unsafe fn enumerate_profile_match_user(username: &str) -> Option<String> {
        let u = username.trim();
        if u.is_empty() {
            return None;
        }
        let key_path: Vec<u16> =
            OsStr::new(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion\ProfileList")
                .encode_wide()
                .chain(std::iter::once(0))
                .collect();
        let mut hkey = null_mut();
        if RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            key_path.as_ptr(),
            0,
            KEY_READ,
            &mut hkey,
        ) != 0
        {
            return None;
        }
        let mut idx = 0u32;
        loop {
            let mut name_buf = vec![0u16; 128];
            let mut name_len = name_buf.len() as u32;
            let e = RegEnumKeyExW(
                hkey,
                idx,
                name_buf.as_mut_ptr(),
                &mut name_len,
                null_mut(),
                null_mut(),
                null_mut(),
                null_mut(),
            );
            if e == ERROR_NO_MORE_ITEMS as i32 {
                break;
            }
            if e != 0 {
                break;
            }
            idx += 1;
            let sid_str = String::from_utf16_lossy(&name_buf[..name_len as usize])
                .trim()
                .to_string();
            if sid_str.is_empty() {
                continue;
            }
            if sid_str == "S-1-5-18" || sid_str == "S-1-5-19" || sid_str == "S-1-5-20" {
                continue;
            }
            if let Some(p) = profile_path_from_sid(&sid_str) {
                if let Some(seg) = std::path::Path::new(&p)
                    .file_name()
                    .and_then(|x| x.to_str())
                {
                    if seg.eq_ignore_ascii_case(u) {
                        RegCloseKey(hkey);
                        log::debug!("[Config] ProfileList folder match: {} -> {}", u, p);
                        return Some(p);
                    }
                }
            }
        }
        RegCloseKey(hkey);
        None
    }

    unsafe {
        for vname in &["LastLoggedOnUserSID", "SelectedUserSID"] {
            if let Some(sid) = read_logon_ui_value(vname) {
                if let Some(p) = profile_path_from_sid(&sid) {
                    log::debug!("[Config] Profile path via {}: {}", vname, p);
                    return Some(p);
                }
            }
        }

        let username_full = read_logon_ui_value("LastLoggedOnUser")?;
        let username = username_tail(&username_full);
        if username.is_empty() {
            return None;
        }

        let guess = format!("C:\\Users\\{}", username);
        if std::path::Path::new(&guess).exists() {
            log::debug!("[Config] Profile path (C:\\Users guess): {}", guess);
            return Some(guess);
        }

        for acc in [username_full.as_str(), username.as_str()] {
            if let Some(sid) = lookup_sid_string(acc) {
                if let Some(p) = profile_path_from_sid(&sid) {
                    log::debug!(
                        "[Config] Profile path via LookupAccountName ({}): {}",
                        acc,
                        p
                    );
                    return Some(p);
                }
            }
        }

        if let Some(p) = enumerate_profile_match_user(&username) {
            return Some(p);
        }

        log::debug!(
            "[Config] User profile path not resolved: LastLoggedOnUser={}",
            username_full
        );
        None
    }
}

impl Config2 {
    fn load() -> Config2 {
        let mut config = Config::load_::<Config2>("2");
        let mut store = crate::mdesk_endpoints::migrate_options(&mut config.options);
        let canonical = crate::mdesk_endpoints::canonical_server(&config.rendezvous_server);
        if canonical != config.rendezvous_server {
            config.rendezvous_server = canonical;
            store = true;
        }
        if let Some(mut socks) = config.socks {
            let (password, _, store2) =
                decrypt_str_or_original(&socks.password, PASSWORD_ENC_VERSION);
            socks.password = password;
            config.socks = Some(socks);
            store |= store2;
        }
        let (unlock_pin, _, store2) =
            decrypt_str_or_original(&config.unlock_pin, PASSWORD_ENC_VERSION);
        config.unlock_pin = unlock_pin;
        store |= store2;
        if store {
            config.store();
        }
        config
    }

    pub fn file() -> PathBuf {
        Config::file_("2")
    }

    fn store(&self) {
        let mut config = self.clone();
        if let Some(mut socks) = config.socks {
            socks.password =
                encrypt_str_or_original(&socks.password, PASSWORD_ENC_VERSION, ENCRYPT_MAX_LEN);
            config.socks = Some(socks);
        }
        config.unlock_pin =
            encrypt_str_or_original(&config.unlock_pin, PASSWORD_ENC_VERSION, ENCRYPT_MAX_LEN);
        Config::store_(&config, "2");
    }

    pub fn get() -> Config2 {
        return CONFIG2.read().unwrap().clone();
    }

    pub fn set(cfg: Config2) -> bool {
        let mut lock = CONFIG2.write().unwrap();
        if *lock == cfg {
            return false;
        }
        *lock = cfg;
        lock.store();
        true
    }

    /// 등록된 원격자 목록 조회
    pub fn get_remote_users() -> Vec<RemoteUser> {
        CONFIG2.read().unwrap().remote_users.clone()
    }

    /// 원격자 추가
    pub fn add_remote_user(user: RemoteUser) {
        let mut lock = CONFIG2.write().unwrap();
        // 중복 체크
        if !lock.remote_users.iter().any(|u| u.id == user.id) {
            lock.remote_users.push(user);
            lock.store();
        }
    }

    /// 원격자 업데이트 (기존 사용자의 연결 암호 변경 등)
    pub fn update_remote_user(user: RemoteUser) {
        let mut lock = CONFIG2.write().unwrap();
        if let Some(existing) = lock.remote_users.iter_mut().find(|u| u.id == user.id) {
            existing.name = user.name;
            existing.connection_password = user.connection_password;
            lock.store();
        } else {
            lock.remote_users.push(user);
            lock.store();
        }
    }

    /// 원격자 삭제
    pub fn remove_remote_user(id: &str) {
        let mut lock = CONFIG2.write().unwrap();
        lock.remote_users.retain(|u| u.id != id);
        lock.store();
    }

    /// 원격자 인증 확인 (아이디와 연결 암호로 확인)
    pub fn verify_remote_user(id: &str, connection_password: &str) -> bool {
        let lock = CONFIG2.read().unwrap();
        lock.remote_users
            .iter()
            .any(|u| u.id == id && u.connection_password == connection_password)
    }

    /// 등록된 원격자 목록을 JSON 문자열로 반환
    pub fn get_remote_users_json() -> String {
        let users = Self::get_remote_users();
        serde_json::to_string(&users).unwrap_or_default()
    }

    /// JSON 문자열로 원격자 목록 설정
    pub fn set_remote_users_json(json: &str) {
        if let Ok(users) = serde_json::from_str::<Vec<RemoteUser>>(json) {
            let mut lock = CONFIG2.write().unwrap();
            lock.remote_users = users;
            lock.store();
        }
    }
}

pub fn load_path<T: serde::Serialize + serde::de::DeserializeOwned + Default + std::fmt::Debug>(
    file: PathBuf,
) -> T {
    log::info!("[Config] Loading config file: {}", file.display());
    let exists = file.exists();
    log::info!("[Config] File exists: {}", exists);

    let cfg = match confy::load_path(&file) {
        Ok(config) => {
            log::info!(
                "[Config] Config loaded successfully from: {}",
                file.display()
            );
            config
        }
        Err(err) => {
            if let confy::ConfyError::GeneralLoadError(err) = &err {
                if err.kind() == std::io::ErrorKind::NotFound {
                    log::info!(
                        "[Config] Config file not found, using default: {}",
                        file.display()
                    );
                    return T::default();
                }
            }
            log::error!(
                "[Config] Failed to load config '{}': {}",
                file.display(),
                err
            );
            T::default()
        }
    };
    cfg
}

#[inline]
pub fn store_path<T: serde::Serialize>(path: PathBuf, cfg: T) -> crate::ResultType<()> {
    #[cfg(not(windows))]
    {
        use std::os::unix::fs::PermissionsExt;
        Ok(confy::store_path_perms(
            path,
            cfg,
            fs::Permissions::from_mode(0o600),
        )?)
    }
    #[cfg(windows)]
    {
        Ok(confy::store_path(path, cfg)?)
    }
}

impl Config {
    /// Read a stopped installed host's identity without migrations or writes.
    #[cfg(windows)]
    pub fn read_host_identity(path: &Path) -> crate::ResultType<Self> {
        let mut identity: Self = toml::from_str(&std::fs::read_to_string(path)?)
            .map_err(|_| anyhow::anyhow!("Installed host identity is unreadable"))?;
        if !identity.enc_id.is_empty() {
            let (id, decrypted, _) = decrypt_str_or_original(&identity.enc_id, PASSWORD_ENC_VERSION);
            if !decrypted { anyhow::bail!("Installed host ID could not be decrypted"); }
            identity.id = id;
        }
        anyhow::ensure!(identity.has_complete_host_identity(), "Installed host identity is incomplete");
        Ok(identity)
    }

    #[cfg(windows)]
    fn has_complete_host_identity(&self) -> bool {
        !self.id.is_empty() && self.key_pair.0.len() == 64 && self.key_pair.1.len() == 32
    }

    /// An installed host may reply before its key pair is present in the IPC
    /// snapshot. Use a complete on-disk identity only if the known parts agree.
    #[cfg(windows)]
    pub fn resolve_running_host_identity(mut self, installed_profile: &Path) -> Option<Self> {
        if self.id.is_empty() && !self.enc_id.is_empty() {
            let (id, decrypted, _) = decrypt_str_or_original(&self.enc_id, PASSWORD_ENC_VERSION);
            if !decrypted {
                return None;
            }
            self.id = id;
        }
        if self.has_complete_host_identity() {
            return Some(self);
        }
        if self.id.is_empty() && self.key_pair.0.is_empty() && self.key_pair.1.is_empty() {
            return None;
        }
        let saved = Self::read_host_identity(installed_profile).ok()?;
        ((self.id.is_empty() || self.id == saved.id)
            && (self.key_pair.0.is_empty() || self.key_pair.0 == saved.key_pair.0)
            && (self.key_pair.1.is_empty() || self.key_pair.1 == saved.key_pair.1))
            .then_some(saved)
    }

    /// A service without a reusable identity must not register its installed
    /// ID with a different key. Give this Mini session its own ID and keys.
    #[cfg(windows)]
    pub fn new_mini_session_identity() -> Self {
        let (pk, sk) = sign::gen_keypair();
        Self {
            id: Self::random_id(),
            key_pair: (sk.0.to_vec(), pk.0.to_vec()),
            ..Self::default()
        }
    }

    /// Copy only identity, never the installed account/password/approval policy.
    /// Call before host startup. The installed profile is never opened for writing.
    #[cfg(windows)]
    pub fn adopt_mini_host_identity(mut identity: Self) -> crate::ResultType<()> {
        if !MINI_PROFILE.load(std::sync::atomic::Ordering::SeqCst)
            || !identity.has_complete_host_identity()
        {
            anyhow::bail!("Mini 호스트 ID와 키를 설정할 수 없습니다.");
        }
        identity.password.clear();
        identity.salt.clear();
        let mut current = CONFIG.write().unwrap();
        identity.try_store_password(true)?;
        *KEY_PAIR.lock().unwrap() = Some(identity.key_pair.clone());
        *current = identity;
        Ok(())
    }

    fn load_<T: serde::Serialize + serde::de::DeserializeOwned + Default + std::fmt::Debug>(
        suffix: &str,
    ) -> T {
        let file = Self::file_(suffix);
        let cfg = load_path(file);
        // Config includes credentials; never log its Debug representation.
        cfg
    }

    fn store_<T: serde::Serialize>(config: &T, suffix: &str) {
        let file = Self::file_(suffix);
        if let Err(err) = store_path(file, config) {
            log::error!("Failed to store {suffix} config: {err}");
        }
    }

    fn load() -> Config {
        let mut config = Config::load_::<Config>("");
        let mut store = false;
        if !crate::credentials::is_record(&config.password) {
            let (password, _, store1) = decrypt_str_or_original(&config.password, PASSWORD_ENC_VERSION);
            config.password = password;
            store |= store1;
        }
        let mut id_valid = false;
        let (id, encrypted, store2) = decrypt_str_or_original(&config.enc_id, PASSWORD_ENC_VERSION);
        if encrypted {
            config.id = id;
            id_valid = true;
            store |= store2;
        } else if
        // Comment out for forward compatible
        // crate::get_modified_time(&Self::file_(""))
        // .checked_sub(std::time::Duration::from_secs(30)) // allow modification during installation
        // .unwrap_or_else(crate::get_exe_time)
        // < crate::get_exe_time()
        // &&
        !config.id.is_empty()
            && config.enc_id.is_empty()
            && !decrypt_str_or_original(&config.id, PASSWORD_ENC_VERSION).1
        {
            id_valid = true;
            store = true;
        }
        if !id_valid {
            for _ in 0..3 {
                if let Some(id) = Config::gen_id() {
                    config.id = id;
                    store = true;
                    break;
                } else {
                    log::error!("Failed to generate new id");
                }
            }
        }
        if store {
            config.store();
        }
        config
    }

    fn store(&self) {
        if let Err(err) = self.try_store() {
            log::error!("Failed to commit host configuration: {err}");
        }
    }

    fn try_store(&self) -> crate::ResultType<()> {
        self.try_store_password(false)
    }

    fn try_store_password(&self, replace_password: bool) -> crate::ResultType<()> {
        let path = Self::file();
        let _lock = crate::credentials::FileLock::acquire(&path)?;
        let mut config = self.clone();
        // A long-lived UI may still cache the pre-migration password. Ordinary
        // ID/options writes must not restore it over the updated host's record.
        if !replace_password && path.exists() {
            let stored: Config = confy::load_path(&path)
                .map_err(|_| anyhow::anyhow!("host configuration unreadable; unchanged"))?;
            config.password = stored.password;
            if !stored.salt.is_empty() { config.salt = stored.salt; }
            // Preserve the exact stored bytes, including damaged or unknown
            // legacy data. An unrelated save must not re-encrypt that data as
            // if it were a newly supplied password.
            return config.store_serialized_unlocked();
        }
        config.store_password_unlocked()
    }

    // Caller holds the stable sidecar lock through read/modify/commit.
    fn store_password_unlocked(&self) -> crate::ResultType<()> {
        let mut config = self.clone();
        if !crate::credentials::is_record(&config.password) {
            config.password =
                encrypt_str_or_original(&config.password, PASSWORD_ENC_VERSION, ENCRYPT_MAX_LEN);
        }
        config.store_serialized_unlocked()
    }

    fn store_serialized_unlocked(&self) -> crate::ResultType<()> {
        let mut config = self.clone();
        config.enc_id = encrypt_str_or_original(&config.id, PASSWORD_ENC_VERSION, ENCRYPT_MAX_LEN);
        config.id = "".to_owned();
        crate::credentials::atomic_write(&Self::file(), toml::to_string_pretty(&config)?.as_bytes())
    }

    fn refresh_credential_unlocked(&mut self) -> crate::ResultType<()> {
        let path = Self::file();
        if path.exists() {
            let stored: Config = confy::load_path(&path)
                .map_err(|_| anyhow::anyhow!("host configuration unreadable; unchanged"))?;
            self.password = if crate::credentials::is_record(&stored.password) {
                crate::credentials::validate_record(&stored.password)?;
                stored.password
            } else {
                let (plain, decrypted, _) = decrypt_str_or_original(&stored.password, PASSWORD_ENC_VERSION);
                if stored.password.starts_with(PASSWORD_ENC_VERSION) && !decrypted {
                    anyhow::bail!("legacy credential could not be decrypted; unchanged");
                }
                plain
            };
            self.salt = stored.salt;
        }
        Ok(())
    }

    pub fn file() -> PathBuf {
        Self::file_("")
    }

    fn file_(suffix: &str) -> PathBuf {
        let name = format!("{}{}", *APP_NAME.read().unwrap(), suffix);
        Config::with_extension(Self::path(name))
    }

    pub fn is_empty(&self) -> bool {
        (self.id.is_empty() && self.enc_id.is_empty()) || self.key_pair.0.is_empty()
    }

    /// Get the user's home directory for configuration purposes.
    ///
    /// # Security Note
    /// This function uses `dirs_next::home_dir()` which reads the `$HOME` environment
    /// variable on Unix systems. This is acceptable for user-space operations (config
    /// file storage, logging) where the user may intentionally redirect their home
    /// directory.
    ///
    /// **DO NOT use this function in privileged contexts** (e.g., code executed via
    /// `gtk_sudo` or system services running as root). For privileged operations on
    /// Linux, use `crate::platform::linux::get_home_dir_trusted()` which bypasses
    /// the `$HOME` environment variable and queries the system password database
    /// directly via `getpwuid`.
    ///
    /// Using `$HOME` in privileged contexts creates a confused-deputy vulnerability
    /// where an attacker can manipulate the environment variable to inject malicious
    /// paths into privileged operations.
    pub fn get_home() -> PathBuf {
        #[cfg(any(target_os = "android", target_os = "ios"))]
        return PathBuf::from(APP_HOME_DIR.read().unwrap().as_str());
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        {
            if let Some(path) = dirs_next::home_dir() {
                patch(path)
            } else if let Ok(path) = std::env::current_dir() {
                path
            } else {
                std::env::temp_dir()
            }
        }
    }

    pub fn path<P: AsRef<Path>>(p: P) -> PathBuf {
        #[cfg(test)]
        {
            return TEST_CONFIG_ROOT
                .join(runtime_namespace())
                .join("config")
                .join(p);
        }
        #[cfg(all(not(test), any(target_os = "android", target_os = "ios")))]
        {
            let mut path: PathBuf = APP_DIR.read().unwrap().clone().into();
            path.push(p);
            return path;
        }
        #[cfg(all(not(test), not(any(target_os = "android", target_os = "ios"))))]
        {
            #[cfg(not(target_os = "macos"))]
            let org = "".to_owned();
            #[cfg(target_os = "macos")]
            let org = ORG.read().unwrap().clone();
            // Windows: AppData\Roaming\{APP_NAME}\config 경로 사용
            // 이 경로는 포터블/일반 모드 모두 동일하게 사용됨
            if let Some(project) =
                directories_next::ProjectDirs::from("", &org, &runtime_namespace())
            {
                let mut path = patch(project.config_dir().to_path_buf());
                path.push(p);
                return path;
            }
            "".into()
        }
    }

    /// Get the log directory path.
    ///
    /// # Security Note
    /// On macOS, this function uses `dirs_next::home_dir()` which reads the `$HOME`
    /// environment variable. On Linux/Android, it uses `Self::get_home()`.
    /// See [`Self::get_home()`] for security considerations regarding `$HOME` usage.
    #[allow(unreachable_code)]
    pub fn log_path() -> PathBuf {
        #[cfg(target_os = "macos")]
        {
            if let Some(path) = dirs_next::home_dir().as_mut() {
                path.push(format!("Library/Logs/{}", *APP_NAME.read().unwrap()));
                return path.clone();
            }
        }
        #[cfg(target_os = "linux")]
        {
            let mut path = Self::get_home();
            path.push(format!(".local/share/logs/{}", *APP_NAME.read().unwrap()));
            std::fs::create_dir_all(&path).ok();
            return path;
        }
        #[cfg(target_os = "android")]
        {
            let mut path = Self::get_home();
            path.push(format!("{}/Logs", *APP_NAME.read().unwrap()));
            std::fs::create_dir_all(&path).ok();
            return path;
        }
        if let Some(path) = Self::path("").parent() {
            let mut path: PathBuf = path.into();
            path.push("log");
            return path;
        }
        "".into()
    }

    pub fn ipc_path(postfix: &str) -> String {
        #[cfg(windows)]
        {
            // \\ServerName\pipe\PipeName
            // where ServerName is either the name of a remote computer or a period, to specify the local computer.
            // https://docs.microsoft.com/en-us/windows/win32/ipc/pipe-names
            format!(
                "\\\\.\\pipe\\{}\\query{}",
                runtime_namespace(),
                postfix
            )
        }
        #[cfg(not(windows))]
        {
            #[cfg(target_os = "android")]
            use std::os::unix::fs::PermissionsExt;
            #[cfg(target_os = "android")]
            let mut path: PathBuf =
                format!("{}/{}", *APP_DIR.read().unwrap(), *APP_NAME.read().unwrap()).into();
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            let mut path: PathBuf = {
                let uid = unsafe { libc::geteuid() as u32 };
                ipc_parent_dir_for_uid(uid, postfix).into()
            };
            #[cfg(not(any(target_os = "android", target_os = "linux", target_os = "macos")))]
            let mut path: PathBuf = format!("/tmp/{}", *APP_NAME.read().unwrap()).into();
            // Android stores IPC sockets under app-controlled directories. Create the IPC parent
            // dir and enforce the expected mode here. On other Unix platforms, `ipc_path()` is
            // intentionally side-effect free (no mkdir/chmod); callers should enforce directory and
            // socket permissions at the IPC server boundary.
            #[cfg(target_os = "android")]
            {
                fs::create_dir_all(&path).ok();
                let path_mode = if is_service_ipc_postfix(postfix) {
                    0o0711
                } else {
                    0o0700
                };
                fs::set_permissions(&path, fs::Permissions::from_mode(path_mode)).ok();
            }
            path.push(format!("ipc{postfix}"));
            path.to_str().unwrap_or("").to_owned()
        }
    }

    #[cfg(target_os = "linux")]
    pub fn ipc_path_for_uid(uid: u32, postfix: &str) -> String {
        let parent = ipc_parent_dir_for_uid(uid, postfix);
        format!("{parent}/ipc{postfix}")
    }

    pub fn icon_path() -> PathBuf {
        let mut path = Self::path("icons");
        if fs::create_dir_all(&path).is_err() {
            path = std::env::temp_dir();
        }
        path
    }

    /// 설정 디렉토리 경로 반환 (부모 디렉토리)
    pub fn config_dir() -> Option<PathBuf> {
        Self::path("").parent().map(|p| p.to_path_buf())
    }

    /// 모든 설정 파일 및 디렉토리 삭제 (포터블 모드 종료 시 사용)
    pub fn cleanup_config_files() {
        let app_name = APP_NAME.read().unwrap().clone();

        // 설정 디렉토리 삭제 (AppData\Roaming\MDesk)
        if let Some(config_dir) = Self::config_dir() {
            if config_dir.exists() {
                log::info!("Cleaning up config directory: {:?}", config_dir);
                if let Err(e) = fs::remove_dir_all(&config_dir) {
                    log::error!("Failed to remove config directory: {}", e);
                }
            }
        }

        // AppData\Local\MDesk 삭제 (Windows)
        #[cfg(windows)]
        {
            if let Ok(local_app_data) = std::env::var("LOCALAPPDATA") {
                let local_dir = std::path::Path::new(&local_app_data).join(&app_name);
                if local_dir.exists() {
                    log::info!("Cleaning up local app data directory: {:?}", local_dir);
                    if let Err(e) = fs::remove_dir_all(&local_dir) {
                        log::error!("Failed to remove local app data directory: {}", e);
                    }
                }
            }

            // AppData\Roaming\MDesk 삭제 (Windows)
            if let Ok(roaming_app_data) = std::env::var("APPDATA") {
                let roaming_dir = std::path::Path::new(&roaming_app_data).join(&app_name);
                if roaming_dir.exists() {
                    log::info!("Cleaning up roaming app data directory: {:?}", roaming_dir);
                    if let Err(e) = fs::remove_dir_all(&roaming_dir) {
                        log::error!("Failed to remove roaming app data directory: {}", e);
                    }
                }
            }
        }

        // 로그 디렉토리 삭제
        let log_dir = Self::log_path();
        if log_dir.exists() {
            log::info!("Cleaning up log directory: {:?}", log_dir);
            if let Err(e) = fs::remove_dir_all(&log_dir) {
                log::error!("Failed to remove log directory: {}", e);
            }
        }

        log::info!("Config cleanup completed");
    }

    #[inline]
    pub fn get_any_listen_addr(is_ipv4: bool) -> SocketAddr {
        if is_ipv4 {
            SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0)
        } else {
            SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0)
        }
    }

    pub fn get_rendezvous_server() -> String {
        let mut rendezvous_server = EXE_RENDEZVOUS_SERVER.read().unwrap().clone();
        if rendezvous_server.is_empty() {
            rendezvous_server = Self::get_option("custom-rendezvous-server");
        }
        if rendezvous_server.is_empty() {
            rendezvous_server = PROD_RENDEZVOUS_SERVER.read().unwrap().clone();
        }
        if rendezvous_server.is_empty() {
            rendezvous_server = CONFIG2.read().unwrap().rendezvous_server.clone();
        }
        if rendezvous_server.is_empty() {
            rendezvous_server = Self::get_rendezvous_servers()
                .drain(..)
                .next()
                .unwrap_or_default();
        }
        // 기본 ID 서버 (Rendezvous 서버) 하드코딩
        if rendezvous_server.is_empty() {
            rendezvous_server = crate::mdesk_endpoints::SERVER_HOST.to_owned();
        }
        rendezvous_server = crate::mdesk_endpoints::canonical_server(&rendezvous_server);
        if !rendezvous_server.contains(':') {
            rendezvous_server = format!("{rendezvous_server}:{RENDEZVOUS_PORT}");
        }
        rendezvous_server
    }

    pub fn get_rendezvous_servers() -> Vec<String> {
        let s = crate::mdesk_endpoints::canonical_server(&EXE_RENDEZVOUS_SERVER.read().unwrap());
        if !s.is_empty() {
            return vec![s];
        }
        let s = Self::get_option("custom-rendezvous-server");
        if !s.is_empty() {
            return vec![s];
        }
        let s = crate::mdesk_endpoints::canonical_server(&PROD_RENDEZVOUS_SERVER.read().unwrap());
        if !s.is_empty() {
            return vec![s];
        }
        let serial_obsolute = CONFIG2.read().unwrap().serial > SERIAL;
        if serial_obsolute {
            let ss: Vec<String> = Self::get_option("rendezvous-servers")
                .split(',')
                .filter(|x| x.contains('.'))
                .map(|x| x.to_owned())
                .collect();
            if !ss.is_empty() {
                return ss;
            }
        }
        return RENDEZVOUS_SERVERS.iter().map(|x| x.to_string()).collect();
    }

    pub fn reset_online() {
        *ONLINE.lock().unwrap() = Default::default();
    }

    pub fn update_latency(host: &str, latency: i64) {
        ONLINE.lock().unwrap().insert(host.to_owned(), latency);
        let mut host = "".to_owned();
        let mut delay = i64::MAX;
        for (tmp_host, tmp_delay) in ONLINE.lock().unwrap().iter() {
            if tmp_delay > &0 && tmp_delay < &delay {
                delay = *tmp_delay;
                host = tmp_host.to_string();
            }
        }
        if !host.is_empty() {
            let mut config = CONFIG2.write().unwrap();
            if host != config.rendezvous_server {
                log::debug!("Update rendezvous_server in config to {}", host);
                log::debug!("{:?}", *ONLINE.lock().unwrap());
                config.rendezvous_server = host;
                config.store();
            }
        }
    }

    pub fn set_id(id: &str) {
        let mut config = CONFIG.write().unwrap();
        if id == config.id {
            return;
        }
        config.id = id.into();
        config.store();
    }

    pub fn set_nat_type(nat_type: i32) {
        let mut config = CONFIG2.write().unwrap();
        if nat_type == config.nat_type {
            return;
        }
        config.nat_type = nat_type;
        config.store();
    }

    pub fn get_nat_type() -> i32 {
        CONFIG2.read().unwrap().nat_type
    }

    pub fn set_serial(serial: i32) {
        let mut config = CONFIG2.write().unwrap();
        if serial == config.serial {
            return;
        }
        config.serial = serial;
        config.store();
    }

    pub fn get_serial() -> i32 {
        std::cmp::max(CONFIG2.read().unwrap().serial, SERIAL)
    }

    #[cfg(any(target_os = "android", target_os = "ios"))]
    fn gen_id() -> Option<String> {
        Self::get_auto_id()
    }

    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    fn gen_id() -> Option<String> {
        let hostname_as_id = BUILTIN_SETTINGS
            .read()
            .unwrap()
            .get(keys::OPTION_ALLOW_HOSTNAME_AS_ID)
            .map(|v| option2bool(keys::OPTION_ALLOW_HOSTNAME_AS_ID, v))
            .unwrap_or(false);
        if hostname_as_id {
            match whoami::fallible::hostname() {
                Ok(h) => Some(h.replace(" ", "-")),
                Err(e) => {
                    log::warn!("Failed to get hostname, \"{}\", fallback to auto id", e);
                    Self::get_auto_id()
                }
            }
        } else {
            Self::get_auto_id()
        }
    }

    fn get_auto_id() -> Option<String> {
        #[cfg(any(target_os = "android", target_os = "ios"))]
        {
            return Some(
                rand::thread_rng()
                    .gen_range(1_000_000_000..2_000_000_000)
                    .to_string(),
            );
        }

        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        {
            let mut id = 0u32;
            if let Ok(Some(ma)) = mac_address::get_mac_address() {
                for x in &ma.bytes()[2..] {
                    id = (id << 8) | (*x as u32);
                }
                id &= 0x1FFFFFFF;
                Some(id.to_string())
            } else {
                None
            }
        }
    }

    pub fn get_auto_password(length: usize) -> String {
        Self::get_auto_password_with_chars(length, CHARS)
    }

    pub fn get_auto_numeric_password(length: usize) -> String {
        Self::get_auto_password_with_chars(length, NUM_CHARS)
    }

    fn get_auto_password_with_chars(length: usize, chars: &[char]) -> String {
        let mut rng = rand::thread_rng();
        (0..length)
            .map(|_| chars[rng.gen::<usize>() % chars.len()])
            .collect()
    }

    pub fn get_key_confirmed() -> bool {
        CONFIG.read().unwrap().key_confirmed
    }

    pub fn set_key_confirmed(v: bool) {
        let mut config = CONFIG.write().unwrap();
        if config.key_confirmed == v {
            return;
        }
        config.key_confirmed = v;
        if !v {
            config.keys_confirmed = Default::default();
        }
        config.store();
    }

    pub fn get_host_key_confirmed(host: &str) -> bool {
        matches!(CONFIG.read().unwrap().keys_confirmed.get(host), Some(true))
    }

    pub fn set_host_key_confirmed(host: &str, v: bool) {
        if Self::get_host_key_confirmed(host) == v {
            return;
        }
        let mut config = CONFIG.write().unwrap();
        config.keys_confirmed.insert(host.to_owned(), v);
        config.store();
    }

    pub fn get_key_pair() -> KeyPair {
        // lock here to make sure no gen_keypair more than once
        // no use of CONFIG directly here to ensure no recursive calling in Config::load because of password dec which calling this function
        let mut lock = KEY_PAIR.lock().unwrap();
        if let Some(p) = lock.as_ref() {
            return p.clone();
        }
        let mut config = Config::load_::<Config>("");
        if config.key_pair.0.is_empty() {
            log::info!("Generated new keypair for id: {}", config.id);
            let (pk, sk) = sign::gen_keypair();
            let key_pair = (sk.0.to_vec(), pk.0.into());
            config.key_pair = key_pair.clone();
            std::thread::spawn(|| {
                let mut config = CONFIG.write().unwrap();
                config.key_pair = key_pair;
                config.store();
            });
        }
        *lock = Some(config.key_pair.clone());
        config.key_pair
    }

    pub fn no_register_device() -> bool {
        BUILTIN_SETTINGS
            .read()
            .unwrap()
            .get(keys::OPTION_REGISTER_DEVICE)
            .map(|v| v == "N")
            .unwrap_or(false)
    }

    pub fn get_id() -> String {
        let mut id = CONFIG.read().unwrap().id.clone();
        if id.is_empty() {
            if let Some(tmp) = Config::gen_id() {
                id = tmp;
                Config::set_id(&id);
            }
        }
        id
    }

    pub fn get_id_or(b: String) -> String {
        let a = CONFIG.read().unwrap().id.clone();
        if a.is_empty() {
            b
        } else {
            a
        }
    }

    pub fn get_options() -> HashMap<String, String> {
        let mut res = DEFAULT_SETTINGS.read().unwrap().clone();
        res.extend(CONFIG2.read().unwrap().options.clone());
        res.extend(OVERWRITE_SETTINGS.read().unwrap().clone());
        crate::mdesk_endpoints::migrate_options(&mut res);
        res
    }

    #[inline]
    fn purify_options(v: &mut HashMap<String, String>) {
        v.retain(|k, v| is_option_can_save(&OVERWRITE_SETTINGS, k, &DEFAULT_SETTINGS, v));
    }

    pub fn set_options(mut v: HashMap<String, String>) {
        crate::mdesk_endpoints::migrate_options(&mut v);
        // "key" 옵션의 빈 문자열 값을 임시로 보관
        let key_empty = v.get("key").map(|x| x.is_empty()).unwrap_or(false);
        Self::purify_options(&mut v);
        // "key" 옵션이 빈 문자열이었으면 다시 추가 (사용자가 명시적으로 키를 지웠음을 표시)
        if key_empty && !v.contains_key("key") {
            v.insert("key".to_owned(), "".to_owned());
        }
        let mut config = CONFIG2.write().unwrap();
        if config.options == v {
            return;
        }
        config.options = v;
        config.store();
    }

    pub fn get_option(k: &str) -> String {
        let value = get_or(
            &OVERWRITE_SETTINGS,
            &CONFIG2.read().unwrap().options,
            &DEFAULT_SETTINGS,
            k,
        )
        .unwrap_or_default();
        crate::mdesk_endpoints::canonical_option(k, &value)
    }

    pub fn get_bool_option(k: &str) -> bool {
        option2bool(k, &Self::get_option(k))
    }

    pub fn set_option(k: String, v: String) {
        let v = crate::mdesk_endpoints::canonical_option(&k, &v);
        // "key" 옵션은 빈 문자열도 저장하여 사용자가 명시적으로 키를 지웠음을 표시
        let is_key_option = k == "key";
        if !is_key_option && !is_option_can_save(&OVERWRITE_SETTINGS, &k, &DEFAULT_SETTINGS, &v) {
            let mut config = CONFIG2.write().unwrap();
            if config.options.remove(&k).is_some() {
                config.store();
            }
            return;
        }
        let mut config = CONFIG2.write().unwrap();
        let v2 = if v.is_empty() && !is_key_option {
            None
        } else {
            Some(&v)
        };
        if v2 != config.options.get(&k) {
            if v2.is_none() {
                config.options.remove(&k);
            } else {
                config.options.insert(k, v);
            }
            config.store();
        }
    }

    fn random_id() -> String {
        rand::thread_rng()
            .gen_range(1_000_000_000..2_000_000_000)
            .to_string()
    }

    pub fn update_id() {
        // to-do: how about if one ip register a lot of ids?
        let id = Self::get_id();
        let new_id = Self::random_id();
        Config::set_id(&new_id);
        log::info!("id updated from {} to {}", id, new_id);
    }

    pub fn set_permanent_password(password: &str) {
        if let Err(err) = Self::try_set_permanent_password(password) {
            log::error!("Permanent password was not changed: {err}");
        }
    }

    pub fn try_set_permanent_password(password: &str) -> crate::ResultType<()> {
        if HARD_SETTINGS
            .read()
            .unwrap()
            .get("password")
            .map_or(false, |v| v == password)
        {
            if CONFIG.read().unwrap().password.is_empty() {
                return Ok(());
            }
        }
        let mut config = CONFIG.write().unwrap();
        let _file_lock = crate::credentials::FileLock::acquire(&Self::file())?;
        let mut next = config.clone();
        next.refresh_credential_unlocked()?;
        let unchanged = password == next.password || crate::credentials::verify_password(&next.password, password.as_bytes());
        if unchanged && (password.is_empty() || crate::credentials::is_record(&next.password)) {
            *config = next;
            return Ok(());
        }
        if next.salt.is_empty() { next.salt = Self::get_auto_password(6); }
        next.password = if password.is_empty() { String::new() }
            else { crate::credentials::create(password, &next.salt)? };
        next.store_password_unlocked()?;
        *config = next;
        drop(config);
        if !unchanged { Self::clear_trusted_devices(); }
        Ok(())
    }

    /// Called by the updated host, never as a side effect of opening the UI.
    /// Commit before publishing the verifier; on failure the old credential lives on.
    pub fn migrate_permanent_password() -> crate::ResultType<bool> {
        let mut config = CONFIG.write().unwrap();
        let _file_lock = crate::credentials::FileLock::acquire(&Self::file())?;
        let mut next = config.clone();
        next.refresh_credential_unlocked()?;
        if next.password.is_empty() || crate::credentials::is_record(&next.password) {
            *config = next;
            return Ok(false);
        }
        if next.salt.is_empty() { next.salt = Self::get_auto_password(6); }
        next.password = crate::credentials::create(&next.password, &next.salt)?;
        next.store_password_unlocked()?;
        *config = next;
        Ok(true)
    }

    pub fn get_permanent_password() -> String {
        let mut password = CONFIG.read().unwrap().password.clone();
        if password.is_empty() {
            if let Some(v) = HARD_SETTINGS.read().unwrap().get("password") {
                password = v.to_owned();
            }
        }
        password
    }

    pub fn set_salt(salt: &str) {
        let mut config = CONFIG.write().unwrap();
        if salt == config.salt {
            return;
        }
        if crate::credentials::is_record(&config.password)
            || LocalConfig::get_option_from_file("registered_remote_users").contains("mdesk-credential-") {
            log::warn!("Refusing to rotate a salt used by compatibility credentials");
            return;
        }
        let mut next = config.clone(); next.salt = salt.into();
        match next.try_store_password(true) {
            Ok(()) => *config = next,
            Err(error) => log::error!("Host salt was not changed: {error}"),
        }
    }

    pub fn has_persisted_salt(salt: &str) -> bool {
        !salt.is_empty() && confy::load_path::<Config>(Self::file())
            .map(|config| config.salt == salt).unwrap_or(false)
    }

    pub fn get_salt() -> String {
        let mut config = CONFIG.write().unwrap();
        if config.salt.is_empty() {
            let result = (|| -> crate::ResultType<()> {
                let _file_lock = crate::credentials::FileLock::acquire(&Self::file())?;
                config.refresh_credential_unlocked()?;
                if !config.salt.is_empty() { return Ok(()); }
                config.salt = Self::get_auto_password(6);
                config.store_password_unlocked()
            })();
            if let Err(error) = result {
                log::error!("Host salt could not be persisted; credential migration will be deferred: {error}");
            }
            if config.salt.is_empty() { config.salt = Self::get_auto_password(6); }
        }
        config.salt.clone()
    }

    pub fn set_socks(socks: Option<Socks5Server>) {
        if OVERWRITE_SETTINGS
            .read()
            .unwrap()
            .contains_key(keys::OPTION_PROXY_URL)
        {
            return;
        }

        let mut config = CONFIG2.write().unwrap();
        if config.socks == socks {
            return;
        }
        if config.socks.is_none() {
            let equal_to_default = |key: &str, value: &str| {
                DEFAULT_SETTINGS
                    .read()
                    .unwrap()
                    .get(key)
                    .map_or(false, |x| *x == value)
            };
            let contains_url = DEFAULT_SETTINGS
                .read()
                .unwrap()
                .get(keys::OPTION_PROXY_URL)
                .is_some();
            let url = equal_to_default(
                keys::OPTION_PROXY_URL,
                &socks.clone().unwrap_or_default().proxy,
            );
            let username = equal_to_default(
                keys::OPTION_PROXY_USERNAME,
                &socks.clone().unwrap_or_default().username,
            );
            let password = equal_to_default(
                keys::OPTION_PROXY_PASSWORD,
                &socks.clone().unwrap_or_default().password,
            );
            if contains_url && url && username && password {
                return;
            }
        }
        config.socks = socks;
        config.store();
    }

    #[inline]
    fn get_socks_from_custom_client_advanced_settings(
        settings: &HashMap<String, String>,
    ) -> Option<Socks5Server> {
        let url = settings.get(keys::OPTION_PROXY_URL)?;
        Some(Socks5Server {
            proxy: url.to_owned(),
            username: settings
                .get(keys::OPTION_PROXY_USERNAME)
                .map(|x| x.to_string())
                .unwrap_or_default(),
            password: settings
                .get(keys::OPTION_PROXY_PASSWORD)
                .map(|x| x.to_string())
                .unwrap_or_default(),
        })
    }

    pub fn get_socks() -> Option<Socks5Server> {
        Self::get_socks_from_custom_client_advanced_settings(&OVERWRITE_SETTINGS.read().unwrap())
            .or(CONFIG2.read().unwrap().socks.clone())
            .or(Self::get_socks_from_custom_client_advanced_settings(
                &DEFAULT_SETTINGS.read().unwrap(),
            ))
    }

    #[inline]
    pub fn is_proxy() -> bool {
        Self::get_network_type() != NetworkType::Direct
    }

    pub fn get_network_type() -> NetworkType {
        if OVERWRITE_SETTINGS
            .read()
            .unwrap()
            .get(keys::OPTION_PROXY_URL)
            .is_some()
        {
            return NetworkType::ProxySocks;
        }
        if CONFIG2.read().unwrap().socks.is_some() {
            return NetworkType::ProxySocks;
        }
        if DEFAULT_SETTINGS
            .read()
            .unwrap()
            .get(keys::OPTION_PROXY_URL)
            .is_some()
        {
            return NetworkType::ProxySocks;
        }
        NetworkType::Direct
    }

    pub fn get_unlock_pin() -> String {
        CONFIG2.read().unwrap().unlock_pin.clone()
    }

    pub fn set_unlock_pin(pin: &str) {
        let mut config = CONFIG2.write().unwrap();
        if pin == config.unlock_pin {
            return;
        }
        config.unlock_pin = pin.to_string();
        config.store();
    }

    pub fn get_trusted_devices_json() -> String {
        serde_json::to_string(&Self::get_trusted_devices()).unwrap_or_default()
    }

    pub fn get_trusted_devices() -> Vec<TrustedDevice> {
        let (devices, synced) = TRUSTED_DEVICES.read().unwrap().clone();
        if synced {
            return devices;
        }
        let devices = CONFIG2.read().unwrap().trusted_devices.clone();
        let (devices, succ, store) = decrypt_str_or_original(&devices, PASSWORD_ENC_VERSION);
        if succ {
            let mut devices: Vec<TrustedDevice> =
                serde_json::from_str(&devices).unwrap_or_default();
            let len = devices.len();
            devices.retain(|d| !d.outdate());
            if store || devices.len() != len {
                Self::set_trusted_devices(devices.clone());
            }
            *TRUSTED_DEVICES.write().unwrap() = (devices.clone(), true);
            devices
        } else {
            Default::default()
        }
    }

    fn set_trusted_devices(mut trusted_devices: Vec<TrustedDevice>) {
        trusted_devices.retain(|d| !d.outdate());
        let devices = serde_json::to_string(&trusted_devices).unwrap_or_default();
        let max_len = 1024 * 1024;
        if devices.bytes().len() > max_len {
            log::error!("Trusted devices too large: {}", devices.bytes().len());
            return;
        }
        let devices = encrypt_str_or_original(&devices, PASSWORD_ENC_VERSION, max_len);
        let mut config = CONFIG2.write().unwrap();
        config.trusted_devices = devices;
        config.store();
        *TRUSTED_DEVICES.write().unwrap() = (trusted_devices, true);
    }

    pub fn add_trusted_device(device: TrustedDevice) {
        let mut devices = Self::get_trusted_devices();
        devices.retain(|d| d.hwid != device.hwid);
        devices.push(device);
        Self::set_trusted_devices(devices);
    }

    pub fn remove_trusted_devices(hwids: &Vec<Bytes>) {
        let mut devices = Self::get_trusted_devices();
        devices.retain(|d| !hwids.contains(&d.hwid));
        Self::set_trusted_devices(devices);
    }

    pub fn clear_trusted_devices() {
        Self::set_trusted_devices(Default::default());
    }

    pub fn get() -> Config {
        return CONFIG.read().unwrap().clone();
    }

    pub fn set(mut cfg: Config) -> bool {
        let mut lock = CONFIG.write().unwrap();
        if crate::credentials::is_record(&lock.password) && !cfg.password.is_empty()
            && !crate::credentials::is_record(&cfg.password) {
            // A mixed-version process must not roll an already migrated host
            // back to a cached recoverable password through background sync.
            cfg.password = lock.password.clone(); cfg.salt = lock.salt.clone();
        }
        if *lock == cfg {
            return false;
        }
        if let Err(error) = cfg.try_store_password(true) {
            log::error!("Configuration sync was not committed: {error}");
            return false;
        }
        *lock = cfg;
        true
    }

    fn with_extension(path: PathBuf) -> PathBuf {
        let ext = path.extension();
        if let Some(ext) = ext {
            let ext = format!("{}.toml", ext.to_string_lossy());
            path.with_extension(ext)
        } else {
            path.with_extension("toml")
        }
    }
}

const PEERS: &str = "peers";

impl PeerConfig {
    pub fn load(id: &str) -> PeerConfig {
        let _lock = CONFIG.read().unwrap();
        match confy::load_path(Self::path(id)) {
            Ok(config) => {
                let mut config: PeerConfig = config;
                let mut store = false;
                let (password, _, store2) =
                    decrypt_vec_or_original(&config.password, PASSWORD_ENC_VERSION);
                config.password = password;
                store = store || store2;
                for opt in ["rdp_password", "os-username", "os-password"] {
                    if let Some(v) = config.options.get_mut(opt) {
                        let (encrypted, _, store2) =
                            decrypt_str_or_original(v, PASSWORD_ENC_VERSION);
                        *v = encrypted;
                        store = store || store2;
                    }
                }
                if store {
                    config.store_(id);
                }
                config
            }
            Err(err) => {
                if let confy::ConfyError::GeneralLoadError(err) = &err {
                    if err.kind() == std::io::ErrorKind::NotFound {
                        return Default::default();
                    }
                }
                log::error!("Failed to load peer config '{}': {}", id, err);
                Default::default()
            }
        }
    }

    pub fn store(&self, id: &str) {
        let _lock = CONFIG.read().unwrap();
        self.store_(id);
    }

    fn store_(&self, id: &str) {
        let mut config = self.clone();
        config.password =
            encrypt_vec_or_original(&config.password, PASSWORD_ENC_VERSION, ENCRYPT_MAX_LEN);
        for opt in ["rdp_password", "os-username", "os-password"] {
            if let Some(v) = config.options.get_mut(opt) {
                *v = encrypt_str_or_original(v, PASSWORD_ENC_VERSION, ENCRYPT_MAX_LEN)
            }
        }
        if let Err(err) = store_path(Self::path(id), config) {
            log::error!("Failed to store config: {}", err);
        }
        NEW_STORED_PEER_CONFIG.lock().unwrap().insert(id.to_owned());
    }

    pub fn remove(id: &str) {
        fs::remove_file(Self::path(id)).ok();
    }

    fn path(id: &str) -> PathBuf {
        //If the id contains invalid chars, encode it
        let forbidden_paths = Regex::new(r".*[<>:/\\|\?\*].*");
        let path: PathBuf;
        if let Ok(forbidden_paths) = forbidden_paths {
            let id_encoded = if forbidden_paths.is_match(id) {
                "base64_".to_string() + base64::encode(id, base64::Variant::Original).as_str()
            } else {
                id.to_string()
            };
            path = [PEERS, id_encoded.as_str()].iter().collect();
        } else {
            log::warn!("Regex create failed: {:?}", forbidden_paths.err());
            // fallback for failing to create this regex.
            path = [PEERS, id.replace(":", "_").as_str()].iter().collect();
        }
        Config::with_extension(Config::path(path))
    }

    // The number of peers to load in the first round when showing the peers card list in the main window.
    // When there're too many peers, loading all of them at once will take a long time.
    // We can load them in two rouds, the first round loads the first 100 peers, and the second round loads the rest.
    // Then the UI will show the first 100 peers first, and the rest will be loaded and shown later.
    pub const BATCH_LOADING_COUNT: usize = 100;

    pub fn get_vec_id_modified_time_path(
        id_filters: &Option<Vec<String>>,
    ) -> Vec<(String, SystemTime, PathBuf)> {
        if let Ok(peers) = Config::path(PEERS).read_dir() {
            let mut vec_id_modified_time_path = peers
                .into_iter()
                .filter_map(|res| match res {
                    Ok(res) => {
                        let p = res.path();
                        if p.is_file()
                            && p.extension().map(|p| p.to_str().unwrap_or("")) == Some("toml")
                        {
                            Some(p)
                        } else {
                            None
                        }
                    }
                    _ => None,
                })
                .map(|p| {
                    let id = p
                        .file_stem()
                        .map(|p| p.to_str().unwrap_or(""))
                        .unwrap_or("")
                        .to_owned();

                    let id_decoded_string = if id.starts_with("base64_") && id.len() != 7 {
                        let id_decoded =
                            base64::decode(&id[7..], base64::Variant::Original).unwrap_or_default();
                        String::from_utf8_lossy(&id_decoded).as_ref().to_owned()
                    } else {
                        id
                    };
                    (id_decoded_string, p)
                })
                .filter(|(id, _)| {
                    let Some(filters) = id_filters else {
                        return true;
                    };
                    filters.contains(id)
                })
                .map(|(id, p)| {
                    let t = crate::get_modified_time(&p);
                    (id, t, p)
                })
                .collect::<Vec<_>>();
            vec_id_modified_time_path.sort_unstable_by(|a, b| b.1.cmp(&a.1));
            vec_id_modified_time_path
        } else {
            vec![]
        }
    }

    #[inline]
    async fn preload_file_async(path: PathBuf) {
        let _ = tokio::fs::File::open(path).await;
    }

    #[tokio::main(flavor = "current_thread")]
    async fn preload_peers_async() {
        let now = std::time::Instant::now();
        let vec_id_modified_time_path = Self::get_vec_id_modified_time_path(&None);
        let total_count = vec_id_modified_time_path.len();
        let mut futs = vec![];
        for (_, _, path) in vec_id_modified_time_path.into_iter() {
            futs.push(Self::preload_file_async(path));
            if futs.len() >= Self::BATCH_LOADING_COUNT {
                let first_load_start = std::time::Instant::now();
                futures::future::join_all(futs).await;
                if first_load_start.elapsed().as_millis() < 10 {
                    // No need to preload the rest if the first load is fast.
                    return;
                }
                futs = vec![];
            }
        }
        if !futs.is_empty() {
            futures::future::join_all(futs).await;
        }
        log::info!(
            "Preload peers done in {:?}, batch_count: {}, total: {}",
            now.elapsed(),
            Self::BATCH_LOADING_COUNT,
            total_count
        );
    }

    // We have to preload all peers in a background thread.
    // Because we find that opening files the first time after the system (Windows) booting will be very slow, up to 200~400ms.
    // The reason is that the Windows has "Microsoft Defender Antivirus Service" running in the background, which will scan the file when it's opened the first time.
    // So we have to preload all peers in a background thread to avoid the delay when opening the file the first time.
    // We can temporarily stop "Microsoft Defender Antivirus Service" or add the fold to the white list, to verify this. But don't do this in the release version.
    pub fn preload_peers() {
        std::thread::spawn(|| {
            Self::preload_peers_async();
        });
    }

    pub fn peers(id_filters: Option<Vec<String>>) -> Vec<(String, SystemTime, PeerConfig)> {
        let vec_id_modified_time_path = Self::get_vec_id_modified_time_path(&id_filters);
        Self::batch_peers(
            &vec_id_modified_time_path,
            0,
            Some(vec_id_modified_time_path.len()),
        )
        .0
    }

    pub fn batch_peers(
        all: &Vec<(String, SystemTime, PathBuf)>,
        from: usize,
        to: Option<usize>,
    ) -> (Vec<(String, SystemTime, PeerConfig)>, usize) {
        if from >= all.len() {
            return (vec![], 0);
        }

        let to = match to {
            Some(to) => to.min(all.len()),
            None => (from + Self::BATCH_LOADING_COUNT).min(all.len()),
        };

        // to <= from is unexpected, but we can just return an empty vec in this case.
        if to <= from {
            return (vec![], from);
        }

        let peers: Vec<_> = all[from..to]
            .iter()
            .map(|(id, t, p)| {
                let c = PeerConfig::load(&id);
                if c.info.platform.is_empty() {
                    fs::remove_file(p).ok();
                }
                (id.clone(), t.clone(), c)
            })
            .filter(|p| !p.2.info.platform.is_empty())
            .collect();
        (peers, to)
    }

    pub fn exists(id: &str) -> bool {
        Self::path(id).exists()
    }

    serde_field_string!(
        default_view_style,
        deserialize_view_style,
        UserDefaultConfig::read(keys::OPTION_VIEW_STYLE)
    );
    serde_field_string!(
        default_scroll_style,
        deserialize_scroll_style,
        UserDefaultConfig::read(keys::OPTION_SCROLL_STYLE)
    );
    serde_field_string!(
        default_image_quality,
        deserialize_image_quality,
        UserDefaultConfig::read(keys::OPTION_IMAGE_QUALITY)
    );
    serde_field_string!(
        default_reverse_mouse_wheel,
        deserialize_reverse_mouse_wheel,
        UserDefaultConfig::read(keys::OPTION_REVERSE_MOUSE_WHEEL)
    );
    serde_field_string!(
        default_displays_as_individual_windows,
        deserialize_displays_as_individual_windows,
        UserDefaultConfig::read(keys::OPTION_DISPLAYS_AS_INDIVIDUAL_WINDOWS)
    );
    serde_field_string!(
        default_use_all_my_displays_for_the_remote_session,
        deserialize_use_all_my_displays_for_the_remote_session,
        UserDefaultConfig::read(keys::OPTION_USE_ALL_MY_DISPLAYS_FOR_THE_REMOTE_SESSION)
    );

    fn default_custom_image_quality() -> Vec<i32> {
        let f: f64 = UserDefaultConfig::read(keys::OPTION_CUSTOM_IMAGE_QUALITY)
            .parse()
            .unwrap_or(50.0);
        vec![f as _]
    }

    fn deserialize_custom_image_quality<'de, D>(deserializer: D) -> Result<Vec<i32>, D::Error>
    where
        D: de::Deserializer<'de>,
    {
        let v: Vec<i32> = de::Deserialize::deserialize(deserializer)?;
        if v.len() == 1 && v[0] >= 10 && v[0] <= 0xFFF {
            Ok(v)
        } else {
            Ok(Self::default_custom_image_quality())
        }
    }

    fn default_options() -> HashMap<String, String> {
        let mut mp: HashMap<String, String> = Default::default();
        let _ = [
            keys::OPTION_CODEC_PREFERENCE,
            keys::OPTION_CUSTOM_FPS,
            keys::OPTION_ZOOM_CURSOR,
            keys::OPTION_I444,
            keys::OPTION_SWAP_LEFT_RIGHT_MOUSE,
            keys::OPTION_COLLAPSE_TOOLBAR,
        ]
        .map(|key| {
            mp.insert(key.to_owned(), UserDefaultConfig::read(key));
        });
        mp
    }

    fn default_trackpad_speed() -> i32 {
        UserDefaultConfig::read(keys::OPTION_TRACKPAD_SPEED)
            .parse()
            .unwrap_or(100)
    }

    fn deserialize_trackpad_speed<'de, D>(deserializer: D) -> Result<i32, D::Error>
    where
        D: de::Deserializer<'de>,
    {
        let v: i32 = de::Deserialize::deserialize(deserializer)?;
        if v >= 10 && v <= 1000 {
            Ok(v)
        } else {
            Ok(Self::default_trackpad_speed())
        }
    }

    fn default_edge_scroll_edge_thickness() -> i32 {
        UserDefaultConfig::read(keys::OPTION_EDGE_SCROLL_EDGE_THICKNESS)
            .parse()
            .unwrap_or(100)
    }

    fn deserialize_edge_scroll_edge_thickness<'de, D>(deserializer: D) -> Result<i32, D::Error>
    where
        D: de::Deserializer<'de>,
    {
        let v: i32 = de::Deserialize::deserialize(deserializer)?;
        if v >= 20 && v <= 150 {
            Ok(v)
        } else {
            Ok(Self::default_edge_scroll_edge_thickness())
        }
    }
}

serde_field_bool!(
    ShowRemoteCursor,
    "show_remote_cursor",
    default_show_remote_cursor,
    "ShowRemoteCursor::default_show_remote_cursor"
);
serde_field_bool!(
    FollowRemoteCursor,
    "follow_remote_cursor",
    default_follow_remote_cursor,
    "FollowRemoteCursor::default_follow_remote_cursor"
);

serde_field_bool!(
    FollowRemoteWindow,
    "follow_remote_window",
    default_follow_remote_window,
    "FollowRemoteWindow::default_follow_remote_window"
);
serde_field_bool!(
    ShowQualityMonitor,
    "show_quality_monitor",
    default_show_quality_monitor,
    "ShowQualityMonitor::default_show_quality_monitor"
);
serde_field_bool!(
    DisableAudio,
    "disable_audio",
    default_disable_audio,
    "DisableAudio::default_disable_audio"
);
serde_field_bool!(
    EnableFileCopyPaste,
    "enable-file-copy-paste",
    default_enable_file_copy_paste,
    "EnableFileCopyPaste::default_enable_file_copy_paste"
);
serde_field_bool!(
    DisableClipboard,
    "disable_clipboard",
    default_disable_clipboard,
    "DisableClipboard::default_disable_clipboard"
);
serde_field_bool!(
    LockAfterSessionEnd,
    "lock_after_session_end",
    default_lock_after_session_end,
    "LockAfterSessionEnd::default_lock_after_session_end"
);
serde_field_bool!(
    TerminalPersistent,
    "terminal-persistent",
    default_terminal_persistent,
    "TerminalPersistent::default_terminal_persistent"
);
serde_field_bool!(
    PrivacyMode,
    "privacy_mode",
    default_privacy_mode,
    "PrivacyMode::default_privacy_mode"
);

serde_field_bool!(
    AllowSwapKey,
    "allow_swap_key",
    default_allow_swap_key,
    "AllowSwapKey::default_allow_swap_key"
);

serde_field_bool!(
    ViewOnly,
    "view_only",
    default_view_only,
    "ViewOnly::default_view_only"
);

serde_field_bool!(
    ShowMyCursor,
    "show_my_cursor",
    default_show_my_cursor,
    "ShowMyCursor::default_show_my_cursor"
);

serde_field_bool!(
    SyncInitClipboard,
    "sync-init-clipboard",
    default_sync_init_clipboard,
    "SyncInitClipboard::default_sync_init_clipboard"
);

#[derive(Debug, Default, Serialize, Deserialize, Clone)]
pub struct LocalConfig {
    #[serde(default, deserialize_with = "deserialize_string")]
    remote_id: String, // latest used one
    #[serde(default, deserialize_with = "deserialize_string")]
    kb_layout_type: String,
    #[serde(default, deserialize_with = "deserialize_size")]
    size: Size,
    #[serde(default, deserialize_with = "deserialize_hashmap_string_string")]
    options: HashMap<String, String>,
    // Various data for flutter ui
    #[serde(default, deserialize_with = "deserialize_hashmap_string_string")]
    ui_flutter: HashMap<String, String>,
}

impl LocalConfig {
    /// Credential updates must not acknowledge a failed write or overwrite a
    /// list changed since it was read. Existing secrets remain usable on error.
    pub fn commit_registered_users(expected: &str, updated: &str) -> crate::ResultType<()> {
        let mut cached = LOCAL_CONFIG.write().unwrap();
        let path = Config::file_("_local");
        let _lock = crate::credentials::FileLock::acquire(&path)?;
        let mut latest: LocalConfig = if path.exists() {
            confy::load_path(&path).map_err(|_| anyhow::anyhow!("local configuration unreadable; unchanged"))?
        } else { Self::default() };
        let current = latest.options.get("registered_remote_users").map(String::as_str).unwrap_or("");
        if current != expected { anyhow::bail!("registered users changed; reload before saving"); }
        latest.options.insert("registered_remote_users".into(), updated.into());
        crate::credentials::atomic_write(&path, toml::to_string_pretty(&latest)?.as_bytes())?;
        *cached = latest;
        Ok(())
    }

    fn load() -> LocalConfig {
        Config::load_::<LocalConfig>("_local")
    }

    fn store(&self) -> crate::ResultType<()> {
        crate::credentials::atomic_write(&Config::file_("_local"), toml::to_string_pretty(self)?.as_bytes())
    }

    /// Update the latest on-disk local configuration instead of blindly
    /// writing this process' cached copy. MDesk has multiple long-lived
    /// processes and a stale process must not erase options saved by another
    /// process.
    fn update_and_store<F>(update: F)
    where
        F: FnOnce(&mut LocalConfig) -> bool,
    {
        let mut cached = LOCAL_CONFIG.write().unwrap();
        let _lock = match crate::credentials::FileLock::acquire(&Config::file_("_local")) {
            Ok(lock) => lock,
            Err(error) => { log::error!("Local configuration lock failed: {error}"); return; }
        };
        let path = Config::file_("_local");
        let mut latest = if path.exists() {
            match confy::load_path::<LocalConfig>(&path) {
                Ok(config) => config,
                Err(_) => { log::error!("Local configuration unreadable; unchanged"); return; }
            }
        } else { Self::default() };
        if update(&mut latest) {
            if let Err(error) = latest.store() {
                log::error!("Local configuration was not committed: {error}");
                return;
            }
        }
        *cached = latest;
    }

    pub fn get_kb_layout_type() -> String {
        LOCAL_CONFIG.read().unwrap().kb_layout_type.clone()
    }

    pub fn set_kb_layout_type(kb_layout_type: String) {
        Self::update_and_store(|config| {
            if config.kb_layout_type == kb_layout_type {
                return false;
            }
            config.kb_layout_type = kb_layout_type;
            true
        });
    }

    pub fn get_size() -> Size {
        LOCAL_CONFIG.read().unwrap().size
    }

    pub fn set_size(x: i32, y: i32, w: i32, h: i32) {
        let size = (x, y, w, h);
        if size.2 < 300 || size.3 < 300 {
            return;
        }
        Self::update_and_store(|config| {
            if size == config.size {
                return false;
            }
            config.size = size;
            true
        });
    }

    pub fn set_remote_id(remote_id: &str) {
        Self::update_and_store(|config| {
            if remote_id == config.remote_id {
                return false;
            }
            config.remote_id = remote_id.into();
            true
        });
    }

    pub fn get_remote_id() -> String {
        LOCAL_CONFIG.read().unwrap().remote_id.clone()
    }

    pub fn get_option(k: &str) -> String {
        if k == keys::OPTION_LANGUAGE {
            return FORCED_LANGUAGE.to_owned();
        }
        get_or(
            &OVERWRITE_LOCAL_SETTINGS,
            &LOCAL_CONFIG.read().unwrap().options,
            &DEFAULT_LOCAL_SETTINGS,
            k,
        )
        .unwrap_or_default()
    }

    // Usually get_option should be used.
    pub fn get_option_from_file(k: &str) -> String {
        if k == keys::OPTION_LANGUAGE {
            return FORCED_LANGUAGE.to_owned();
        }
        get_or(
            &OVERWRITE_LOCAL_SETTINGS,
            &Self::load().options,
            &DEFAULT_LOCAL_SETTINGS,
            k,
        )
        .unwrap_or_default()
    }

    pub fn get_bool_option(k: &str) -> bool {
        option2bool(k, &Self::get_option(k))
    }

    /// Read a boolean option from disk so a newly started session sees a
    /// setting changed by another MDesk process immediately.
    pub fn get_bool_option_from_file(k: &str) -> bool {
        option2bool(k, &Self::get_option_from_file(k))
    }

    pub fn set_option(k: String, v: String) {
        let v = if k == keys::OPTION_LANGUAGE {
            FORCED_LANGUAGE.to_owned()
        } else {
            v
        };
        if !is_option_can_save(&OVERWRITE_LOCAL_SETTINGS, &k, &DEFAULT_LOCAL_SETTINGS, &v) {
            Self::update_and_store(|config| config.options.remove(&k).is_some());
            return;
        }
        // The custom client will explictly set "default" as the default language.
        let is_custom_client_default_lang = k == keys::OPTION_LANGUAGE && v == "default";
        if is_custom_client_default_lang {
            Self::update_and_store(|config| {
                if config.options.get(&k).is_some_and(|value| value.is_empty()) {
                    return false;
                }
                config.options.insert(k, "".to_owned());
                true
            });
            return;
        }
        Self::update_and_store(|config| {
            let v2 = if v.is_empty() { None } else { Some(&v) };
            if v2 == config.options.get(&k) {
                return false;
            }
            if v2.is_none() {
                config.options.remove(&k);
            } else {
                config.options.insert(k, v);
            }
            true
        });
    }

    pub fn get_flutter_option(k: &str) -> String {
        if k == keys::OPTION_LANGUAGE {
            return FORCED_LANGUAGE.to_owned();
        }
        get_or(
            &OVERWRITE_LOCAL_SETTINGS,
            &LOCAL_CONFIG.read().unwrap().ui_flutter,
            &DEFAULT_LOCAL_SETTINGS,
            k,
        )
        .unwrap_or_default()
    }

    pub fn set_flutter_option(k: String, v: String) {
        let v = if k == keys::OPTION_LANGUAGE {
            FORCED_LANGUAGE.to_owned()
        } else {
            v
        };
        Self::update_and_store(|config| {
            let v2 = if v.is_empty() { None } else { Some(&v) };
            if v2 == config.ui_flutter.get(&k) {
                return false;
            }
            if v2.is_none() {
                config.ui_flutter.remove(&k);
            } else {
                config.ui_flutter.insert(k, v);
            }
            true
        });
    }
}

#[derive(Debug, Default, Serialize, Deserialize, Clone)]
pub struct DiscoveryPeer {
    #[serde(default, deserialize_with = "deserialize_string")]
    pub id: String,
    #[serde(default, deserialize_with = "deserialize_string")]
    pub username: String,
    #[serde(default, deserialize_with = "deserialize_string")]
    pub hostname: String,
    #[serde(default, deserialize_with = "deserialize_string")]
    pub platform: String,
    #[serde(default, deserialize_with = "deserialize_bool")]
    pub online: bool,
    #[serde(default, deserialize_with = "deserialize_hashmap_string_string")]
    pub ip_mac: HashMap<String, String>,
}

impl DiscoveryPeer {
    pub fn is_same_peer(&self, other: &DiscoveryPeer) -> bool {
        self.id == other.id && self.username == other.username
    }
}

#[derive(Debug, Default, Serialize, Deserialize, Clone)]
pub struct LanPeers {
    #[serde(default, deserialize_with = "deserialize_vec_discoverypeer")]
    pub peers: Vec<DiscoveryPeer>,
}

impl LanPeers {
    pub fn load() -> LanPeers {
        let _lock = CONFIG.read().unwrap();
        match confy::load_path(Config::file_("_lan_peers")) {
            Ok(peers) => peers,
            Err(err) => {
                log::error!("Failed to load lan peers: {}", err);
                Default::default()
            }
        }
    }

    pub fn store(peers: &[DiscoveryPeer]) {
        let f = LanPeers {
            peers: peers.to_owned(),
        };
        if let Err(err) = store_path(Config::file_("_lan_peers"), f) {
            log::error!("Failed to store lan peers: {}", err);
        }
    }

    pub fn modify_time() -> crate::ResultType<u64> {
        let p = Config::file_("_lan_peers");
        Ok(fs::metadata(p)?
            .modified()?
            .duration_since(SystemTime::UNIX_EPOCH)?
            .as_millis() as _)
    }
}

#[derive(Debug, Default, Serialize, Deserialize, Clone)]
pub struct UserDefaultConfig {
    #[serde(default, deserialize_with = "deserialize_hashmap_string_string")]
    options: HashMap<String, String>,
}

impl UserDefaultConfig {
    fn read(key: &str) -> String {
        let mut cfg = USER_DEFAULT_CONFIG.write().unwrap();
        // we do so, because default config may changed in another process, but we don't sync it
        // but no need to read every time, give a small interval to avoid too many redundant read waste
        if cfg.1.elapsed() > Duration::from_secs(1) {
            *cfg = (Self::load(), Instant::now());
        }
        cfg.0.get(key)
    }

    pub fn load() -> UserDefaultConfig {
        Config::load_::<UserDefaultConfig>("_default")
    }

    #[inline]
    fn store(&self) {
        Config::store_(self, "_default");
    }

    pub fn get(&self, key: &str) -> String {
        match key {
            #[cfg(any(target_os = "android", target_os = "ios"))]
            keys::OPTION_VIEW_STYLE => self.get_string(key, "adaptive", vec!["original"]),
            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            keys::OPTION_VIEW_STYLE => self.get_string(key, "adaptive", vec!["original"]),
            keys::OPTION_SCROLL_STYLE => {
                self.get_string(key, "scrollauto", vec!["scrolledge", "scrollbar"])
            }
            keys::OPTION_IMAGE_QUALITY => {
                self.get_string(key, "balanced", vec!["best", "low", "custom"])
            }
            keys::OPTION_CODEC_PREFERENCE => {
                self.get_string(key, "auto", vec!["vp8", "vp9", "av1", "h264", "h265", "pyrowave"])
            }
            keys::OPTION_CUSTOM_IMAGE_QUALITY => self.get_num_string(key, 50.0, 10.0, 0xFFF as f64),
            keys::OPTION_CUSTOM_FPS => self.get_num_string(key, 30.0, 5.0, 120.0),
            keys::OPTION_ENABLE_FILE_COPY_PASTE => self.get_string(key, "Y", vec!["", "N"]),
            keys::OPTION_EDGE_SCROLL_EDGE_THICKNESS => self.get_num_string(key, 100, 20, 150),
            keys::OPTION_TRACKPAD_SPEED => self.get_num_string(key, 100, 10, 1000),
            keys::OPTION_DISABLE_AUDIO => self.get_string(key, "Y", vec!["", "N"]),
            keys::OPTION_USE_ALL_MY_DISPLAYS_FOR_THE_REMOTE_SESSION => {
                self.get_string(key, "", vec!["Y", "N"])
            }
            _ => self
                .get_after(key)
                .map(|v| v.to_string())
                .unwrap_or_default(),
        }
    }

    pub fn set(&mut self, key: String, value: String) {
        if !is_option_can_save(
            &OVERWRITE_DISPLAY_SETTINGS,
            &key,
            &DEFAULT_DISPLAY_SETTINGS,
            &value,
        ) {
            if self.options.remove(&key).is_some() {
                self.store();
            }
            return;
        }
        if value.is_empty() {
            self.options.remove(&key);
        } else {
            self.options.insert(key, value);
        }
        self.store();
    }

    #[inline]
    fn get_string(&self, key: &str, default: &str, others: Vec<&str>) -> String {
        match self.get_after(key) {
            Some(option) => {
                if others.contains(&option.as_str()) {
                    option.to_owned()
                } else {
                    default.to_owned()
                }
            }
            None => default.to_owned(),
        }
    }

    #[inline]
    fn get_num_string<T>(&self, key: &str, default: T, min: T, max: T) -> String
    where
        T: ToString + std::str::FromStr + std::cmp::PartialOrd + std::marker::Copy,
    {
        match self.get_after(key) {
            Some(option) => {
                let v: T = option.parse().unwrap_or(default);
                if v >= min && v <= max {
                    v.to_string()
                } else {
                    default.to_string()
                }
            }
            None => default.to_string(),
        }
    }

    fn get_after(&self, k: &str) -> Option<String> {
        get_or(
            &OVERWRITE_DISPLAY_SETTINGS,
            &self.options,
            &DEFAULT_DISPLAY_SETTINGS,
            k,
        )
    }
}

#[derive(Debug, Default, Serialize, Deserialize, Clone)]
pub struct AbPeer {
    #[serde(
        default,
        deserialize_with = "deserialize_string",
        skip_serializing_if = "String::is_empty"
    )]
    pub id: String,
    #[serde(
        default,
        deserialize_with = "deserialize_string",
        skip_serializing_if = "String::is_empty"
    )]
    pub hash: String,
    #[serde(
        default,
        deserialize_with = "deserialize_string",
        skip_serializing_if = "String::is_empty"
    )]
    pub username: String,
    #[serde(
        default,
        deserialize_with = "deserialize_string",
        skip_serializing_if = "String::is_empty"
    )]
    pub hostname: String,
    #[serde(
        default,
        deserialize_with = "deserialize_string",
        skip_serializing_if = "String::is_empty"
    )]
    pub platform: String,
    #[serde(
        default,
        deserialize_with = "deserialize_string",
        skip_serializing_if = "String::is_empty"
    )]
    pub alias: String,
    #[serde(default, deserialize_with = "deserialize_vec_string")]
    pub tags: Vec<String>,
}

#[derive(Debug, Default, Serialize, Deserialize, Clone)]
pub struct AbEntry {
    #[serde(
        default,
        deserialize_with = "deserialize_string",
        skip_serializing_if = "String::is_empty"
    )]
    pub guid: String,
    #[serde(
        default,
        deserialize_with = "deserialize_string",
        skip_serializing_if = "String::is_empty"
    )]
    pub name: String,
    #[serde(default, deserialize_with = "deserialize_vec_abpeer")]
    pub peers: Vec<AbPeer>,
    #[serde(default, deserialize_with = "deserialize_vec_string")]
    pub tags: Vec<String>,
    #[serde(
        default,
        deserialize_with = "deserialize_string",
        skip_serializing_if = "String::is_empty"
    )]
    pub tag_colors: String,
}

impl AbEntry {
    pub fn personal(&self) -> bool {
        self.name == "My address book" || self.name == "Legacy address book"
    }
}

#[derive(Debug, Default, Serialize, Deserialize, Clone)]
pub struct Ab {
    #[serde(
        default,
        deserialize_with = "deserialize_string",
        skip_serializing_if = "String::is_empty"
    )]
    pub access_token: String,
    #[serde(default, deserialize_with = "deserialize_vec_abentry")]
    pub ab_entries: Vec<AbEntry>,
}

impl Ab {
    fn path() -> PathBuf {
        let filename = format!("{}_ab", APP_NAME.read().unwrap().clone());
        Config::path(filename)
    }

    pub fn store(json: String) {
        if let Ok(mut file) = std::fs::File::create(Self::path()) {
            let data = compress(json.as_bytes());
            let max_len = 64 * 1024 * 1024;
            if data.len() > max_len {
                // maxlen of function decompress
                log::error!("ab data too large, {} > {}", data.len(), max_len);
                return;
            }
            if let Ok(data) = symmetric_crypt(&data, true) {
                file.write_all(&data).ok();
            }
        };
    }

    pub fn load() -> Ab {
        if let Ok(mut file) = std::fs::File::open(Self::path()) {
            let mut data = vec![];
            if file.read_to_end(&mut data).is_ok() {
                if let Ok(data) = symmetric_crypt(&data, false) {
                    let data = decompress(&data);
                    if let Ok(ab) = serde_json::from_str::<Ab>(&String::from_utf8_lossy(&data)) {
                        return ab;
                    }
                }
            }
        };
        Self::remove();
        Ab::default()
    }

    pub fn remove() {
        std::fs::remove_file(Self::path()).ok();
    }
}

// use default value when field type is wrong
macro_rules! deserialize_default {
    ($func_name:ident, $return_type:ty) => {
        fn $func_name<'de, D>(deserializer: D) -> Result<$return_type, D::Error>
        where
            D: de::Deserializer<'de>,
        {
            Ok(de::Deserialize::deserialize(deserializer).unwrap_or_default())
        }
    };
}

#[derive(Debug, Default, Serialize, Deserialize, Clone)]
pub struct GroupPeer {
    #[serde(
        default,
        deserialize_with = "deserialize_string",
        skip_serializing_if = "String::is_empty"
    )]
    pub id: String,
    #[serde(
        default,
        deserialize_with = "deserialize_string",
        skip_serializing_if = "String::is_empty"
    )]
    pub username: String,
    #[serde(
        default,
        deserialize_with = "deserialize_string",
        skip_serializing_if = "String::is_empty"
    )]
    pub hostname: String,
    #[serde(
        default,
        deserialize_with = "deserialize_string",
        skip_serializing_if = "String::is_empty"
    )]
    pub platform: String,
    #[serde(
        default,
        deserialize_with = "deserialize_string",
        skip_serializing_if = "String::is_empty"
    )]
    pub login_name: String,
}

#[derive(Debug, Default, Serialize, Deserialize, Clone)]
pub struct GroupUser {
    #[serde(
        default,
        deserialize_with = "deserialize_string",
        skip_serializing_if = "String::is_empty"
    )]
    pub name: String,
}

#[derive(Debug, Default, Serialize, Deserialize, Clone)]
pub struct DeviceGroup {
    #[serde(
        default,
        deserialize_with = "deserialize_string",
        skip_serializing_if = "String::is_empty"
    )]
    pub name: String,
}

#[derive(Debug, Default, Serialize, Deserialize, Clone)]
pub struct Group {
    #[serde(
        default,
        deserialize_with = "deserialize_string",
        skip_serializing_if = "String::is_empty"
    )]
    pub access_token: String,
    #[serde(default, deserialize_with = "deserialize_vec_groupuser")]
    pub users: Vec<GroupUser>,
    #[serde(default, deserialize_with = "deserialize_vec_grouppeer")]
    pub peers: Vec<GroupPeer>,
    #[serde(default, deserialize_with = "deserialize_vec_devicegroup")]
    pub device_groups: Vec<DeviceGroup>,
}

impl Group {
    fn path() -> PathBuf {
        let filename = format!("{}_group", APP_NAME.read().unwrap().clone());
        Config::path(filename)
    }

    pub fn store(json: String) {
        if let Ok(mut file) = std::fs::File::create(Self::path()) {
            let data = compress(json.as_bytes());
            let max_len = 64 * 1024 * 1024;
            if data.len() > max_len {
                // maxlen of function decompress
                return;
            }
            if let Ok(data) = symmetric_crypt(&data, true) {
                file.write_all(&data).ok();
            }
        };
    }

    pub fn load() -> Self {
        if let Ok(mut file) = std::fs::File::open(Self::path()) {
            let mut data = vec![];
            if file.read_to_end(&mut data).is_ok() {
                if let Ok(data) = symmetric_crypt(&data, false) {
                    let data = decompress(&data);
                    if let Ok(group) = serde_json::from_str::<Self>(&String::from_utf8_lossy(&data))
                    {
                        return group;
                    }
                }
            }
        };
        Self::remove();
        Self::default()
    }

    pub fn remove() {
        std::fs::remove_file(Self::path()).ok();
    }
}

#[derive(Debug, Default, Serialize, Deserialize, Clone)]
pub struct TrustedDevice {
    pub hwid: Bytes,
    pub time: i64,
    pub id: String,
    pub name: String,
    pub platform: String,
}

impl TrustedDevice {
    pub fn outdate(&self) -> bool {
        const DAYS_90: i64 = 90 * 24 * 60 * 60 * 1000;
        self.time + DAYS_90 < crate::get_time()
    }
}

deserialize_default!(deserialize_string, String);
deserialize_default!(deserialize_bool, bool);
deserialize_default!(deserialize_i32, i32);
deserialize_default!(deserialize_vec_u8, Vec<u8>);
deserialize_default!(deserialize_vec_string, Vec<String>);
deserialize_default!(deserialize_vec_i32_string_i32, Vec<(i32, String, i32)>);
deserialize_default!(deserialize_vec_discoverypeer, Vec<DiscoveryPeer>);
deserialize_default!(deserialize_vec_abpeer, Vec<AbPeer>);
deserialize_default!(deserialize_vec_abentry, Vec<AbEntry>);
deserialize_default!(deserialize_vec_groupuser, Vec<GroupUser>);
deserialize_default!(deserialize_vec_grouppeer, Vec<GroupPeer>);
deserialize_default!(deserialize_vec_devicegroup, Vec<DeviceGroup>);
deserialize_default!(deserialize_keypair, KeyPair);
deserialize_default!(deserialize_size, Size);
deserialize_default!(deserialize_hashmap_string_string, HashMap<String, String>);
deserialize_default!(deserialize_hashmap_string_bool,  HashMap<String, bool>);
deserialize_default!(deserialize_hashmap_resolutions, HashMap<String, Resolution>);

#[inline]
fn get_or(
    a: &RwLock<HashMap<String, String>>,
    b: &HashMap<String, String>,
    c: &RwLock<HashMap<String, String>>,
    k: &str,
) -> Option<String> {
    a.read()
        .unwrap()
        .get(k)
        .or(b.get(k))
        .or(c.read().unwrap().get(k))
        .cloned()
}

#[inline]
fn is_option_can_save(
    overwrite: &RwLock<HashMap<String, String>>,
    k: &str,
    defaults: &RwLock<HashMap<String, String>>,
    v: &str,
) -> bool {
    if overwrite.read().unwrap().contains_key(k) {
        return false;
    }
    // These options are consumed by separate long-lived processes. Keep an
    // explicit on-disk value even when it matches a custom-client default so
    // every process observes the same recording preference.
    if k == keys::OPTION_ALLOW_AUTO_RECORD_INCOMING || k == keys::OPTION_ALLOW_AUTO_RECORD_OUTGOING
    {
        return true;
    }
    if defaults.read().unwrap().get(k).map_or(false, |x| x == v) {
        return false;
    }
    true
}

#[inline]
pub fn is_incoming_only() -> bool {
    HARD_SETTINGS
        .read()
        .unwrap()
        .get("conn-type")
        .map_or(false, |x| x == ("incoming"))
}

#[inline]
pub fn is_outgoing_only() -> bool {
    HARD_SETTINGS
        .read()
        .unwrap()
        .get("conn-type")
        .map_or(false, |x| x == ("outgoing"))
}

#[inline]
fn is_some_hard_opton(name: &str) -> bool {
    HARD_SETTINGS
        .read()
        .unwrap()
        .get(name)
        .map_or(false, |x| x == ("Y"))
}

#[inline]
pub fn is_disable_tcp_listen() -> bool {
    is_some_hard_opton("disable-tcp-listen")
}

#[inline]
pub fn is_disable_settings() -> bool {
    is_some_hard_opton("disable-settings")
}

#[inline]
pub fn is_disable_ab() -> bool {
    is_some_hard_opton("disable-ab")
}

#[inline]
pub fn is_disable_account() -> bool {
    is_some_hard_opton("disable-account")
}

#[inline]
pub fn is_disable_installation() -> bool {
    is_some_hard_opton("disable-installation")
}

// This function must be kept the same as the one in flutter and sciter code.
// flutter: flutter/lib/common.dart -> option2bool()
// sciter: Does not have the function, but it should be kept the same.
pub fn option2bool(option: &str, value: &str) -> bool {
    if option.starts_with("enable-") {
        value != "N"
    } else if option.starts_with("allow-")
        || option == "stop-service"
        || option == keys::OPTION_DIRECT_SERVER
        || option == "force-always-relay"
    {
        value == "Y"
    } else {
        value != "N"
    }
}

/// Temporary MDesk password-only rollout (2026-09-12).
/// Remove this helper and its call sites once existing installations have migrated;
/// keep the regular `password` product default. Until then, MDesk startup resets
/// any subsequently selected click/both mode to password again. Passwords and the
/// verification method are deliberately unchanged.
fn migrate_password_approval_options(options: &mut HashMap<String, String>) -> bool {
    let key = keys::OPTION_APPROVE_MODE;
    if options.get(key).map(String::as_str) == Some("password") {
        return false;
    }
    options.insert(key.to_owned(), "password".to_owned());
    true
}

/// Apply the temporary migration after custom/product settings are initialized.
/// Keep this out of Config2::load: Mini has a separate certificate approval policy.
pub fn migrate_password_approval_for_rollout() {
    migrate_password_approval_options(&mut DEFAULT_SETTINGS.write().unwrap());
    {
        let mut overwrite = OVERWRITE_SETTINGS.write().unwrap();
        // Migrate an existing custom policy too, without making the setting fixed
        // for clients that did not already have an enforced approval policy.
        if overwrite.contains_key(keys::OPTION_APPROVE_MODE) {
            migrate_password_approval_options(&mut overwrite);
        }
    }
    let mut config = CONFIG2.write().unwrap();
    if migrate_password_approval_options(&mut config.options) {
        config.store();
    }
}

/// Product defaults merged into [`DEFAULT_SETTINGS`] when a key is not already set
/// (for example by custom client). Call after [`load_custom_client`] / `read_custom_client`.
pub fn apply_product_default_settings() {
    DEFAULT_SETTINGS
        .write()
        .unwrap()
        .entry(keys::OPTION_APPROVE_MODE.to_string())
        .or_insert_with(|| "password".to_string());
    DEFAULT_SETTINGS
        .write()
        .unwrap()
        .entry(keys::OPTION_ALLOW_AUTO_RECORD_INCOMING.to_string())
        .or_insert_with(|| "Y".to_string());
    DEFAULT_LOCAL_SETTINGS
        .write()
        .unwrap()
        .entry(keys::OPTION_ALLOW_AUTO_RECORD_OUTGOING.to_string())
        .or_insert_with(|| "N".to_string());
    DEFAULT_LOCAL_SETTINGS
        .write()
        .unwrap()
        .entry(keys::OPTION_RECORDING_NOTE_ON_END.to_string())
        .or_insert_with(|| "Y".to_string());
    DEFAULT_SETTINGS
        .write()
        .unwrap()
        .entry(keys::OPTION_ALLOW_REMOVE_WALLPAPER.to_string())
        .or_insert_with(|| "Y".to_string());
    DEFAULT_SETTINGS
        .write()
        .unwrap()
        .entry(keys::OPTION_ALLOW_FAST_RELAY_FALLBACK.to_string())
        .or_insert_with(|| "Y".to_string());
}

/// Persist recording preferences even when they currently match a custom
/// client's defaults. Remote-session and service processes reload these
/// values from disk and may not have received the same in-memory defaults.
pub fn persist_recording_options() {
    let incoming = Config::get_option(keys::OPTION_ALLOW_AUTO_RECORD_INCOMING);
    if !incoming.is_empty() {
        Config::set_option(keys::OPTION_ALLOW_AUTO_RECORD_INCOMING.to_owned(), incoming);
    }

    #[cfg(windows)]
    LocalConfig::update_and_store(|local| {
        // The UI and each new session run this startup hook. Commit the reset and
        // its marker together under the local profile lock so a later opt-in wins.
        const RESET_DONE: &str = "outgoing-recording-default-off-202611";
        if local.options.contains_key(RESET_DONE) {
            return false;
        }
        local.options.insert(keys::OPTION_ALLOW_AUTO_RECORD_OUTGOING.into(), "N".into());
        local.options.insert(RESET_DONE.into(), "Y".into());
        true
    });
    #[cfg(not(windows))]
    {
        let outgoing = LocalConfig::get_option(keys::OPTION_ALLOW_AUTO_RECORD_OUTGOING);
        if !outgoing.is_empty() {
            LocalConfig::set_option(keys::OPTION_ALLOW_AUTO_RECORD_OUTGOING.to_owned(), outgoing);
        }
    }
}

static REQUIRE_WEBSOCKET: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Require WS for this Mini process only, including when saved/custom settings
/// say N. Do not persist Y: an installed MDesk may share the same config files.
pub fn require_websocket_for_process() {
    REQUIRE_WEBSOCKET.store(true, std::sync::atomic::Ordering::Relaxed);
}

/// Mini requires WS; installed clients merely allow it as a fallback transport.
pub fn websocket_required_for_process() -> bool {
    REQUIRE_WEBSOCKET.load(std::sync::atomic::Ordering::Relaxed)
}

#[cfg(test)]
pub(crate) fn replace_websocket_requirement_for_test(required: bool) -> bool {
    REQUIRE_WEBSOCKET.swap(required, std::sync::atomic::Ordering::Relaxed)
}

pub fn relay_required(explicit_relay: bool) -> bool {
    explicit_relay || websocket_required_for_process() || Config::is_proxy()
}

pub fn use_ws() -> bool {
    if websocket_required_for_process() {
        return true;
    }
    let option = keys::OPTION_ALLOW_WEBSOCKET;
    option2bool(option, &Config::get_option(option))
}

pub fn allow_insecure_tls_fallback() -> bool {
    let option = keys::OPTION_ALLOW_INSECURE_TLS_FALLBACK;
    option2bool(option, &Config::get_option(option))
}

pub mod keys {
    pub const OPTION_VIEW_ONLY: &str = "view_only";
    pub const OPTION_SHOW_MONITORS_TOOLBAR: &str = "show_monitors_toolbar";
    pub const OPTION_COLLAPSE_TOOLBAR: &str = "collapse_toolbar";
    pub const OPTION_SHOW_REMOTE_CURSOR: &str = "show_remote_cursor";
    pub const OPTION_FOLLOW_REMOTE_CURSOR: &str = "follow_remote_cursor";
    pub const OPTION_FOLLOW_REMOTE_WINDOW: &str = "follow_remote_window";
    pub const OPTION_ZOOM_CURSOR: &str = "zoom-cursor";
    pub const OPTION_SHOW_QUALITY_MONITOR: &str = "show_quality_monitor";
    pub const OPTION_DISABLE_AUDIO: &str = "disable_audio";
    pub const OPTION_ENABLE_REMOTE_PRINTER: &str = "enable-remote-printer";
    pub const OPTION_ENABLE_FILE_COPY_PASTE: &str = "enable-file-copy-paste";
    pub const OPTION_DISABLE_CLIPBOARD: &str = "disable_clipboard";
    pub const OPTION_LOCK_AFTER_SESSION_END: &str = "lock_after_session_end";
    pub const OPTION_PRIVACY_MODE: &str = "privacy_mode";
    pub const OPTION_TOUCH_MODE: &str = "touch-mode";
    pub const OPTION_I444: &str = "i444";
    pub const OPTION_REVERSE_MOUSE_WHEEL: &str = "reverse_mouse_wheel";
    pub const OPTION_SWAP_LEFT_RIGHT_MOUSE: &str = "swap-left-right-mouse";
    pub const OPTION_DISPLAYS_AS_INDIVIDUAL_WINDOWS: &str = "displays_as_individual_windows";
    pub const OPTION_USE_ALL_MY_DISPLAYS_FOR_THE_REMOTE_SESSION: &str =
        "use_all_my_displays_for_the_remote_session";
    pub const OPTION_VIEW_STYLE: &str = "view_style";
    pub const OPTION_SCROLL_STYLE: &str = "scroll_style";
    pub const OPTION_EDGE_SCROLL_EDGE_THICKNESS: &str = "edge-scroll-edge-thickness";
    pub const OPTION_IMAGE_QUALITY: &str = "image_quality";
    pub const OPTION_CUSTOM_IMAGE_QUALITY: &str = "custom_image_quality";
    pub const OPTION_CUSTOM_FPS: &str = "custom-fps";
    pub const OPTION_CODEC_PREFERENCE: &str = "codec-preference";
    pub const OPTION_DESKTOP_REGION_UPDATES: &str = "desktop-region-updates";
    pub const OPTION_SYNC_INIT_CLIPBOARD: &str = "sync-init-clipboard";
    pub const OPTION_THEME: &str = "theme";
    pub const OPTION_LANGUAGE: &str = "lang";
    pub const OPTION_REMOTE_MENUBAR_DRAG_LEFT: &str = "remote-menubar-drag-left";
    pub const OPTION_REMOTE_MENUBAR_DRAG_RIGHT: &str = "remote-menubar-drag-right";
    pub const OPTION_HIDE_AB_TAGS_PANEL: &str = "hideAbTagsPanel";
    pub const OPTION_ENABLE_CONFIRM_CLOSING_TABS: &str = "enable-confirm-closing-tabs";
    pub const OPTION_ENABLE_OPEN_NEW_CONNECTIONS_IN_TABS: &str =
        "enable-open-new-connections-in-tabs";
    pub const OPTION_TEXTURE_RENDER: &str = "use-texture-render";
    pub const OPTION_ALLOW_D3D_RENDER: &str = "allow-d3d-render";
    pub const OPTION_ENABLE_CHECK_UPDATE: &str = "enable-check-update";
    pub const OPTION_ALLOW_AUTO_UPDATE: &str = "allow-auto-update";
    pub const OPTION_SYNC_AB_WITH_RECENT_SESSIONS: &str = "sync-ab-with-recent-sessions";
    pub const OPTION_SYNC_AB_TAGS: &str = "sync-ab-tags";
    pub const OPTION_FILTER_AB_BY_INTERSECTION: &str = "filter-ab-by-intersection";
    pub const OPTION_ACCESS_MODE: &str = "access-mode";
    pub const OPTION_ENABLE_KEYBOARD: &str = "enable-keyboard";
    pub const OPTION_ENABLE_CLIPBOARD: &str = "enable-clipboard";
    pub const OPTION_ENABLE_FILE_TRANSFER: &str = "enable-file-transfer";
    pub const OPTION_ENABLE_CAMERA: &str = "enable-camera";
    pub const OPTION_ENABLE_TERMINAL: &str = "enable-terminal";
    pub const OPTION_TERMINAL_PERSISTENT: &str = "terminal-persistent";
    pub const OPTION_ENABLE_AUDIO: &str = "enable-audio";
    pub const OPTION_ENABLE_TUNNEL: &str = "enable-tunnel";
    pub const OPTION_ENABLE_REMOTE_RESTART: &str = "enable-remote-restart";
    pub const OPTION_ENABLE_RECORD_SESSION: &str = "enable-record-session";
    pub const OPTION_ENABLE_BLOCK_INPUT: &str = "enable-block-input";
    pub const OPTION_ALLOW_REMOTE_CONFIG_MODIFICATION: &str = "allow-remote-config-modification";
    pub const OPTION_ALLOW_NUMERNIC_ONE_TIME_PASSWORD: &str = "allow-numeric-one-time-password";
    pub const OPTION_ENABLE_LAN_DISCOVERY: &str = "enable-lan-discovery";
    pub const OPTION_DIRECT_SERVER: &str = "direct-server";
    pub const OPTION_DIRECT_ACCESS_PORT: &str = "direct-access-port";
    pub const OPTION_WHITELIST: &str = "whitelist";
    pub const OPTION_ALLOW_AUTO_DISCONNECT: &str = "allow-auto-disconnect";
    pub const OPTION_AUTO_DISCONNECT_TIMEOUT: &str = "auto-disconnect-timeout";
    pub const OPTION_ALLOW_ONLY_CONN_WINDOW_OPEN: &str = "allow-only-conn-window-open";
    pub const OPTION_ALLOW_AUTO_RECORD_INCOMING: &str = "allow-auto-record-incoming";
    pub const OPTION_ALLOW_AUTO_RECORD_OUTGOING: &str = "allow-auto-record-outgoing";
    pub const OPTION_RECORDING_NOTE_ON_END: &str = "recording-note-on-end";
    pub const OPTION_VIDEO_SAVE_DIRECTORY: &str = "video-save-directory";
    pub const OPTION_ENABLE_ABR: &str = "enable-abr";
    pub const OPTION_ALLOW_REMOVE_WALLPAPER: &str = "allow-remove-wallpaper";
    pub const OPTION_ALLOW_FAST_RELAY_FALLBACK: &str = "allow-fast-relay-fallback";
    pub const OPTION_ALLOW_ALWAYS_SOFTWARE_RENDER: &str = "allow-always-software-render";
    pub const OPTION_ALLOW_LINUX_HEADLESS: &str = "allow-linux-headless";
    pub const OPTION_ENABLE_HWCODEC: &str = "enable-hwcodec";
    pub const OPTION_APPROVE_MODE: &str = "approve-mode";
    pub const OPTION_VERIFICATION_METHOD: &str = "verification-method";
    pub const OPTION_TEMPORARY_PASSWORD_LENGTH: &str = "temporary-password-length";
    pub const OPTION_CUSTOM_RENDEZVOUS_SERVER: &str = "custom-rendezvous-server";
    pub const OPTION_API_SERVER: &str = "api-server";
    pub const OPTION_KEY: &str = "key";
    pub const OPTION_ALLOW_WEBSOCKET: &str = "allow-websocket";
    pub const OPTION_PRESET_ADDRESS_BOOK_NAME: &str = "preset-address-book-name";
    pub const OPTION_PRESET_ADDRESS_BOOK_TAG: &str = "preset-address-book-tag";
    pub const OPTION_PRESET_ADDRESS_BOOK_ALIAS: &str = "preset-address-book-alias";
    pub const OPTION_PRESET_ADDRESS_BOOK_PASSWORD: &str = "preset-address-book-password";
    pub const OPTION_PRESET_ADDRESS_BOOK_NOTE: &str = "preset-address-book-note";
    pub const OPTION_PRESET_DEVICE_USERNAME: &str = "preset-device-username";
    pub const OPTION_PRESET_DEVICE_NAME: &str = "preset-device-name";
    pub const OPTION_PRESET_NOTE: &str = "preset-note";
    pub const OPTION_ENABLE_DIRECTX_CAPTURE: &str = "enable-directx-capture";
    pub const OPTION_ENABLE_ANDROID_SOFTWARE_ENCODING_HALF_SCALE: &str =
        "enable-android-software-encoding-half-scale";
    pub const OPTION_ENABLE_TRUSTED_DEVICES: &str = "enable-trusted-devices";
    pub const OPTION_AV1_TEST: &str = "av1-test";
    pub const OPTION_TRACKPAD_SPEED: &str = "trackpad-speed";
    pub const OPTION_REGISTER_DEVICE: &str = "register-device";
    pub const OPTION_RELAY_SERVER: &str = "relay-server";
    pub const OPTION_ICE_SERVERS: &str = "ice-servers";
    /// Maximum number of files allowed during a single file transfer request.
    ///
    /// Key: `file-transfer-max-files`.
    /// Unit: number of files (not bytes).
    ///
    /// Behaviour:
    /// - If set to a positive integer N, at most N files are allowed.
    /// - If set to 0, a safe built-in default is used (see DEFAULT_MAX_VALIDATED_FILES).
    /// - If unset, negative, or non-integer, no explicit limit is enforced for backward compatibility.
    pub const OPTION_FILE_TRANSFER_MAX_FILES: &str = "file-transfer-max-files";
    pub const OPTION_DISABLE_UDP: &str = "disable-udp";
    pub const OPTION_ALLOW_INSECURE_TLS_FALLBACK: &str = "allow-insecure-tls-fallback";
    pub const OPTION_SHOW_VIRTUAL_MOUSE: &str = "show-virtual-mouse";
    // joystick is the virtual mouse.
    // So `OPTION_SHOW_VIRTUAL_MOUSE` should also be set if `OPTION_SHOW_VIRTUAL_JOYSTICK` is set.
    pub const OPTION_SHOW_VIRTUAL_JOYSTICK: &str = "show-virtual-joystick";
    pub const OPTION_ENABLE_FLUTTER_HTTP_ON_RUST: &str = "enable-flutter-http-on-rust";
    pub const OPTION_ALLOW_ASK_FOR_NOTE: &str = "allow-ask-for-note";

    // built-in options
    pub const OPTION_DISPLAY_NAME: &str = "display-name";
    pub const OPTION_PRESET_DEVICE_GROUP_NAME: &str = "preset-device-group-name";
    pub const OPTION_PRESET_USERNAME: &str = "preset-user-name";
    pub const OPTION_PRESET_STRATEGY_NAME: &str = "preset-strategy-name";
    pub const OPTION_REMOVE_PRESET_PASSWORD_WARNING: &str = "remove-preset-password-warning";
    pub const OPTION_HIDE_SECURITY_SETTINGS: &str = "hide-security-settings";
    pub const OPTION_HIDE_NETWORK_SETTINGS: &str = "hide-network-settings";
    pub const OPTION_HIDE_SERVER_SETTINGS: &str = "hide-server-settings";
    pub const OPTION_HIDE_PROXY_SETTINGS: &str = "hide-proxy-settings";
    pub const OPTION_HIDE_REMOTE_PRINTER_SETTINGS: &str = "hide-remote-printer-settings";
    pub const OPTION_HIDE_WEBSOCKET_SETTINGS: &str = "hide-websocket-settings";

    // Connection punch-through options
    pub const OPTION_ENABLE_UDP_PUNCH: &str = "enable-udp-punch";
    pub const OPTION_ENABLE_IPV6_PUNCH: &str = "enable-ipv6-punch";
    pub const OPTION_HIDE_USERNAME_ON_CARD: &str = "hide-username-on-card";
    pub const OPTION_HIDE_HELP_CARDS: &str = "hide-help-cards";
    pub const OPTION_DEFAULT_CONNECT_PASSWORD: &str = "default-connect-password";
    pub const OPTION_HIDE_TRAY: &str = "hide-tray";
    pub const OPTION_ONE_WAY_CLIPBOARD_REDIRECTION: &str = "one-way-clipboard-redirection";
    pub const OPTION_ALLOW_LOGON_SCREEN_PASSWORD: &str = "allow-logon-screen-password";
    pub const OPTION_ALLOW_DEEP_LINK_PASSWORD: &str = "allow-deep-link-password";
    pub const OPTION_ALLOW_DEEP_LINK_SERVER_SETTINGS: &str = "allow-deep-link-server-settings";
    pub const OPTION_ONE_WAY_FILE_TRANSFER: &str = "one-way-file-transfer";
    pub const OPTION_ALLOW_HTTPS_21114: &str = "allow-https-21114";
    pub const OPTION_ALLOW_HOSTNAME_AS_ID: &str = "allow-hostname-as-id";
    pub const OPTION_HIDE_POWERED_BY_ME: &str = "hide-powered-by-me";
    pub const OPTION_MAIN_WINDOW_ALWAYS_ON_TOP: &str = "main-window-always-on-top";

    // flutter local options
    pub const OPTION_FLUTTER_REMOTE_MENUBAR_STATE: &str = "remoteMenubarState";
    pub const OPTION_FLUTTER_PEER_SORTING: &str = "peer-sorting";
    pub const OPTION_FLUTTER_PEER_TAB_INDEX: &str = "peer-tab-index";
    pub const OPTION_FLUTTER_PEER_TAB_ORDER: &str = "peer-tab-order";
    pub const OPTION_FLUTTER_PEER_TAB_VISIBLE: &str = "peer-tab-visible";
    pub const OPTION_FLUTTER_PEER_CARD_UI_TYLE: &str = "peer-card-ui-type";
    pub const OPTION_FLUTTER_CURRENT_AB_NAME: &str = "current-ab-name";
    pub const OPTION_ALLOW_REMOTE_CM_MODIFICATION: &str = "allow-remote-cm-modification";

    pub const OPTION_PRINTER_INCOMING_JOB_ACTION: &str = "printer-incomming-job-action";
    pub const OPTION_PRINTER_ALLOW_AUTO_PRINT: &str = "allow-printer-auto-print";
    pub const OPTION_PRINTER_SELECTED_NAME: &str = "printer-selected-name";

    // android floating window options
    pub const OPTION_DISABLE_FLOATING_WINDOW: &str = "disable-floating-window";
    pub const OPTION_FLOATING_WINDOW_SIZE: &str = "floating-window-size";
    pub const OPTION_FLOATING_WINDOW_UNTOUCHABLE: &str = "floating-window-untouchable";
    pub const OPTION_FLOATING_WINDOW_TRANSPARENCY: &str = "floating-window-transparency";
    pub const OPTION_FLOATING_WINDOW_SVG: &str = "floating-window-svg";

    // android keep screen on
    pub const OPTION_KEEP_SCREEN_ON: &str = "keep-screen-on";

    pub const OPTION_DISABLE_GROUP_PANEL: &str = "disable-group-panel";
    pub const OPTION_DISABLE_DISCOVERY_PANEL: &str = "disable-discovery-panel";
    pub const OPTION_PRE_ELEVATE_SERVICE: &str = "pre-elevate-service";

    // proxy settings
    // The following options are not real keys, they are just used for custom client advanced settings.
    // The real keys are in Config2::socks.
    pub const OPTION_PROXY_URL: &str = "proxy-url";
    pub const OPTION_PROXY_USERNAME: &str = "proxy-username";
    pub const OPTION_PROXY_PASSWORD: &str = "proxy-password";

    // DEFAULT_DISPLAY_SETTINGS, OVERWRITE_DISPLAY_SETTINGS
    pub const KEYS_DISPLAY_SETTINGS: &[&str] = &[
        OPTION_VIEW_ONLY,
        OPTION_SHOW_MONITORS_TOOLBAR,
        OPTION_COLLAPSE_TOOLBAR,
        OPTION_SHOW_REMOTE_CURSOR,
        OPTION_FOLLOW_REMOTE_CURSOR,
        OPTION_FOLLOW_REMOTE_WINDOW,
        OPTION_ZOOM_CURSOR,
        OPTION_SHOW_QUALITY_MONITOR,
        OPTION_DISABLE_AUDIO,
        OPTION_ENABLE_FILE_COPY_PASTE,
        OPTION_DISABLE_CLIPBOARD,
        OPTION_LOCK_AFTER_SESSION_END,
        OPTION_PRIVACY_MODE,
        OPTION_TOUCH_MODE,
        OPTION_I444,
        OPTION_REVERSE_MOUSE_WHEEL,
        OPTION_SWAP_LEFT_RIGHT_MOUSE,
        OPTION_DISPLAYS_AS_INDIVIDUAL_WINDOWS,
        OPTION_USE_ALL_MY_DISPLAYS_FOR_THE_REMOTE_SESSION,
        OPTION_VIEW_STYLE,
        OPTION_TERMINAL_PERSISTENT,
        OPTION_SCROLL_STYLE,
        OPTION_EDGE_SCROLL_EDGE_THICKNESS,
        OPTION_IMAGE_QUALITY,
        OPTION_CUSTOM_IMAGE_QUALITY,
        OPTION_CUSTOM_FPS,
        OPTION_CODEC_PREFERENCE,
        OPTION_SYNC_INIT_CLIPBOARD,
        OPTION_TRACKPAD_SPEED,
    ];
    // DEFAULT_LOCAL_SETTINGS, OVERWRITE_LOCAL_SETTINGS
    pub const KEYS_LOCAL_SETTINGS: &[&str] = &[
        OPTION_THEME,
        OPTION_LANGUAGE,
        OPTION_ENABLE_CONFIRM_CLOSING_TABS,
        OPTION_ENABLE_OPEN_NEW_CONNECTIONS_IN_TABS,
        OPTION_TEXTURE_RENDER,
        OPTION_ALLOW_D3D_RENDER,
        OPTION_SYNC_AB_WITH_RECENT_SESSIONS,
        OPTION_SYNC_AB_TAGS,
        OPTION_FILTER_AB_BY_INTERSECTION,
        OPTION_REMOTE_MENUBAR_DRAG_LEFT,
        OPTION_REMOTE_MENUBAR_DRAG_RIGHT,
        OPTION_HIDE_AB_TAGS_PANEL,
        OPTION_FLUTTER_REMOTE_MENUBAR_STATE,
        OPTION_FLUTTER_PEER_SORTING,
        OPTION_FLUTTER_PEER_TAB_INDEX,
        OPTION_FLUTTER_PEER_TAB_ORDER,
        OPTION_FLUTTER_PEER_TAB_VISIBLE,
        OPTION_FLUTTER_PEER_CARD_UI_TYLE,
        OPTION_FLUTTER_CURRENT_AB_NAME,
        OPTION_DISABLE_FLOATING_WINDOW,
        OPTION_FLOATING_WINDOW_SIZE,
        OPTION_FLOATING_WINDOW_UNTOUCHABLE,
        OPTION_FLOATING_WINDOW_TRANSPARENCY,
        OPTION_FLOATING_WINDOW_SVG,
        OPTION_KEEP_SCREEN_ON,
        OPTION_DISABLE_GROUP_PANEL,
        OPTION_DISABLE_DISCOVERY_PANEL,
        OPTION_PRE_ELEVATE_SERVICE,
        OPTION_ALLOW_REMOTE_CM_MODIFICATION,
        OPTION_ALLOW_AUTO_RECORD_OUTGOING,
        OPTION_RECORDING_NOTE_ON_END,
        OPTION_VIDEO_SAVE_DIRECTORY,
        OPTION_ENABLE_UDP_PUNCH,
        OPTION_ENABLE_IPV6_PUNCH,
        OPTION_TOUCH_MODE,
        OPTION_SHOW_VIRTUAL_MOUSE,
        OPTION_SHOW_VIRTUAL_JOYSTICK,
        OPTION_ENABLE_FLUTTER_HTTP_ON_RUST,
        OPTION_ALLOW_ASK_FOR_NOTE,
    ];
    // DEFAULT_SETTINGS, OVERWRITE_SETTINGS
    pub const KEYS_SETTINGS: &[&str] = &[
        OPTION_ACCESS_MODE,
        OPTION_ENABLE_KEYBOARD,
        OPTION_ENABLE_CLIPBOARD,
        OPTION_ENABLE_FILE_TRANSFER,
        OPTION_ENABLE_CAMERA,
        OPTION_ENABLE_TERMINAL,
        OPTION_ENABLE_REMOTE_PRINTER,
        OPTION_ENABLE_AUDIO,
        OPTION_ENABLE_TUNNEL,
        OPTION_ENABLE_REMOTE_RESTART,
        OPTION_ENABLE_RECORD_SESSION,
        OPTION_ENABLE_BLOCK_INPUT,
        OPTION_ALLOW_REMOTE_CONFIG_MODIFICATION,
        OPTION_ALLOW_NUMERNIC_ONE_TIME_PASSWORD,
        OPTION_ENABLE_LAN_DISCOVERY,
        OPTION_DIRECT_SERVER,
        OPTION_DIRECT_ACCESS_PORT,
        OPTION_WHITELIST,
        OPTION_ALLOW_AUTO_DISCONNECT,
        OPTION_AUTO_DISCONNECT_TIMEOUT,
        OPTION_ALLOW_ONLY_CONN_WINDOW_OPEN,
        OPTION_ALLOW_AUTO_RECORD_INCOMING,
        OPTION_ENABLE_ABR,
        OPTION_ALLOW_REMOVE_WALLPAPER,
        OPTION_ALLOW_FAST_RELAY_FALLBACK,
        OPTION_ALLOW_ALWAYS_SOFTWARE_RENDER,
        OPTION_ALLOW_LINUX_HEADLESS,
        OPTION_ENABLE_HWCODEC,
        OPTION_APPROVE_MODE,
        OPTION_VERIFICATION_METHOD,
        OPTION_TEMPORARY_PASSWORD_LENGTH,
        OPTION_PROXY_URL,
        OPTION_PROXY_USERNAME,
        OPTION_PROXY_PASSWORD,
        OPTION_CUSTOM_RENDEZVOUS_SERVER,
        OPTION_API_SERVER,
        OPTION_KEY,
        OPTION_ALLOW_WEBSOCKET,
        OPTION_PRESET_ADDRESS_BOOK_NAME,
        OPTION_PRESET_ADDRESS_BOOK_TAG,
        OPTION_PRESET_ADDRESS_BOOK_ALIAS,
        OPTION_PRESET_ADDRESS_BOOK_PASSWORD,
        OPTION_PRESET_ADDRESS_BOOK_NOTE,
        OPTION_PRESET_DEVICE_USERNAME,
        OPTION_PRESET_DEVICE_NAME,
        OPTION_PRESET_NOTE,
        OPTION_ENABLE_DIRECTX_CAPTURE,
        OPTION_ENABLE_ANDROID_SOFTWARE_ENCODING_HALF_SCALE,
        OPTION_ENABLE_TRUSTED_DEVICES,
        OPTION_RELAY_SERVER,
        OPTION_ICE_SERVERS,
        OPTION_DISABLE_UDP,
        OPTION_ALLOW_INSECURE_TLS_FALLBACK,
    ];

    // BUILDIN_SETTINGS
    pub const KEYS_BUILDIN_SETTINGS: &[&str] = &[
        OPTION_DISPLAY_NAME,
        OPTION_PRESET_DEVICE_GROUP_NAME,
        OPTION_PRESET_USERNAME,
        OPTION_PRESET_STRATEGY_NAME,
        OPTION_REMOVE_PRESET_PASSWORD_WARNING,
        OPTION_HIDE_SECURITY_SETTINGS,
        OPTION_HIDE_NETWORK_SETTINGS,
        OPTION_HIDE_SERVER_SETTINGS,
        OPTION_HIDE_PROXY_SETTINGS,
        OPTION_HIDE_REMOTE_PRINTER_SETTINGS,
        OPTION_HIDE_WEBSOCKET_SETTINGS,
        OPTION_HIDE_USERNAME_ON_CARD,
        OPTION_HIDE_HELP_CARDS,
        OPTION_DEFAULT_CONNECT_PASSWORD,
        OPTION_HIDE_TRAY,
        OPTION_ONE_WAY_CLIPBOARD_REDIRECTION,
        OPTION_ALLOW_LOGON_SCREEN_PASSWORD,
        OPTION_ALLOW_DEEP_LINK_PASSWORD,
        OPTION_ALLOW_DEEP_LINK_SERVER_SETTINGS,
        OPTION_ONE_WAY_FILE_TRANSFER,
        OPTION_ALLOW_HTTPS_21114,
        OPTION_ALLOW_HOSTNAME_AS_ID,
        OPTION_REGISTER_DEVICE,
        OPTION_HIDE_POWERED_BY_ME,
        OPTION_MAIN_WINDOW_ALWAYS_ON_TOP,
        OPTION_FILE_TRANSFER_MAX_FILES,
    ];
}

pub fn common_load<
    T: serde::Serialize + serde::de::DeserializeOwned + Default + std::fmt::Debug,
>(
    suffix: &str,
) -> T {
    Config::load_::<T>(suffix)
}

pub fn common_store<T: serde::Serialize>(config: &T, suffix: &str) {
    Config::store_(config, suffix);
}

#[derive(Debug, Default, Serialize, Deserialize, Clone)]
pub struct Status {
    #[serde(default, deserialize_with = "deserialize_hashmap_string_string")]
    values: HashMap<String, String>,
}

impl Status {
    fn load() -> Status {
        Config::load_::<Status>("_status")
    }

    fn store(&self) {
        Config::store_(self, "_status");
    }

    pub fn get(k: &str) -> String {
        STATUS
            .read()
            .unwrap()
            .values
            .get(k)
            .cloned()
            .unwrap_or_default()
    }

    pub fn set(k: &str, v: String) {
        if Self::get(k) == v {
            return;
        }

        let mut st = STATUS.write().unwrap();
        st.values.insert(k.to_owned(), v);
        st.store();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(windows)]
    fn mini_profile_preserves_installed_identity_and_settings() {
        // The profile choice is process-wide. Exercise it alone in a fresh test
        // process so other credential tests retain their ordinary test profile.
        const CHILD: &str = "MDESK_MINI_PROFILE_TEST_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "config::tests::mini_profile_preserves_installed_identity_and_settings", "--nocapture"])
                .env(CHILD, "1").output().unwrap();
            assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
            return;
        }
        crate::tcp::init_sodium().unwrap();
        let (pk, sk) = sign::gen_keypair();
        let installed = Config { id: "12345678".into(), password: "synthetic installed password".into(),
            salt: "existing salt".into(), key_pair: (sk.0.to_vec(), pk.0.to_vec()), ..Default::default() };
        installed.try_store_password(true).unwrap();
        let installed_file = Config::file();
        let installed_bytes = fs::read(&installed_file).unwrap();
        let installed_pipe = Config::ipc_path("");
        let settings = Config2 { options: HashMap::from([("approve-mode".into(), "password".into())]), ..Default::default() };
        settings.store();
        let installed_settings = Config2::file();
        let settings_bytes = fs::read(&installed_settings).unwrap();

        let identity = Config::read_host_identity(&installed_file).unwrap();
        assert_eq!(identity.id, installed.id);
        let ipc_encoded: Config = toml::from_str(std::str::from_utf8(&installed_bytes).unwrap()).unwrap();
        assert!(ipc_encoded.id.is_empty());
        let decoded = ipc_encoded.resolve_running_host_identity(&installed_file).unwrap();
        assert_eq!(decoded.id, installed.id);
        assert_eq!(decoded.key_pair, installed.key_pair);
        let partial = Config { id: installed.id.clone(), ..Default::default() };
        let partial_file = installed_file.with_extension("partial");
        fs::write(&partial_file, toml::to_string(&partial).unwrap()).unwrap();
        assert!(Config::read_host_identity(&partial_file).is_err());
        let recovered = partial.clone().resolve_running_host_identity(&installed_file).unwrap();
        assert_eq!(recovered.key_pair, installed.key_pair);
        let missing_file = installed_file.with_extension("missing");
        assert!(partial.resolve_running_host_identity(&missing_file).is_none());
        assert!(Config::default().resolve_running_host_identity(&installed_file).is_none());
        let mismatched = Config { id: "another-host".into(), ..Default::default() };
        assert!(mismatched.resolve_running_host_identity(&installed_file).is_none());
        let mismatched_key = Config { id: installed.id.clone(), key_pair: (vec![], vec![0; 32]), ..Default::default() };
        assert!(mismatched_key.resolve_running_host_identity(&installed_file).is_none());
        let short_key = Config { id: installed.id.clone(), key_pair: (vec![0; 63], vec![0; 32]), ..Default::default() };
        assert!(!short_key.has_complete_host_identity());
        enable_mini_profile();
        assert_ne!(Config::file(), installed_file);
        assert_ne!(Config::ipc_path(""), installed_pipe);
        assert!(Config::ipc_path("_cm").contains("MDeskMini"));
        Config::adopt_mini_host_identity(identity).unwrap();
        assert_eq!(Config::get_id(), installed.id);
        assert_eq!(Config::get_key_pair(), installed.key_pair);
        assert!(Config::get_permanent_password().is_empty());
        Config::set_permanent_password("synthetic Mini password");
        Config::set_option("approve-mode".into(), "click".into());
        assert_eq!(fs::read(&installed_file).unwrap(), installed_bytes);
        assert_eq!(fs::read(&installed_settings).unwrap(), settings_bytes);
        let mini_before = fs::read(Config::file()).unwrap();
        assert!(Config::adopt_mini_host_identity(Config::default()).is_err());
        assert_eq!(fs::read(Config::file()).unwrap(), mini_before);
        let session = Config::new_mini_session_identity();
        assert!(session.has_complete_host_identity());
        assert_ne!(session.id, installed.id);
        assert_ne!(session.key_pair, installed.key_pair);
        Config::adopt_mini_host_identity(session.clone()).unwrap();
        assert_eq!(Config::get_id(), session.id);
        assert_eq!(Config::get_key_pair(), session.key_pair);
        assert_eq!(fs::read(&installed_file).unwrap(), installed_bytes);
        assert_eq!(fs::read(&installed_settings).unwrap(), settings_bytes);
    }

    #[test]
    #[cfg(windows)]
    fn credential_migration_recovers_after_locked_files_and_stale_processes() {
        use crate::credentials;
        use std::{fs, os::windows::fs::OpenOptionsExt};
        // All paths resolve under TEST_CONFIG_ROOT, never the installed profile.
        let original = CONFIG.read().unwrap().clone();
        let mut old = original.clone();
        old.password = "synthetic old password".into();
        old.salt = "salt01".into();
        old.try_store_password(true).unwrap();
        *CONFIG.write().unwrap() = old.clone();
        let before = fs::read(Config::file()).unwrap();
        let held = fs::OpenOptions::new().read(true).share_mode(1).open(Config::file()).unwrap();
        assert!(Config::migrate_permanent_password().is_err());
        assert_eq!(fs::read(Config::file()).unwrap(), before);
        assert_eq!(Config::get_permanent_password(), old.password);
        assert_eq!(Config::get_salt(), "salt01");
        drop(held);
        assert!(Config::migrate_permanent_password().unwrap());
        let migrated = Config::get_permanent_password();
        assert!(credentials::is_record(&migrated));
        assert!(credentials::verify_password(&migrated, old.password.as_bytes()));
        assert_eq!(Config::get_salt(), "salt01");
        // Simulate an old in-memory snapshot writing an unrelated setting.
        old.try_store().unwrap();
        assert_eq!(Config::load().password, migrated);
        *CONFIG.write().unwrap() = old.clone();
        assert!(!Config::migrate_permanent_password().unwrap());
        assert_eq!(Config::get_permanent_password(), migrated);
        Config::try_set_permanent_password(&old.password).unwrap();
        assert_eq!(Config::get_permanent_password(), migrated);
        let held = fs::OpenOptions::new().read(true).share_mode(1).open(Config::file()).unwrap();
        assert!(Config::try_set_permanent_password("new test password").is_err());
        assert_eq!(Config::get_permanent_password(), migrated);
        drop(held);
        Config::try_set_permanent_password("new test password").unwrap();
        assert_eq!(Config::get_salt(), "salt01");
        assert!(!credentials::verify_password(&Config::get_permanent_password(), old.password.as_bytes()));
        let mut cleared = Config::get();
        cleared.password.clear();
        assert!(Config::set(cleared));
        assert!(CONFIG.read().unwrap().password.is_empty());
        assert!(Config::load().password.is_empty());
        let mut damaged = old.clone();
        damaged.password = "00broken".into();
        let damaged_bytes = toml::to_string_pretty(&damaged).unwrap();
        fs::write(Config::file(), &damaged_bytes).unwrap();
        assert!(Config::migrate_permanent_password().is_err());
        assert_eq!(fs::read_to_string(Config::file()).unwrap(), damaged_bytes);
        old.try_store().unwrap();
        let still_damaged: Config = confy::load_path(Config::file()).unwrap();
        assert_eq!(still_damaged.password, "00broken");
        old.try_store_password(true).unwrap();

        let local_path = Config::file_("_local");
        let original_local = LOCAL_CONFIG.read().unwrap().clone();
        let json = r#"[{"id":"operator","connectionPassword":"synthetic password"}]"#;
        let mut local = original_local.clone();
        local.options.insert("registered_remote_users".into(), json.into());
        local.store().unwrap();
        *LOCAL_CONFIG.write().unwrap() = local;
        let updated = credentials::migrate_registered(json, "salt01").unwrap();
        let before = fs::read(&local_path).unwrap();
        let held = fs::OpenOptions::new().read(true).share_mode(1).open(&local_path).unwrap();
        assert!(LocalConfig::commit_registered_users(json, &updated).is_err());
        assert_eq!(fs::read(&local_path).unwrap(), before);
        assert_eq!(LocalConfig::get_option("registered_remote_users"), json);
        drop(held);
        LocalConfig::commit_registered_users(json, &updated).unwrap();
        assert!(LocalConfig::commit_registered_users(json, "[]").is_err());
        LocalConfig::set_option("synthetic-option".into(), "keep".into());
        assert_eq!(LocalConfig::get_option_from_file("registered_remote_users"), updated);
        // A corrupt config must not be replaced with defaults on an unrelated write.
        fs::write(&local_path, b"not valid toml [").unwrap();
        LocalConfig::set_option("synthetic-option".into(), "changed".into());
        assert_eq!(fs::read(&local_path).unwrap(), b"not valid toml [");
        assert!(LocalConfig::commit_registered_users("", "[]").is_err());
        original_local.store().unwrap();
        *LOCAL_CONFIG.write().unwrap() = original_local;
        original.try_store_password(true).unwrap();
        *CONFIG.write().unwrap() = original;
    }

    #[test]
    fn test_config_paths_are_isolated() {
        assert!(TEST_CONFIG_ROOT.is_absolute());
        for path in [
            Config::file(),
            Config2::file(),
            Config::file_("_local"),
            Config::file_("_default"),
            Config::path("peers/test-peer.toml"),
        ] {
            assert!(path.starts_with(TEST_CONFIG_ROOT.as_path()), "{:?}", path);
        }
    }

    #[test]
    fn test_password_approval_rollout_migration() {
        for previous in [
            None,
            Some(""),
            Some("click"),
            Some("password-click"),
            Some("both"),
            Some("password"),
            Some("unknown"),
        ] {
            let mut options = HashMap::from([
                (
                    "verification-method".to_owned(),
                    "use-permanent-password".to_owned(),
                ),
                ("unrelated-option".to_owned(), "keep-me".to_owned()),
            ]);
            if let Some(value) = previous {
                options.insert(keys::OPTION_APPROVE_MODE.to_owned(), value.to_owned());
            }
            assert_eq!(
                migrate_password_approval_options(&mut options),
                previous != Some("password"),
            );
            assert_eq!(options[keys::OPTION_APPROVE_MODE], "password");
            assert_eq!(options["verification-method"], "use-permanent-password");
            assert_eq!(options["unrelated-option"], "keep-me");
            assert_eq!(options.len(), 3);
            // Repeated UI/service initialization must not rewrite unchanged settings.
            assert!(!migrate_password_approval_options(&mut options));
            let serialized = toml::to_string(&options).unwrap();
            let mut reloaded: HashMap<String, String> = toml::from_str(&serialized).unwrap();
            assert!(!migrate_password_approval_options(&mut reloaded));
        }
    }

    #[test]
    fn test_serialize() {
        let cfg: Config = Default::default();
        let res = toml::to_string_pretty(&cfg);
        assert!(res.is_ok());
        let cfg: PeerConfig = Default::default();
        let res = toml::to_string_pretty(&cfg);
        assert!(res.is_ok());
    }

    #[test]
    fn test_recording_options_are_saved_when_matching_defaults() {
        let overwrite = RwLock::new(HashMap::new());
        let defaults = RwLock::new(HashMap::from([
            (
                keys::OPTION_ALLOW_AUTO_RECORD_INCOMING.to_owned(),
                "Y".to_owned(),
            ),
            (
                keys::OPTION_ALLOW_AUTO_RECORD_OUTGOING.to_owned(),
                "Y".to_owned(),
            ),
        ]));

        assert!(is_option_can_save(
            &overwrite,
            keys::OPTION_ALLOW_AUTO_RECORD_INCOMING,
            &defaults,
            "Y",
        ));
        assert!(is_option_can_save(
            &overwrite,
            keys::OPTION_ALLOW_AUTO_RECORD_OUTGOING,
            &defaults,
            "Y",
        ));
    }

    #[test]
    fn test_overwrite_settings() {
        // Exercise the actual startup migration/store path in an isolated profile;
        // the migration must never touch the developer's installed MDesk config.
        let original_app_name = APP_NAME.read().unwrap().clone();
        *APP_NAME.write().unwrap() = format!("MDesk-approval-test-{}", uuid::Uuid::new_v4());
        let mut legacy = Config2::default();
        legacy
            .options
            .insert(keys::OPTION_APPROVE_MODE.to_owned(), "click".to_owned());
        legacy.options.insert(
            "verification-method".to_owned(),
            "use-permanent-password".to_owned(),
        );
        legacy.store();
        *CONFIG2.write().unwrap() = Config2::load();
        apply_product_default_settings();
        migrate_password_approval_for_rollout();
        let loaded = Config2::get();
        assert_eq!(loaded.options[keys::OPTION_APPROVE_MODE], "password");
        assert_eq!(
            loaded.options["verification-method"],
            "use-permanent-password"
        );
        let persisted: Config2 = Config::load_("2");
        assert_eq!(persisted, loaded);
        DEFAULT_SETTINGS.write().unwrap().clear();
        DEFAULT_LOCAL_SETTINGS.write().unwrap().clear();

        DEFAULT_SETTINGS
            .write()
            .unwrap()
            .insert("b".to_string(), "a".to_string());
        DEFAULT_SETTINGS
            .write()
            .unwrap()
            .insert("c".to_string(), "a".to_string());
        CONFIG2
            .write()
            .unwrap()
            .options
            .insert("a".to_string(), "b".to_string());
        CONFIG2
            .write()
            .unwrap()
            .options
            .insert("b".to_string(), "b".to_string());
        OVERWRITE_SETTINGS
            .write()
            .unwrap()
            .insert("b".to_string(), "c".to_string());
        OVERWRITE_SETTINGS
            .write()
            .unwrap()
            .insert("c".to_string(), "f".to_string());
        OVERWRITE_SETTINGS
            .write()
            .unwrap()
            .insert("d".to_string(), "c".to_string());
        let mut res: HashMap<String, String> = Default::default();
        res.insert("b".to_owned(), "c".to_string());
        res.insert("d".to_owned(), "c".to_string());
        res.insert("c".to_owned(), "a".to_string());
        Config::purify_options(&mut res);
        assert!(res.len() == 0);
        res.insert("b".to_owned(), "c".to_string());
        res.insert("d".to_owned(), "c".to_string());
        res.insert("c".to_owned(), "a".to_string());
        res.insert("f".to_owned(), "a".to_string());
        Config::purify_options(&mut res);
        assert!(res.len() == 1);
        res.insert("b".to_owned(), "c".to_string());
        res.insert("d".to_owned(), "c".to_string());
        res.insert("c".to_owned(), "a".to_string());
        res.insert("f".to_owned(), "a".to_string());
        res.insert("e".to_owned(), "d".to_string());
        Config::purify_options(&mut res);
        assert!(res.len() == 2);
        res.insert("b".to_owned(), "c".to_string());
        res.insert("d".to_owned(), "c".to_string());
        res.insert("c".to_owned(), "a".to_string());
        res.insert("f".to_owned(), "a".to_string());
        res.insert("c".to_owned(), "d".to_string());
        res.insert("d".to_owned(), "cc".to_string());
        Config::purify_options(&mut res);
        DEFAULT_SETTINGS
            .write()
            .unwrap()
            .insert("f".to_string(), "c".to_string());
        Config::purify_options(&mut res);
        assert!(res.len() == 2);
        DEFAULT_SETTINGS
            .write()
            .unwrap()
            .insert("f".to_string(), "a".to_string());
        Config::purify_options(&mut res);
        assert!(res.len() == 1);
        let res = Config::get_options();
        assert!(res["a"] == "b");
        assert!(res["c"] == "f");
        assert!(res["b"] == "c");
        assert!(res["d"] == "c");
        assert!(Config::get_option("a") == "b");
        assert!(Config::get_option("c") == "f");
        assert!(Config::get_option("b") == "c");
        assert!(Config::get_option("d") == "c");
        DEFAULT_SETTINGS.write().unwrap().clear();
        OVERWRITE_SETTINGS.write().unwrap().clear();
        CONFIG2.write().unwrap().options.clear();

        DEFAULT_LOCAL_SETTINGS
            .write()
            .unwrap()
            .insert("b".to_string(), "a".to_string());
        DEFAULT_LOCAL_SETTINGS
            .write()
            .unwrap()
            .insert("c".to_string(), "a".to_string());
        LOCAL_CONFIG
            .write()
            .unwrap()
            .options
            .insert("a".to_string(), "b".to_string());
        LOCAL_CONFIG
            .write()
            .unwrap()
            .options
            .insert("b".to_string(), "b".to_string());
        OVERWRITE_LOCAL_SETTINGS
            .write()
            .unwrap()
            .insert("b".to_string(), "c".to_string());
        OVERWRITE_LOCAL_SETTINGS
            .write()
            .unwrap()
            .insert("d".to_string(), "c".to_string());
        assert!(LocalConfig::get_option("a") == "b");
        assert!(LocalConfig::get_option("c") == "a");
        assert!(LocalConfig::get_option("b") == "c");
        assert!(LocalConfig::get_option("d") == "c");
        DEFAULT_LOCAL_SETTINGS.write().unwrap().clear();
        OVERWRITE_LOCAL_SETTINGS.write().unwrap().clear();
        LOCAL_CONFIG.write().unwrap().options.clear();

        DEFAULT_DISPLAY_SETTINGS
            .write()
            .unwrap()
            .insert("b".to_string(), "a".to_string());
        DEFAULT_DISPLAY_SETTINGS
            .write()
            .unwrap()
            .insert("c".to_string(), "a".to_string());
        USER_DEFAULT_CONFIG
            .write()
            .unwrap()
            .0
            .options
            .insert("a".to_string(), "b".to_string());
        USER_DEFAULT_CONFIG
            .write()
            .unwrap()
            .0
            .options
            .insert("b".to_string(), "b".to_string());
        OVERWRITE_DISPLAY_SETTINGS
            .write()
            .unwrap()
            .insert("b".to_string(), "c".to_string());
        OVERWRITE_DISPLAY_SETTINGS
            .write()
            .unwrap()
            .insert("d".to_string(), "c".to_string());
        assert!(UserDefaultConfig::read("a") == "b");
        assert!(UserDefaultConfig::read("c") == "a");
        assert!(UserDefaultConfig::read("b") == "c");
        assert!(UserDefaultConfig::read("d") == "c");
        DEFAULT_DISPLAY_SETTINGS.write().unwrap().clear();
        OVERWRITE_DISPLAY_SETTINGS.write().unwrap().clear();
        LOCAL_CONFIG.write().unwrap().options.clear();

        // Exercise product approval defaults in this existing global-state test.
        use crate::password_security::{self, ApproveMode};
        let key = keys::OPTION_APPROVE_MODE;
        apply_product_default_settings();
        assert_eq!(Config::get_option(key), "password");
        assert_eq!(Config::get_options().get(key).unwrap(), "password");
        assert_eq!(password_security::approve_mode(), ApproveMode::Password);

        for (value, expected) in [
            ("password", ApproveMode::Password),
            ("click", ApproveMode::Click),
            ("password-click", ApproveMode::Both),
            ("both", ApproveMode::Both),
        ] {
            CONFIG2
                .write()
                .unwrap()
                .options
                .insert(key.to_owned(), value.to_owned());
            assert_eq!(Config::get_option(key), value);
            assert_eq!(password_security::approve_mode(), expected);
        }
        assert!(is_option_can_save(
            &OVERWRITE_SETTINGS,
            key,
            &DEFAULT_SETTINGS,
            "password-click",
        ));

        OVERWRITE_SETTINGS
            .write()
            .unwrap()
            .insert(key.to_owned(), "click".to_owned());
        assert_eq!(Config::get_option(key), "click");
        apply_product_default_settings();
        migrate_password_approval_for_rollout();
        assert_eq!(Config::get_option(key), "password");
        assert_eq!(password_security::approve_mode(), ApproveMode::Password);
        OVERWRITE_SETTINGS.write().unwrap().clear();
        CONFIG2.write().unwrap().options.clear();

        DEFAULT_SETTINGS
            .write()
            .unwrap()
            .insert(key.to_owned(), "password-click".to_owned());
        apply_product_default_settings();
        migrate_password_approval_for_rollout();
        assert_eq!(Config::get_option(key), "password");
        DEFAULT_SETTINGS.write().unwrap().clear();
        DEFAULT_LOCAL_SETTINGS.write().unwrap().clear();
        std::fs::remove_file(Config2::file()).unwrap();
        *APP_NAME.write().unwrap() = original_app_name;
    }

    #[test]
    fn test_config_deserialize() {
        let wrong_type_str = r#"
        id = true
        enc_id = []
        password = 1
        salt = "123456"
        key_pair = {}
        key_confirmed = "1"
        keys_confirmed = 1
        "#;
        let cfg = toml::from_str::<Config>(wrong_type_str);
        assert_eq!(
            cfg,
            Ok(Config {
                salt: "123456".to_string(),
                ..Default::default()
            })
        );

        let wrong_field_str = r#"
        hello = "world"
        key_confirmed = true
        "#;
        let cfg = toml::from_str::<Config>(wrong_field_str);
        assert_eq!(
            cfg,
            Ok(Config {
                key_confirmed: true,
                ..Default::default()
            })
        );
    }

    #[test]
    fn test_peer_config_deserialize() {
        let default_peer_config = toml::from_str::<PeerConfig>("").unwrap();
        // test custom_resolution
        {
            let wrong_type_str = r#"
            view_style = "adaptive"
            scroll_style = "scrollbar"
            custom_resolutions = true
            "#;
            let mut cfg_to_compare = default_peer_config.clone();
            cfg_to_compare.view_style = "adaptive".to_string();
            cfg_to_compare.scroll_style = "scrollbar".to_string();
            let cfg = toml::from_str::<PeerConfig>(wrong_type_str);
            assert_eq!(cfg, Ok(cfg_to_compare), "Failed to test wrong_type_str");

            let wrong_type_str = r#"
            view_style = "adaptive"
            scroll_style = "scrollbar"
            [custom_resolutions.0]
            w = "1920"
            h = 1080
            "#;
            let mut cfg_to_compare = default_peer_config.clone();
            cfg_to_compare.view_style = "adaptive".to_string();
            cfg_to_compare.scroll_style = "scrollbar".to_string();
            let cfg = toml::from_str::<PeerConfig>(wrong_type_str);
            assert_eq!(cfg, Ok(cfg_to_compare), "Failed to test wrong_type_str");

            let wrong_field_str = r#"
            [custom_resolutions.0]
            w = 1920
            h = 1080
            hello = "world"
            [ui_flutter]
            "#;
            let mut cfg_to_compare = default_peer_config.clone();
            cfg_to_compare.custom_resolutions =
                HashMap::from([("0".to_string(), Resolution { w: 1920, h: 1080 })]);
            let cfg = toml::from_str::<PeerConfig>(wrong_field_str);
            assert_eq!(cfg, Ok(cfg_to_compare), "Failed to test wrong_field_str");
        }
    }

    #[test]
    fn test_store_load() {
        let peerconfig_id = "123456789";
        let cfg: PeerConfig = Default::default();
        cfg.store(&peerconfig_id);
        assert_eq!(PeerConfig::load(&peerconfig_id), cfg);

        #[cfg(not(windows))]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                // ignore file type information by masking with 0o777 (see https://stackoverflow.com/a/50045872)
                fs::metadata(PeerConfig::path(&peerconfig_id))
                    .expect("reading metadata failed")
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn test_uinput_ipc_path_is_shared_across_uids() {
        const ROOT_UID: u32 = 0;
        const USER_UID: u32 = 1000;

        let path_root = Config::ipc_path_for_uid(ROOT_UID, "_uinput_keyboard");
        let path_user = Config::ipc_path_for_uid(USER_UID, "_uinput_keyboard");
        assert_eq!(path_root, path_user);

        let app_name = APP_NAME.read().unwrap().clone();
        assert!(
            path_root.starts_with(&format!("/tmp/{app_name}-service/")),
            "unexpected uinput ipc path: {}",
            path_root
        );

        let non_service_root = Config::ipc_path_for_uid(ROOT_UID, "");
        let non_service_user = Config::ipc_path_for_uid(USER_UID, "");
        assert_ne!(non_service_root, non_service_user);
    }
}
