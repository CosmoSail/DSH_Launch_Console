//! 0.5.1 MCP 模式 / 独立 DSH_HOME / 唯一 Profile / 遗留共享 / 外部宿主 — 真实隔离 e2e。
//!
//! 默认忽略；必须显式提供隔离环境（见测试内 required_env）：
//! - `DSH_LAUNCH_CONSOLE_DATA`：独立启动器数据目录
//! - `DSH_HOME`：隔离的全局 DSH 主目录（用于全局实例）
//! - `APPDATA`：隔离目录，内含 `npm/node_modules/@deepseek-ai/dsh` 指向已装 DSH 包的 junction
//! - `DSH_LAUNCH_CONSOLE_NODE`：实际用于运行 DSH CLI/宿主的 Node（如 24.24.0 或 24.16.0；
//!   Node engines 声明不匹配只记警告，不再硬阻断注册）
//!
//! 不会触碰真实用户配置；仅写入上述隔离目录与实例自管 home。

#![cfg(windows)]

use dsh_launch_console::config;
use dsh_launch_console::integration::{
    self, AuthorizationMode, MaintenanceState, RegisterOptions, RegistrationCode, RegistrationState,
};
use dsh_launch_console::settings::{InstanceConfig, McpMode, Settings};
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn required_env(key: &str) -> String {
    std::env::var(key).unwrap_or_else(|_| panic!("missing {key}; run only through the 0.5.1 isolated harness"))
}

fn install_managed_version(app_data: &Path, instance_id: &str, version: &str, dsh_package: &Path) {
    let parent = app_data
        .join("instances")
        .join(instance_id)
        .join("versions")
        .join(version)
        .join("node_modules")
        .join("@deepseek-ai");
    fs::create_dir_all(&parent).unwrap();
    let link = parent.join("dsh");
    if !link.exists() {
        let status = Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&link)
            .arg(dsh_package)
            .status()
            .expect("mklink /J");
        assert!(status.success());
    }
    assert!(link.join("lib").join("bin.js").is_file());
}

fn record_json(record: &Path) -> Value {
    serde_json::from_str(&fs::read_to_string(record).unwrap()).unwrap()
}

#[test]
#[ignore = "requires the isolated 0.5.1 MCP harness environment"]
fn mcp_modes_auto_register_unique_profile_and_external_host_guard() {
    let app_data = PathBuf::from(required_env("DSH_LAUNCH_CONSOLE_DATA"));
    let home_root = PathBuf::from(required_env("DSH_HOME"));
    let appdata = PathBuf::from(required_env("APPDATA"));
    let fake_global = appdata
        .join("npm")
        .join("node_modules")
        .join("@deepseek-ai")
        .join("dsh");
    let dsh_pkg = fs::canonicalize(&fake_global).expect("global DSH package junction");
    let new_version = {
        let doc: Value =
            serde_json::from_str(&fs::read_to_string(dsh_pkg.join("package.json")).unwrap()).unwrap();
        doc["version"].as_str().unwrap().to_string()
    };

    // 清理本测试会用到的隔离实例目录（仅限隔离 data 目录下的固定实例）。
    for id in ["inst2", "inst3", "inst4"] {
        let dir = app_data.join("instances").join(id);
        if dir.exists() {
            fs::remove_dir_all(&dir).unwrap();
        }
    }
    // inst2/inst3/inst4 各自安装同一个 rc.4（通过 junction 只读复用）。
    for id in ["inst2", "inst3", "inst4"] {
        install_managed_version(&app_data, id, &new_version, &dsh_pkg);
    }

    let mut settings = Settings::default();
    settings.url = "http://127.0.0.1:3199".to_string();
    settings.profile = "web".to_string();
    let mut global = Settings::global_instance(3199, "web");
    assert_eq!(global.mcp_mode(), McpMode::Write, "全局实例固定允许写入");
    // 旧设置/调用方把全局实例写成 off/read_only 也不能生效：归一化后只能是 Write。
    global.mcp = Some(McpMode::Off);
    assert_eq!(global.mcp_mode(), McpMode::Write);
    settings.instances.push(global.clone());
    settings.normalize_mcp_modes();
    assert_eq!(settings.instances[0].mcp, Some(McpMode::Write));
    let child = InstanceConfig {
        id: "inst2".into(),
        name: "mcp-child".into(),
        version: new_version.clone(),
        port: 3201,
        profile: "lc-inst2".into(),
        own_home: true,
        home: String::new(),
        mcp: Some(McpMode::ReadOnly),
        ..Default::default()
    };
    settings.instances.push(child.clone());
    assert_ne!(
        config::normalized_home_key(&child.resolved_home()),
        config::normalized_home_key(&global.resolved_home()),
        "子实例默认 HOME 不能等于全局 HOME"
    );

    // 1) 全局实例：启动自动按允许写入注册（写入隔离 DSH_HOME 的 web Profile）。
    let r = integration::auto_apply_mcp_mode(&settings, "global");
    assert!(r.ok && r.code == RegistrationCode::Registered, "global auto register: {r:?}");
    assert_eq!(r.authorization_mode, Some(AuthorizationMode::Write));
    let global_record = app_data.join("instances/global/integration/mcp-registration.json");
    let rec = record_json(&global_record);
    let key = integration::profile_key("web");
    let entry = &rec["profiles"][key.as_str()];
    assert_eq!(entry["dsh_version"].as_str(), Some(new_version.as_str()));
    assert_eq!(entry["authorization_mode"].as_str(), Some("write"));
    assert_eq!(
        config::normalized_home_key(Path::new(entry["dsh_home"].as_str().unwrap())),
        config::normalized_home_key(&home_root),
        "全局记录绑定实际 DSH_HOME"
    );
    assert_eq!(integration::status(&settings, "global").state, RegistrationState::Registered);
    let global_patch = fs::read_to_string(
        app_data
            .join("instances/global/integration/bundles")
            .join(&key)
            .join("cordis.patch.yml"),
    )
    .unwrap();
    assert!(
        global_patch.contains("'--allow-write'"),
        "全局允许写入 Bundle 缺少 allow-write: {global_patch}"
    );

    // 2) 子实例只读自动注册：写入自己独立 HOME 的 lc-inst2 Profile，不碰全局 Profile。
    let global_profile_dir = home_root.join("profiles").join("web");
    let global_manifest_before = fs::read_to_string(global_profile_dir.join("package.json")).unwrap();
    let r = integration::apply_mcp_mode(&settings, "inst2");
    assert!(r.ok && r.code == RegistrationCode::Registered, "child register: {r:?}");
    assert_eq!(r.profile, "lc-inst2");
    assert_eq!(r.authorization_mode, Some(AuthorizationMode::ReadOnly));
    assert_eq!(
        fs::read_to_string(global_profile_dir.join("package.json")).unwrap(),
        global_manifest_before,
        "子实例注册不得改动全局 Profile"
    );
    let child_home = child.resolved_home();
    let child_profile_dir = child_home.join("profiles").join("lc-inst2");
    let child_manifest: Value =
        serde_json::from_str(&fs::read_to_string(child_profile_dir.join("package.json")).unwrap())
            .unwrap();
    let child_key = integration::profile_key("lc-inst2");
    let pkg_name = format!("@dsh-launch-console/mcp-{child_key}");
    assert!(child_manifest["dependencies"].get(pkg_name.as_str()).is_some());
    let child_record = app_data.join("instances/inst2/integration/mcp-registration.json");
    let doc = record_json(&child_record);
    let entry = &doc["profiles"][child_key.as_str()];
    assert_eq!(entry["instance_id"].as_str(), Some("inst2"));
    assert_eq!(entry["profile"].as_str(), Some("lc-inst2"));
    assert_eq!(
        config::normalized_home_key(Path::new(entry["dsh_home"].as_str().unwrap())),
        config::normalized_home_key(&child_home),
        "归属键 = 实例 ID + 规范化实际 DSH_HOME + Profile"
    );
    let patch = fs::read_to_string(
        app_data
            .join("instances/inst2/integration/bundles")
            .join(&child_key)
            .join("cordis.patch.yml"),
    )
    .unwrap();
    assert!(!patch.contains("--allow-write"), "只读 Bundle 不得带 allow-write");
    println!("STEP global_write_and_child_read_only=PASS version={new_version}");

    // 3) 切换到 write：自动替换为写入 Bundle（无需确认），再切回 read_only。
    let mut write_settings = settings.clone();
    write_settings.instances[1].mcp = Some(McpMode::Write);
    let w = integration::apply_mcp_mode(&write_settings, "inst2");
    assert!(w.ok && w.code == RegistrationCode::Registered, "switch to write: {w:?}");
    assert_eq!(w.authorization_mode, Some(AuthorizationMode::Write));
    let doc = record_json(&child_record);
    assert_eq!(doc["profiles"][child_key.as_str()]["authorization_mode"].as_str(), Some("write"));
    let patch = fs::read_to_string(
        app_data
            .join("instances/inst2/integration/bundles")
            .join(&child_key)
            .join("cordis.patch.yml"),
    )
    .unwrap();
    assert!(patch.contains("'--allow-write'"), "写入 Bundle 缺少 allow-write: {patch}");
    let ro_settings = settings.clone();
    let back = integration::apply_mcp_mode(&ro_settings, "inst2");
    assert!(back.ok && back.code == RegistrationCode::Registered, "switch back read_only: {back:?}");
    assert_eq!(back.authorization_mode, Some(AuthorizationMode::ReadOnly));
    println!("STEP mode_switch=PASS");

    // 4) 主动关闭（解除注册）后不再自动重拉；显式恢复只读才会重新注册。
    let mut off_settings = settings.clone();
    off_settings.instances[1].mcp = Some(McpMode::Off);
    let off = integration::apply_mcp_mode(&off_settings, "inst2");
    assert!(off.ok && off.code == RegistrationCode::Unregistered, "off unregister: {off:?}");
    assert!(!child_record.exists());
    let status = integration::status(&off_settings, "inst2");
    assert_eq!(status.state, RegistrationState::NotRegistered, "{status:?}");
    // 启动器自动路径对 Off 不调用；即使误调用 auto_apply_mcp_mode 也只会保持未注册。
    let again = integration::auto_apply_mcp_mode(&off_settings, "inst2");
    assert_eq!(again.code, RegistrationCode::AlreadyUnregistered, "off mode must not register: {again:?}");
    assert!(!again.changed);
    assert!(!child_record.exists());
    // 中央 Profile 里我们的包已被移除/清理。
    let manifest: Value =
        serde_json::from_str(&fs::read_to_string(child_profile_dir.join("package.json")).unwrap())
            .unwrap();
    assert!(manifest["dependencies"].get(pkg_name.as_str()).is_none());
    println!("STEP off_and_no_auto_re_registration=PASS");

    // 全局实例主动解除注册后，下次启动/自动路径仍恢复到允许写入；旧设置里的 off/read_only
    // 也只会按 Write 处理，不能把全局降级或关闭。
    for raw in [McpMode::Off, McpMode::ReadOnly] {
        let mut forced = settings.clone();
        forced.instances[0].mcp = Some(raw);
        let applied = integration::apply_mcp_mode(&forced, "global");
        assert!(
            applied.ok && applied.authorization_mode == Some(AuthorizationMode::Write),
            "raw={raw:?} global apply must stay Write: {applied:?}"
        );
        assert_eq!(
            record_json(&global_record)["profiles"][key.as_str()]["authorization_mode"].as_str(),
            Some("write")
        );
    }
    let mut global_off = settings.clone();
    global_off.instances[0].mcp = Some(McpMode::Off);
    let unreg = integration::unregister(&global_off, "global");
    assert!(
        unreg.ok && unreg.code == RegistrationCode::Unregistered,
        "explicit global unregister: {unreg:?}"
    );
    assert!(!global_record.exists());
    let g_auto = integration::auto_apply_mcp_mode(&global_off, "global");
    assert!(
        g_auto.ok && g_auto.code == RegistrationCode::Registered,
        "global auto path must restore Write: {g_auto:?}"
    );
    assert_eq!(g_auto.authorization_mode, Some(AuthorizationMode::Write));
    assert!(global_record.exists());
    assert_eq!(
        record_json(&global_record)["profiles"][key.as_str()]["authorization_mode"].as_str(),
        Some("write")
    );
    let global_patch = fs::read_to_string(
        app_data
            .join("instances/global/integration/bundles")
            .join(&key)
            .join("cordis.patch.yml"),
    )
    .unwrap();
    assert!(global_patch.contains("'--allow-write'"), "{global_patch}");
    println!("STEP global_fixed_write_and_restore_after_unregister=PASS");

    // 5) 外部宿主正在运行（端口在监听、无 host-run 标识）：自动路径只检查、不写配置；
    //    显式选择模式仍允许写入（下次启动生效），状态显示等待连接/等待重启。
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let mut ext_settings = settings.clone();
    ext_settings.instances.push(InstanceConfig {
        id: "inst3".into(),
        name: "ext".into(),
        version: new_version.clone(),
        port,
        profile: "lc-inst3".into(),
        own_home: true,
        home: String::new(),
        mcp: Some(McpMode::ReadOnly),
        ..Default::default()
    });
    let auto = integration::auto_apply_mcp_mode(&ext_settings, "inst3");
    assert_eq!(auto.code, RegistrationCode::Blocked, "external host auto must not write: {auto:?}");
    assert!(!auto.message.is_empty());
    assert!(!app_data.join("instances/inst3/integration/mcp-registration.json").exists());
    let explicit = integration::apply_mcp_mode(&ext_settings, "inst3");
    assert!(explicit.ok && explicit.code == RegistrationCode::Registered, "explicit mode select: {explicit:?}");
    let ms = integration::maintenance_status(&ext_settings, "inst3");
    assert_eq!(ms.state, MaintenanceState::WaitingRestart, "external host must wait for restart: {ms:?}");
    assert_ne!(ms.state, MaintenanceState::Connected);
    assert!(!ms.evidence.eq(&integration::ConnectionEvidence::HostStatus));
    // 自动维护开启时也不得自动改写外部宿主正在使用的配置：只检查不写。
    drop(listener);
    println!("STEP external_host_guard=PASS");

    // 6) 遗留共享环境：旧配置与全局共用 HOME（已存在合法注册也禁止自动维护/注册）。
    let mut legacy_settings = settings.clone();
    let legacy = InstanceConfig {
        id: "inst4".into(),
        name: "legacy".into(),
        version: new_version.clone(),
        port: 3204,
        profile: "web".into(),
        own_home: false,
        home: String::new(),
        mcp: Some(McpMode::ReadOnly),
        ..Default::default()
    };
    legacy_settings.instances.push(legacy.clone());
    let shared = integration::auto_apply_mcp_mode(&legacy_settings, "inst4");
    assert_eq!(shared.code, RegistrationCode::Blocked, "legacy shared must block: {shared:?}");
    assert!(!app_data.join("instances/inst4/integration/mcp-registration.json").exists());
    let ms = integration::maintenance_status(&legacy_settings, "inst4");
    assert_eq!(ms.state, MaintenanceState::LegacyShared, "{ms:?}");
    // 同 HOME 的全局实例也因共享环境被阻断自动注册。
    let g_shared = integration::auto_apply_mcp_mode(&legacy_settings, "global");
    assert_eq!(g_shared.code, RegistrationCode::Blocked, "global shared env must block: {g_shared:?}");
    let ms = integration::status(&legacy_settings, "global");
    assert_eq!(ms.state, RegistrationState::Blocked, "{ms:?}");
    println!("STEP legacy_shared_blocked=PASS");

    // 7) 同名外部条目（没有归属记录）：冲突、不覆盖、不写记录。
    let conflict_home = app_data.join("instances/inst3/home");
    let conflict_profile = conflict_home.join("profiles").join("lc-inst3");
    // 先清掉 inst3 的合法注册，模拟外部残留（保留 Profile 中手工加入的同名依赖）。
    let _ = integration::apply_mcp_mode(
        &{
            let mut s = ext_settings.clone();
            s.instances.iter_mut().find(|i| i.id == "inst3").unwrap().mcp = Some(McpMode::Off);
            s
        },
        "inst3",
    );
    fs::create_dir_all(&conflict_profile).unwrap();
    let manifest_path = conflict_profile.join("package.json");
    let mut manifest: Value = if manifest_path.is_file() {
        serde_json::from_str(&fs::read_to_string(&manifest_path).unwrap()).unwrap()
    } else {
        serde_json::json!({"name": "dsh-profile-lc-inst3", "private": true, "dependencies": {}, "dsh": {"profile": {"bundles": []}}})
    };
    let pkg3 = format!("@dsh-launch-console/mcp-{}", integration::profile_key("lc-inst3"));
    manifest["dependencies"][pkg3.as_str()] = Value::String("link:D:/external-manual".into());
    fs::write(&manifest_path, serde_json::to_string_pretty(&manifest).unwrap()).unwrap();
    let before = fs::read_to_string(&manifest_path).unwrap();
    let conflict = integration::register(&ext_settings, "inst3", &RegisterOptions::read_only());
    assert_eq!(conflict.code, RegistrationCode::Conflict, "{conflict:?}");
    assert_eq!(fs::read_to_string(&manifest_path).unwrap(), before, "冲突时不得改写 Profile");
    assert!(!conflict_home.join("../integration/mcp-registration.json").exists());
    println!("STEP external_entry_conflict=PASS");

    println!("MCP_051_ACCEPTANCE=PASS");
}
