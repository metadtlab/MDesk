//! UI boundary: return metadata only, and acknowledge durable credential writes.
use hbb_common::{
    config::{Config, LocalConfig},
    credentials, tokio, ResultType,
};

#[cfg(not(any(target_os = "android", target_os = "ios")))]
async fn host_salt() -> ResultType<String> {
    // An old portable host may also own the endpoint. Only a genuinely absent
    // host permits a local save; lack of a version reply is not permission.
    if crate::ipc::connect(1000, "").await.is_err() {
        if crate::platform::is_installed() {
            hbb_common::bail!("Restart the updated MDesk service before changing passwords");
        }
        let salt = Config::get_salt();
        if !Config::has_persisted_salt(&salt) {
            hbb_common::bail!("Host salt could not be saved; credentials unchanged");
        }
        return Ok(salt);
    }
    match crate::ipc::get_config_async("credential-storage-version", 1000).await {
        Ok(Some(version)) if version == "1" => {
            crate::ipc::get_config_async("credential-persisted-salt", 1000)
                .await?
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    hbb_common::anyhow::anyhow!(
                        "Host salt unavailable; existing credentials retained"
                    )
                })
        }
        _ => {
            hbb_common::bail!("Restart the updated MDesk service before changing passwords")
        }
    }
}

#[cfg(any(target_os = "android", target_os = "ios"))]
async fn host_salt() -> ResultType<String> {
    let salt = Config::get_salt();
    if !Config::has_persisted_salt(&salt) {
        hbb_common::bail!("Host salt could not be saved; credentials unchanged");
    }
    Ok(salt)
}

fn revision(value: &str) -> String {
    use hbb_common::sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(value.as_bytes()))
}

#[tokio::main(flavor = "current_thread")]
pub async fn registered(proposed: Option<&str>) -> String {
    let result = async {
        #[cfg(target_os = "linux")]
        let current = crate::registered_remote_users::load().await?;
        #[cfg(not(target_os = "linux"))]
        let current = LocalConfig::get_option_from_file("registered_remote_users");
        if let Some(proposed) = proposed {
            let request: serde_json::Value = serde_json::from_str(proposed)
                .map_err(|_| hbb_common::anyhow::anyhow!("Invalid registration update"))?;
            if request.get("revision").and_then(|v| v.as_str()) != Some(revision(&current).as_str())
            {
                hbb_common::bail!("Registration list changed; reload settings before saving");
            }
            let proposed = request
                .get("users")
                .ok_or_else(|| hbb_common::anyhow::anyhow!("Missing registration list"))?
                .to_string();
            let salt = host_salt().await?;
            let updated = credentials::update_registered(&current, &proposed, &salt)?;
            #[cfg(target_os = "linux")]
            crate::registered_remote_users::commit_credentials(&current, &updated).await?;
            #[cfg(not(target_os = "linux"))]
            LocalConfig::commit_registered_users(&current, &updated)?;
            Ok((
                credentials::registered_metadata(&updated)?,
                revision(&updated),
            ))
        } else {
            Ok((
                credentials::registered_metadata(&current)?,
                revision(&current),
            ))
        }
    }
    .await;
    match result {
        Ok((value, revision)) => {
            serde_json::json!({"value": value, "revision": revision}).to_string()
        }
        Err(error) => response(Err(error)),
    }
}

pub fn response(result: ResultType<String>) -> String {
    match result {
        Ok(value) => serde_json::json!({"value": value}).to_string(),
        Err(error) => serde_json::json!({"error": error.to_string()}).to_string(),
    }
}

pub fn permanent_set(password: &str) -> String {
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    let result = crate::ipc::set_permanent_password(password.into());
    #[cfg(any(target_os = "android", target_os = "ios"))]
    let result = Config::try_set_permanent_password(password);
    response(result.map(|_| String::new()))
}

pub fn permanent_check(password: &str) -> bool {
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    let stored = crate::ipc::get_permanent_password();
    #[cfg(any(target_os = "android", target_os = "ios"))]
    let stored = Config::get_permanent_password();
    if password.is_empty() {
        stored.is_empty()
    } else {
        credentials::verify_password(&stored, password.as_bytes())
    }
}

pub async fn migrate_on_host_start() {
    let result = async {
        tokio::task::spawn_blocking(Config::migrate_permanent_password).await??;
        let salt = Config::get_salt();
        if !Config::has_persisted_salt(&salt) {
            hbb_common::bail!("host salt could not be persisted");
        }
        #[cfg(target_os = "linux")]
        let current = crate::registered_remote_users::load().await?;
        #[cfg(not(target_os = "linux"))]
        let current = LocalConfig::get_option_from_file("registered_remote_users");
        if current.is_empty() {
            return Ok(());
        }
        let source = current.clone();
        let updated =
            tokio::task::spawn_blocking(move || credentials::migrate_registered(&source, &salt))
                .await??;
        if current != updated {
            #[cfg(target_os = "linux")]
            crate::registered_remote_users::commit_credentials(&current, &updated).await?;
            #[cfg(not(target_os = "linux"))]
            LocalConfig::commit_registered_users(&current, &updated)?;
        }
        Ok::<(), hbb_common::anyhow::Error>(())
    }
    .await;
    if let Err(error) = result {
        hbb_common::log::warn!(
            "Credential migration deferred; previous credentials retained: {error}"
        );
    }
}
