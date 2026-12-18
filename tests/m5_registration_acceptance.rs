//! W41 M5.1 independent acceptance — real product library, isolated environment.
//!
//! This test intentionally calls the product `dsh_launch_console` library
//! (integration + settings) instead of reimplementing registration rules. It
//! is ignored by default and must be launched through the isolated runner in
//! `.dev/m5-qa` so the test executable itself is staged at the frozen launcher
//! path (the product records `current_exe()` as the managed MCP program path).
//!
//! The runner creates the isolated DSH_HOME / TEMP / APPDATA / data dirs, a
//! real instance through the product CLI, and a workspace-local global DSH
//! junction. Only the QA run directory is written.

use dsh_launch_console::integration::{
    self, AuthorizationMode, BlockReason, RegisterOptions, RegistrationCode, RegistrationState,
    RECORD_FORMAT_VERSION, VERIFIED_DSH_VERSION,
};
use dsh_launch_console::settings::{InstanceConfig, Settings};
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

fn required_env(key: &str) -> String {
    std::env::var(key).unwrap_or_else(|_| {
        panic!(
            "missing {key}; run this test through .dev/m5-qa/run-m5-1-acceptance (never cargo test directly)"
        )
    })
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

fn pass(label: &str, detail: &str) {
    println!("PASS {label} :: {detail}");
}

fn assert_no_run_root_leak(run_root: &str, message: &str, log_tail: &[String], label: &str) {
    assert!(
        !message.contains(run_root),
        "{label}: result message leaked the absolute run root"
    );
    let joined = log_tail.join("\n");
    assert!(
        !joined.contains(run_root),
        "{label}: result log_tail leaked the absolute run root"
    );
}

fn assert_registered_read_only(settings: &Settings, instance_id: &str, expected_server: &str) {
    let status = integration::status(settings, instance_id);
    assert_eq!(
        status.state,
        RegistrationState::Registered,
        "status after registration: {status:?}"
    );
    assert_eq!(
        status.authorization_mode,
        Some(AuthorizationMode::ReadOnly)
    );
    assert_eq!(status.server_name.as_deref(), Some(expected_server));
    assert_eq!(status.profile, "web");
    assert_eq!(status.instance_id, instance_id);
    assert!(status.registration_id.is_some());
}

fn assert_manifest_trace(profile_dir: &Path, package_name: &str, present: bool) {
    let manifest = read_json(&profile_dir.join("package.json"));
    let dependency_present = manifest
        .get("dependencies")
        .and_then(|deps| deps.get(package_name))
        .is_some();
    let bundle_selected = manifest
        .pointer("/dsh/profile/bundles")
        .and_then(|bundles| bundles.as_array())
        .map(|bundles| bundles.iter().any(|item| item.as_str() == Some(package_name)))
        .unwrap_or(false);
    assert_eq!(dependency_present, present, "profile dependency trace");
    assert_eq!(bundle_selected, present, "profile bundle-selection trace");
    if present {
        let installed = profile_dir
            .join("node_modules")
            .join(package_name)
            .join("package.json");
        assert!(installed.is_file(), "installed bundle manifest missing: {}", installed.display());
        let installed_doc = read_json(&installed);
        assert_eq!(installed_doc["name"].as_str(), Some(package_name));
    }
}

#[test]
#[ignore = "requires isolated M5 QA environment via .dev/m5-qa runner"]
fn m5_1_registration_acceptance() {
    assert_eq!(
        std::env::var("DSH_LAUNCH_CONSOLE_M5QA").as_deref(),
        Ok("1"),
        "set DSH_LAUNCH_CONSOLE_M5QA=1 via the isolated runner"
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

    let instance_id = required_env("DSH_LAUNCH_CONSOLE_M5QA_INSTANCE_ID");
    assert!(!instance_id.trim().is_empty() && instance_id != "global");
    let run_root = required_env("DSH_LAUNCH_CONSOLE_M5QA_RUN_ROOT");
    let app_data = PathBuf::from(required_env("DSH_LAUNCH_CONSOLE_DATA"));
    let profile_key = integration::profile_key("web");
    let package_name = format!("@dsh-launch-console/mcp-{}", profile_key);
    let server_name = integration::server_name_for_instance(&instance_id);
    let mutex_name = required_env("DSH_LAUNCH_CONSOLE_MUTEX");
    let ctl_file = std::env::temp_dir().join("DSH-Launch-Console-ctl.json");

    let instance_dir = app_data.join("instances").join(&instance_id);
    let instance_home = instance_dir.join("home");
    let integration_dir = instance_dir.join("integration");
    let record_path = integration_dir.join("mcp-registration.json");
    let bundle_dir = integration_dir.join("bundles").join(&profile_key);
    let profile_dir = instance_home.join("profiles").join("web");
    let manifest_path = profile_dir.join("package.json");
    let package_json_path = bundle_dir.join("package.json");
    let patch_path = bundle_dir.join("cordis.patch.yml");

    println!("INFO run_root={run_root}");
    println!("INFO instance_id={instance_id} server_name={server_name}");
    println!("INFO current_exe={}", current_exe.display());

    let settings = Settings::load();
    let instance = settings
        .find_instance(&instance_id)
        .unwrap_or_else(|| panic!("instance {instance_id} missing from isolated settings"))
        .clone();
    assert_eq!(instance.id, instance_id);
    assert!(instance.own_home, "target instance must own its DSH_HOME");
    assert!(instance.home.trim().is_empty(), "target instance must use self-managed home");
    assert_eq!(instance.profile_or_default(), "web");
    assert!(instance.version.trim().is_empty(), "target instance uses global DSH install");
    assert_eq!(instance.resolved_home(), instance_home);

    // 0) Read-only environment precheck and initial state.
    let env_check = integration::check_environment(&settings, &instance_id);
    assert!(env_check.eligible, "check_environment blocked: {env_check:?}");
    assert_eq!(env_check.block_reason, None);
    assert!(
        env_check.message.contains(VERIFIED_DSH_VERSION),
        "env message missing verified DSH version: {}",
        env_check.message
    );
    let initial_status = integration::status(&settings, &instance_id);
    assert_eq!(initial_status.state, RegistrationState::NotRegistered, "initial: {initial_status:?}");
    assert!(!record_path.exists(), "fresh run must not have a registration record");
    assert!(!bundle_dir.exists(), "fresh run must not have a managed bundle");
    pass("0 environment eligible / initial not registered", &format!("instance={instance_id} dsh={VERIFIED_DSH_VERSION}"));

    // 1) Default read-only registration via the real product library.
    let first = integration::register(&settings, &instance_id, &RegisterOptions::read_only());
    assert_eq!(first.code, RegistrationCode::Registered, "first register: {first:?}");
    assert!(first.ok && first.changed, "first register flags: {first:?}");
    assert!(!first.timed_out, "first register timed out: {first:?}");
    assert_eq!(first.instance_id, instance_id);
    assert_eq!(first.profile, "web");
    assert_eq!(first.authorization_mode, Some(AuthorizationMode::ReadOnly));
    assert_eq!(first.server_name.as_deref(), Some(server_name.as_str()));
    assert_no_run_root_leak(&run_root, &first.message, &first.log_tail, "register read-only");

    let record_doc = read_json(&record_path);
    assert_eq!(record_doc["format_version"].as_u64(), Some(RECORD_FORMAT_VERSION as u64));
    let profiles = record_doc["profiles"].as_object().expect("profiles object");
    let rec = profiles
        .get(profile_key.as_str())
        .unwrap_or_else(|| panic!("missing profile key {profile_key} in record"));
    let registration_id = rec["registration_id"].as_str().expect("registration_id").to_string();
    let row_id = rec["row_id"].as_str().expect("row_id").to_string();
    let record_program_path = rec["program_path"].as_str().expect("program_path").to_string();
    assert_eq!(first.registration_id.as_deref(), Some(registration_id.as_str()));
    assert_eq!(rec["format_version"].as_u64(), Some(RECORD_FORMAT_VERSION as u64));
    assert_eq!(rec["instance_id"].as_str(), Some(instance_id.as_str()));
    assert_eq!(rec["profile"].as_str(), Some("web"));
    assert_eq!(rec["package_name"].as_str(), Some(package_name.as_str()));
    assert_eq!(rec["server_name"].as_str(), Some(server_name.as_str()));
    assert_eq!(rec["launcher_version"].as_str(), Some(env!("CARGO_PKG_VERSION")));
    assert_eq!(rec["dsh_version"].as_str(), Some(VERIFIED_DSH_VERSION));
    assert_eq!(rec["transport"].as_str(), Some("stdio"));
    assert_eq!(rec["authorization_mode"].as_str(), Some("read_only"));
    assert_eq!(rec["auto_maintenance"].as_bool(), Some(false));
    assert!(rec["last_verified_at"].is_null());
    assert_eq!(rec["last_check"]["status"].as_str(), Some("registered"));
    assert!(same_path_text(&record_program_path, &expected_exe), "record program_path={record_program_path}");
    assert!(
        same_path_text(rec["dsh_home"].as_str().unwrap_or(""), &instance_home),
        "record dsh_home mismatch"
    );
    assert!(Path::new(&record_program_path).is_absolute());
    pass("1 read-only registration", &format!("registration_id={registration_id} row_id={row_id}"));

    // Generated bundle contents: read-only args and explicit managed identity.
    let bundle_pkg = read_json(&package_json_path);
    assert_eq!(bundle_pkg["name"].as_str(), Some(package_name.as_str()));
    assert_eq!(bundle_pkg["version"].as_str(), Some("1.0.0"));
    assert_eq!(bundle_pkg["private"].as_bool(), Some(true));
    assert_eq!(bundle_pkg["dsh"]["bundle"]["patch"].as_str(), Some("./cordis.patch.yml"));

    let patch = read_text(&patch_path);
    assert!(patch.contains(&format!("    - id: {row_id}\n")), "bundle row id missing");
    assert!(patch.contains("      name: '@deepseek-ai/dsh-mcp-client'\n"));
    assert!(patch.contains(&format!("        serverName: {server_name}\n")));
    assert!(patch.contains(&record_program_path), "bundle command does not match record program_path");
    assert!(patch.contains("          - 'mcp'\n"), "read-only bundle must pass mcp");
    assert!(!patch.contains("--allow-write"), "read-only bundle must not authorize writes");
    assert!(patch.contains(&format!("          DSH_LAUNCH_CONSOLE_INSTANCE: '{instance_id}'\n")));
    assert!(patch.contains(&format!("          DSH_LAUNCH_CONSOLE_CTL: '{}'\n", ctl_file.display())));
    assert!(patch.contains(&format!("          DSH_LAUNCH_CONSOLE_DATA: '{}'\n", app_data.display())));
    assert!(patch.contains(&format!("          DSH_LAUNCH_CONSOLE_MUTEX: '{mutex_name}'\n")));
    assert!(patch.contains(&format!("          DSH_LAUNCH_CONSOLE_MANAGED: '{registration_id}'\n")));
    assert!(patch.contains("        toolCallTimeoutMs: 90000\n"));
    assert!(patch.contains("        startupTimeoutMs: 30000\n"));
    assert!(patch.contains("        failOnStartupError: false\n"));
    assert!(!patch.contains("        cwd:"), "product bundle should not pin a cwd");
    pass("2 generated bundle", "read-only args + full identity env + managed marker");

    // Official plugin add initializes the web Profile and links the bundle.
    assert_manifest_trace(&profile_dir, &package_name, true);
    let manifest = read_json(&manifest_path);
    let bundles = manifest
        .pointer("/dsh/profile/bundles")
        .and_then(|value| value.as_array())
        .expect("profile bundles array");
    assert!(bundles.iter().any(|item| item.as_str() == Some("@deepseek-ai/dsh-base")));
    assert!(bundles.iter().any(|item| item.as_str() == Some("@deepseek-ai/dsh-web-app")));
    pass("3 profile installed", &format!("package={package_name} bundles={}", bundles.len()));

    assert_registered_read_only(&settings, &instance_id, &server_name);
    let registered_status = integration::status(&settings, &instance_id);
    assert_eq!(registered_status.registration_id.as_deref(), Some(registration_id.as_str()));
    assert_eq!(registered_status.launcher_version.as_deref(), Some(env!("CARGO_PKG_VERSION")));
    assert_eq!(registered_status.dsh_version.as_deref(), Some(VERIFIED_DSH_VERSION));
    pass("4 status registered", &format!("state={:?}", registered_status.state));

    // 2) Idempotent read-only register: no changes.
    let saved_record = read_text(&record_path);
    let saved_bundle_pkg = read_text(&package_json_path);
    let saved_patch = read_text(&patch_path);
    let saved_manifest = read_text(&manifest_path);
    let again = integration::register(&settings, &instance_id, &RegisterOptions::read_only());
    assert_eq!(again.code, RegistrationCode::AlreadyRegistered, "idempotent: {again:?}");
    assert!(again.ok && !again.changed, "idempotent flags: {again:?}");
    assert_eq!(again.registration_id.as_deref(), Some(registration_id.as_str()));
    assert_eq!(read_text(&record_path), saved_record, "idempotent register changed the record");
    assert_eq!(read_text(&package_json_path), saved_bundle_pkg, "idempotent register changed bundle package");
    assert_eq!(read_text(&patch_path), saved_patch, "idempotent register changed bundle patch");
    assert_eq!(read_text(&manifest_path), saved_manifest, "idempotent register changed profile manifest");
    pass("5 idempotent register", "AlreadyRegistered, no byte changes");

    // 3) Write escalation on an existing read-only registration is a conflict.
    let escalate = integration::register(&settings, &instance_id, &RegisterOptions::with_write());
    assert_eq!(escalate.code, RegistrationCode::Conflict, "write escalation: {escalate:?}");
    assert!(!escalate.changed, "write escalation must not change files: {escalate:?}");
    assert_eq!(escalate.authorization_mode, Some(AuthorizationMode::ReadOnly));
    assert_eq!(read_text(&patch_path), saved_patch, "write escalation altered the bundle");
    assert!(!read_text(&patch_path).contains("--allow-write"));
    assert_eq!(read_text(&record_path), saved_record, "write escalation altered the record");
    pass("6 write escalation refused", "Conflict, read-only bundle/record unchanged");

    // 4) Hand-edit conflict: managed bundle patch.
    fs::write(&patch_path, format!("{saved_patch}\n# QA hand edit\n")).expect("write tampered patch");
    let tampered_patch = read_text(&patch_path);
    assert_eq!(
        integration::status(&settings, &instance_id).state,
        RegistrationState::Conflict,
        "status must report Conflict for a hand-edited bundle"
    );
    let reg_conflict = integration::register(&settings, &instance_id, &RegisterOptions::read_only());
    assert_eq!(reg_conflict.code, RegistrationCode::Conflict, "register on tampered bundle: {reg_conflict:?}");
    assert!(!reg_conflict.changed);
    let undo_conflict = integration::unregister(&settings, &instance_id);
    assert_eq!(undo_conflict.code, RegistrationCode::Conflict, "unregister on tampered bundle: {undo_conflict:?}");
    assert!(!undo_conflict.changed);
    assert!(record_path.exists(), "conflict must not delete the registration record");
    assert!(bundle_dir.exists(), "conflict must not delete the managed bundle");
    assert_eq!(read_text(&patch_path), tampered_patch, "conflict must not overwrite the hand edit");
    assert_eq!(read_text(&manifest_path), saved_manifest, "conflict must not alter the profile manifest");
    fs::write(&patch_path, &saved_patch).expect("restore bundle patch");
    assert_eq!(integration::status(&settings, &instance_id).state, RegistrationState::Registered);
    pass("7 hand-edited bundle conflict", "status/register/unregister Conflict, files preserved");

    // 4b) Hand-edit conflict: profile manifest dependency redirect.
    let mut tampered_manifest: Value = serde_json::from_str(&saved_manifest).expect("parse manifest");
    tampered_manifest["dependencies"][package_name.as_str()] =
        Value::String("link:C:/nonexistent/m5qa-tamper".to_string());
    let tampered_manifest_text = serde_json::to_string_pretty(&tampered_manifest).expect("serialize manifest");
    fs::write(&manifest_path, &tampered_manifest_text).expect("write tampered manifest");
    assert_eq!(
        integration::status(&settings, &instance_id).state,
        RegistrationState::Conflict,
        "status must report Conflict for a hand-edited profile manifest"
    );
    let reg_manifest_conflict =
        integration::register(&settings, &instance_id, &RegisterOptions::read_only());
    assert_eq!(reg_manifest_conflict.code, RegistrationCode::Conflict, "register on tampered manifest: {reg_manifest_conflict:?}");
    assert!(!reg_manifest_conflict.changed);
    let undo_manifest_conflict = integration::unregister(&settings, &instance_id);
    assert_eq!(undo_manifest_conflict.code, RegistrationCode::Conflict, "unregister on tampered manifest: {undo_manifest_conflict:?}");
    assert!(!undo_manifest_conflict.changed);
    assert_eq!(read_text(&manifest_path), tampered_manifest_text, "conflict must not overwrite the manifest");
    assert!(record_path.exists() && bundle_dir.exists());
    fs::write(&manifest_path, &saved_manifest).expect("restore profile manifest");
    assert_eq!(integration::status(&settings, &instance_id).state, RegistrationState::Registered);
    pass("8 hand-edited profile manifest conflict", "status/register/unregister Conflict, files preserved");

    // 5) Unregister via official plugin remove, then idempotent unregister.
    let undo = integration::unregister(&settings, &instance_id);
    assert_eq!(undo.code, RegistrationCode::Unregistered, "unregister: {undo:?}");
    assert!(undo.ok && undo.changed, "unregister flags: {undo:?}");
    assert!(!record_path.exists(), "unregister must remove the registration record");
    assert!(!bundle_dir.exists(), "unregister must remove the managed bundle source");
    assert_manifest_trace(&profile_dir, &package_name, false);
    assert_eq!(integration::status(&settings, &instance_id).state, RegistrationState::NotRegistered);
    let undo_again = integration::unregister(&settings, &instance_id);
    assert_eq!(undo_again.code, RegistrationCode::AlreadyUnregistered, "idempotent unregister: {undo_again:?}");
    assert!(undo_again.ok && !undo_again.changed, "idempotent unregister flags: {undo_again:?}");
    pass("9 unregister / idempotent unregister", "record+bundle removed, profile cleaned");

    // 6) Explicit write authorization, then cleanup and final read-only state.
    let write_reg = integration::register(&settings, &instance_id, &RegisterOptions::with_write());
    assert_eq!(write_reg.code, RegistrationCode::Registered, "write register: {write_reg:?}");
    assert!(write_reg.ok && write_reg.changed);
    assert_eq!(write_reg.authorization_mode, Some(AuthorizationMode::Write));
    let write_patch = read_text(&patch_path);
    assert!(write_patch.contains("          - 'mcp'\n          - '--allow-write'\n"), "write bundle args");
    let write_record = read_json(&record_path);
    let write_rec = write_record["profiles"]
        .get(profile_key.as_str())
        .expect("write record entry");
    assert_eq!(write_rec["authorization_mode"].as_str(), Some("write"));
    assert_eq!(write_rec["server_name"].as_str(), Some(server_name.as_str()));
    assert_eq!(write_rec["row_id"].as_str(), Some(row_id.as_str()), "row_id must stay stable for the target");
    assert_eq!(
        write_rec["registration_id"].as_str() != Some(registration_id.as_str()),
        true,
        "re-registration should mint a new registration id"
    );
    let downgrade = integration::register(&settings, &instance_id, &RegisterOptions::read_only());
    assert_eq!(downgrade.code, RegistrationCode::Conflict, "read-only request against write registration: {downgrade:?}");
    assert!(!downgrade.changed);
    assert!(read_text(&patch_path).contains("--allow-write"));
    let undo_write = integration::unregister(&settings, &instance_id);
    assert_eq!(undo_write.code, RegistrationCode::Unregistered, "write unregister: {undo_write:?}");
    assert!(undo_write.ok && undo_write.changed);
    assert!(!record_path.exists() && !bundle_dir.exists());
    assert_manifest_trace(&profile_dir, &package_name, false);
    pass("10 explicit write registration", "write args generated; downgrade refused; cleaned");

    // 7) Final read-only registration through the same spawned-job path the GUI uses.
    let notified = Arc::new(AtomicBool::new(false));
    let notified_clone = notified.clone();
    let job = integration::spawn_register(
        settings.clone(),
        instance_id.clone(),
        RegisterOptions::read_only(),
        move || notified_clone.store(true, Ordering::SeqCst),
    );
    let final_reg = job.wait();
    assert_eq!(final_reg.code, RegistrationCode::Registered, "spawn_register final: {final_reg:?}");
    assert!(final_reg.ok && final_reg.changed);
    assert_eq!(final_reg.authorization_mode, Some(AuthorizationMode::ReadOnly));
    let notify_deadline = Instant::now() + Duration::from_secs(2);
    while !notified.load(Ordering::SeqCst) && Instant::now() < notify_deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(notified.load(Ordering::SeqCst), "spawn_register notify callback was not invoked");
    let final_registration_id = final_reg.registration_id.clone().expect("final registration id");
    let final_record = read_json(&record_path);
    let final_rec = final_record["profiles"]
        .get(profile_key.as_str())
        .expect("final record entry");
    assert_eq!(final_rec["registration_id"].as_str(), Some(final_registration_id.as_str()));
    assert_eq!(final_rec["authorization_mode"].as_str(), Some("read_only"));
    assert_eq!(final_rec["row_id"].as_str(), Some(row_id.as_str()), "row_id stable across cycles");
    assert_eq!(final_rec["server_name"].as_str(), Some(server_name.as_str()));
    assert!(!read_text(&patch_path).contains("--allow-write"));
    assert_manifest_trace(&profile_dir, &package_name, true);
    assert_registered_read_only(&settings, &instance_id, &server_name);
    let final_status = integration::status(&settings, &instance_id);
    assert_eq!(final_status.registration_id.as_deref(), Some(final_registration_id.as_str()));
    pass("11 final read-only registration via spawn_register", &format!("registration_id={final_registration_id}"));

    // 8) Global, shared, custom-home and non-web profile must all be refused
    // without creating integration artifacts or touching the target home.
    let mut blocked_settings = settings.clone();
    if blocked_settings.find_instance("global").is_none() {
        blocked_settings.instances.push(InstanceConfig {
            id: "global".to_string(),
            name: "global".to_string(),
            port: 3080,
            profile: "web".to_string(),
            own_home: false,
            version: String::new(),
            ..Default::default()
        });
    }
    let global_check = integration::check_environment(&blocked_settings, "global");
    assert!(!global_check.eligible);
    assert_eq!(global_check.block_reason, Some(BlockReason::GlobalInstance));
    let global_status = integration::status(&blocked_settings, "global");
    assert_eq!(global_status.state, RegistrationState::Blocked);
    assert_eq!(global_status.block_reason, Some(BlockReason::GlobalInstance));
    let global_reg = integration::register(&blocked_settings, "global", &RegisterOptions::read_only());
    assert_eq!(global_reg.code, RegistrationCode::Blocked, "global register: {global_reg:?}");
    assert!(!global_reg.changed);
    let global_undo = integration::unregister(&blocked_settings, "global");
    assert_eq!(global_undo.code, RegistrationCode::Blocked, "global unregister: {global_undo:?}");
    assert!(!global_undo.changed);
    assert!(!app_data.join("instances").join("global").join("integration").exists());
    pass("12 global instance refused", "Blocked/GlobalInstance, no artifacts");

    let shared_id = "m5qa_shared_instance";
    blocked_settings.instances.push(InstanceConfig {
        id: shared_id.to_string(),
        name: "m5qa-shared".to_string(),
        port: 3197,
        profile: "web".to_string(),
        own_home: false,
        version: String::new(),
        ..Default::default()
    });
    let shared_check = integration::check_environment(&blocked_settings, shared_id);
    assert!(!shared_check.eligible);
    assert_eq!(shared_check.block_reason, Some(BlockReason::SharedOrCustomHome));
    assert_eq!(integration::status(&blocked_settings, shared_id).block_reason, Some(BlockReason::SharedOrCustomHome));
    let shared_reg = integration::register(&blocked_settings, shared_id, &RegisterOptions::read_only());
    assert_eq!(shared_reg.code, RegistrationCode::Blocked, "shared register: {shared_reg:?}");
    assert!(!shared_reg.changed);
    let shared_undo = integration::unregister(&blocked_settings, shared_id);
    assert_eq!(shared_undo.code, RegistrationCode::Blocked);
    assert!(!shared_undo.changed);
    assert!(!app_data.join("instances").join(shared_id).exists(), "blocked shared instance dir was created");
    pass("13 shared-home instance refused", "Blocked/SharedOrCustomHome, no instance dir");

    let custom_id = "m5qa_custom_instance";
    let custom_home = PathBuf::from(&run_root).join("custom-home-must-not-exist");
    blocked_settings.instances.push(InstanceConfig {
        id: custom_id.to_string(),
        name: "m5qa-custom".to_string(),
        port: 3198,
        profile: "web".to_string(),
        own_home: true,
        home: custom_home.to_string_lossy().to_string(),
        version: String::new(),
        ..Default::default()
    });
    let custom_check = integration::check_environment(&blocked_settings, custom_id);
    assert!(!custom_check.eligible);
    assert_eq!(custom_check.block_reason, Some(BlockReason::SharedOrCustomHome));
    let custom_status = integration::status(&blocked_settings, custom_id);
    assert_eq!(custom_status.state, RegistrationState::Blocked);
    assert_eq!(custom_status.block_reason, Some(BlockReason::SharedOrCustomHome));
    let custom_reg = integration::register(&blocked_settings, custom_id, &RegisterOptions::read_only());
    assert_eq!(custom_reg.code, RegistrationCode::Blocked, "custom home register: {custom_reg:?}");
    assert!(!custom_reg.changed);
    let custom_undo = integration::unregister(&blocked_settings, custom_id);
    assert_eq!(custom_undo.code, RegistrationCode::Blocked);
    assert!(!custom_undo.changed);
    assert!(!custom_home.exists(), "blocked custom home directory was created");
    assert!(!app_data.join("instances").join(custom_id).exists());
    pass("14 custom-home instance refused", "Blocked/SharedOrCustomHome, no custom/instance dir");

    let other_profile_id = "m5qa_other_profile";
    blocked_settings.instances.push(InstanceConfig {
        id: other_profile_id.to_string(),
        name: "m5qa-tui".to_string(),
        port: 3199,
        profile: "tui".to_string(),
        own_home: true,
        version: String::new(),
        ..Default::default()
    });
    let profile_check = integration::check_environment(&blocked_settings, other_profile_id);
    assert!(!profile_check.eligible);
    assert_eq!(profile_check.block_reason, Some(BlockReason::UnsupportedProfile));
    let profile_reg = integration::register(&blocked_settings, other_profile_id, &RegisterOptions::read_only());
    assert_eq!(profile_reg.code, RegistrationCode::Blocked);
    assert!(!profile_reg.changed);
    assert!(!app_data.join("instances").join(other_profile_id).exists());
    pass("15 non-web profile refused", "Blocked/UnsupportedProfile, no instance dir");

    // 9) Hand state to the isolated DSH Web status phase.
    let state_path = PathBuf::from(required_env("DSH_LAUNCH_CONSOLE_M5QA_STATE"));
    let state = serde_json::json!({
        "instanceId": instance_id,
        "profile": "web",
        "serverName": server_name,
        "packageName": package_name,
        "rowId": row_id,
        "registrationId": final_registration_id,
        "authorizationMode": "read_only",
        "instanceHome": instance_home.to_string_lossy(),
        "profileDir": profile_dir.to_string_lossy(),
        "bundleDir": bundle_dir.to_string_lossy(),
        "recordPath": record_path.to_string_lossy(),
        "launcherExe": expected_exe.to_string_lossy(),
        "programPath": record_program_path,
        "appDataDir": app_data.to_string_lossy(),
        "tempDir": std::env::temp_dir().to_string_lossy(),
        "mutexName": mutex_name,
        "ctlFile": ctl_file.to_string_lossy(),
        "runRoot": run_root,
    });
    fs::write(&state_path, serde_json::to_string_pretty(&state).expect("serialize state"))
        .unwrap_or_else(|error| panic!("write state {}: {error}", state_path.display()));
    pass("16 state written", &format!("{}", state_path.display()));
    println!("M5QA_RUST_TEST=PASS");
}
