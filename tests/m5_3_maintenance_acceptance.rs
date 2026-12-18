//! W47 M5.3 independent acceptance — ownership, maintenance, connection, logs.
//!
//! The key host-proof test starts real DSH 0.3.0-rc.2 Web hosts through the
//! product's own `dsh::spawn_in` launch chain (host-run token injected by
//! product code), drives each host's official loopback Web API with a local
//! model stub, and has the real DSH host call the registered launcher's
//! read-only `status` tool. While the hosts are still running, this test calls
//! the product's own `integration::maintenance_status`/`check_registration`
//! and requires `MaintenanceState::Connected` with
//! `ConnectionEvidence::HostStatus`.
//!
//! The test intentionally does NOT call note_host_started,
//! record_mcp_status_success, or write any host-run/receipt file. Those files
//! are produced by product code and the real MCP child.
//!
//! Launch-path staging: the test executable starts at the path where the
//! product records its managed `program_path` (so the Rust library records
//! that path). After registration the running test file is renamed aside and
//! the byte-identical frozen product exe is copied to that path; DSH then
//! launches the real launcher exe for the MCP child while this test process
//! continues from its renamed image. The test verifies the swap and that its
//! own `current_exe()` still resolves to the recorded product path.

#![cfg(windows)]

use dsh_launch_console::dsh;
use dsh_launch_console::integration::{
    self, AuthorizationMode, ConnectionEvidence, MaintenanceCode, MaintenanceState,
    MaintenanceOptions, RegisterOptions, RegistrationCode, RegistrationState,
};
use dsh_launch_console::settings::{InstanceConfig, Settings};
use dsh_launch_console::winproc;
use serde_json::{json, Value};
use std::fs;
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

fn required_env(key: &str) -> String {
    std::env::var(key).unwrap_or_else(|_| panic!("missing {key}; run via the W47 runner"))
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

fn files_equal(left: &Path, right: &Path) -> bool {
    match (fs::read(left), fs::read(right)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

fn pass(label: &str, detail: &str) {
    println!("PASS {label} :: {detail}");
}

struct TargetPaths {
    instance_home: PathBuf,
    integration_dir: PathBuf,
    profile_dir: PathBuf,
    bundle_dir: PathBuf,
    record_file: PathBuf,
    events_file: PathBuf,
    host_run_file: PathBuf,
    receipt_dir: PathBuf,
    handshake_dir: PathBuf,
}

fn target_paths(app_data: &Path, instance_id: &str, profile_key: &str) -> TargetPaths {
    let instance_dir = app_data.join("instances").join(instance_id);
    let instance_home = instance_dir.join("home");
    let integration_dir = instance_dir.join("integration");
    TargetPaths {
        profile_dir: instance_home.join("profiles").join("web"),
        instance_home,
        events_file: integration_dir.join("mcp-maintenance-events.jsonl"),
        host_run_file: integration_dir.join("mcp-host-run.json"),
        record_file: integration_dir.join("mcp-registration.json"),
        bundle_dir: integration_dir.join("bundles").join(profile_key),
        receipt_dir: integration_dir.join("mcp-receipts"),
        handshake_dir: integration_dir.join("mcp-handshakes"),
        integration_dir,
    }
}

fn free_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback ephemeral port");
    listener.local_addr().expect("local_addr").port()
}

fn wait_until<F: FnMut() -> bool>(label: &str, timeout: Duration, mut condition: F) {
    let started = Instant::now();
    loop {
        if condition() {
            return;
        }
        assert!(started.elapsed() < timeout, "timed out waiting for {label}");
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn record_entry(record_file: &Path, profile_key: &str) -> Value {
    let doc = read_json(record_file);
    doc["profiles"]
        .get(profile_key)
        .unwrap_or_else(|| panic!("missing record profile key {profile_key}"))
        .clone()
}

fn copy_dir_recursive(source: &Path, destination: &Path) {
    fs::create_dir_all(destination).expect("create destination dir for copy");
    for entry in fs::read_dir(source).expect("read source dir for copy") {
        let entry = entry.expect("source dir entry");
        let target = destination.join(entry.file_name());
        if entry.file_type().expect("entry type").is_dir() {
            copy_dir_recursive(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), &target).expect("copy file");
        }
    }
}

fn copy_proof_files(target: &TargetPaths, evidence_dir: &Path, label: &str) -> Vec<String> {
    fs::create_dir_all(evidence_dir).expect("create evidence dir");
    let mut copied = Vec::new();
    for (source, name) in [
        (target.host_run_file.clone(), format!("{label}-mcp-host-run.json")),
    ] {
        if source.exists() {
            let dest = evidence_dir.join(&name);
            fs::copy(&source, &dest).unwrap_or_else(|error| panic!("copy {}: {error}", source.display()));
            copied.push(dest.display().to_string());
        }
    }
    for (source_dir, prefix) in [
        (target.receipt_dir.clone(), format!("{label}-receipt-")),
        (target.handshake_dir.clone(), format!("{label}-handshake-")),
    ] {
        if let Ok(entries) = fs::read_dir(&source_dir) {
            for entry in entries.flatten() {
                if entry.path().is_file() {
                    let name = format!("{prefix}{}", entry.file_name().to_string_lossy());
                    let dest = evidence_dir.join(name);
                    fs::copy(entry.path(), &dest).expect("copy proof JSON");
                    copied.push(dest.display().to_string());
                }
            }
        }
    }
    copied
}

fn write_stub_overlay(profile_dir: &Path, template_path: &Path, stub_port: u16) {
    let template = read_text(template_path);
    let rendered = template.replace("__STUB_PORT__", &stub_port.to_string());
    assert_ne!(rendered, template, "overlay template placeholder was not substituted");
    fs::write(profile_dir.join("cordis.patch.yml"), rendered).expect("write isolated profile model overlay");
}

struct HostGuard {
    inner: Option<dsh::DshInstance>,
    pid: u32,
    log_path: PathBuf,
}

impl HostGuard {
    fn start(
        instance_id: &str,
        entry: &dsh::DshEntry,
        port: u16,
        home: &Path,
        log_path: &Path,
    ) -> Self {
        let instance = dsh::spawn_in(entry, "127.0.0.1", port, "web", home, log_path, Some(instance_id))
            .unwrap_or_else(|error| panic!("product dsh::spawn_in failed: {error}"));
        let pid = instance.pid;
        Self { inner: Some(instance), pid, log_path: log_path.to_path_buf() }
    }

    fn alive(&self) -> bool {
        self.inner.is_some() && winproc::pid_alive(self.pid)
    }

    fn stop(&mut self) {
        if let Some(mut instance) = self.inner.take() {
            instance.shutdown();
        }
        wait_until(&format!("host pid {} to exit", self.pid), Duration::from_secs(10), || {
            !winproc::pid_alive(self.pid)
        });
        // Raw host logs can contain the process-scoped launch token. The Node
        // helper already wrote a redacted copy; remove the raw file here.
        let _ = fs::remove_file(&self.log_path);
    }
}

impl Drop for HostGuard {
    fn drop(&mut self) {
        if self.inner.is_some() {
            self.stop();
        }
    }
}

fn run_driver(
    node: &str,
    driver_script: &Path,
    host_port: u16,
    host_log: &Path,
    stub_port: u16,
    stub_script: &Path,
    stub_log: &Path,
    expected_tool: &str,
    work_dir: &Path,
    out_path: &Path,
    redacted_host_log: &Path,
) -> Value {
    let output = Command::new(node)
        .arg(driver_script)
        .args(["--host-port", &host_port.to_string()])
        .arg("--host-log")
        .arg(host_log)
        .args(["--stub-port", &stub_port.to_string()])
        .arg("--stub-script")
        .arg(stub_script)
        .arg("--stub-log")
        .arg(stub_log)
        .arg("--expected-tool")
        .arg(expected_tool)
        .arg("--work-dir")
        .arg(work_dir)
        .arg("--out")
        .arg(out_path)
        .arg("--redacted-host-log")
        .arg(redacted_host_log)
        .stdin(Stdio::null())
        .output()
        .expect("run W47 DSH Web status driver");
    let parsed = if out_path.is_file() { read_json(out_path) } else { Value::Null };
    assert!(
        output.status.success() && parsed["ok"].as_bool() == Some(true),
        "W47 Web status driver failed: status={:?} error={} stdout={} stderr={}",
        output.status.code(),
        parsed["error"].as_str().unwrap_or("(none)"),
        String::from_utf8_lossy(&output.stdout).chars().take(500).collect::<String>(),
        String::from_utf8_lossy(&output.stderr).chars().take(500).collect::<String>()
    );
    let expected_tool = expected_tool.to_string();
    assert_eq!(parsed["toolCall"]["name"].as_str(), Some(expected_tool.as_str()), "driver tool call mismatch");
    assert_eq!(parsed["toolResult"]["isError"].as_bool(), Some(false), "status MCP result was an error");
    assert_eq!(parsed["statusResult"]["ok"].as_bool(), Some(true), "status envelope was not ok=true");
    parsed
}

fn run_direct_probe(
    node: &str,
    probe_script: &Path,
    product_exe: &Path,
    temp_dir: &Path,
    app_data: &Path,
    ctl_file: &Path,
    mutex_name: &str,
    instance_id: &str,
    managed_id: &str,
    out_path: &Path,
) -> Value {
    let output = Command::new(node)
        .arg(probe_script)
        .arg("--exe")
        .arg(product_exe)
        .arg("--temp")
        .arg(temp_dir)
        .arg("--data")
        .arg(app_data)
        .arg("--ctl")
        .arg(ctl_file)
        .arg("--mutex")
        .arg(mutex_name)
        .arg("--instance")
        .arg(instance_id)
        .arg("--managed")
        .arg(managed_id)
        .arg("--out")
        .arg(out_path)
        .stdin(Stdio::null())
        .output()
        .expect("run W47 direct MCP probe");
    let parsed = if out_path.is_file() { read_json(out_path) } else { Value::Null };
    assert!(
        output.status.success() && parsed["ok"].as_bool() == Some(true),
        "W47 direct probe failed: status={:?} error={} stdout={} stderr={}",
        output.status.code(),
        parsed["error"].as_str().unwrap_or("(none)"),
        String::from_utf8_lossy(&output.stdout).chars().take(500).collect::<String>(),
        String::from_utf8_lossy(&output.stderr).chars().take(500).collect::<String>()
    );
    assert_eq!(parsed["statusResult"]["ok"].as_bool(), Some(true));
    assert_eq!(parsed["hostRunEnvInjected"].as_bool(), Some(false));
    parsed
}

fn assert_not_connected(status: &integration::MaintenanceStatus, label: &str) {
    assert_ne!(status.state, MaintenanceState::Connected, "{label}: unexpectedly Connected: {status:?}");
    assert_ne!(status.evidence, ConnectionEvidence::HostStatus, "{label}: unexpected HostStatus evidence");
}

fn assert_sanitized_event_text(text: &str, run_root: &str, label: &str) {
    assert!(!text.contains(run_root), "{label}: message leaked run root");
    assert!(!text.contains("token="), "{label}: message leaked token parameter");
    assert!(!text.contains("http://"), "{label}: message leaked URL");
    assert!(text.chars().count() <= 600, "{label}: message is unexpectedly long");
}

#[test]
#[ignore = "requires isolated W47 M5.3 QA environment via .dev/m5-qa/w47 runner"]
fn m53_host_proof_dual_instance() {
    assert_eq!(std::env::var("DSH_LAUNCH_CONSOLE_M5QA").as_deref(), Ok("1"));
    assert_eq!(std::env::var("DSH_LAUNCH_CONSOLE_M5QA_W47").as_deref(), Ok("1"));

    let expected_exe = PathBuf::from(required_env("DSH_LAUNCH_CONSOLE_M5QA_EXPECTED_EXE"));
    let product_exe = PathBuf::from(required_env("DSH_LAUNCH_CONSOLE_M5QA_PRODUCT_EXE"));
    let current_exe = fs::canonicalize(std::env::current_exe().expect("current_exe")).expect("canonical current_exe");
    assert!(
        same_path_text(&current_exe.to_string_lossy(), &expected_exe),
        "test executable must start at the recorded launcher path: current={}, expected={}",
        current_exe.display(),
        expected_exe.display()
    );
    assert!(product_exe.is_file(), "frozen product exe missing: {}", product_exe.display());

    let run_root = required_env("DSH_LAUNCH_CONSOLE_M5QA_RUN_ROOT");
    let app_data = PathBuf::from(required_env("DSH_LAUNCH_CONSOLE_DATA"));
    let node = required_env("DSH_LAUNCH_CONSOLE_NODE");
    let driver_script = PathBuf::from(required_env("DSH_LAUNCH_CONSOLE_M5QA_DRIVER"));
    let probe_script = PathBuf::from(required_env("DSH_LAUNCH_CONSOLE_M5QA_DIRECT_PROBE"));
    let overlay_template = PathBuf::from(required_env("DSH_LAUNCH_CONSOLE_M5QA_OVERLAY_TEMPLATE"));
    let stub_script = PathBuf::from(required_env("DSH_LAUNCH_CONSOLE_M5QA_STUB_SCRIPT"));
    let evidence_dir = PathBuf::from(required_env("DSH_LAUNCH_CONSOLE_M5QA_EVIDENCE_DIR"));
    fs::create_dir_all(&evidence_dir).expect("create evidence dir");
    let state_path = PathBuf::from(required_env("DSH_LAUNCH_CONSOLE_M5QA_STATE"));

    let ids = (
        required_env("DSH_LAUNCH_CONSOLE_M5QA_INSTANCE_A"),
        required_env("DSH_LAUNCH_CONSOLE_M5QA_INSTANCE_B"),
        required_env("DSH_LAUNCH_CONSOLE_M5QA_INSTANCE_C"),
    );
    let (a_id, b_id, c_id) = (ids.0.as_str(), ids.1.as_str(), ids.2.as_str());
    assert!(a_id != b_id && b_id != c_id && a_id != c_id);
    let profile_key = integration::profile_key("web");
    let settings = Settings::load();
    let instance_a = settings.find_instance(a_id).expect("instance A").clone();
    let instance_b = settings.find_instance(b_id).expect("instance B").clone();
    let _instance_c = settings.find_instance(c_id).expect("instance C").clone();
    let paths_a = target_paths(&app_data, a_id, &profile_key);
    let paths_b = target_paths(&app_data, b_id, &profile_key);
    let paths_c = target_paths(&app_data, c_id, &profile_key);

    println!("INFO run_root={run_root} A={a_id} B={b_id} C={c_id}");
    let mut snapshots: Vec<Value> = Vec::new();
    let mut driver_results = Vec::new();
    let mut proof_copies: Vec<String> = Vec::new();

    // Register two independent instances (and one unregistered copy target C).
    let reg_a = integration::register(&settings, a_id, &RegisterOptions::read_only());
    assert!(reg_a.ok && reg_a.code == RegistrationCode::Registered, "{reg_a:?}");
    assert_eq!(reg_a.authorization_mode, Some(AuthorizationMode::ReadOnly));
    let rec_a = record_entry(&paths_a.record_file, &profile_key);
    let registration_a = rec_a["registration_id"].as_str().expect("A registration id").to_string();
    let server_a = rec_a["server_name"].as_str().expect("A server name").to_string();
    let reg_b = integration::register(&settings, b_id, &RegisterOptions::read_only());
    assert!(reg_b.ok && reg_b.code == RegistrationCode::Registered, "{reg_b:?}");
    let rec_b = record_entry(&paths_b.record_file, &profile_key);
    let registration_b = rec_b["registration_id"].as_str().expect("B registration id").to_string();
    let server_b = rec_b["server_name"].as_str().expect("B server name").to_string();
    assert!(same_path_text(rec_a["program_path"].as_str().unwrap_or(""), &expected_exe));
    assert!(same_path_text(rec_b["program_path"].as_str().unwrap_or(""), &expected_exe));

    // Fresh offline state: registered is NOT Connected; check emits a scoped event.
    let offline_a = integration::maintenance_status(&settings, a_id);
    assert_eq!(offline_a.state, MaintenanceState::WaitingConnection, "{offline_a:?}");
    assert_eq!(offline_a.evidence, ConnectionEvidence::None);
    assert!(!offline_a.host_running);
    assert_eq!(offline_a.registration_id.as_deref(), Some(registration_a.as_str()));
    assert!(!offline_a.auto_maintenance);
    snapshots.push(json!({"label": "A-offline-fresh", "status": offline_a}));
    let initial_check = integration::check_registration(&settings, a_id);
    assert_eq!(initial_check.code, MaintenanceCode::Checked, "{initial_check:?}");
    assert_eq!(initial_check.status.state, MaintenanceState::WaitingConnection, "{:?}", initial_check.status);
    let initial_events = integration::maintenance_events(&settings, a_id, 200);
    assert!(initial_events.iter().any(|event| event.outcome == "waiting_connection"), "{initial_events:?}");
    pass("M5.3-1 offline fresh not Connected", "WaitingConnection/None; check event waiting_connection");

    // Copied registration under another instance id must not be adopted.
    let a_record_before_copy = read_text(&paths_a.record_file);
    copy_dir_recursive(&paths_a.integration_dir, &paths_c.integration_dir);
    let copied_status = integration::maintenance_status(&settings, c_id);
    assert_eq!(copied_status.state, MaintenanceState::Conflict, "copied record must be a Conflict: {copied_status:?}");
    assert_eq!(copied_status.evidence, ConnectionEvidence::None);
    let copied_check = integration::check_registration(&settings, c_id);
    assert_eq!(copied_check.code, MaintenanceCode::Conflict, "{copied_check:?}");
    let copied_repair = integration::repair_registration(&settings, c_id);
    assert_eq!(copied_repair.code, MaintenanceCode::Conflict, "{copied_repair:?}");
    assert_eq!(read_text(&paths_a.record_file), a_record_before_copy, "copy test must not modify A record");
    snapshots.push(json!({"label": "C-copied-record", "status": copied_status}));
    let _ = fs::remove_dir_all(&paths_c.integration_dir);
    pass("M5.3-2 copied ownership rejected", "Conflict; no inference/repair; A record untouched");

    // Rewrite the isolated profile's official patch layer to add only a local
    // model stub; this is an unrelated profile change and must not cause a
    // managed-config conflict.
    let web_a1 = free_port();
    let stub_a1 = free_port();
    let web_b1 = free_port();
    let stub_b1 = free_port();
    let web_a2 = free_port();
    let stub_a2 = free_port();
    write_stub_overlay(&paths_a.profile_dir, &overlay_template, stub_a1);
    write_stub_overlay(&paths_b.profile_dir, &overlay_template, stub_b1);
    let overlay_check = integration::check_registration(&settings, a_id);
    assert_eq!(overlay_check.code, MaintenanceCode::Checked, "unrelated profile model overlay caused {overlay_check:?}");
    assert_eq!(overlay_check.status.state, MaintenanceState::WaitingConnection, "{:?}", overlay_check.status);

    // Swap the recorded launcher path from the running test image to the real
    // frozen product exe. current_exe() stays the recorded path, while DSH's
    // MCP child now launches the real product exe.
    let renamed_test_image = expected_exe.with_file_name(format!("w47-running-test-image-{}.exe", std::process::id()));
    if renamed_test_image.exists() {
        fs::remove_file(&renamed_test_image).expect("remove old renamed test image");
    }
    fs::rename(&expected_exe, &renamed_test_image).expect("rename running test image");
    fs::copy(&product_exe, &expected_exe).expect("copy frozen product exe to recorded launcher path");
    assert!(files_equal(&product_exe, &expected_exe), "launcher path is not the frozen product exe after swap");
    assert!(
        same_path_text(&fs::canonicalize(std::env::current_exe().expect("current_exe")).expect("canonical").to_string_lossy(), &expected_exe),
        "current_exe() changed after rename/swap"
    );
    let swapped_product_size = fs::metadata(&expected_exe).expect("swapped product metadata").len();
    pass("M5.3-3 launcher path swap", &format!("real product exe at recorded path, size={swapped_product_size}"));

    // Start both hosts through the product's own launch chain (product code
    // writes the host-run state and injects LC_HOST_RUN).
    let entry_a = dsh::resolve_entry_for(a_id, Some(instance_a.version.as_str())).expect("resolve DSH entry A");
    let entry_b = dsh::resolve_entry_for(b_id, Some(instance_b.version.as_str())).expect("resolve DSH entry B");
    let host_log_a1 = PathBuf::from(&run_root).join("host-a1.log");
    let host_log_b1 = PathBuf::from(&run_root).join("host-b1.log");
    let mut host_a1 = HostGuard::start(a_id, &entry_a, web_a1, &paths_a.instance_home, &host_log_a1);
    let mut host_b1 = HostGuard::start(b_id, &entry_b, web_b1, &paths_b.instance_home, &host_log_b1);
    assert!(host_a1.alive() && host_b1.alive(), "product-launched hosts are not alive");

    // Before any host tool call, registration cannot be Connected. Record the
    // strongest observed non-host evidence (handshake if it appears).
    let mut pre_a = integration::maintenance_status(&settings, a_id);
    let handshake_deadline = Instant::now() + Duration::from_secs(25);
    while Instant::now() < handshake_deadline {
        pre_a = integration::maintenance_status(&settings, a_id);
        if pre_a.evidence == ConnectionEvidence::Handshake || pre_a.state == MaintenanceState::Connected {
            break;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    assert_not_connected(&pre_a, "A before status call");
    assert!(pre_a.host_running, "A host should be running before status call: {pre_a:?}");
    let pre_b = integration::maintenance_status(&settings, b_id);
    assert!(pre_b.host_running, "B host should be running: {pre_b:?}");
    assert_not_connected(&pre_b, "B before status call");
    snapshots.push(json!({"label": "A-host1-before-status", "status": pre_a}));
    snapshots.push(json!({"label": "B-host1-before-status", "status": pre_b}));

    // Drive the real DSH Web hosts with the local stub and real launcher MCP
    // child, keeping both hosts alive throughout.
    let driver_out_a1 = PathBuf::from(&run_root).join("driver-a1.json");
    let driver_out_b1 = PathBuf::from(&run_root).join("driver-b1.json");
    let stub_log_a1 = PathBuf::from(&run_root).join("stub-a1.jsonl");
    let stub_log_b1 = PathBuf::from(&run_root).join("stub-b1.jsonl");
    let work_a = PathBuf::from(&run_root).join("work-a");
    let work_b = PathBuf::from(&run_root).join("work-b");
    let expected_tool_a = format!("mcp__{server_a}__status");
    let expected_tool_b = format!("mcp__{server_b}__status");
    let driver_a1 = run_driver(
        &node, &driver_script, web_a1, &host_log_a1, stub_a1, &stub_script, &stub_log_a1,
        &expected_tool_a, &work_a, &driver_out_a1,
        &evidence_dir.join("host-a1.redacted.log"),
    );
    let driver_b1 = run_driver(
        &node, &driver_script, web_b1, &host_log_b1, stub_b1, &stub_script, &stub_log_b1,
        &expected_tool_b, &work_b, &driver_out_b1,
        &evidence_dir.join("host-b1.redacted.log"),
    );
    assert!(host_a1.alive() && host_b1.alive(), "hosts must still be running after status calls");
    driver_results.push(json!({"label": "A-host1", "driver": driver_a1}));
    driver_results.push(json!({"label": "B-host1", "driver": driver_b1}));

    // While both hosts are still running: product maintenance state must be Connected.
    let mut connected_a = integration::maintenance_status(&settings, a_id);
    wait_until("A Connected", Duration::from_secs(10), || {
        connected_a = integration::maintenance_status(&settings, a_id);
        connected_a.state == MaintenanceState::Connected
    });
    let mut connected_b = integration::maintenance_status(&settings, b_id);
    wait_until("B Connected", Duration::from_secs(10), || {
        connected_b = integration::maintenance_status(&settings, b_id);
        connected_b.state == MaintenanceState::Connected
    });
    assert_eq!(connected_a.evidence, ConnectionEvidence::HostStatus);
    assert_eq!(connected_b.evidence, ConnectionEvidence::HostStatus);
    assert!(connected_a.host_running && connected_b.host_running);
    assert!(connected_a.last_verified_at.is_some() && connected_b.last_verified_at.is_some());
    assert!(winproc::pid_alive(host_a1.pid) && winproc::pid_alive(host_b1.pid), "hosts must be alive while Connected");
    snapshots.push(json!({"label": "A-host1-connected", "status": connected_a}));
    snapshots.push(json!({"label": "B-host1-connected", "status": connected_b}));
    proof_copies.extend(copy_proof_files(&paths_a, &evidence_dir, "A-host1"));
    proof_copies.extend(copy_proof_files(&paths_b, &evidence_dir, "B-host1"));
    pass("M5.3-4 real product-launched host status => Connected", "A and B hosts alive; HostStatus evidence");

    // Full product check while connected must also report Connected and log it.
    let check_a = integration::check_registration(&settings, a_id);
    assert_eq!(check_a.code, MaintenanceCode::Checked, "{check_a:?}");
    assert_eq!(check_a.status.state, MaintenanceState::Connected, "{:?}", check_a.status);
    assert_eq!(check_a.status.evidence, ConnectionEvidence::HostStatus);
    let check_b = integration::check_registration(&settings, b_id);
    assert_eq!(check_b.code, MaintenanceCode::Checked, "{check_b:?}");
    assert_eq!(check_b.status.state, MaintenanceState::Connected, "{:?}", check_b.status);
    pass("M5.3-5 full check while host alive", "check_registration => Checked/Connected for both");

    let overview = integration::maintenance_overview(&settings);
    for id in [a_id, b_id] {
        let status = overview.iter().find(|item| item.instance_id == id).unwrap_or_else(|| panic!("missing overview {id}"));
        assert_eq!(status.state, MaintenanceState::Connected, "overview {id}: {status:?}");
    }

    // Profile isolation: the same instance key with another profile must not
    // inherit the web registration/events.
    let mut tui_settings = settings.clone();
    tui_settings.instances.iter_mut().find(|item| item.id == a_id).unwrap().profile = "tui".to_string();
    let tui_status = integration::maintenance_status(&tui_settings, a_id);
    assert_ne!(tui_status.state, MaintenanceState::Connected, "{tui_status:?}");
    assert!(integration::maintenance_events_for_profile(&settings, a_id, "tui", 50).is_empty());
    assert!(!integration::maintenance_events_for_profile(&settings, a_id, "web", 50).is_empty());
    snapshots.push(json!({"label": "A-tui-profile", "status": tui_status.clone()}));
    pass("M5.3-6 profile isolation", "tui snapshot not Connected; no tui events; web events separate");

    // Hand-edit protection while the host is running.
    let patch_a = paths_a.bundle_dir.join("cordis.patch.yml");
    let saved_patch = read_text(&patch_a);
    fs::write(&patch_a, format!("{saved_patch}# W47 hand edit\n")).expect("tamper bundle");
    let tampered_status = integration::maintenance_status(&settings, a_id);
    assert_eq!(tampered_status.state, MaintenanceState::Conflict, "{tampered_status:?}");
    let tampered_check = integration::check_registration(&settings, a_id);
    assert_eq!(tampered_check.code, MaintenanceCode::Conflict, "{tampered_check:?}");
    let tampered_repair = integration::repair_registration(&settings, a_id);
    assert_eq!(tampered_repair.code, MaintenanceCode::Conflict, "{tampered_repair:?}");
    assert!(read_text(&patch_a).contains("# W47 hand edit"), "hand edit was overwritten");
    snapshots.push(json!({"label": "A-hand-edited", "status": tampered_status}));
    fs::write(&patch_a, &saved_patch).expect("restore bundle");
    let restored_status = integration::maintenance_status(&settings, a_id);
    assert_eq!(restored_status.state, MaintenanceState::Connected, "after restore: {restored_status:?}");
    pass("M5.3-7 hand-edit protection while live", "Conflict/no overwrite; restore => Connected again");

    // Stop A host1. B stays running and must remain Connected. A's old receipt
    // is now stale/offline.
    host_a1.stop();
    assert!(!winproc::pid_alive(host_a1.pid));
    std::thread::sleep(Duration::from_millis(250));
    let offline_a = integration::maintenance_status(&settings, a_id);
    assert_not_connected(&offline_a, "A after host1 stop");
    assert!(!offline_a.host_running);
    assert_eq!(offline_a.state, MaintenanceState::WaitingConnection, "{offline_a:?}");
    assert_eq!(offline_a.evidence, ConnectionEvidence::StaleReceipt, "{offline_a:?}");
    let b_after_a_stop = integration::maintenance_status(&settings, b_id);
    assert_eq!(b_after_a_stop.state, MaintenanceState::Connected, "B should stay connected: {b_after_a_stop:?}");
    assert_eq!(b_after_a_stop.evidence, ConnectionEvidence::HostStatus);
    snapshots.push(json!({"label": "A-offline-after-host1", "status": offline_a}));
    snapshots.push(json!({"label": "B-still-connected-after-A-stop", "status": b_after_a_stop}));
    pass("M5.3-8 offline A / B unaffected", "A WaitingConnection+StaleReceipt; B remains Connected");

    // Start A host2 with a new run token. The old host1 receipt must not count;
    // no Connected until host2 itself calls status.
    write_stub_overlay(&paths_a.profile_dir, &overlay_template, stub_a2);
    let host_log_a2 = PathBuf::from(&run_root).join("host-a2.log");
    let mut host_a2 = HostGuard::start(a_id, &entry_a, web_a2, &paths_a.instance_home, &host_log_a2);
    let mut stale_a = integration::maintenance_status(&settings, a_id);
    wait_until("A host2 running", Duration::from_secs(10), || {
        stale_a = integration::maintenance_status(&settings, a_id);
        stale_a.host_running
    });
    assert_not_connected(&stale_a, "A host2 before status call");
    assert!(
        matches!(stale_a.evidence, ConnectionEvidence::StaleReceipt | ConnectionEvidence::Handshake | ConnectionEvidence::None),
        "unexpected stale evidence: {stale_a:?}"
    );
    snapshots.push(json!({"label": "A-host2-before-status", "status": stale_a}));
    let driver_out_a2 = PathBuf::from(&run_root).join("driver-a2.json");
    let stub_log_a2 = PathBuf::from(&run_root).join("stub-a2.jsonl");
    let driver_a2 = run_driver(
        &node, &driver_script, web_a2, &host_log_a2, stub_a2, &stub_script, &stub_log_a2,
        &expected_tool_a, &work_a, &driver_out_a2,
        &evidence_dir.join("host-a2.redacted.log"),
    );
    driver_results.push(json!({"label": "A-host2", "driver": driver_a2}));
    let mut connected_a2 = integration::maintenance_status(&settings, a_id);
    wait_until("A host2 Connected", Duration::from_secs(10), || {
        connected_a2 = integration::maintenance_status(&settings, a_id);
        connected_a2.state == MaintenanceState::Connected
    });
    assert_eq!(connected_a2.evidence, ConnectionEvidence::HostStatus);
    assert!(connected_a2.host_running && host_a2.alive());
    snapshots.push(json!({"label": "A-host2-connected", "status": connected_a2}));
    proof_copies.extend(copy_proof_files(&paths_a, &evidence_dir, "A-host2"));
    pass("M5.3-9 expired old receipt not reused", "new host run not Connected until its own status call; then Connected");

    host_a2.stop();
    let offline_a2 = integration::maintenance_status(&settings, a_id);
    assert_not_connected(&offline_a2, "A after host2 stop");
    assert!(!offline_a2.host_running);
    snapshots.push(json!({"label": "A-offline-after-host2", "status": offline_a2}));

    // Deliberate DIRECT MCP probe (no host run context): product must classify
    // it as DirectProbe, never Connected.
    let direct_out = PathBuf::from(&run_root).join("direct-probe-a.json");
    let ctl_file = PathBuf::from(required_env("TEMP")).join("DSH-Launch-Console-ctl.json");
    let mutex_name = required_env("DSH_LAUNCH_CONSOLE_MUTEX");
    let direct = run_direct_probe(
        &node, &probe_script, &expected_exe, &std::env::temp_dir(), &app_data, &ctl_file,
        &mutex_name, a_id, &registration_a, &direct_out,
    );
    let direct_status = integration::maintenance_status(&settings, a_id);
    assert_eq!(direct_status.evidence, ConnectionEvidence::DirectProbe, "{direct_status:?}");
    assert_eq!(direct_status.state, MaintenanceState::WaitingConnection, "{direct_status:?}");
    assert!(!direct_status.host_running);
    assert_not_connected(&direct_status, "A direct probe");
    snapshots.push(json!({"label": "A-direct-probe", "status": direct_status}));
    proof_copies.extend(copy_proof_files(&paths_a, &evidence_dir, "A-direct"));
    pass("M5.3-10 direct probe not Connected", "evidence DirectProbe; WaitingConnection");

    // Finish B: stop, then retain-data disable and normal unregister; A stays intact.
    host_b1.stop();
    let b_offline = integration::maintenance_status(&settings, b_id);
    assert_not_connected(&b_offline, "B after stop");
    let disabled = integration::disable_managed_for_instance(b_id).expect("disable B");
    assert_eq!(disabled, 1);
    let b_disabled = integration::maintenance_status(&settings, b_id);
    assert_eq!(b_disabled.state, MaintenanceState::Disabled, "{b_disabled:?}");
    assert!(b_disabled.disabled);
    assert!(paths_b.record_file.exists() && paths_b.bundle_dir.exists(), "retain-data disable must keep record/bundle");
    let toggle_disabled = integration::set_auto_maintenance(&settings, b_id, true);
    assert_eq!(toggle_disabled.code, MaintenanceCode::NotRegistered, "{toggle_disabled:?}");
    let removed = integration::unregister_managed_for_instance(b_id).expect("unregister B");
    assert_eq!(removed, 1);
    assert!(!paths_b.record_file.exists() && !paths_b.bundle_dir.exists());
    assert!(paths_a.record_file.exists(), "A must not be removed with B");
    assert_eq!(integration::status(&settings, a_id).state, RegistrationState::Registered);
    snapshots.push(json!({"label": "B-disabled", "status": b_disabled}));
    pass("M5.3-11 disable/unregister ownership", "B disabled retains files; unregister removes only B; A intact");

    // Event/log invariants and profile filtering.
    let events_a = integration::maintenance_events(&settings, a_id, 200);
    assert!(!events_a.is_empty(), "expected maintenance events for A");
    for event in &events_a {
        assert_eq!(event.instance_id, a_id, "{event:?}");
        assert_eq!(event.profile, "web", "{event:?}");
        assert_sanitized_event_text(&event.message, &run_root, "event.message");
        if let Some(next) = &event.next_step {
            assert_sanitized_event_text(next, &run_root, "event.next_step");
        }
    }
    assert!(events_a.iter().any(|event| event.outcome == "connected"), "missing connected event: {events_a:?}");
    assert!(events_a.iter().any(|event| event.outcome == "waiting_connection"), "missing waiting event");
    let events_b = integration::maintenance_events(&settings, b_id, 200);
    assert!(!events_b.is_empty());
    for event in &events_b {
        assert_eq!(event.instance_id, b_id, "{event:?}");
        assert_eq!(event.profile, "web", "{event:?}");
        assert_sanitized_event_text(&event.message, &run_root, "B event.message");
    }
    assert!(integration::maintenance_events_for_profile(&settings, a_id, "tui", 50).is_empty());
    pass("M5.3-12 logs/events scoped & sanitized", &format!("A events={} B events={}", events_a.len(), events_b.len()));

    let state = json!({
        "ok": true,
        "instanceA": a_id,
        "instanceB": b_id,
        "instanceC": c_id,
        "registrationA": registration_a,
        "registrationB": registration_b,
        "serverA": server_a,
        "serverB": server_b,
        "launcherPath": expected_exe.to_string_lossy(),
        "swappedProductExeSize": swapped_product_size,
        "runRoot": run_root,
        "ports": {
            "webA1": web_a1, "stubA1": stub_a1,
            "webB1": web_b1, "stubB1": stub_b1,
            "webA2": web_a2, "stubA2": stub_a2,
        },
        "hostPids": {"A1": host_a1.pid, "B1": host_b1.pid, "A2": host_a2.pid},
        "snapshots": snapshots,
        "drivers": driver_results,
        "directProbe": direct,
        "proofCopies": proof_copies,
        "eventsA": events_a,
        "eventsB": events_b,
        "tuiStatus": tui_status,
        "overview": overview,
        "initialEvents": initial_events,
        "renamedTestImage": renamed_test_image.to_string_lossy(),
    });
    fs::write(&state_path, serde_json::to_string_pretty(&state).expect("serialize evidence"))
        .unwrap_or_else(|error| panic!("write evidence {}: {error}", state_path.display()));
    pass("M5.3-13 host proof evidence", &state_path.display().to_string());
    println!("M5QA_M5_3_HOST_TEST=PASS");
}

/// Two-process migration boundary test.
///
/// The runner runs this same test function from an OLD launcher path for the
/// `prepare` phase (authentic product `register`, so the record points at the
/// old path), then stages the same test binary under a NEW path and runs one
/// of the three repair phases. No record/bundle is hand-forged.
#[test]
#[ignore = "requires isolated W47 migration staging via .dev/m5-qa/w47 runner"]
fn m53_migration_phase() {
    assert_eq!(std::env::var("DSH_LAUNCH_CONSOLE_M5QA").as_deref(), Ok("1"));
    assert_eq!(std::env::var("DSH_LAUNCH_CONSOLE_M5QA_W47").as_deref(), Ok("1"));
    let expected_exe = PathBuf::from(required_env("DSH_LAUNCH_CONSOLE_M5QA_EXPECTED_EXE"));
    let current = fs::canonicalize(std::env::current_exe().expect("current_exe")).expect("canonical current_exe");
    assert!(
        same_path_text(&current.to_string_lossy(), &expected_exe),
        "migration test must run from expected stage: current={}, expected={}",
        current.display(),
        expected_exe.display()
    );
    let phase = required_env("DSH_LAUNCH_CONSOLE_M5QA_MIGRATION_PHASE");
    let instance_id = required_env("DSH_LAUNCH_CONSOLE_M5QA_MIGRATION_INSTANCE");
    let evidence_path = PathBuf::from(required_env("DSH_LAUNCH_CONSOLE_M5QA_MIGRATION_EVIDENCE"));
    let app_data = PathBuf::from(required_env("DSH_LAUNCH_CONSOLE_DATA"));
    let profile_key = integration::profile_key("web");
    let settings = Settings::load();
    let instance = settings.find_instance(&instance_id).expect("migration instance").clone();
    assert_eq!(instance.version, String::new(), "migration target uses global DSH rc.2");
    let paths = target_paths(&app_data, &instance_id, &profile_key);
    let mut evidence = json!({
        "phase": phase,
        "instanceId": instance_id,
        "expectedExe": expected_exe.to_string_lossy(),
        "recordPath": paths.record_file.to_string_lossy(),
        "bundleDir": paths.bundle_dir.to_string_lossy(),
    });

    match phase.as_str() {
        "prepare" => {
            assert!(!paths.record_file.exists(), "prepare phase expects an unregistered instance");
            let reg = integration::register(&settings, &instance_id, &RegisterOptions::read_only());
            assert!(reg.ok && reg.code == RegistrationCode::Registered, "{reg:?}");
            let rec = record_entry(&paths.record_file, &profile_key);
            let registration_id = rec["registration_id"].as_str().expect("registration id").to_string();
            assert!(same_path_text(rec["program_path"].as_str().unwrap_or(""), &expected_exe));
            let tree = integration::set_auto_maintenance(&settings, &instance_id, true);
            assert!(tree.ok && tree.changed, "{tree:?}");
            let status = integration::maintenance_status(&settings, &instance_id);
            assert_eq!(status.state, MaintenanceState::WaitingConnection, "{status:?}");
            assert!(status.auto_maintenance, "{status:?}");
            assert!(status.registration_id.as_deref() == Some(registration_id.as_str()));
            evidence["registrationId"] = json!(registration_id);
            evidence["programPath"] = rec["program_path"].clone();
            evidence["status"] = serde_json::to_value(&status).expect("serialize status");
            pass("M5.3-M1 migration prepare", "product register at old path + auto_maintenance on; WaitingConnection");
        }
        "auto" | "confirm" => {
            let rec = record_entry(&paths.record_file, &profile_key);
            assert!(!same_path_text(rec["program_path"].as_str().unwrap_or(""), &expected_exe), "record should still point at old path");
            let old_path = PathBuf::from(rec["program_path"].as_str().expect("old program path"));
            assert_eq!(old_path.exists(), phase == "confirm", "phase-specific old program existence setup is wrong");
            let status = integration::maintenance_status(&settings, &instance_id);
            assert_eq!(status.state, MaintenanceState::NeedsRepair, "{status:?}");
            assert!(status.can_repair, "{status:?}");
            assert_eq!(status.needs_user_action, phase == "confirm", "{status:?}");
            assert_eq!(status.auto_maintenance, true, "{status:?}");
            evidence["beforeRepair"] = serde_json::to_value(&status).expect("serialize status");
            let old_patch = read_text(&paths.bundle_dir.join("cordis.patch.yml"));

            if phase == "confirm" {
                let auto_attempt = integration::check_registration(&settings, &instance_id);
                assert_eq!(auto_attempt.code, MaintenanceCode::NeedsRepair, "auto check must not switch with two copies: {auto_attempt:?}");
                assert!(!auto_attempt.changed);
                let default_attempt = integration::repair_registration(&settings, &instance_id);
                assert_eq!(default_attempt.code, MaintenanceCode::NeedsRepair, "unconfirmed repair must not switch two copies: {default_attempt:?}");
                assert!(!default_attempt.changed);
                assert!(old_path.exists(), "old program file must still exist");
                let still_old = record_entry(&paths.record_file, &profile_key);
                assert!(same_path_text(still_old["program_path"].as_str().unwrap_or(""), &old_path));
                assert_eq!(read_text(&paths.bundle_dir.join("cordis.patch.yml")), old_patch);
                evidence["autoAttemptCode"] = json!(auto_attempt.code);
                evidence["defaultAttemptCode"] = json!(default_attempt.code);
            }

            let options = if phase == "confirm" {
                MaintenanceOptions::default().user_confirmed_program_switch()
            } else {
                MaintenanceOptions::default()
            };
            let repaired = if phase == "confirm" {
                integration::repair_registration_with(&settings, &instance_id, &options)
            } else {
                integration::check_registration(&settings, &instance_id)
            };
            assert_eq!(repaired.code, MaintenanceCode::Repaired, "{repaired:?}");
            assert!(repaired.changed, "{repaired:?}");
            assert_eq!(repaired.status.state, MaintenanceState::WaitingConnection, "{:?}", repaired.status);
            let new_rec = record_entry(&paths.record_file, &profile_key);
            assert!(same_path_text(new_rec["program_path"].as_str().unwrap_or(""), &expected_exe));
            assert_eq!(new_rec["authorization_mode"].as_str(), Some("read_only"));
            assert_eq!(new_rec["registration_id"], rec["registration_id"]);
            let new_patch = read_text(&paths.bundle_dir.join("cordis.patch.yml"));
            assert!(new_patch.contains(&expected_exe.to_string_lossy().to_string()), "new bundle command not current path");
            assert!(!new_patch.contains("--allow-write"));
            evidence["repaired"] = serde_json::to_value(&repaired).expect("serialize result");
            evidence["newProgramPath"] = new_rec["program_path"].clone();
            evidence["oldProgramStillExists"] = json!(old_path.exists());
            if phase == "confirm" {
                assert!(old_path.exists(), "confirmed switch must not delete the old program");
                pass("M5.3-M2 migration two-copy confirmation", "auto/default refused; user-confirmed repair switched to current program");
            } else {
                pass("M5.3-M3 migration auto repair (old missing)", "auto_maintenance repaired to current program; WaitingConnection");
            }
        }
        "rollback" => {
            let rec = record_entry(&paths.record_file, &profile_key);
            assert!(!same_path_text(rec["program_path"].as_str().unwrap_or(""), &expected_exe));
            let old_path = PathBuf::from(rec["program_path"].as_str().expect("old program path"));
            assert!(!old_path.exists(), "rollback phase expects the old program to be missing");
            let before_status = integration::maintenance_status(&settings, &instance_id);
            assert_eq!(before_status.state, MaintenanceState::NeedsRepair, "{before_status:?}");
            let old_pkg = read_text(&paths.bundle_dir.join("package.json"));
            let old_patch = read_text(&paths.bundle_dir.join("cordis.patch.yml"));
            let registration_id = rec["registration_id"].as_str().expect("registration id").to_string();
            // Hold the record file open with read-only sharing for the
            // duration of the repair: the plugin add and config re-check can
            // succeed, but the final atomic record write must fail. The
            // product should restore the old bundle files and leave the
            // record's path/authorization unchanged.
            let record_lock = fs::OpenOptions::new()
                .read(true)
                .share_mode(1) // FILE_SHARE_READ: allow reads, deny write/delete sharing
                .open(&paths.record_file)
                .expect("hold registration record with read-only sharing");
            let failed = integration::check_registration(&settings, &instance_id);
            drop(record_lock);
            assert_eq!(failed.code, MaintenanceCode::Failed, "record-write failure during repair: {failed:?}");
            assert!(!failed.changed, "rolled-back repair must report changed=false: {failed:?}");
            assert_eq!(failed.status.state, MaintenanceState::Conflict, "{:?}", failed.status);
            let after_rec = record_entry(&paths.record_file, &profile_key);
            assert_eq!(after_rec["program_path"], rec["program_path"], "record path changed after rollback");
            assert_eq!(after_rec["registration_id"].as_str(), Some(registration_id.as_str()));
            assert_eq!(after_rec["authorization_mode"].as_str(), Some("read_only"));
            assert_eq!(read_text(&paths.bundle_dir.join("package.json")), old_pkg, "bundle package not restored");
            assert_eq!(read_text(&paths.bundle_dir.join("cordis.patch.yml")), old_patch, "bundle patch not restored");
            let events = integration::maintenance_events(&settings, &instance_id, 200);
            assert!(events.iter().any(|event| event.outcome == "repair_record_failed"), "{events:?}");
            assert!(
                failed.message.contains("保存注册记录失败") || failed.message.contains("恢复原受管") || failed.message.contains("记录"),
                "expected record-save rollback diagnostics: {}",
                failed.message
            );
            evidence["failed"] = serde_json::to_value(&failed).expect("serialize result");
            evidence["events"] = serde_json::to_value(&events).expect("serialize events");
            evidence["oldProgramPath"] = json!(old_path.to_string_lossy());
            evidence["bundleRestored"] = json!(true);
            pass("M5.3-M4 repair rollback on failure", "injected record-write failure: Failed/changed=false; old bundle+record path restored; repair_record_failed event");
        }
        other => panic!("unknown migration phase: {other}"),
    }

    fs::write(&evidence_path, serde_json::to_string_pretty(&evidence).expect("serialize migration evidence"))
        .unwrap_or_else(|error| panic!("write migration evidence {}: {error}", evidence_path.display()));
    println!("M5QA_M5_3_MIGRATION_TEST=PASS phase={phase}");
}
