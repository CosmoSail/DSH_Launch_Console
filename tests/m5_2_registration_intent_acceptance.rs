//! W44 M5.2 independent acceptance — real registration-intent API, isolated env.
//!
//! This test calls the product library's M5.2 intent API
//! (`on_instance_created`, `trigger_pending_registration`, `intent_status`,
//! `revoke_create_intent`, `on_instance_config_changed`) plus M5.1
//! `register`/`unregister`/`status` on isolated settings. It is ignored by
//! default and must be launched through `.dev/m5-qa/w44` so the test binary is
//! staged at the frozen launcher path and all writes stay under the run dir.
//!
//! This session deliberately has NO global DSH install. All instances use the
//! verified DSH version in their own managed-version directory (a junction to
//! the installed rc.2 package is created under the QA run dir). That makes
//! "missing install -> installed later" genuine instead of falling back to a
//! global install.

#![cfg(windows)]

use dsh_launch_console::integration::{
    self, AuthorizationMode, IntentState, RegisterOptions, RegistrationCode, RegistrationJob,
    RegistrationResult, RegistrationState,
};
use dsh_launch_console::settings::{InstanceConfig, Settings};
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// This acceptance session installs the historical DSH 0.3.0-rc.2 package as its
/// managed version target; the product itself no longer pins any DSH version.
const RC2_VERSION: &str = "0.3.0-rc.2";

fn required_env(key: &str) -> String {
    std::env::var(key).unwrap_or_else(|_| panic!("missing {key}; run via .dev/m5-qa/w44 runner"))
}

fn read_text(path: &Path) -> String {
    fs::read_to_string(path).unwrap_or_else(|error| panic!("read {}: {error}", path.display()))
}

fn read_json(path: &Path) -> Value {
    serde_json::from_str(&read_text(path))
        .unwrap_or_else(|error| panic!("parse JSON {}: {error}", path.display()))
}

fn normalized_path(path: &Path) -> String {
    let canonical = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    canonical
        .to_string_lossy()
        .trim_start_matches("\\\\?\\")
        .replace('/', "\\")
        .to_ascii_lowercase()
}

fn same_path_text(text: &str, expected: &Path) -> bool {
    normalized_path(Path::new(text)) == normalized_path(expected)
}

fn profile_snapshot(profile_dir: &Path) -> Option<String> {
    match fs::read_to_string(profile_dir.join("package.json")) {
        Ok(text) => Some(text),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => panic!("read profile manifest {}: {error}", profile_dir.display()),
    }
}

fn wait_job(job: RegistrationJob, timeout_ms: u64) -> RegistrationResult {
    let started = Instant::now();
    loop {
        if let Some(result) = job.poll() {
            return result;
        }
        assert!(
            started.elapsed() < Duration::from_millis(timeout_ms),
            "timed out waiting for the background registration job"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

struct TargetPaths {
    instance_home: PathBuf,
    profile_dir: PathBuf,
    integration_dir: PathBuf,
    intent_file: PathBuf,
    record_file: PathBuf,
    bundle_dir: PathBuf,
}

fn target_paths(app_data: &Path, instance_id: &str, profile_key: &str) -> TargetPaths {
    let instance_dir = app_data.join("instances").join(instance_id);
    let instance_home = instance_dir.join("home");
    let integration_dir = instance_dir.join("integration");
    TargetPaths {
        profile_dir: instance_home.join("profiles").join("web"),
        instance_home,
        intent_file: integration_dir.join("mcp-registration-intent.json"),
        record_file: integration_dir.join("mcp-registration.json"),
        bundle_dir: integration_dir.join("bundles").join(profile_key),
        integration_dir,
    }
}

/// Installs the verified DSH package into an instance's self-managed version
/// directory, exactly where the product's `dsh::installed_managed_version`
/// looks. Only a directory junction is created (no package copy, no global
/// install, no real user config).
fn install_managed_version(app_data: &Path, instance_id: &str, dsh_package: &Path) -> PathBuf {
    let link_parent = app_data
        .join("instances")
        .join(instance_id)
        .join("versions")
        .join(RC2_VERSION)
        .join("node_modules")
        .join("@deepseek-ai");
    fs::create_dir_all(&link_parent).unwrap_or_else(|error| panic!("create {}: {error}", link_parent.display()));
    let link = link_parent.join("dsh");
    if !link.exists() {
        let output = Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&link)
            .arg(dsh_package)
            .stdin(Stdio::null())
            .output()
            .expect("run mklink /J for managed DSH junction");
        assert!(
            output.status.success(),
            "mklink /J failed for {} -> {}: status={:?} stdout={} stderr={}",
            link.display(),
            dsh_package.display(),
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let entry = link.join("lib").join("bin.js");
    assert!(entry.is_file(), "managed DSH entry missing after junction: {}", entry.display());
    let pkg = read_json(&link.join("package.json"));
    assert_eq!(pkg["version"].as_str(), Some(RC2_VERSION));
    link
}

fn managed_version_entry(app_data: &Path, instance_id: &str) -> PathBuf {
    app_data
        .join("instances")
        .join(instance_id)
        .join("versions")
        .join(RC2_VERSION)
        .join("node_modules")
        .join("@deepseek-ai")
        .join("dsh")
        .join("lib")
        .join("bin.js")
}

fn intent_entry(intent_file: &Path, profile_key: &str) -> Value {
    let doc = read_json(intent_file);
    assert_eq!(doc["format_version"].as_u64(), Some(1));
    doc["profiles"]
        .get(profile_key)
        .unwrap_or_else(|| panic!("missing intent profile key {profile_key}"))
        .clone()
}

fn record_entry(record_file: &Path, profile_key: &str) -> Value {
    let doc = read_json(record_file);
    doc["profiles"]
        .get(profile_key)
        .unwrap_or_else(|| panic!("missing registration profile key {profile_key}"))
        .clone()
}

fn pass(label: &str, detail: &str) {
    println!("PASS {label} :: {detail}");
}

#[test]
#[ignore = "requires isolated M5.2 QA environment via .dev/m5-qa/w44 runner"]
fn m5_2_registration_intent_acceptance() {
    assert_eq!(
        std::env::var("DSH_LAUNCH_CONSOLE_M5QA").as_deref(),
        Ok("1"),
        "set DSH_LAUNCH_CONSOLE_M5QA=1 through the isolated runner"
    );
    assert_eq!(
        std::env::var("DSH_LAUNCH_CONSOLE_M5QA_W44").as_deref(),
        Ok("1"),
        "set DSH_LAUNCH_CONSOLE_M5QA_W44=1 through the isolated runner"
    );

    let expected_exe = PathBuf::from(required_env("DSH_LAUNCH_CONSOLE_M5QA_EXPECTED_EXE"));
    let current_exe = fs::canonicalize(std::env::current_exe().expect("current_exe"))
        .expect("canonical current_exe");
    assert!(
        same_path_text(&current_exe.to_string_lossy(), &expected_exe),
        "test executable must be staged at the frozen launcher path: current={}, expected={}",
        current_exe.display(),
        expected_exe.display()
    );
    assert_eq!(
        current_exe.file_name().and_then(|name| name.to_str()).map(|s| s.to_ascii_lowercase()),
        Some("dsh-launch-console.exe".to_string())
    );

    let run_root = required_env("DSH_LAUNCH_CONSOLE_M5QA_RUN_ROOT");
    let app_data = PathBuf::from(required_env("DSH_LAUNCH_CONSOLE_DATA"));
    let dsh_package = PathBuf::from(required_env("DSH_LAUNCH_CONSOLE_M5QA_DSH_PKG"));
    assert_eq!(
        read_json(&dsh_package.join("package.json"))["version"].as_str(),
        Some(RC2_VERSION)
    );
    let appdata = PathBuf::from(required_env("APPDATA"));
    assert!(
        !appdata.join("npm").join("node_modules").join("@deepseek-ai").join("dsh").join("lib").join("bin.js").exists(),
        "M5.2 session must not expose a global DSH install (missing-install case would be masked)"
    );

    let ids = (
        required_env("DSH_LAUNCH_CONSOLE_M5QA_OFF_ID"),
        required_env("DSH_LAUNCH_CONSOLE_M5QA_NORMAL_ID"),
        required_env("DSH_LAUNCH_CONSOLE_M5QA_MISSING_ID"),
        required_env("DSH_LAUNCH_CONSOLE_M5QA_WRITE_ID"),
        required_env("DSH_LAUNCH_CONSOLE_M5QA_CANCEL_ID"),
        required_env("DSH_LAUNCH_CONSOLE_M5QA_FAIL_ID"),
    );
    let (off_id, normal_id, missing_id, write_id, cancel_id, fail_id) = (
        ids.0.as_str(),
        ids.1.as_str(),
        ids.2.as_str(),
        ids.3.as_str(),
        ids.4.as_str(),
        ids.5.as_str(),
    );
    let all_ids = [off_id, normal_id, missing_id, write_id, cancel_id, fail_id];
    for (index, id) in all_ids.iter().enumerate() {
        assert!(!id.is_empty() && *id != "global", "bad instance id for role {index}");
        assert!(!all_ids[..index].contains(id), "instance ids must be distinct");
        assert!(id.starts_with("inst"), "unexpected instance id shape: {id}");
    }

    let settings = Settings::load();
    let instance_for = |id: &str| -> InstanceConfig {
        let instance = settings
            .find_instance(id)
            .unwrap_or_else(|| panic!("instance {id} missing from isolated settings"))
            .clone();
        assert_eq!(instance.id, id);
        assert!(instance.own_home, "{id}: target must own its DSH_HOME");
        assert!(instance.home.trim().is_empty(), "{id}: target must use a self-managed home");
        assert_eq!(instance.profile_or_default(), "web");
        assert_eq!(instance.version, RC2_VERSION, "{id}: expected managed rc.2 target");
        instance
    };
    for id in all_ids {
        let _ = instance_for(id);
    }

    let profile_key = integration::profile_key("web");
    let package_name = format!("@dsh-launch-console/mcp-{}", profile_key);
    let off = target_paths(&app_data, off_id, &profile_key);
    let normal = target_paths(&app_data, normal_id, &profile_key);
    let missing = target_paths(&app_data, missing_id, &profile_key);
    let write_target = target_paths(&app_data, write_id, &profile_key);
    let cancel_target = target_paths(&app_data, cancel_id, &profile_key);
    let fail_target = target_paths(&app_data, fail_id, &profile_key);

    println!("INFO run_root={run_root}");
    println!("INFO ids off={off_id} normal={normal_id} missing={missing_id} write={write_id} cancel={cancel_id} fail={fail_id}");
    println!("INFO current_exe={}", current_exe.display());

    // A) Default off: no binding, no file, no profile write, trigger is a no-op.
    let off_profile_before = profile_snapshot(&off.profile_dir);
    let off_created = integration::on_instance_created(&settings, off_id, false, || {});
    assert!(!off_created.started(), "default-off must not start a job: {:?}", off_created.status);
    assert!(!off_created.status.bound, "{:?}", off_created.status);
    assert_eq!(off_created.status.state, None);
    assert!(!off_created.status.read_only);
    assert!(!off.integration_dir.exists(), "default-off must not create an integration directory");
    assert!(!off.intent_file.exists());
    assert!(!off.record_file.exists());
    assert!(!off.bundle_dir.exists());
    assert_eq!(profile_snapshot(&off.profile_dir), off_profile_before);
    let off_trigger = integration::trigger_pending_registration(&settings, off_id, || {});
    assert!(!off_trigger.started());
    assert!(!off_trigger.status.bound);
    assert!(!off.intent_file.exists());
    assert!(!off.record_file.exists());
    pass("M5.2-A default off", "no intent/registration/profile write; trigger no-op");

    // B) Explicit opt-in at creation binds only a read-only Pending intent.
    install_managed_version(&app_data, normal_id, &dsh_package);
    let normal_profile_before = profile_snapshot(&normal.profile_dir);
    assert!(normal_profile_before.is_none(), "fresh normal instance should have no profile manifest yet");
    let normal_created = integration::on_instance_created(&settings, normal_id, true, || {});
    assert!(normal_created.status.bound, "{:?}", normal_created.status);
    assert_eq!(normal_created.status.state, Some(IntentState::Pending), "{:?}", normal_created.status);
    assert!(normal_created.status.read_only);
    assert_eq!(normal_created.status.target_version.as_deref(), Some(RC2_VERSION));
    assert!(!normal_created.started(), "creation must not start the registration job");
    assert!(normal_created.status.message.contains("等待") || normal_created.status.message.contains("Pending"), "unexpected message: {}", normal_created.status.message);
    assert!(normal.intent_file.exists(), "Pending intent file missing");
    assert!(!normal.record_file.exists());
    assert!(!normal.bundle_dir.exists());
    assert_eq!(profile_snapshot(&normal.profile_dir), normal_profile_before, "create intent must not write Profile");
    let intent_doc = intent_entry(&normal.intent_file, &profile_key);
    assert_eq!(intent_doc["state"].as_str(), Some("pending"));
    assert_eq!(intent_doc["authorization_mode"].as_str(), Some("read_only"));
    assert_eq!(intent_doc["instance_id"].as_str(), Some(normal_id));
    assert_eq!(intent_doc["profile"].as_str(), Some("web"));
    assert_eq!(intent_doc["target_version"].as_str(), Some(RC2_VERSION));
    assert!(same_path_text(intent_doc["dsh_home"].as_str().unwrap_or(""), &normal.instance_home));
    pass("M5.2-B create binds Pending only", "intent read_only/Pending; no record/bundle/profile write");

    // C) Missing install stays Pending; installing the target version later
    // triggers exactly one read-only background registration.
    let missing_profile_before = profile_snapshot(&missing.profile_dir);
    assert!(missing_profile_before.is_none(), "fresh missing instance should have no profile manifest");
    assert!(!managed_version_entry(&app_data, missing_id).exists());
    let missing_created = integration::on_instance_created(&settings, missing_id, true, || {});
    assert!(missing_created.status.bound, "{:?}", missing_created.status);
    assert_eq!(missing_created.status.state, Some(IntentState::Pending), "{:?}", missing_created.status);
    assert!(missing_created.status.read_only);
    assert!(!missing_created.started());
    assert!(missing.intent_file.exists());
    assert!(!missing.record_file.exists());
    assert!(!missing.bundle_dir.exists());
    assert_eq!(profile_snapshot(&missing.profile_dir), missing_profile_before);
    let missing_pending = integration::trigger_pending_registration(&settings, missing_id, || {});
    assert!(!missing_pending.started(), "missing install must not start registration: {:?}", missing_pending.status);
    assert!(missing_pending.status.bound);
    assert_eq!(missing_pending.status.state, Some(IntentState::Pending));
    assert!(missing.intent_file.exists(), "Pending intent must survive missing install");
    assert!(!missing.record_file.exists());
    assert!(!missing.bundle_dir.exists());
    assert_eq!(profile_snapshot(&missing.profile_dir), missing_profile_before);
    install_managed_version(&app_data, missing_id, &dsh_package);
    assert!(managed_version_entry(&app_data, missing_id).is_file());
    let missing_triggered = integration::trigger_pending_registration(&settings, missing_id, || {});
    assert!(missing_triggered.started(), "installed target must trigger registration: {:?}", missing_triggered.status);
    assert_eq!(missing_triggered.status.state, Some(IntentState::InFlight), "{:?}", missing_triggered.status);
    let missing_result = wait_job(missing_triggered.job.expect("missing-install registration job"), 180_000);
    assert!(missing_result.ok && missing_result.code == RegistrationCode::Registered, "{missing_result:?}");
    assert_eq!(missing_result.authorization_mode, Some(AuthorizationMode::ReadOnly));
    let missing_intent = integration::intent_status(&settings, missing_id);
    assert!(missing_intent.bound, "{:?}", missing_intent);
    assert_eq!(missing_intent.state, Some(IntentState::Done), "{:?}", missing_intent);
    assert!(missing_intent.read_only);
    assert_eq!(
        missing_intent.last_result.as_ref().map(|result| result.code),
        Some(RegistrationCode::Registered)
    );
    let missing_record = record_entry(&missing.record_file, &profile_key);
    assert_eq!(missing_record["authorization_mode"].as_str(), Some("read_only"));
    assert!(same_path_text(missing_record["program_path"].as_str().unwrap_or(""), &expected_exe));
    let missing_patch = read_text(&missing.bundle_dir.join("cordis.patch.yml"));
    assert!(missing_patch.contains("          - 'mcp'\n"));
    assert!(!missing_patch.contains("--allow-write"));
    let missing_again = integration::trigger_pending_registration(&settings, missing_id, || {});
    assert!(!missing_again.started());
    assert_eq!(missing_again.status.state, Some(IntentState::Done));
    pass("M5.2-C missing install then available", "Pending preserved; later install triggers one read-only registration");

    // D) Duplicate trigger calls while the first job is in flight merge into
    // that job; after Done, further triggers never start again.
    let first = integration::trigger_pending_registration(&settings, normal_id, || {});
    assert!(first.started(), "{:?}", first.status);
    assert_eq!(first.status.state, Some(IntentState::InFlight), "{:?}", first.status);
    let second = integration::trigger_pending_registration(&settings, normal_id, || {});
    assert!(!second.started(), "second trigger started a duplicate job: {:?}", second.status);
    assert_eq!(second.status.state, Some(IntentState::InFlight), "second trigger did not merge into in-flight job: {:?}", second.status);
    let third = integration::trigger_pending_registration(&settings, normal_id, || {});
    assert!(!third.started(), "third trigger started a duplicate job: {:?}", third.status);
    assert!(matches!(third.status.state, Some(IntentState::InFlight) | Some(IntentState::Done)), "{:?}", third.status);
    let normal_result = wait_job(first.job.expect("normal registration job"), 180_000);
    assert!(normal_result.ok && normal_result.code == RegistrationCode::Registered, "{normal_result:?}");
    assert_eq!(normal_result.authorization_mode, Some(AuthorizationMode::ReadOnly));
    let normal_intent = integration::intent_status(&settings, normal_id);
    assert!(normal_intent.bound);
    assert_eq!(normal_intent.state, Some(IntentState::Done), "{:?}", normal_intent);
    assert!(normal_intent.read_only);
    assert_eq!(
        normal_intent.last_result.as_ref().map(|result| result.code),
        Some(RegistrationCode::Registered)
    );
    let normal_record = record_entry(&normal.record_file, &profile_key);
    let normal_registration_id = normal_record["registration_id"].as_str().expect("normal registration id").to_string();
    assert_eq!(normal_record["authorization_mode"].as_str(), Some("read_only"));
    assert_eq!(normal_record["server_name"].as_str(), Some(integration::server_name_for_instance(normal_id).as_str()));
    assert!(same_path_text(normal_record["program_path"].as_str().unwrap_or(""), &expected_exe));
    let normal_patch = read_text(&normal.bundle_dir.join("cordis.patch.yml"));
    assert!(normal_patch.contains("          - 'mcp'\n"));
    assert!(!normal_patch.contains("--allow-write"), "auto registration must never grant write");
    assert!(normal_patch.contains(&format!("DSH_LAUNCH_CONSOLE_MANAGED: '{normal_registration_id}'\n")));
    let normal_status = integration::status(&settings, normal_id);
    assert_eq!(normal_status.state, RegistrationState::Registered);
    assert_eq!(normal_status.authorization_mode, Some(AuthorizationMode::ReadOnly));
    let normal_again = integration::trigger_pending_registration(&settings, normal_id, || {});
    assert!(!normal_again.started());
    assert_eq!(normal_again.status.state, Some(IntentState::Done));
    pass("M5.2-D duplicate task merge / one-shot", "one job only; Done; read-only bundle; second/third/fourth triggers no-op");

    // E) Permission not inherited: an existing write-authorized registration
    // is not escalated/downgraded by a later read-only intent; the automatic
    // task must terminate as Conflict and leave the write registration intact.
    install_managed_version(&app_data, write_id, &dsh_package);
    let write_reg = integration::register(&settings, write_id, &RegisterOptions::with_write());
    assert!(write_reg.ok && write_reg.code == RegistrationCode::Registered, "{write_reg:?}");
    assert_eq!(write_reg.authorization_mode, Some(AuthorizationMode::Write));
    let write_patch_before = read_text(&write_target.bundle_dir.join("cordis.patch.yml"));
    assert!(write_patch_before.contains("--allow-write"));
    let write_record_before = read_text(&write_target.record_file);
    let write_created = integration::on_instance_created(&settings, write_id, true, || {});
    assert!(write_created.status.bound, "{:?}", write_created.status);
    assert_eq!(write_created.status.state, Some(IntentState::Pending));
    assert!(write_created.status.read_only);
    assert!(!write_created.started());
    let write_intent_doc = intent_entry(&write_target.intent_file, &profile_key);
    assert_eq!(write_intent_doc["authorization_mode"].as_str(), Some("read_only"));
    let write_triggered = integration::trigger_pending_registration(&settings, write_id, || {});
    assert!(write_triggered.started(), "{:?}", write_triggered.status);
    let write_attempt = wait_job(write_triggered.job.expect("write-target intent job"), 180_000);
    assert_eq!(write_attempt.code, RegistrationCode::Conflict, "intent must not inherit write: {write_attempt:?}");
    assert!(!write_attempt.ok);
    let write_intent_after = integration::intent_status(&settings, write_id);
    assert_eq!(write_intent_after.state, Some(IntentState::Done), "{:?}", write_intent_after);
    assert_eq!(
        write_intent_after.last_result.as_ref().map(|result| result.code),
        Some(RegistrationCode::Conflict)
    );
    assert_eq!(read_text(&write_target.record_file), write_record_before, "automatic intent must not alter existing write record");
    assert_eq!(read_text(&write_target.bundle_dir.join("cordis.patch.yml")), write_patch_before);
    let write_record_after = record_entry(&write_target.record_file, &profile_key);
    assert_eq!(write_record_after["authorization_mode"].as_str(), Some("write"));
    let write_status = integration::status(&settings, write_id);
    assert_eq!(write_status.state, RegistrationState::Registered);
    assert_eq!(write_status.authorization_mode, Some(AuthorizationMode::Write));
    let write_undo = integration::unregister(&settings, write_id);
    assert!(write_undo.ok && write_undo.code == RegistrationCode::Unregistered, "{write_undo:?}");
    assert!(!write_target.intent_file.exists());
    assert!(!write_target.record_file.exists());
    pass("M5.2-E permission not inherited", "new intent is read_only; existing write record preserved; auto task Conflicts, then cleanup");

    // F) Cancel a Pending intent; non-binding edits preserve it; Profile /
    // home / version changes invalidate it permanently (switching back does
    // not revive it).
    let cancel_created = integration::on_instance_created(&settings, cancel_id, true, || {});
    assert!(cancel_created.status.bound);
    assert_eq!(cancel_created.status.state, Some(IntentState::Pending));
    assert!(cancel_target.intent_file.exists());
    let revoked = integration::revoke_create_intent(&settings, cancel_id);
    assert!(!revoked.bound, "{:?}", revoked);
    assert!(!cancel_target.intent_file.exists(), "cancel must delete the intent file");
    assert!(!cancel_target.record_file.exists());
    let after_revoke = integration::trigger_pending_registration(&settings, cancel_id, || {});
    assert!(!after_revoke.started());
    assert!(!after_revoke.status.bound);
    assert!(!cancel_target.record_file.exists());

    let rebound = integration::on_instance_created(&settings, cancel_id, true, || {});
    assert!(rebound.status.bound);
    assert_eq!(rebound.status.state, Some(IntentState::Pending));
    let mut renamed = settings.clone();
    {
        let instance = renamed.instances.iter_mut().find(|item| item.id == cancel_id).unwrap();
        let old_name = instance.name.clone();
        instance.name = format!("{old_name} renamed");
        instance.port = instance.port.saturating_add(1);
    }
    let preserved = integration::on_instance_config_changed(&renamed, cancel_id);
    assert!(preserved.bound, "name/port edits must not invalidate the intent: {:?}", preserved);
    assert_eq!(preserved.state, Some(IntentState::Pending));
    assert!(cancel_target.intent_file.exists());

    let mut profile_changed = settings.clone();
    profile_changed.instances.iter_mut().find(|item| item.id == cancel_id).unwrap().profile = "tui".to_string();
    let profile_invalidated = integration::on_instance_config_changed(&profile_changed, cancel_id);
    assert!(!profile_invalidated.bound, "{:?}", profile_invalidated);
    assert!(!cancel_target.intent_file.exists());
    let profile_back = integration::intent_status(&settings, cancel_id);
    assert!(!profile_back.bound, "switching back must not revive the old intent");
    assert!(!integration::trigger_pending_registration(&settings, cancel_id, || {}).started());

    let rebound_home = integration::on_instance_created(&settings, cancel_id, true, || {});
    assert!(rebound_home.status.bound);
    assert_eq!(rebound_home.status.state, Some(IntentState::Pending));
    let mut home_changed = settings.clone();
    home_changed.instances.iter_mut().find(|item| item.id == cancel_id).unwrap().own_home = false;
    let home_invalidated = integration::on_instance_config_changed(&home_changed, cancel_id);
    assert!(!home_invalidated.bound, "{:?}", home_invalidated);
    assert!(!cancel_target.intent_file.exists());
    let home_back = integration::intent_status(&settings, cancel_id);
    assert!(!home_back.bound);
    assert!(!integration::trigger_pending_registration(&settings, cancel_id, || {}).started());

    let rebound_version = integration::on_instance_created(&settings, cancel_id, true, || {});
    assert!(rebound_version.status.bound);
    assert_eq!(rebound_version.status.state, Some(IntentState::Pending));
    let mut version_changed = settings.clone();
    version_changed.instances.iter_mut().find(|item| item.id == cancel_id).unwrap().version = String::new();
    let version_invalidated = integration::on_instance_config_changed(&version_changed, cancel_id);
    assert!(!version_invalidated.bound, "{:?}", version_invalidated);
    assert!(!cancel_target.intent_file.exists());
    let version_back = integration::intent_status(&settings, cancel_id);
    assert!(!version_back.bound);
    assert!(!integration::trigger_pending_registration(&settings, cancel_id, || {}).started());
    assert!(!cancel_target.record_file.exists());
    pass("M5.2-F cancel / switch invalidation", "cancel clears Pending; profile/home/version changes invalidate and never revive");

    // G) A failing automatic attempt terminates once, does not block the
    // caller, does not retry, and leaves no registration record.
    install_managed_version(&app_data, fail_id, &dsh_package);
    fs::create_dir_all(&fail_target.bundle_dir).expect("create conflicting unmanaged bundle dir");
    fs::write(fail_target.bundle_dir.join("package.json"), "{\"name\":\"qa-conflict\"}").expect("write conflict bundle");
    let fail_profile_before = profile_snapshot(&fail_target.profile_dir);
    let fail_created = integration::on_instance_created(&settings, fail_id, true, || {});
    assert!(fail_created.status.bound);
    assert_eq!(fail_created.status.state, Some(IntentState::Pending));
    assert!(!fail_created.started());
    assert!(!fail_target.record_file.exists());
    assert_eq!(profile_snapshot(&fail_target.profile_dir), fail_profile_before);
    let trigger_started = Instant::now();
    let fail_triggered = integration::trigger_pending_registration(&settings, fail_id, || {});
    let trigger_elapsed = trigger_started.elapsed();
    assert!(fail_triggered.started(), "{:?}", fail_triggered.status);
    assert_eq!(fail_triggered.status.state, Some(IntentState::InFlight));
    assert!(
        trigger_elapsed < Duration::from_secs(5),
        "trigger_pending_registration blocked the caller for {trigger_elapsed:?}"
    );
    let fail_result = wait_job(fail_triggered.job.expect("failing intent job"), 180_000);
    assert_eq!(fail_result.code, RegistrationCode::Conflict, "{fail_result:?}");
    assert!(!fail_result.ok);
    let fail_intent = integration::intent_status(&settings, fail_id);
    assert_eq!(fail_intent.state, Some(IntentState::Done), "{:?}", fail_intent);
    assert_eq!(
        fail_intent.last_result.as_ref().map(|result| result.code),
        Some(RegistrationCode::Conflict)
    );
    assert!(!fail_target.record_file.exists(), "failed attempt must not write a record");
    assert_eq!(profile_snapshot(&fail_target.profile_dir), fail_profile_before);
    let fail_retry = integration::trigger_pending_registration(&settings, fail_id, || {});
    assert!(!fail_retry.started(), "Done intent must not retry");
    assert_eq!(fail_retry.status.state, Some(IntentState::Done));
    std::thread::sleep(Duration::from_millis(300));
    assert!(!fail_target.record_file.exists(), "failure must not leave a late registration");
    let fail_intent_later = integration::intent_status(&settings, fail_id);
    assert_eq!(fail_intent_later.state, Some(IntentState::Done));
    fs::remove_dir_all(&fail_target.bundle_dir).expect("remove conflict bundle dir");
    let fail_revoked = integration::revoke_create_intent(&settings, fail_id);
    assert!(!fail_revoked.bound);
    assert!(!fail_target.intent_file.exists());
    println!(
        "INFO failure trigger returned in {:.1} ms; result={:?}; intent={:?}",
        trigger_elapsed.as_secs_f64() * 1000.0,
        fail_result.code,
        fail_intent_later.state
    );
    pass("M5.2-G failure non-blocking / no retry", "background Conflict; Done; no record; no retry; cleanup");

    // Final normal state: intent Done + read-only registration, used for the
    // real DSH Web host status phase after the frozen product exe is restored.
    let final_normal_intent = integration::intent_status(&settings, normal_id);
    assert_eq!(final_normal_intent.state, Some(IntentState::Done), "{:?}", final_normal_intent);
    assert!(final_normal_intent.read_only);
    assert_eq!(final_normal_intent.last_result.as_ref().map(|result| result.ok), Some(true));
    let final_normal_status = integration::status(&settings, normal_id);
    assert_eq!(final_normal_status.state, RegistrationState::Registered);
    assert_eq!(final_normal_status.authorization_mode, Some(AuthorizationMode::ReadOnly));
    let final_record = record_entry(&normal.record_file, &profile_key);
    let normal_program_path = final_record["program_path"].as_str().expect("normal program_path").to_string();
    let normal_server_name = final_record["server_name"].as_str().expect("normal server_name").to_string();
    assert_eq!(normal_server_name, integration::server_name_for_instance(normal_id));
    let profile_manifest = read_json(&normal.profile_dir.join("package.json"));
    assert!(profile_manifest["dependencies"].get(&package_name).is_some());
    assert!(
        profile_manifest["dsh"]["profile"]["bundles"]
            .as_array()
            .unwrap_or_else(|| panic!("profile bundles missing"))
            .iter()
            .any(|item| item.as_str() == Some(package_name.as_str()))
    );

    let state_path = PathBuf::from(required_env("DSH_LAUNCH_CONSOLE_M5QA_STATE"));
    let state = serde_json::json!({
        "instanceId": normal_id,
        "serverName": normal_server_name,
        "instanceHome": normal.instance_home.to_string_lossy(),
        "profileDir": normal.profile_dir.to_string_lossy(),
        "bundleDir": normal.bundle_dir.to_string_lossy(),
        "recordPath": normal.record_file.to_string_lossy(),
        "intentPath": normal.intent_file.to_string_lossy(),
        "launcherExe": expected_exe.to_string_lossy(),
        "programPath": normal_program_path,
        "registrationId": normal_registration_id,
        "authorizationMode": "read_only",
        "runRoot": run_root,
        "instanceIds": {
            "off": off_id,
            "normal": normal_id,
            "missing": missing_id,
            "write": write_id,
            "cancel": cancel_id,
            "fail": fail_id,
        },
        "missing": {
            "instanceId": missing_id,
            "recordPath": missing.record_file.to_string_lossy(),
            "instanceHome": missing.instance_home.to_string_lossy(),
            "serverName": integration::server_name_for_instance(missing_id),
            "entry": managed_version_entry(&app_data, missing_id).to_string_lossy(),
        },
        "normalEntry": managed_version_entry(&app_data, normal_id).to_string_lossy(),
    });
    fs::write(&state_path, serde_json::to_string_pretty(&state).expect("serialize state"))
        .unwrap_or_else(|error| panic!("write state {}: {error}", state_path.display()));
    pass("M5.2-H final state", &format!("normal intent Done; registered read-only; state={}", state_path.display()));
    println!("M5QA_M5_2_RUST_TEST=PASS");
}
