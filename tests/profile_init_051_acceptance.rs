//! 0.5.1 P0-1 真实隔离验收：Profile 官方初始化 + 真实启动 DSH Web。
//!
//! 覆盖：
//! 1. 全新独立 HOME + 自动唯一 Profile → `ensure_profile_on_create` 用 rc.4 官方模板创建 → 真实启动后 Web UI 就绪；
//! 2. 旧坏实例（HOME 只有 skills、没有 profiles）→ `ensure_profile_ready` 自愈 → 真实启动后 Web UI 就绪；
//! 3. 自定义已初始化 HOME 中新建唯一 Profile → 可启动，且其它 Profile 完全不被触碰。
//!
//! 默认忽略；仅在隔离环境运行（不会触碰真实用户目录）：
//! - `DSH_LAUNCH_CONSOLE_PROFILE_INIT_IT=1`
//! - `DSH_LAUNCH_CONSOLE_DATA=<隔离数据目录>`
//! - `APPDATA=<隔离目录，含 npm/node_modules/@deepseek-ai/dsh 指向 rc.4 的 junction>`
//! - `DSH_LAUNCH_CONSOLE_NODE=<Node 可执行文件，24.16 也可>`
//! - 其余 HOME/USERPROFILE/LOCALAPPDATA/TEMP/DSH_HOME 由隔离 harness 指向沙盒。

#![cfg(windows)]

use dsh_launch_console::dsh;
use dsh_launch_console::integration::{self, ProfileEnsure};
use dsh_launch_console::settings::InstanceConfig;
use dsh_launch_console::webui;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

fn required_env(key: &str) -> String {
    std::env::var(key)
        .unwrap_or_else(|_| panic!("missing {key}; run only through the isolated profile-init harness"))
}

fn free_port() -> u16 {
    let l = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("bind ephemeral port");
    l.local_addr().expect("local_addr").port()
}

fn install_managed_version(app_data: &Path, instance_id: &str, version: &str, dsh_package: &Path) {
    let parent = app_data
        .join("instances")
        .join(instance_id)
        .join("versions")
        .join(version)
        .join("node_modules")
        .join("@deepseek-ai");
    fs::create_dir_all(&parent).expect("create managed version dir");
    let link = parent.join("dsh");
    assert!(!link.exists(), "managed version junction already exists: {}", link.display());
    let status = Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(&link)
        .arg(dsh_package)
        .status()
        .expect("mklink /J");
    assert!(status.success());
    assert!(link.join("lib").join("bin.js").is_file());
}

fn http_ok(port: u16) -> bool {
    let addr = format!("127.0.0.1:{port}").parse().expect("addr");
    let Ok(mut stream) = std::net::TcpStream::connect_timeout(&addr, Duration::from_secs(2)) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.write_all(b"GET / HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n");
    let mut buf = [0u8; 256];
    let Ok(n) = stream.read(&mut buf) else {
        return false;
    };
    let head = String::from_utf8_lossy(&buf[..n]);
    head.starts_with("HTTP/1.") && !head.contains(" 500 ") && !head.contains(" 502 ")
}

fn wait_web_ready(port: u16, dsh: &mut dsh::DshInstance, timeout: Duration) -> Result<(), String> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Some(code) = dsh.exited() {
            return Err(format!("DSH exited early with code {code}"));
        }
        if webui::listening("127.0.0.1", port) && http_ok(port) {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    Err("DSH Web UI did not become ready before timeout".to_string())
}

fn start_and_verify(entry: &dsh::DshEntry, instance_id: &str, profile: &str, home: &Path, port: u16) -> Result<(), String> {
    let log = home.join("server.log");
    let mut spawned = dsh::spawn_in(entry, "127.0.0.1", port, profile, home, &log, None)
        .map_err(|e| format!("spawn failed: {e}"))?;
    let result = wait_web_ready(port, &mut spawned, Duration::from_secs(90));
    spawned.shutdown();
    if result.is_err() {
        let tail = fs::read_to_string(&log)
            .map(|t| t.chars().rev().take(2000).collect::<String>().chars().rev().collect::<String>())
            .unwrap_or_default();
        return Err(format!("{instance_id}/{profile}: {result:?}\n--- log tail ---\n{tail}"));
    }
    Ok(())
}

fn file_snapshot(dir: &Path) -> Vec<(String, Vec<u8>)> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if p.is_file() {
                let rel = p.strip_prefix(dir).unwrap_or(&p).to_string_lossy().to_string();
                out.push((rel, fs::read(&p).unwrap_or_default()));
            }
        }
    }
    out.sort();
    out
}

#[test]
#[ignore = "requires the isolated profile-init environment (DSH_LAUNCH_CONSOLE_PROFILE_INIT_IT=1)"]
fn profile_init_real_rc4_start_web_ui_for_fresh_legacy_and_custom_home() {
    assert_eq!(
        std::env::var("DSH_LAUNCH_CONSOLE_PROFILE_INIT_IT").as_deref(),
        Ok("1"),
        "set DSH_LAUNCH_CONSOLE_PROFILE_INIT_IT=1 through the isolated harness"
    );
    let app_data = PathBuf::from(required_env("DSH_LAUNCH_CONSOLE_DATA"));
    let appdata = PathBuf::from(required_env("APPDATA"));
    let dsh_pkg = fs::canonicalize(
        appdata
            .join("npm")
            .join("node_modules")
            .join("@deepseek-ai")
            .join("dsh"),
    )
    .expect("rc.4 global DSH junction");
    let rc4: serde_json::Value =
        serde_json::from_slice(&fs::read(dsh_pkg.join("package.json")).unwrap()).unwrap();
    let rc4 = rc4["version"].as_str().expect("rc.4 version").to_string();

    // 只清理/操作隔离数据目录下的固定实例与自定义 HOME。
    for id in ["inst2", "inst3", "inst4"] {
        let dir = app_data.join("instances").join(id);
        if dir.exists() {
            fs::remove_dir_all(&dir).unwrap();
        }
        install_managed_version(&app_data, id, &rc4, &dsh_pkg);
    }
    let custom_home = app_data.join("profile-init-custom-home");
    if custom_home.exists() {
        fs::remove_dir_all(&custom_home).unwrap();
    }
    fs::create_dir_all(custom_home.join("profiles")).unwrap();
    // 另一个已有 Profile：整个目录（含 sentinel 文件与清单）必须保持原样。
    let keep = custom_home.join("profiles").join("keep-me");
    fs::create_dir_all(&keep).unwrap();
    fs::write(
        keep.join("package.json"),
        r#"{"name":"dsh-profile-keep-me","private":true,"dependencies":{},"dsh":{"profile":{"bundles":[]}}}"#,
    )
    .unwrap();
    fs::write(keep.join("sentinel.txt"), b"do-not-touch-051").unwrap();
    let keep_before = file_snapshot(&keep);

    let entry2 = dsh::resolve_entry_for("inst2", Some(&rc4)).expect("inst2 managed entry");
    let entry3 = dsh::resolve_entry_for("inst3", Some(&rc4)).expect("inst3 managed entry");
    let entry4 = dsh::resolve_entry_for("inst4", Some(&rc4)).expect("inst4 managed entry");

    // 1) 全新独立 HOME + 自动唯一 Profile。
    let inst2 = InstanceConfig {
        id: "inst2".into(),
        name: "fresh".into(),
        version: rc4.clone(),
        port: free_port(),
        profile: "lc-inst2".into(),
        own_home: true,
        home: String::new(),
        ..Default::default()
    };
    let home2 = inst2.resolved_home();
    assert!(!home2.exists(), "fresh independent home must start absent: {}", home2.display());
    let outcome = integration::ensure_profile_on_create(&inst2).expect("create-time profile init");
    assert_eq!(outcome, ProfileEnsure::Initialized, "fresh profile must be initialized by DSH CLI");
    let manifest: serde_json::Value =
        serde_json::from_slice(&fs::read(home2.join("profiles/lc-inst2/package.json")).unwrap())
            .unwrap();
    let bundles: Vec<&str> = manifest["dsh"]["profile"]["bundles"]
        .as_array()
        .expect("bundles")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert!(bundles.contains(&"@deepseek-ai/dsh-web-app"), "{manifest}");
    let names: Vec<String> = fs::read_dir(home2.join("profiles"))
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().to_string())
        .collect();
    assert_eq!(names, vec!["lc-inst2".to_string()], "only the instance's own profile may be created");
    start_and_verify(&entry2, "inst2", "lc-inst2", &home2, inst2.port)
        .expect("fresh independent HOME must boot Web UI");
    println!("PROFILE_INIT_STEP fresh_home=PASS version={rc4} node={}", std::env::var("DSH_LAUNCH_CONSOLE_NODE").unwrap_or_default());

    // 2) 旧坏实例（用户现场）：HOME 只有 skills，没有 profiles；启动前自愈。
    let inst3 = InstanceConfig {
        id: "inst3".into(),
        name: "legacy-bad".into(),
        version: rc4.clone(),
        port: free_port(),
        profile: "lc-inst3".into(),
        own_home: true,
        home: String::new(),
        ..Default::default()
    };
    let home3 = inst3.resolved_home();
    fs::create_dir_all(home3.join("skills/dsh-launcher-control")).unwrap();
    fs::write(home3.join("skills/dsh-launcher-control/SKILL.md"), b"skill-sentinel").unwrap();
    assert!(!home3.join("profiles").exists(), "legacy home has no profiles dir");
    let healed = integration::ensure_profile_ready(&entry3, &inst3).expect("legacy bad instance must self-heal");
    assert_eq!(healed, ProfileEnsure::Initialized, "{healed:?}");
    assert!(home3.join("profiles/lc-inst3/package.json").is_file());
    assert_eq!(
        fs::read(home3.join("skills/dsh-launcher-control/SKILL.md")).unwrap(),
        b"skill-sentinel",
        "existing skills must be preserved"
    );
    start_and_verify(&entry3, "inst3", "lc-inst3", &home3, inst3.port)
        .expect("healed legacy HOME must boot Web UI");
    println!("PROFILE_INIT_STEP legacy_empty_home_healed=PASS");

    // 3) 自定义已初始化 HOME：新建唯一 Profile 可启动，其它 Profile 原样保留。
    let inst4 = InstanceConfig {
        id: "inst4".into(),
        name: "custom".into(),
        version: rc4.clone(),
        port: free_port(),
        profile: "lc-custom-4".into(),
        own_home: false,
        home: custom_home.to_string_lossy().to_string(),
        ..Default::default()
    };
    let outcome = integration::ensure_profile_on_create(&inst4).expect("custom home profile init");
    assert_eq!(outcome, ProfileEnsure::Initialized);
    assert!(custom_home.join("profiles/lc-custom-4/package.json").is_file());
    assert_eq!(file_snapshot(&keep), keep_before, "other profiles must not be touched");
    start_and_verify(&entry4, "inst4", "lc-custom-4", &custom_home, inst4.port)
        .expect("custom initialized HOME must boot Web UI");
    assert_eq!(file_snapshot(&keep), keep_before, "booting the new profile must not touch other profiles");
    println!("PROFILE_INIT_STEP custom_home_new_profile=PASS");

    // 4) 自定义 HOME 中已存在同名目录但缺 package.json：拒绝覆盖并保留现场。
    let broken = custom_home.join("profiles/lc-broken");
    fs::create_dir_all(&broken).unwrap();
    fs::write(broken.join("sentinel.txt"), b"keep-broken").unwrap();
    let inst_broken = InstanceConfig {
        id: "inst4".into(),
        version: rc4.clone(),
        profile: "lc-broken".into(),
        own_home: false,
        home: custom_home.to_string_lossy().to_string(),
        ..Default::default()
    };
    let err = integration::ensure_profile_on_create(&inst_broken).expect_err("must not overwrite existing profile dir");
    assert!(err.contains("不会覆盖") || err.contains("package.json"), "{err}");
    assert_eq!(fs::read(broken.join("sentinel.txt")).unwrap(), b"keep-broken");
    assert!(!broken.join("package.json").exists());
    println!("PROFILE_INIT_STEP refuse_overwrite=PASS");

    println!("PROFILE_INIT_051_ACCEPTANCE=PASS");
}
