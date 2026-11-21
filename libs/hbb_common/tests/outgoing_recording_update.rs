#![cfg(windows)]

use hbb_common::config::{self, keys, Config, LocalConfig};
use std::{env, fs, process::Command};

#[test]
fn upgrade_disables_outgoing_recording_once() {
    const PROFILE: &str = "MDESK_TEST_OUTGOING_RECORDING_PROFILE";
    let reopened = env::var(PROFILE).ok();
    let name = reopened
        .clone()
        .unwrap_or_else(|| format!("mdesk-record-test-{}", uuid::Uuid::new_v4()));
    assert!(name.starts_with("mdesk-record-test-"));
    *config::APP_NAME.write().unwrap() = name.clone();
    let file = Config::file();
    let dir = file.parent().unwrap();
    let profile = dir.parent().unwrap();
    assert_eq!(profile.file_name().unwrap().to_str(), Some(name.as_str()));
    config::apply_product_default_settings();

    let key = keys::OPTION_ALLOW_AUTO_RECORD_OUTGOING;
    let assert_checked = |expected| {
        assert_eq!(LocalConfig::get_bool_option(key), expected);
        assert_eq!(LocalConfig::get_bool_option_from_file(key), expected);
    };
    if reopened.is_some() {
        config::persist_recording_options();
        assert_checked(true);
        return;
    }
    assert!(!profile.exists());
    assert_checked(false);
    LocalConfig::set_option(key.into(), "Y".into());
    Config::set_option(keys::OPTION_ALLOW_AUTO_RECORD_INCOMING.into(), "N".into());
    LocalConfig::set_option(keys::OPTION_RECORDING_NOTE_ON_END.into(), "N".into());
    assert_checked(true);
    config::persist_recording_options();
    assert_checked(false);
    assert_eq!(
        Config::get_option(keys::OPTION_ALLOW_AUTO_RECORD_INCOMING),
        "N"
    );
    assert_eq!(
        LocalConfig::get_option(keys::OPTION_RECORDING_NOTE_ON_END),
        "N"
    );

    LocalConfig::set_option(key.into(), "Y".into());
    let child = Command::new(env::current_exe().unwrap())
        .args(["--exact", "upgrade_disables_outgoing_recording_once"])
        .env(PROFILE, &name)
        .output()
        .unwrap();
    assert!(
        child.status.success(),
        "{}",
        String::from_utf8_lossy(&child.stdout)
    );
    config::persist_recording_options();
    assert_checked(true);
    LocalConfig::set_option(key.into(), String::new());
    config::persist_recording_options();
    assert_checked(false);

    for entry in fs::read_dir(dir).unwrap() {
        fs::remove_file(entry.unwrap().path()).unwrap();
    }
    fs::remove_dir(dir).unwrap();
    fs::remove_dir(profile).unwrap();
}
