//! Host password verifiers. The legacy SHA-256 key is retained ONLY for wire
//! compatibility; stealing it is still sufficient to authenticate old clients.
//! Never use this format for client-side remembered passwords.
use crate::{bail, ResultType};
use serde_derive::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sodiumoxide::{base64, crypto::pwhash::argon2id13 as argon, utils};
use std::{convert::TryInto, fs, io::Write, path::Path, sync::Mutex};

pub const PREFIX: &str = "mdesk-credential-v1:";
pub const MAX_PASSWORD_BYTES: usize = 4096;
const MEM: usize = 64 * 1024 * 1024;
const OPS: usize = 2;
static KDF: Mutex<()> = Mutex::new(());

// Deliberately no Debug implementation: neither verifier belongs in logs.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    version: u32,
    salt: String,
    argon2id: Vec<String>,
    legacy: String,
}

pub struct Secret(pub Vec<u8>);
impl Drop for Secret {
    fn drop(&mut self) {
        utils::memzero(&mut self.0);
    }
}

/// A stable sidecar lock serializes the read/modify/replace transaction across
/// the UI and host processes. The lock file is never unlinked while in use.
pub struct FileLock(fs::File);
impl FileLock {
    pub fn acquire(path: &Path) -> ResultType<Self> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut name = path.as_os_str().to_os_string();
        name.push(".lock");
        let mut options = fs::OpenOptions::new();
        options.read(true).write(true).create(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = options.open(name)?;
        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawHandle;
            let mut overlapped = unsafe { std::mem::zeroed() };
            let ok = unsafe {
                winapi::um::fileapi::LockFileEx(
                    file.as_raw_handle() as _,
                    winapi::um::minwinbase::LOCKFILE_EXCLUSIVE_LOCK,
                    0,
                    1,
                    0,
                    &mut overlapped,
                )
            };
            if ok == 0 {
                return Err(std::io::Error::last_os_error().into());
            }
        }
        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
                return Err(std::io::Error::last_os_error().into());
            }
        }
        Ok(Self(file))
    }
}
impl Drop for FileLock {
    fn drop(&mut self) {
        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawHandle;
            let mut overlapped = unsafe { std::mem::zeroed() };
            unsafe {
                winapi::um::fileapi::UnlockFileEx(
                    self.0.as_raw_handle() as _,
                    0,
                    1,
                    0,
                    &mut overlapped,
                );
            }
        }
        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;
            unsafe {
                libc::flock(self.0.as_raw_fd(), libc::LOCK_UN);
            }
        }
    }
}

pub fn is_record(value: &str) -> bool {
    value.starts_with("mdesk-credential-")
}

fn parse(value: &str) -> ResultType<Record> {
    if value.len() > 32 * 1024 {
        bail!("credential record too large");
    }
    let record: Record = serde_json::from_str(
        value
            .strip_prefix(PREFIX)
            .ok_or_else(|| anyhow::anyhow!("unknown credential format"))?,
    )
    .map_err(|_| anyhow::anyhow!("invalid credential record"))?;
    if record.version != 1
        || record.salt.is_empty()
        || record.argon2id.is_empty()
        || record.argon2id.len() > 2
        || record.legacy.is_empty()
        || record.argon2id.iter().any(|p| {
            !p.starts_with("$argon2id$v=19$m=65536,t=2,p=1$")
                || p.len() >= argon::HASHEDPASSWORDBYTES
        })
    {
        bail!("unsupported credential record");
    }
    Ok(record)
}

pub fn validate_record(value: &str) -> ResultType<()> {
    parse(value).map(|_| ())
}

pub fn legacy_key(password: &[u8], salt: &str) -> Vec<u8> {
    let mut h = Sha256::new();
    h.update(password);
    h.update(salt.as_bytes());
    h.finalize().to_vec()
}

pub fn legacy_response(key: &[u8], challenge: &str) -> Vec<u8> {
    let mut h = Sha256::new();
    h.update(key);
    h.update(challenge.as_bytes());
    h.finalize().to_vec()
}

pub fn create(password: &str, salt: &str) -> ResultType<String> {
    create_with_alias(password.as_bytes(), None, salt)
}

fn create_with_alias(password: &[u8], alias: Option<&[u8]>, salt: &str) -> ResultType<String> {
    if password.is_empty() || password.len() > MAX_PASSWORD_BYTES || salt.is_empty() {
        bail!("invalid credential input");
    }
    crate::tcp::init_sodium().map_err(|_| anyhow::anyhow!("crypto initialization failed"))?;
    let _permit = KDF
        .lock()
        .map_err(|_| anyhow::anyhow!("credential worker unavailable"))?;
    let mut hashes = Vec::new();
    let mut keys = Secret(Vec::new());
    for p in std::iter::once(password).chain(alias.filter(|a| *a != password)) {
        if p.len() > MAX_PASSWORD_BYTES {
            bail!("credential input too long");
        }
        let hash = argon::pwhash(p, argon::OpsLimit(OPS), argon::MemLimit(MEM))
            .map_err(|_| anyhow::anyhow!("password hashing failed"))?;
        let end = hash.0.iter().position(|b| *b == 0).unwrap_or(hash.0.len());
        hashes.push(String::from_utf8(hash.0[..end].to_vec())?);
        keys.0.extend(legacy_key(p, salt));
    }
    let record = Record {
        version: 1,
        salt: salt.into(),
        argon2id: hashes,
        legacy: protect(&keys.0)?,
    };
    Ok(format!("{PREFIX}{}", serde_json::to_string(&record)?))
}

/// Migrates known old formats without guessing that damaged modern data is plaintext.
/// The old registered-user verifier also accepted the stored ciphertext literally;
/// its alias is retained during compatibility so migration cannot revoke that input.
pub fn migrate(value: &str, salt: &str, registered: bool) -> ResultType<String> {
    if value.is_empty() {
        return Ok(String::new());
    }
    if is_record(value) {
        validate_record(value)?;
        return Ok(value.into());
    }
    let plain = if value.starts_with("00") {
        let (plain, ok, _) = crate::password_security::decrypt_str_or_original(value, "00");
        if !ok {
            bail!("legacy credential could not be decrypted; unchanged");
        }
        plain
    } else if registered {
        decode_registered_legacy(value)
    } else {
        value.into()
    };
    let secret = Secret(plain.into_bytes());
    create_with_alias(&secret.0, registered.then_some(value.as_bytes()), salt)
}

pub fn decode_registered_legacy(value: &str) -> String {
    if is_record(value) {
        return value.into();
    }
    if value.starts_with("00") {
        let (plain, ok, _) = crate::password_security::decrypt_str_or_original(value, "00");
        if ok {
            return plain;
        }
    }
    const KEY: &[u8] = b"MDesk2024SecureKey!@#";
    if let Ok(bytes) = base64::decode(value, base64::Variant::Original) {
        let bytes: Vec<u8> = bytes
            .iter()
            .enumerate()
            .map(|(i, b)| b ^ KEY[i % KEY.len()])
            .collect();
        if let Ok(s) = String::from_utf8(bytes) {
            if s.chars()
                .all(|c| c.is_ascii_graphic() || c.is_ascii_whitespace())
            {
                return s;
            }
        }
    }
    value.into()
}

pub fn verify_challenge(stored: &str, salt: &str, challenge: &str, response: &[u8]) -> bool {
    if response.len() != 32 || stored.is_empty() {
        return false;
    }
    if !is_record(stored) {
        return utils::memcmp(
            &legacy_response(&legacy_key(stored.as_bytes(), salt), challenge),
            response,
        );
    }
    let record = match parse(stored) {
        Ok(v) => v,
        Err(_) => return false,
    };
    if record.salt != salt {
        return false;
    }
    let keys = match unprotect(&record.legacy) {
        Ok(v) => v,
        Err(_) => return false,
    };
    if keys.0.len() != record.argon2id.len() * 32 {
        return false;
    }
    keys.0
        .chunks_exact(32)
        .any(|key| utils::memcmp(&legacy_response(key, challenge), response))
}

pub fn verify_password(stored: &str, password: &[u8]) -> bool {
    if password.is_empty() || password.len() > MAX_PASSWORD_BYTES || stored.is_empty() {
        return false;
    }
    if !is_record(stored) {
        return utils::memcmp(stored.as_bytes(), password);
    }
    let record = match parse(stored) {
        Ok(v) => v,
        Err(_) => return false,
    };
    let _permit = match KDF.lock() {
        Ok(v) => v,
        Err(_) => return false,
    };
    record.argon2id.iter().any(|p| {
        let mut bytes = [0u8; argon::HASHEDPASSWORDBYTES];
        bytes[..p.len()].copy_from_slice(p.as_bytes());
        argon::pwhash_verify(&argon::HashedPassword(bytes), password)
    })
}

type Users = Vec<std::collections::BTreeMap<String, String>>;

fn users(json: &str) -> ResultType<Users> {
    if json.is_empty() {
        return Ok(Vec::new());
    }
    if json.len() > 1024 * 1024 {
        bail!("registration list too large");
    }
    serde_json::from_str(json).map_err(|_| anyhow::anyhow!("invalid registration list; unchanged"))
}

pub fn migrate_registered(json: &str, salt: &str) -> ResultType<String> {
    let mut values = users(json)?;
    for user in &mut values {
        if let Some(value) = user.get_mut("connectionPassword") {
            *value = migrate(value, salt, true)?;
        }
    }
    Ok(serde_json::to_string(&values)?)
}

pub fn registered_metadata(json: &str) -> ResultType<String> {
    let values: Users = users(json)?
        .into_iter()
        .map(|mut u| {
            let set = u
                .remove("connectionPassword")
                .is_some_and(|s| !s.is_empty());
            u.insert("credentialSet".into(), if set { "Y" } else { "" }.into());
            u
        })
        .collect();
    Ok(serde_json::to_string(&values)?)
}

/// Missing password means keep the credential; an explicit empty password is
/// rejected. Removing an entry is the only way to delete its credential here.
pub fn update_registered(current: &str, proposed: &str, salt: &str) -> ResultType<String> {
    let old = users(current)?;
    let mut values = users(proposed)?;
    let mut seen = std::collections::HashSet::new();
    for user in &mut values {
        let id = user
            .get("id")
            .ok_or_else(|| anyhow::anyhow!("missing account ID"))?
            .trim()
            .to_lowercase();
        if id.is_empty() || !seen.insert(id.clone()) {
            bail!("empty or duplicate account ID");
        }
        let credential = if let Some(password) = user.remove("connectionPassword") {
            create(&password, salt)?
        } else {
            old.iter()
                .find(|u| u.get("id").is_some_and(|v| v.trim().to_lowercase() == id))
                .and_then(|u| u.get("connectionPassword"))
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("password required for new account"))?
        };
        user.remove("credentialSet");
        user.insert("connectionPassword".into(), credential);
    }
    Ok(serde_json::to_string(&values)?)
}

// Windows hosts run in both the interactive user and SYSTEM sessions. Machine
// scope is intentional for that compatibility; file ACLs remain the access
// boundary. This is NOT protection against a process which can read the file
// on the same PC. It avoids using public MachineGuid as the encryption key.
#[cfg(windows)]
fn dpapi(data: &[u8], encrypt: bool) -> ResultType<Vec<u8>> {
    use std::ptr::null_mut;
    use winapi::um::{dpapi::*, winbase::LocalFree, wincrypt::DATA_BLOB};
    let mut input = DATA_BLOB {
        cbData: data.len().try_into()?,
        pbData: data.as_ptr() as *mut _,
    };
    let mut output = DATA_BLOB {
        cbData: 0,
        pbData: null_mut(),
    };
    let ok = unsafe {
        if encrypt {
            CryptProtectData(
                &mut input,
                std::ptr::null(),
                null_mut(),
                null_mut(),
                null_mut(),
                CRYPTPROTECT_UI_FORBIDDEN | CRYPTPROTECT_LOCAL_MACHINE,
                &mut output,
            )
        } else {
            CryptUnprotectData(
                &mut input,
                null_mut(),
                null_mut(),
                null_mut(),
                null_mut(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        }
    };
    if ok == 0 {
        bail!(
            "OS credential protection failed: {}",
            std::io::Error::last_os_error()
        );
    }
    let result =
        unsafe { std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec() };
    unsafe {
        utils::memzero(std::slice::from_raw_parts_mut(
            output.pbData,
            output.cbData as usize,
        ));
        LocalFree(output.pbData as *mut _);
    }
    Ok(result)
}

fn protect(data: &[u8]) -> ResultType<String> {
    #[cfg(windows)]
    {
        return Ok(format!(
            "dpapi-machine:{}",
            base64::encode(dpapi(data, true)?, base64::Variant::Original)
        ));
    }
    #[cfg(not(windows))]
    {
        Ok(format!(
            "file-permissions:{}",
            base64::encode(data, base64::Variant::Original)
        ))
    }
}

fn unprotect(value: &str) -> ResultType<Secret> {
    #[cfg(windows)]
    if let Some(v) = value.strip_prefix("dpapi-machine:") {
        let data = base64::decode(v, base64::Variant::Original)
            .map_err(|_| anyhow::anyhow!("invalid protected credential"))?;
        return dpapi(&data, false).map(Secret);
    }
    #[cfg(not(windows))]
    if let Some(v) = value.strip_prefix("file-permissions:") {
        return base64::decode(v, base64::Variant::Original)
            .map(Secret)
            .map_err(|_| anyhow::anyhow!("invalid protected credential"));
    }
    bail!("credential belongs to a different protection provider")
}

/// Commit only after serialization, write, flush and readback succeed. On any
/// pre-commit error the original file remains the recovery copy. No vulnerable
/// plaintext/ciphertext backup is left behind after a successful migration.
pub fn atomic_write(path: &Path, bytes: &[u8]) -> ResultType<()> {
    let parent = path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("invalid config path"))?;
    fs::create_dir_all(parent)?;
    let temp = parent.join(format!(
        ".credential-{}-{}.tmp",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    let result = (|| -> ResultType<()> {
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        if fs::read(&temp)? != bytes {
            bail!("credential write verification failed");
        }
        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStrExt;
            use winapi::um::winbase::{MoveFileExW, MOVEFILE_WRITE_THROUGH};
            // winapi 0.3.9 accidentally omits ReplaceFileW's BOOL return type.
            #[link(name = "kernel32")]
            extern "system" {
                fn ReplaceFileW(
                    dest: *const u16,
                    source: *const u16,
                    backup: *const u16,
                    flags: u32,
                    exclude: *mut std::ffi::c_void,
                    reserved: *mut std::ffi::c_void,
                ) -> i32;
            }
            let to_wide = |p: &Path| {
                p.as_os_str()
                    .encode_wide()
                    .chain(Some(0))
                    .collect::<Vec<_>>()
            };
            let dest = to_wide(path);
            let source = to_wide(&temp);
            let ok = unsafe {
                if path.exists() {
                    ReplaceFileW(
                        dest.as_ptr(),
                        source.as_ptr(),
                        std::ptr::null(),
                        0,
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                    )
                } else {
                    MoveFileExW(source.as_ptr(), dest.as_ptr(), MOVEFILE_WRITE_THROUGH)
                }
            };
            if ok == 0 {
                return Err(std::io::Error::last_os_error().into());
            }
        }
        #[cfg(not(windows))]
        {
            fs::rename(&temp, path)?;
            let _ = fs::File::open(parent).and_then(|f| f.sync_all());
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn compatibility_and_password_checks() {
        let record = create("암호 Test 123", "old-salt").unwrap();
        assert!(verify_password(&record, "암호 Test 123".as_bytes()));
        assert!(!verify_password(&record, b"wrong"));
        let remembered = legacy_key("암호 Test 123".as_bytes(), "old-salt");
        for challenge in ["old-client", "reconnect", "new-client"] {
            assert!(verify_challenge(
                &record,
                "old-salt",
                challenge,
                &legacy_response(&remembered, challenge)
            ));
        }
        assert!(!verify_challenge(
            &record,
            "changed-salt",
            "old-client",
            &legacy_response(&remembered, "old-client")
        ));
        assert!(!verify_password(&record, record.as_bytes()));
        assert!(!record.contains("암호 Test 123"));
    }
    #[test]
    fn migration_is_idempotent_and_preserves_legacy_inputs() {
        let encrypted =
            crate::password_security::encrypt_str_or_original("old password", "00", 128);
        let record = migrate(&encrypted, "s", true).unwrap();
        assert_eq!(migrate(&record, "s", true).unwrap(), record);
        for p in ["old password", encrypted.as_str()] {
            assert!(verify_challenge(
                &record,
                "s",
                "c",
                &legacy_response(&legacy_key(p.as_bytes(), "s"), "c")
            ));
        }
        assert!(migrate("00broken", "s", true).is_err());
        assert!(!verify_password("mdesk-credential-v1:broken", b"anything"));
    }
    #[test]
    fn registered_metadata_updates_and_failed_migration_preserve_credentials() {
        let old = r#"[{"id":"operator","name":"Original","connectionPassword":"plain password"}]"#;
        let migrated = migrate_registered(old, "old-salt").unwrap();
        let before = users(&migrated).unwrap()[0]["connectionPassword"].clone();
        let metadata = registered_metadata(&migrated).unwrap();
        assert!(!metadata.contains("connectionPassword"));
        assert!(!metadata.contains(PREFIX));
        assert!(!metadata.contains("plain password"));
        let edited = update_registered(
            &migrated,
            &metadata.replace("Original", "Renamed"),
            "old-salt",
        )
        .unwrap();
        assert_eq!(users(&edited).unwrap()[0]["connectionPassword"], before);
        assert!(update_registered(
            &edited,
            r#"[{"id":"operator","connectionPassword":""}]"#,
            "old-salt"
        )
        .is_err());
        assert!(update_registered(&edited, r#"[{"id":"new-account"}]"#, "old-salt").is_err());
        assert!(update_registered(
            &edited,
            r#"[{"id":"operator"},{"id":" Operator "}]"#,
            "old-salt"
        )
        .is_err());
        assert_eq!(update_registered(&edited, "[]", "old-salt").unwrap(), "[]");
        assert!(migrate_registered(r#"[{"id":"one","connectionPassword":"valid"},{"id":"two","connectionPassword":"00broken"}]"#, "old-salt").is_err());
        assert!(migrate("mdesk-credential-v99:future", "old-salt", false).is_err());
        assert_eq!(migrate_registered(&migrated, "old-salt").unwrap(), migrated);
    }
    #[test]
    fn failed_commit_keeps_previous_file() {
        let dir =
            std::env::temp_dir().join(format!("mdesk-credential-test-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        atomic_write(&path, b"old").unwrap();
        atomic_write(&path, b"new").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"new");
        // A directory cannot be atomically replaced with the temporary file.
        assert!(atomic_write(&dir, b"replacement").is_err());
        assert_eq!(fs::read(&path).unwrap(), b"new");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        fs::remove_dir_all(dir).unwrap();
    }
}
