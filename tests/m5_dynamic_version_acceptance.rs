//! Dynamic DSH version acceptance — real product library, isolated environment.
//!
//! Verifies that managed MCP registration/maintenance is no longer pinned to DSH
//! 0.3.0-rc.2: a newer installed DSH (for example 0.3.0-rc.4) passes the runtime
//! environment check (package.json version + CLI capability probe; Node engines mismatch is only a warning),
//! registers, and stays valid/maintainable when the target DSH version changes.
//! Invalid versions and CLIs without the required commands are still blocked
//! without writing any registration state.
//!
//! Ignored by default. Run only in an explicitly isolated environment:
//! - `DSH_LAUNCH_CONSOLE_DYNAMIC_IT=1`
//! - `DSH_LAUNCH_CONSOLE_DATA=<empty isolated data dir>`
//! - `DSH_LAUNCH_CONSOLE_DYNAMIC_OLD_PKG=<DSH 0.3.0-rc.2 package dir>`
//! - `DSH_LAUNCH_CONSOLE_DYNAMIC_NEW_PKG=<newer DSH package dir, e.g. 0.3.0-rc.4>`
//! - `DSH_LAUNCH_CONSOLE_NODE=<Node used to run the DSH CLI, e.g. 24.16.0 or 24.24.0>`
//!
//! Only `instances/inst2`, `instances/inst3` and `instances/inst4` under the
//! isolated data dir are written. No global DSH install or user profile is touched.

#![cfg(windows)]

use dsh_launch_console::integration::{
    self, BlockReason, MaintenanceCode, MaintenanceState, RegisterOptions, RegistrationCode,
    RegistrationState,
};
use dsh_launch_console::settings::{InstanceConfig, Settings};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn required_env(key: &str) -> String {
    std::env::var(key).unwrap_or_else(|_| panic!("missing {key}; run only through the isolated dynamic-version harness"))
}

fn package_version(pkg: &Path) -> String {
    let text = fs::read_to_string(pkg.join("package.json"))
        .unwrap_or_else(|e| panic!("read {}: {e}", pkg.join("package.json").display()));
    let doc: serde_json::Value = serde_json::from_str(&text).expect("parse package.json");
    doc["version"].as_str().expect("package version").to_string()
}

fn install_managed_version(app_data: &Path, instance_id: &str, version: &str, dsh_package: &Path) {
    let parent = app_data
        .join("instances")
        .join(instance_id)
        .join("versions")
        .join(version)
        .join("node_modules")
        .join("@deepseek-ai");
    fs::create_dir_all(&parent).expect("create managed version parent");
    let link = parent.join("dsh");
    assert!(!link.exists(), "managed version junction already exists: {}", link.display());
    let output = Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(&link)
        .arg(dsh_package)
        .output()
        .expect("run mklink /J");
    assert!(
        output.status.success(),
        "mklink /J failed for {} -> {}: {}",
        link.display(),
        dsh_package.display(),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(link.join("lib").join("bin.js").is_file(), "managed DSH entry missing: {}", link.display());
}

fn make_instance(id: &str, version: &str) -> InstanceConfig {
    InstanceConfig {
        id: id.to_string(),
        name: id.to_string(),
        version: version.to_string(),
        port: 3199,
        profile: "web".to_string(),
        own_home: true,
        home: String::new(),
        ..Default::default()
    }
}

fn record_entry(record_file: &Path, profile_key: &str) -> serde_json::Value {
    let text = fs::read_to_string(record_file)
        .unwrap_or_else(|e| panic!("read {}: {e}", record_file.display()));
    let doc: serde_json::Value = serde_json::from_str(&text).expect("parse record JSON");
    doc["profiles"]
        .get(profile_key)
        .unwrap_or_else(|| panic!("missing record profile key {profile_key}"))
        .clone()
}

#[test]
#[ignore = "requires the isolated dynamic-version environment (DSH_LAUNCH_CONSOLE_DYNAMIC_IT=1)"]
fn latest_dsh_registers_maintains_and_rejects_invalid_versions() {
    assert_eq!(
        std::env::var("DSH_LAUNCH_CONSOLE_DYNAMIC_IT").as_deref(),
        Ok("1"),
        "set DSH_LAUNCH_CONSOLE_DYNAMIC_IT=1 through the isolated harness"
    );
    let app_data = PathBuf::from(required_env("DSH_LAUNCH_CONSOLE_DATA"));
    let old_pkg = PathBuf::from(required_env("DSH_LAUNCH_CONSOLE_DYNAMIC_OLD_PKG"));
    let new_pkg = PathBuf::from(required_env("DSH_LAUNCH_CONSOLE_DYNAMIC_NEW_PKG"));
    let old_version = package_version(&old_pkg);
    let new_version = package_version(&new_pkg);
    assert_ne!(old_version, new_version, "old and new DSH packages must differ");

    // Only the three instance directories below the explicitly isolated data dir are reset.
    for id in ["inst2", "inst3", "inst4"] {
        let dir = app_data.join("instances").join(id);
        if dir.exists() {
            fs::remove_dir_all(&dir).unwrap_or_else(|e| panic!("clean {}: {e}", dir.display()));
        }
    }

    // inst2: historical rc.2 + newer DSH both available as instance-managed versions (junction, no copy).
    install_managed_version(&app_data, "inst2", &old_version, &old_pkg);
    install_managed_version(&app_data, "inst2", &new_version, &new_pkg);

    // inst3: a fake DSH package whose version is invalid.
    let bad_dir = app_data.join("instances/inst3/versions/9.9.9/node_modules/@deepseek-ai/dsh");
    fs::create_dir_all(bad_dir.join("lib")).unwrap();
    fs::write(bad_dir.join("lib/bin.js"), "console.log('0.0.0');\n").unwrap();
    fs::write(
        bad_dir.join("package.json"),
        r#"{"name":"@deepseek-ai/dsh","version":"not-a-version","engines":{"node":">=18.0.0"}}"#,
    )
    .unwrap();

    // inst4: valid version + Node engines, but the CLI does not advertise the required commands.
    let cli_dir = app_data.join("instances/inst4/versions/8.8.8/node_modules/@deepseek-ai/dsh");
    fs::create_dir_all(cli_dir.join("lib")).unwrap();
    fs::write(cli_dir.join("lib/bin.js"), "console.log('Usage: dsh <profile>');\n").unwrap();
    fs::write(
        cli_dir.join("package.json"),
        r#"{"name":"@deepseek-ai/dsh","version":"8.8.8","engines":{"node":">=18.0.0"}}"#,
    )
    .unwrap();

    let profile_key = integration::profile_key("web");
    let mut settings = Settings::default();
    settings.profile = "web".to_string();
    settings.instances = vec![
        make_instance("inst2", &old_version),
        make_instance("inst3", "9.9.9"),
        make_instance("inst4", "8.8.8"),
    ];

    // 1) Runtime environment check accepts both the historical and the newer DSH version.
    for version in [&old_version, &new_version] {
        let mut probe = settings.clone();
        probe.instances[0].version = version.clone();
        let check = integration::check_environment(&probe, "inst2");
        assert!(check.eligible, "check_environment blocked for {version}: {check:?}");
        assert!(check.message.contains(version), "environment message missing {version}: {}", check.message);
    }
    println!("DYNAMIC_STEP environment_check=PASS old={old_version} new={new_version}");

    // 2) Register with the historical version, then switch the target to the newer version.
    let record_file = app_data.join("instances/inst2/integration/mcp-registration.json");
    let reg = integration::register(&settings, "inst2", &RegisterOptions::read_only());
    assert!(reg.ok && reg.code == RegistrationCode::Registered, "{reg:?}");
    assert_eq!(
        record_entry(&record_file, &profile_key)["dsh_version"].as_str(),
        Some(old_version.as_str())
    );

    settings.instances[0].version = new_version.clone();
    let upgraded_env = integration::check_environment(&settings, "inst2");
    assert!(upgraded_env.eligible, "check_environment after upgrade: {upgraded_env:?}");
    assert!(upgraded_env.message.contains(&new_version), "{}", upgraded_env.message);
    let upgraded_status = integration::status(&settings, "inst2");
    assert_eq!(
        upgraded_status.state,
        RegistrationState::Registered,
        "record written under {old_version} must stay valid after target upgrade: {upgraded_status:?}"
    );
    let upgraded_maint = integration::maintenance_status(&settings, "inst2");
    assert_eq!(
        upgraded_maint.state,
        MaintenanceState::WaitingConnection,
        "maintenance status after upgrade: {upgraded_maint:?}"
    );
    // Runs the newer CLI's --dump-config against the existing profile and compares managed fields.
    let upgraded_check = integration::check_registration(&settings, "inst2");
    assert_eq!(
        upgraded_check.code,
        MaintenanceCode::Checked,
        "maintenance check after upgrade: {upgraded_check:?}"
    );
    let undo = integration::unregister(&settings, "inst2");
    assert!(undo.ok && undo.code == RegistrationCode::Unregistered, "{undo:?}");
    assert!(!record_file.exists());
    println!("DYNAMIC_STEP upgrade_maintenance=PASS record={old_version} target={new_version}");

    // 3) Fresh registration directly on the newer DSH records the newer version.
    let reg_new = integration::register(&settings, "inst2", &RegisterOptions::read_only());
    assert!(reg_new.ok && reg_new.code == RegistrationCode::Registered, "{reg_new:?}");
    assert_eq!(
        record_entry(&record_file, &profile_key)["dsh_version"].as_str(),
        Some(new_version.as_str())
    );
    let status_new = integration::status(&settings, "inst2");
    assert_eq!(status_new.state, RegistrationState::Registered, "{status_new:?}");
    let undo_new = integration::unregister(&settings, "inst2");
    assert!(undo_new.ok && undo_new.code == RegistrationCode::Unregistered, "{undo_new:?}");
    println!("DYNAMIC_STEP register_new=PASS version={new_version}");

    // 4) Invalid version is still blocked and writes nothing.
    let bad_check = integration::check_environment(&settings, "inst3");
    assert!(!bad_check.eligible, "{bad_check:?}");
    assert_eq!(
        bad_check.block_reason,
        Some(BlockReason::UnsupportedDshVersion),
        "{bad_check:?}"
    );
    let bad_reg = integration::register(&settings, "inst3", &RegisterOptions::read_only());
    assert_eq!(bad_reg.code, RegistrationCode::Blocked, "{bad_reg:?}");
    assert!(!app_data.join("instances/inst3/integration").exists());
    println!("DYNAMIC_STEP invalid_version_blocked=PASS");

    // 5) A CLI without plugin/--profile/--dump-config is blocked and writes nothing.
    let cli_check = integration::check_environment(&settings, "inst4");
    assert!(!cli_check.eligible, "{cli_check:?}");
    assert_eq!(
        cli_check.block_reason,
        Some(BlockReason::UnsupportedDshCli),
        "{cli_check:?}"
    );
    let cli_reg = integration::register(&settings, "inst4", &RegisterOptions::read_only());
    assert_eq!(cli_reg.code, RegistrationCode::Blocked, "{cli_reg:?}");
    assert!(!app_data.join("instances/inst4/integration").exists());
    println!("DYNAMIC_STEP cli_capability_blocked=PASS");

    println!("DYNAMIC_VERSION_ACCEPTANCE=PASS old={old_version} new={new_version}");
}
