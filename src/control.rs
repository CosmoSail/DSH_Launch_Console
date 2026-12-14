//! 命令行控制面：同一 exe 的 CLI 子命令 + 启动器内的回环控制通道。
//!
//! 两层：
//! - **CLI 模式**（`dsh-launch-console.exe status --json`）：`main()` 在 GUI 初始化前
//!   解析参数；启动器在跑就把命令经回环 TCP 交给 GUI，没跑就直接读写 settings.json。
//! - **GUI 模式**：启动时绑定 `127.0.0.1:0`，把 `{port, token, pid}` 写进
//!   `%TEMP%\DSH-Launch-Console-ctl.json`；后台线程 accept 请求，交给 UI 线程在
//!   `logic()` 里执行（建实例/改设置实时进界面，start/stop 复用现有进程树管理）。
//!
//! 关键约束：零新依赖、只绑 loopback、随机 token、命令白名单、请求串行。

use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc::{channel, sync_channel, Receiver, Sender, SyncSender};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::config;
use crate::settings::{self, InstanceConfig, Settings};

// ------------------------------------------------------------------ 退出码

pub const EXIT_OK: i32 = 0;
/// 用法错误（参数缺失/未知命令/未知设置键）。
pub const EXIT_USAGE: i32 = 2;
/// 找不到实例。
pub const EXIT_NOT_FOUND: i32 = 3;
/// 校验/冲突失败（重名、端口重复、配额、运行中删除、权限不足）。
pub const EXIT_CONFLICT: i32 = 4;
/// 启动器未运行（运行类命令）。
pub const EXIT_NOT_RUNNING: i32 = 5;
/// 等待超时。
pub const EXIT_TIMEOUT: i32 = 6;

#[derive(Debug, Clone)]
pub struct CtlError {
    pub code: i32,
    pub message: String,
}

impl CtlError {
    pub fn new(code: i32, message: impl Into<String>) -> Self {
        Self { code, message: message.into() }
    }

    fn usage(msg: impl Into<String>) -> Self {
        Self::new(EXIT_USAGE, msg)
    }

    fn not_found(msg: impl Into<String>) -> Self {
        Self::new(EXIT_NOT_FOUND, msg)
    }

    fn conflict(msg: impl Into<String>) -> Self {
        Self::new(EXIT_CONFLICT, msg)
    }

    fn not_running() -> Self {
        Self::new(EXIT_NOT_RUNNING, "启动器未运行；先启动 DSH Launch Console".to_string())
    }
}

// ------------------------------------------------------------------ 命令模型

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum Command {
    Status,
    List {
        #[serde(default)]
        tree: bool,
    },
    Show {
        target: String,
    },
    Create {
        name: String,
        #[serde(default)]
        port: Option<u16>,
        #[serde(default)]
        profile: Option<String>,
        #[serde(default)]
        version: Option<String>,
        #[serde(default)]
        home: Option<String>,
        #[serde(default)]
        own_home: Option<bool>,
        #[serde(default)]
        parent: Option<String>,
        #[serde(default)]
        ephemeral: bool,
        #[serde(default)]
        ttl_secs: Option<u64>,
    },
    Update {
        target: String,
        #[serde(default)]
        name: Option<String>,
        #[serde(default)]
        port: Option<u16>,
        #[serde(default)]
        profile: Option<String>,
        #[serde(default)]
        version: Option<String>,
        #[serde(default)]
        home: Option<String>,
        #[serde(default)]
        own_home: Option<bool>,
    },
    Delete {
        target: String,
        #[serde(default)]
        force: bool,
        #[serde(default)]
        recursive: bool,
        #[serde(default)]
        keep_data: bool,
    },
    Start {
        target: String,
        #[serde(default)]
        no_wait: bool,
        #[serde(default)]
        no_browser: bool,
        #[serde(default)]
        timeout_secs: Option<u64>,
    },
    Stop {
        target: String,
        #[serde(default)]
        no_wait: bool,
    },
    Open {
        target: String,
    },
    Wait {
        target: String,
        state: String,
    },
    SettingsGet,
    SettingsSet {
        key: String,
        value: String,
    },
    Help,
    Version,
}

#[derive(Debug, Clone)]
pub struct Invocation {
    pub command: Command,
    pub json: bool,
    /// `instance start`/`stop` 是否要等状态（CLI 侧轮询，GUI 不阻塞）
    pub wait: bool,
    pub timeout_secs: u64,
}

/// 解析 CLI 参数；`args` 不含 exe 本身。
pub fn parse_invocation(args: &[String]) -> Result<Invocation, CtlError> {
    let mut json = false;
    let mut rest: Vec<String> = Vec::new();
    if args.iter().any(|a| a == "--help" || a == "-h") {
        return Ok(Invocation {
            command: Command::Help,
            json: args.iter().any(|a| a == "--json"),
            wait: false,
            timeout_secs: 60,
        });
    }
    // 全局 --version/-V 只在**第一个参数**时生效；子命令里的版本参数是
    // `--dsh-version`（保留 `--version` 作为别名），否则 `instance create
    // --version 1.2.3` 会被误当成打印程序版本。
    if args
        .first()
        .map(|a| a == "--version" || a == "-V")
        .unwrap_or(false)
    {
        return Ok(Invocation {
            command: Command::Version,
            json: args.iter().any(|a| a == "--json"),
            wait: false,
            timeout_secs: 60,
        });
    }
    for a in args {
        match a.as_str() {
            "--json" => json = true,
            _ => rest.push(a.clone()),
        }
    }
    if rest.is_empty() || rest[0] == "help" {
        return Ok(Invocation {
            command: Command::Help,
            json,
            wait: false,
            timeout_secs: 60,
        });
    }
    let mut wait = true;
    let mut timeout_secs = 60u64;
    let command = match rest[0].as_str() {
        "status" => {
            expect_args(&rest, 1, "status")?;
            Command::Status
        }
        "instance" => parse_instance(&rest[1..], &mut wait, &mut timeout_secs)?,
        "settings" => parse_settings(&rest[1..])?,
        other => {
            return Err(CtlError::usage(format!(
                "未知命令「{}」；用 help 查看命令清单",
                other
            )))
        }
    };
    Ok(Invocation { command, json, wait, timeout_secs })
}

fn expect_args(rest: &[String], n: usize, what: &str) -> Result<(), CtlError> {
    if rest.len() != n {
        return Err(CtlError::usage(format!(
            "{} 不接受额外参数；用 help 查看用法",
            what
        )));
    }
    Ok(())
}

fn parse_instance(
    args: &[String],
    wait: &mut bool,
    timeout_secs: &mut u64,
) -> Result<Command, CtlError> {
    let Some(sub) = args.first().map(|s| s.as_str()) else {
        return Err(CtlError::usage("instance 需要子命令（list/show/create/update/delete/start/stop/open/wait）"));
    };
    let rest = &args[1..];
    match sub {
        "list" => {
            let mut tree = false;
            for a in rest {
                match a.as_str() {
                    "--tree" => tree = true,
                    other => return Err(CtlError::usage(format!("未知参数：{}", other))),
                }
            }
            Ok(Command::List { tree })
        }
        "show" | "open" => {
            let target = one_target(rest, sub)?;
            Ok(if sub == "show" {
                Command::Show { target }
            } else {
                Command::Open { target }
            })
        }
        "delete" => {
            let mut target = None;
            let mut force = false;
            let mut recursive = false;
            let mut keep_data = false;
            for a in rest {
                match a.as_str() {
                    "--force" => force = true,
                    "--recursive" => recursive = true,
                    "--keep-data" => keep_data = true,
                    s if s.starts_with("--") => {
                        return Err(CtlError::usage(format!("未知参数：{}", s)))
                    }
                    s => {
                        if target.is_some() {
                            return Err(CtlError::usage("delete 只能指定一个实例"));
                        }
                        target = Some(s.to_string());
                    }
                }
            }
            let target = target.ok_or_else(|| CtlError::usage("instance delete 需要 <id|名字>"))?;
            Ok(Command::Delete { target, force, recursive, keep_data })
        }
        "create" => {
            let mut name: Option<String> = None;
            let mut port = None;
            let mut profile = None;
            let mut version = None;
            let mut home = None;
            let mut own_home = None;
            let mut parent = None;
            let mut ephemeral = false;
            let mut ttl_secs = None;
            let mut i = 0;
            while i < rest.len() {
                let a = rest[i].as_str();
                let mut next = |what: &str| -> Result<String, CtlError> {
                    i += 1;
                    rest.get(i)
                        .cloned()
                        .ok_or_else(|| CtlError::usage(format!("{} 缺少值", what)))
                };
                match a {
                    "--name" => name = Some(next("--name")?),
                    "--port" => {
                        let v = next("--port")?;
                        port = Some(
                            v.parse::<u16>()
                                .map_err(|_| CtlError::usage("--port 需要 1024~65535 的整数"))?,
                        );
                    }
                    "--profile" => profile = Some(next("--profile")?),
                    "--dsh-version" | "--version" => version = Some(next("--dsh-version")?),
                    "--home" => home = Some(next("--home")?),
                    "--parent" => parent = Some(next("--parent")?),
                    "--own-home" => {
                        if let Some(v) = rest.get(i + 1).filter(|v| *v == "true" || *v == "false") {
                            i += 1;
                            own_home = Some(v == "true");
                        } else {
                            own_home = Some(true);
                        }
                    }
                    "--ephemeral" => ephemeral = true,
                    "--ttl" => {
                        let v = next("--ttl")?;
                        ttl_secs = Some(parse_duration(&v)?);
                    }
                    other => return Err(CtlError::usage(format!("未知参数：{}", other))),
                }
                i += 1;
            }
            let name = name.ok_or_else(|| CtlError::usage("instance create 需要 --name <名字>"))?;
            Ok(Command::Create {
                name,
                port,
                profile,
                version,
                home,
                own_home,
                parent,
                ephemeral,
                ttl_secs,
            })
        }
        "update" => {
            let Some(first) = rest.first().cloned() else {
                return Err(CtlError::usage("instance update 需要 <id|名字>"));
            };
            if first.starts_with("--") {
                return Err(CtlError::usage("instance update 需要 <id|名字>"));
            }
            let mut name = None;
            let mut port = None;
            let mut profile = None;
            let mut version = None;
            let mut home = None;
            let mut own_home = None;
            let mut i = 1;
            while i < rest.len() {
                let a = rest[i].as_str();
                let mut next = |what: &str| -> Result<String, CtlError> {
                    i += 1;
                    rest.get(i)
                        .cloned()
                        .ok_or_else(|| CtlError::usage(format!("{} 缺少值", what)))
                };
                match a {
                    "--name" => name = Some(next("--name")?),
                    "--port" => {
                        let v = next("--port")?;
                        port = Some(
                            v.parse::<u16>()
                                .map_err(|_| CtlError::usage("--port 需要 1024~65535 的整数"))?,
                        );
                    }
                    "--profile" => profile = Some(next("--profile")?),
                    "--dsh-version" | "--version" => version = Some(next("--dsh-version")?),
                    "--home" => home = Some(next("--home")?),
                    "--own-home" => {
                        let v = next("--own-home")?;
                        own_home = Some(parse_bool(&v)?);
                    }
                    other => return Err(CtlError::usage(format!("未知参数：{}", other))),
                }
                i += 1;
            }
            if name.is_none()
                && port.is_none()
                && profile.is_none()
                && version.is_none()
                && home.is_none()
                && own_home.is_none()
            {
                return Err(CtlError::usage(
                    "instance update 至少要给一个要改的字段（--name/--port/--profile/--version/--home/--own-home）",
                ));
            }
            Ok(Command::Update { target: first, name, port, profile, version, home, own_home })
        }
        "start" => {
            let mut target = None;
            let mut no_wait = false;
            let mut no_browser = false;
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--no-wait" => no_wait = true,
                    "--no-browser" => no_browser = true,
                    "--timeout" => {
                        i += 1;
                        let v = rest
                            .get(i)
                            .ok_or_else(|| CtlError::usage("--timeout 缺少值"))?;
                        *timeout_secs = parse_duration(v)?;
                    }
                    s if s.starts_with("--") => {
                        return Err(CtlError::usage(format!("未知参数：{}", s)))
                    }
                    s => {
                        if target.is_some() {
                            return Err(CtlError::usage("start 只能指定一个实例"));
                        }
                        target = Some(s.to_string());
                    }
                }
                i += 1;
            }
            *wait = !no_wait;
            Ok(Command::Start {
                target: target.ok_or_else(|| CtlError::usage("instance start 需要 <id>"))?,
                no_wait,
                no_browser,
                timeout_secs: Some(*timeout_secs),
            })
        }
        "stop" => {
            let mut target = None;
            let mut no_wait = false;
            for a in rest {
                match a.as_str() {
                    "--no-wait" => no_wait = true,
                    s if s.starts_with("--") => {
                        return Err(CtlError::usage(format!("未知参数：{}", s)))
                    }
                    s => {
                        if target.is_some() {
                            return Err(CtlError::usage("stop 只能指定一个实例"));
                        }
                        target = Some(s.to_string());
                    }
                }
            }
            *wait = !no_wait;
            Ok(Command::Stop {
                target: target.ok_or_else(|| CtlError::usage("instance stop 需要 <id>"))?,
                no_wait,
            })
        }
        "wait" => {
            let Some(target) = rest.first().cloned() else {
                return Err(CtlError::usage("instance wait 需要 <id|名字>"));
            };
            let mut state = "running".to_string();
            let mut i = 1;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--state" => {
                        i += 1;
                        let v = rest
                            .get(i)
                            .ok_or_else(|| CtlError::usage("--state 缺少值"))?;
                        if v != "running" && v != "stopped" {
                            return Err(CtlError::usage("--state 只能是 running / stopped"));
                        }
                        state = v.clone();
                    }
                    "--timeout" => {
                        i += 1;
                        let v = rest
                            .get(i)
                            .ok_or_else(|| CtlError::usage("--timeout 缺少值"))?;
                        *timeout_secs = parse_duration(v)?;
                    }
                    other => return Err(CtlError::usage(format!("未知参数：{}", other))),
                }
                i += 1;
            }
            Ok(Command::Wait { target, state })
        }
        other => Err(CtlError::usage(format!("未知 instance 子命令：{}", other))),
    }
}

fn one_target(rest: &[String], what: &str) -> Result<String, CtlError> {
    match rest {
        [t] if !t.starts_with("--") => Ok(t.clone()),
        _ => Err(CtlError::usage(format!("instance {} 需要且只需要一个 <id|名字>", what))),
    }
}

fn parse_settings(args: &[String]) -> Result<Command, CtlError> {
    match args.first().map(|s| s.as_str()) {
        Some("get") if args.len() == 1 => Ok(Command::SettingsGet),
        Some("set") if args.len() == 3 => Ok(Command::SettingsSet {
            key: args[1].clone(),
            value: args[2].clone(),
        }),
        Some("set") => Err(CtlError::usage("settings set 需要 <key> <value>")),
        _ => Err(CtlError::usage("settings 需要 get / set <key> <value>")),
    }
}

fn parse_bool(v: &str) -> Result<bool, CtlError> {
    match v {
        "true" => Ok(true),
        "false" => Ok(false),
        _ => Err(CtlError::usage("需要 true / false")),
    }
}

/// `30m` / `90s` / `1h` / 纯秒数。
fn parse_duration(v: &str) -> Result<u64, CtlError> {
    let v = v.trim();
    if v.ends_with("ms") {
        return Err(CtlError::usage("不支持毫秒：时长请用 30s / 30m / 1h"));
    }
    let (num, mul) = if let Some(rest) = v.strip_suffix('s') {
        (rest, 1u64)
    } else if let Some(rest) = v.strip_suffix('m') {
        (rest, 60u64)
    } else if let Some(rest) = v.strip_suffix('h') {
        (rest, 3600u64)
    } else {
        (v, 1u64)
    };
    let n = num
        .trim()
        .parse::<u64>()
        .map_err(|_| CtlError::usage("时长格式不对（例：30s / 30m / 1h）"))?;
    let secs = n.saturating_mul(mul).max(1);
    Ok(secs)
}

// ------------------------------------------------------------------ 执行后端

/// CLI（离线）与 GUI（在线）共用的执行入口需要的运行时能力。
pub trait Backend {
    fn settings(&self) -> &Settings;
    fn settings_mut(&mut self) -> &mut Settings;
    /// GUI 是否在运行（离线后端返回 false）。
    fn launcher_running(&self) -> bool;
    /// 正在运行/启动中的实例 id。
    fn running_ids(&self) -> Vec<String>;
    fn is_running(&self, id: &str) -> bool;
    fn state(&self, id: &str) -> String;
    fn token(&self, id: &str) -> Option<String>;
    fn url(&self, id: &str) -> String;

    /// 发起启动（GUI 立即返回；真正的就绪由 CLI 侧轮询 `Wait`）。
    fn start(&mut self, id: &str, no_browser: bool) -> Result<(), CtlError>;
    fn stop(&mut self, id: &str) -> Result<(), CtlError>;
    fn open(&mut self, id: &str) -> Result<(), CtlError>;
    /// 删除实例：停进程 + 删配置；`keep_data=false` 时连数据目录一起删。
    fn remove_instance(&mut self, id: &str, keep_data: bool) -> Result<(), CtlError>;

    fn save_settings(&mut self) -> Result<(), CtlError>;
    /// 落盘后自检：这些 id 必须已经不在配置里（离线后端会重新读文件确认）。
    fn verify_deleted(&mut self, ids: &[String]) -> Result<(), CtlError> {
        let _ = ids;
        Ok(())
    }
    fn on_create(&mut self, cfg: &InstanceConfig) {
        let _ = cfg;
    }
    fn on_update(&mut self, cfg: &InstanceConfig) {
        let _ = cfg;
    }
    fn on_delete(&mut self, id: &str) {
        let _ = id;
    }
    fn settings_changed(&mut self) {}
}

/// 一个实例的 JSON 表示。`secrets=true` 时带上 token（只给 show/start）。
pub fn item_json<B: Backend>(b: &B, cfg: &InstanceConfig, secrets: bool) -> Value {
    let s = b.settings();
    let parent_name = cfg
        .parent_id
        .as_deref()
        .and_then(|p| s.instances.iter().find(|i| i.id == p))
        .map(|p| p.name.clone());
    let ttl = if !cfg.ephemeral {
        0
    } else if cfg.ttl_secs == 0 {
        settings::DEFAULT_TTL_SECS
    } else {
        cfg.ttl_secs
    };
    let mut v = json!({
        "id": cfg.id,
        "name": cfg.name,
        "port": cfg.port,
        "profile": cfg.profile_or_default(),
        "version": cfg.version,
        "own_home": cfg.own_home,
        "home": cfg.resolved_home().display().to_string(),
        "parent_id": cfg.parent_id,
        "parent_name": parent_name,
        "ephemeral": cfg.ephemeral,
        "created_at": cfg.created_at,
        "ttl_secs": ttl,
        "running": b.is_running(&cfg.id),
        "state": b.state(&cfg.id),
        "url": b.url(&cfg.id),
    });
    if secrets {
        if let Some(t) = b.token(&cfg.id) {
            v["token"] = json!(t);
        }
    }
    v
}

fn user_count(s: &Settings) -> usize {
    s.instances.iter().filter(|i| !i.is_global()).count()
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn descendant_ids(s: &Settings, id: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut stack = s.children_of(id);
    while let Some(c) = stack.pop() {
        stack.extend(s.children_of(&c));
        out.push(c);
    }
    out
}

fn target_id(s: &Settings, key: &str) -> Result<String, CtlError> {
    s.find_instance(key)
        .map(|i| i.id.clone())
        .ok_or_else(|| CtlError::not_found(format!("找不到实例：{}", key)))
}

/// 共用执行入口：CLI 离线路径与 GUI 在线路径都走这里，保证规则只有一份。
pub fn execute<B: Backend>(
    cmd: Command,
    b: &mut B,
    caller: Option<&str>,
) -> Result<Value, CtlError> {
    match cmd {
        Command::Help => Ok(json!({ "help": help_text() })),
        Command::Version => Ok(json!({ "version": env!("CARGO_PKG_VERSION") })),
        Command::Status => {
            let s = b.settings();
            Ok(json!({
                "launcher": if b.launcher_running() { "running" } else { "stopped" },
                "version": env!("CARGO_PKG_VERSION"),
                "instances": s.instances.len(),
                "running": b.running_ids().len(),
                "url": s.url,
                "profile": s.profile,
                "language": lang_str(s.language),
                "theme": theme_str(s.theme),
            }))
        }
        Command::List { tree } => {
            let s = b.settings();
            if tree {
                let mut roots: Vec<&InstanceConfig> = s
                    .instances
                    .iter()
                    .filter(|i| {
                        i.parent_id
                            .as_deref()
                            .map(|p| s.instances.iter().all(|x| x.id != p))
                            .unwrap_or(true)
                    })
                    .collect();
                // 全局实例排最前，其余按 id
                roots.sort_by_key(|i| (!i.is_global(), i.id.clone()));
                let nodes: Vec<Value> = roots
                    .into_iter()
                    .map(|r| tree_node(b, s, r))
                    .collect();
                Ok(json!({ "instances": nodes }))
            } else {
                let items: Vec<Value> =
                    s.instances.iter().map(|i| item_json(b, i, false)).collect();
                Ok(json!({ "instances": items }))
            }
        }
        Command::Show { target } => {
            let id = target_id(b.settings(), &target)?;
            let cfg = b.settings().find_instance(&id).cloned().unwrap();
            Ok(item_json(b, &cfg, true))
        }
        Command::Create {
            name,
            port,
            profile,
            version,
            home,
            own_home,
            parent,
            ephemeral,
            ttl_secs,
        } => cmd_create(
            b,
            caller,
            name,
            port,
            profile,
            version,
            home,
            own_home,
            parent,
            ephemeral,
            ttl_secs,
        ),
        Command::Update {
            target,
            name,
            port,
            profile,
            version,
            home,
            own_home,
        } => cmd_update(b, caller, target, name, port, profile, version, home, own_home),
        Command::Delete {
            target,
            force,
            recursive,
            keep_data,
        } => cmd_delete(b, caller, target, force, recursive, keep_data),
        Command::Start { target, no_browser, .. } => {
            let id = target_id(b.settings(), &target)?;
            if b.is_running(&id) {
                let cfg = b.settings().find_instance(&id).cloned().unwrap();
                return Ok(item_json(b, &cfg, true));
            }
            let running = b.running_ids().len();
            if running >= settings::MAX_RUNNING {
                return Err(CtlError::conflict(format!(
                    "同时运行的实例已达上限 {}：先停掉一个再启动",
                    settings::MAX_RUNNING
                )));
            }
            b.start(&id, no_browser)?;
            let cfg = b.settings().find_instance(&id).cloned().unwrap();
            Ok(item_json(b, &cfg, true))
        }
        Command::Stop { target, .. } => {
            let id = target_id(b.settings(), &target)?;
            // 父实例停止时，它的 ephemeral 后代一并清理
            let eph: Vec<String> = {
                let s = b.settings();
                descendant_ids(s, &id)
                    .into_iter()
                    .filter(|c| {
                        s.instances
                            .iter()
                            .find(|i| i.id == *c)
                            .map(|i| i.ephemeral)
                            .unwrap_or(false)
                    })
                    .collect()
            };
            for child in eph {
                let _ = b.stop(&child);
                b.remove_instance(&child, false)?;
                b.on_delete(&child);
            }
            b.stop(&id)?;
            let cfg = b.settings().find_instance(&id).cloned().unwrap();
            Ok(item_json(b, &cfg, true))
        }
        Command::Open { target } => {
            let id = target_id(b.settings(), &target)?;
            b.open(&id)?;
            Ok(json!({
                "id": id,
                "url": b.url(&id),
            }))
        }
        Command::Wait { target, state } => {
            let id = target_id(b.settings(), &target)?;
            Ok(json!({ "id": id, "state": b.state(&id), "wanted": state }))
        }
        Command::SettingsGet => {
            let s = b.settings();
            Ok(json!({
                "url": s.url,
                "profile": s.profile,
                "language": lang_str(s.language),
                "theme": theme_str(s.theme),
                "close_action": close_str(s.close_action),
                "auto_open_browser": s.auto_open_browser,
            }))
        }
        Command::SettingsSet { key, value } => cmd_settings_set(b, &key, &value),
    }
}

fn tree_node<B: Backend>(b: &B, s: &Settings, cfg: &InstanceConfig) -> Value {
    let mut v = item_json(b, cfg, false);
    let children: Vec<Value> = s
        .children_of(&cfg.id)
        .iter()
        .filter_map(|c| s.instances.iter().find(|i| &i.id == c))
        .map(|c| tree_node(b, s, c))
        .collect();
    if !children.is_empty() {
        v["children"] = json!(children);
    }
    v
}

#[allow(clippy::too_many_arguments)]
fn cmd_create<B: Backend>(
    b: &mut B,
    caller: Option<&str>,
    mut name: String,
    port: Option<u16>,
    profile: Option<String>,
    version: Option<String>,
    home: Option<String>,
    own_home: Option<bool>,
    parent: Option<String>,
    ephemeral: bool,
    ttl_secs: Option<u64>,
) -> Result<Value, CtlError> {
    let mut port = port;
    let mut profile = profile;
    let mut version = version;
    let mut home = home;
    let mut parent_id: Option<String> = None;
    {
        let s = b.settings();
        name = s
            .validate_instance_name(&name, None)
            .map_err(CtlError::conflict)?;
        port = Some(match port {
            Some(p) => s.validate_port(p, None).map_err(CtlError::conflict)?,
            None => s.suggest_port(),
        });
        profile = Some(
            profile
                .map(|p| p.trim().to_string())
                .filter(|p| !p.is_empty())
                .unwrap_or_else(|| s.profile.trim().to_string()),
        );
        version = Some(
            version
                .map(|v| v.trim().to_string())
                .unwrap_or_else(|| s.recommended_version()),
        );
        home = Some(home.map(|h| h.trim().to_string()).unwrap_or_default());
        if user_count(s) >= settings::MAX_INSTANCES {
            return Err(CtlError::conflict(format!(
                "实例总数已达上限 {}：先删掉不再用的实例",
                settings::MAX_INSTANCES
            )));
        }
        // 父实例：显式 --parent 优先，否则用调用者（agent 自动记录来源）
        let explicit_parent = parent.clone().filter(|p| !p.trim().is_empty());
        let parent_key = explicit_parent
            .clone()
            .or_else(|| caller.map(|s| s.to_string()).filter(|p| !p.trim().is_empty()));
        if let Some(key) = parent_key {
            match s.find_instance(&key) {
                Some(p) => {
                    let parent_depth = s.depth_of(&p.id);
                    if parent_depth + 1 >= settings::MAX_DEPTH {
                        return Err(CtlError::conflict(format!(
                            "嵌套最多三层（A→B→C，全局实例不算）；父实例「{}」的深度是 {}",
                            p.name,
                            parent_depth
                        )));
                    }
                    parent_id = Some(p.id.clone());
                }
                // 显式 --parent 写错要报错；caller 是环境变量，可能已过期，忽略即可
                None if explicit_parent.is_some() => {
                    return Err(CtlError::not_found(format!("找不到父实例：{}", key)))
                }
                None => {}
            }
        }
    }
    let cfg = {
        let s = b.settings_mut();
        let mut n = s.instances.len() + 1;
        let taken = config::existing_instance_ids();
        loop {
            let id = format!("inst{}", n);
            if !s.instances.iter().any(|i| i.id == id)
                && !taken.contains(&config::safe_slug(&id))
            {
                break;
            }
            n += 1;
        }
        let id = format!("inst{}", n);
        let cfg = InstanceConfig {
            id,
            name,
            version: version.unwrap_or_default(),
            port: port.unwrap_or(0),
            profile: profile.unwrap_or_default(),
            own_home: own_home.unwrap_or(true),
            home: home.unwrap_or_default(),
            parent_id,
            ephemeral,
            created_at: now_secs(),
            ttl_secs: if ephemeral { ttl_secs.unwrap_or(settings::DEFAULT_TTL_SECS) } else { 0 },
        };
        s.instances.push(cfg.clone());
        cfg
    };
    b.save_settings()?;
    b.on_create(&cfg);
    Ok(item_json(b, &cfg, true))
}

#[allow(clippy::too_many_arguments)]
fn cmd_update<B: Backend>(
    b: &mut B,
    caller: Option<&str>,
    target: String,
    name: Option<String>,
    port: Option<u16>,
    profile: Option<String>,
    version: Option<String>,
    home: Option<String>,
    own_home: Option<bool>,
) -> Result<Value, CtlError> {
    let id = target_id(b.settings(), &target)?;
    // 权限：agent 只能改自己创建的后代；caller 解析不到就拒绝
    if let Some(agent) = caller {
        let s = b.settings();
        let Some(agent_cfg) = s.find_instance(agent) else {
            return Err(CtlError::conflict(format!(
                "调用者实例不存在（{}）：拒绝修改",
                agent
            )));
        };
        if agent_cfg.id == id {
            return Err(CtlError::conflict("不能修改自己的配置"));
        }
        if !s.is_descendant_of(&id, &agent_cfg.id) {
            return Err(CtlError::conflict(
                "只能修改自己创建的后代实例（不能改祖先或无关实例）",
            ));
        }
    }
    {
        let s = b.settings();
        let cfg = s.find_instance(&id).unwrap();
        if cfg.is_global()
            && (name.is_some() || version.is_some() || home.is_some() || own_home.is_some())
        {
            return Err(CtlError::conflict(
                "全局实例的名字 / 版本 / 主目录是固定的，不能修改",
            ));
        }
        if let Some(n) = &name {
            s.validate_instance_name(n, Some(&id))
                .map_err(CtlError::conflict)?;
        }
        if let Some(p) = port {
            s.validate_port(p, Some(&id)).map_err(CtlError::conflict)?;
        }
        if let Some(p) = &profile {
            if p.trim().is_empty() {
                return Err(CtlError::conflict("profile 不能为空"));
            }
        }
    }
    let new_name = match &name {
        Some(n) => Some(
            b.settings()
                .validate_instance_name(n, Some(&id))
                .map_err(CtlError::conflict)?,
        ),
        None => None,
    };
    let is_global_target = b
        .settings()
        .find_instance(&id)
        .map(|c| c.is_global())
        .unwrap_or(false);
    let sync_port = port;
    let sync_profile = profile.clone();
    let cfg = {
        let s = b.settings_mut();
        let cfg = s.instances.iter_mut().find(|i| i.id == id).unwrap();
        if let Some(n) = new_name {
            cfg.name = n;
        }
        if let Some(p) = port {
            cfg.port = p;
        }
        if let Some(p) = profile {
            cfg.profile = p.trim().to_string();
        }
        if let Some(v) = version {
            cfg.version = v.trim().to_string();
        }
        if let Some(h) = home {
            cfg.home = h.trim().to_string();
        }
        if let Some(o) = own_home {
            cfg.own_home = o;
        }
        cfg.clone()
    };
    // 全局实例的端口/profile 是 settings.url/profile 的来源：反向同步，
    // 否则 status/settings get 会一直显示旧值，直到 GUI 重启自愈。
    if is_global_target {
        let old_url = b.settings().url.clone();
        let host = config::url_host_port(&old_url).0;
        let scheme = if old_url.starts_with("https://") { "https" } else { "http" };
        let s = b.settings_mut();
        if let Some(p) = sync_port {
            s.url = format!("{}://{}:{}", scheme, host, p);
        }
        if let Some(p) = sync_profile {
            s.profile = p.trim().to_string();
        }
        s.sync_global_instance_mirror();
    }
    b.on_update(&cfg);
    b.save_settings()?;
    Ok(item_json(b, &cfg, true))
}

fn cmd_delete<B: Backend>(
    b: &mut B,
    caller: Option<&str>,
    target: String,
    force: bool,
    recursive: bool,
    keep_data: bool,
) -> Result<Value, CtlError> {
    let id = target_id(b.settings(), &target)?;
    let (children, global, custom_home, managed_exists) = {
        let s = b.settings();
        let cfg = s.find_instance(&id).unwrap();
        (
            s.children_of(&id),
            cfg.is_global(),
            if cfg.home.trim().is_empty() {
                None
            } else {
                Some(cfg.home.trim().to_string())
            },
            config::instance_dir(&id).is_dir(),
        )
    };
    if global {
        return Err(CtlError::conflict("全局实例不能删除"));
    }
    // 权限：agent 只能删自己创建的后代；caller 解析不到就拒绝（防伪造 env 绕过）
    if let Some(agent) = caller {
        let s = b.settings();
        let Some(agent_cfg) = s.find_instance(agent) else {
            return Err(CtlError::conflict(format!(
                "调用者实例不存在（{}）：拒绝删除",
                agent
            )));
        };
        if agent_cfg.id == id {
            return Err(CtlError::conflict("不能删除自己"));
        }
        if !s.is_descendant_of(&id, &agent_cfg.id) {
            return Err(CtlError::conflict(
                "只能删除自己创建的后代实例（不能删祖先或无关实例）",
            ));
        }
    }
    if b.is_running(&id) && !force {
        return Err(CtlError::conflict(
            "实例正在运行：先 stop，或加 --force 强制停掉再删",
        ));
    }
    if !children.is_empty() && !recursive {
        return Err(CtlError::conflict(format!(
            "还有 {} 个子实例：加 --recursive 递归删除",
            children.len()
        )));
    }
    let descendants = descendant_ids(b.settings(), &id);
    if !force {
        for c in &descendants {
            if b.is_running(c) {
                return Err(CtlError::conflict(format!(
                    "子实例 {} 正在运行：加 --force 一并停掉",
                    c
                )));
            }
        }
    }
    let mut deleted: Vec<String> = Vec::new();
    for c in descendants.iter().chain(std::iter::once(&id)) {
        match b.remove_instance(c, keep_data) {
            Ok(()) => {
                b.on_delete(c);
                deleted.push(c.clone());
            }
            Err(e) => {
                // 半删状态也要把已删的落盘，并回报清楚
                let save_note = match b.save_settings() {
                    Ok(()) => String::new(),
                    Err(se) => format!("；且保存设置失败：{}", se.message),
                };
                return Err(CtlError::new(
                    e.code,
                    format!(
                        "删除实例 {} 失败（已删除 {} 个：{}{}）：{}",
                        c,
                        deleted.len(),
                        if deleted.is_empty() {
                            "-".to_string()
                        } else {
                            deleted.join(", ")
                        },
                        save_note,
                        e.message
                    ),
                ));
            }
        }
    }
    // RED 修复：删除后必须落盘，并重新确认该 id 确实不在配置里
    b.save_settings()?;
    b.verify_deleted(&deleted)?;
    let custom_home_kept = custom_home.is_some();
    Ok(json!({
        "deleted": deleted,
        "managed_dir_removed": !keep_data && managed_exists,
        "managed_dir_kept": keep_data,
        "custom_home": custom_home,
        "custom_home_kept": custom_home_kept,
    }))
}

fn cmd_settings_set<B: Backend>(
    b: &mut B,
    key: &str,
    value: &str,
) -> Result<Value, CtlError> {
    let key = key.trim().to_lowercase();
    let value = value.trim();
    match key.as_str() {
        "url" => {
            if !(value.starts_with("http://") || value.starts_with("https://")) {
                return Err(CtlError::conflict("url 必须以 http:// 或 https:// 开头"));
            }
            let (host, port) = config::url_host_port(value);
            if host.trim().is_empty() || port == 0 {
                return Err(CtlError::conflict("url 解析不出 host/port"));
            }
            if port < 1024 {
                return Err(CtlError::conflict("url 的端口必须 >= 1024"));
            }
            b.settings_mut().url = value.to_string();
        }
        "profile" => {
            if value.is_empty() {
                return Err(CtlError::conflict("profile 不能为空"));
            }
            b.settings_mut().profile = value.to_string();
        }
        "language" => {
            let lang = match value {
                "zh" => crate::i18n::Lang::Zh,
                "en" => crate::i18n::Lang::En,
                _ => return Err(CtlError::conflict("language 只能是 zh / en")),
            };
            b.settings_mut().language = lang;
        }
        "theme" => {
            let theme = match value {
                "light" => settings::ThemeMode::Light,
                "dark" => settings::ThemeMode::Dark,
                _ => return Err(CtlError::conflict("theme 只能是 light / dark")),
            };
            b.settings_mut().theme = theme;
        }
        "close_action" => {
            let action = match value {
                "tray" => settings::CloseAction::Tray,
                "exit" => settings::CloseAction::Exit,
                _ => return Err(CtlError::conflict("close_action 只能是 tray / exit")),
            };
            b.settings_mut().close_action = action;
        }
        "auto_open_browser" => {
            let v = parse_bool(value).map_err(|_| CtlError::conflict("需要 true / false"))?;
            b.settings_mut().auto_open_browser = v;
        }
        other => {
            return Err(CtlError::usage(format!(
                "未知设置键「{}」；支持 url/profile/language/theme/close_action/auto_open_browser",
                other
            )))
        }
    }
    // url/profile 是全局实例的镜像：同步写回，避免 GUI 下次持久化时回退
    if key == "url" || key == "profile" {
        b.settings_mut().sync_global_instance_mirror();
    }
    b.settings_changed();
    b.save_settings()?;
    Ok(json!({ "key": key, "value": value }))
}

fn lang_str(l: crate::i18n::Lang) -> &'static str {
    match l {
        crate::i18n::Lang::Zh => "zh",
        crate::i18n::Lang::En => "en",
    }
}

fn theme_str(t: settings::ThemeMode) -> &'static str {
    match t {
        settings::ThemeMode::Light => "light",
        settings::ThemeMode::Dark => "dark",
    }
}

fn close_str(c: settings::CloseAction) -> &'static str {
    match c {
        settings::CloseAction::Tray => "tray",
        settings::CloseAction::Exit => "exit",
    }
}

// ------------------------------------------------------------------ 离线后端

/// 启动器没开时：直接读写 settings.json；运行类命令返回 exit 5。
struct Offline {
    settings: Settings,
}

impl Backend for Offline {
    fn settings(&self) -> &Settings {
        &self.settings
    }
    fn settings_mut(&mut self) -> &mut Settings {
        &mut self.settings
    }
    fn launcher_running(&self) -> bool {
        false
    }
    fn running_ids(&self) -> Vec<String> {
        Vec::new()
    }
    fn is_running(&self, _id: &str) -> bool {
        false
    }
    fn state(&self, _id: &str) -> String {
        "stopped".to_string()
    }
    fn token(&self, _id: &str) -> Option<String> {
        None
    }
    fn url(&self, id: &str) -> String {
        self.settings
            .find_instance(id)
            .map(|c| c.url(&self.settings.host_port().0))
            .unwrap_or_default()
    }
    fn start(&mut self, _id: &str, _no_browser: bool) -> Result<(), CtlError> {
        Err(CtlError::not_running())
    }
    fn stop(&mut self, _id: &str) -> Result<(), CtlError> {
        Err(CtlError::not_running())
    }
    fn open(&mut self, _id: &str) -> Result<(), CtlError> {
        Err(CtlError::not_running())
    }
    fn remove_instance(&mut self, id: &str, keep_data: bool) -> Result<(), CtlError> {
        if !keep_data {
            config::remove_instance_dir(id).map_err(CtlError::conflict)?;
        }
        self.settings.instances.retain(|i| i.id != id);
        Ok(())
    }
    fn save_settings(&mut self) -> Result<(), CtlError> {
        self.settings.save().map_err(|e| {
            CtlError::new(EXIT_CONFLICT, format!("保存 settings.json 失败：{}", e))
        })
    }

    fn verify_deleted(&mut self, ids: &[String]) -> Result<(), CtlError> {
        let path = config::settings_file();
        let txt = std::fs::read_to_string(&path).map_err(|e| {
            CtlError::new(
                EXIT_CONFLICT,
                format!("重新读取 settings.json 失败（{}）：{}", path.display(), e),
            )
        })?;
        let saved: Settings = serde_json::from_str(&txt).map_err(|e| {
            CtlError::new(EXIT_CONFLICT, format!("重新解析 settings.json 失败：{}", e))
        })?;
        for id in ids {
            if saved.instances.iter().any(|i| &i.id == id) {
                return Err(CtlError::new(
                    EXIT_CONFLICT,
                    format!("删除后 settings.json 里仍有实例 {}：写盘未生效", id),
                ));
            }
        }
        Ok(())
    }
    fn on_create(&mut self, cfg: &InstanceConfig) {
        let _ = crate::dsh::install_launcher_skill(&cfg.resolved_home());
    }
}

fn execute_offline(cmd: Command, caller: Option<String>) -> Result<Value, CtlError> {
    // 运行类命令在没启动器时直接拒绝（不碰 settings.json）
    if matches!(
        cmd,
        Command::Start { .. } | Command::Stop { .. } | Command::Open { .. } | Command::Wait { .. }
    ) {
        return Err(CtlError::not_running());
    }
    let settings = Settings::load();
    let mut backend = Offline { settings };
    let result = execute(cmd, &mut backend, caller.as_deref());
    result
}

// ------------------------------------------------------------------ 回环通道

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CtlInfo {
    pub port: u16,
    pub token: String,
    pub pid: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WireRequest {
    pub token: String,
    #[serde(default)]
    pub caller: Option<String>,
    pub command: Command,
}

/// GUI 侧的请求：收到后由 UI 线程执行，结果通过 `reply` 回传。
pub struct Incoming {
    pub request: WireRequest,
    pub reply: SyncSender<String>,
}

/// 控制通道服务端（GUI 持有）。
pub struct Server {
    pub port: u16,
    pub rx: Receiver<Incoming>,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(config::ctl_file());
    }
}

impl Server {
    /// 启动监听并把 `{port, token, pid}` 写入描述文件。
    pub fn start(ctx: egui::Context) -> Result<Self, String> {
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .map_err(|e| format!("控制通道监听失败: {}", e))?;
        let port = listener
            .local_addr()
            .map_err(|e| format!("控制通道地址读取失败: {}", e))?
            .port();
        let token = random_token();
        let (tx, rx) = channel::<Incoming>();
        let token_for_thread = token.clone();
        std::thread::Builder::new()
            .name("dsh-ctl-server".into())
            .spawn(move || {
                for stream in listener.incoming().flatten() {
                    let tx = tx.clone();
                    let token = token_for_thread.clone();
                    let ctx = ctx.clone();
                    std::thread::spawn(move || handle_conn(stream, tx, token, ctx));
                }
            })
            .map_err(|e| format!("控制通道线程启动失败: {}", e))?;
        let info = CtlInfo { port, token: token.clone(), pid: std::process::id() };
        let txt = serde_json::to_string(&info).map_err(|e| e.to_string())?;
        std::fs::write(config::ctl_file(), txt).map_err(|e| format!("写控制描述文件失败: {}", e))?;
        Ok(Self { port, rx })
    }
}

fn handle_conn(mut stream: TcpStream, tx: Sender<Incoming>, token: String, ctx: egui::Context) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
    let Ok(clone) = stream.try_clone() else { return };
    let mut reader = BufReader::new(clone);
    let mut line = String::new();
    if reader.read_line(&mut line).is_err() {
        return;
    }
    let request: WireRequest = match serde_json::from_str(line.trim()) {
        Ok(r) => r,
        Err(e) => {
            let _ = write_line(&mut stream, &reply_error(&CtlError::usage(format!("请求 JSON 无法解析: {}", e))));
            return;
        }
    };
    if request.token != token {
        let _ = write_line(&mut stream, &reply_error(&CtlError::new(EXIT_USAGE, "token 不匹配")));
        return;
    }
    let timeout = command_timeout(&request.command);
    let (rtx, rrx) = sync_channel(1);
    if tx.send(Incoming { request, reply: rtx }).is_err() {
        let _ = write_line(&mut stream, &reply_error(&CtlError::new(EXIT_NOT_RUNNING, "启动器正在退出")));
        return;
    }
    // 请求到了：叫醒 UI 线程（窗口收进托盘/空闲时也要处理）
    ctx.request_repaint();
    let reply = match rrx.recv_timeout(timeout) {
        Ok(line) => line,
        Err(_) => reply_error(&CtlError::new(EXIT_TIMEOUT, "启动器处理请求超时")),
    };
    let _ = write_line(&mut stream, &reply);
}

fn write_line(stream: &mut TcpStream, line: &str) -> std::io::Result<()> {
    stream.write_all(line.as_bytes())?;
    stream.write_all(b"\n")?;
    stream.flush()
}

/// 单条命令的 GUI 处理时限：删除大目录可能较久，给 70s；其余 10s。
fn command_timeout(cmd: &Command) -> Duration {
    if matches!(cmd, Command::Delete { .. }) {
        Duration::from_secs(70)
    } else {
        Duration::from_secs(10)
    }
}

fn random_token() -> String {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
        .hash(&mut h);
    std::process::id().hash(&mut h);
    let local = 0u8;
    (&local as *const u8 as usize).hash(&mut h);
    format!("{:016x}", h.finish())
}

fn read_ctl_info() -> Result<CtlInfo, CtlError> {
    // agent 可能从另一个 TEMP 环境里调用；启动器通过 DSH_LAUNCH_CONSOLE_CTL
    // 注入自己的描述文件路径，优先用它。
    let path = config::env_nonempty("DSH_LAUNCH_CONSOLE_CTL")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(config::ctl_file);
    let txt = std::fs::read_to_string(&path).map_err(|_| {
        CtlError::new(
            EXIT_NOT_RUNNING,
            "启动器在运行但控制通道不可用（可能是旧版本）：请重启启动器",
        )
    })?;
    serde_json::from_str(&txt).map_err(|_| {
        CtlError::new(EXIT_NOT_RUNNING, "控制描述文件损坏：请重启启动器")
    })
}

fn send_request(cmd: &Command, caller: Option<&str>) -> Result<Value, CtlError> {
    let info = read_ctl_info()?;
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], info.port));
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(3))
        .map_err(|e| CtlError::new(EXIT_NOT_RUNNING, format!("连接启动器失败：{}", e)))?;
    // 删除大目录可能较久：客户端等待 75s；其它命令 15s
    let _ = stream.set_read_timeout(Some(command_timeout(cmd) + Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
    let req = WireRequest {
        token: info.token,
        caller: caller.map(|s| s.to_string()),
        command: cmd.clone(),
    };
    let line = serde_json::to_string(&req)
        .map_err(|e| CtlError::usage(format!("请求序列化失败: {}", e)))?;
    write_line(&mut stream, &line)
        .map_err(|e| CtlError::new(EXIT_NOT_RUNNING, format!("发送请求失败：{}", e)))?;
    let mut reader = BufReader::new(stream);
    let mut reply = String::new();
    reader
        .read_line(&mut reply)
        .map_err(|e| CtlError::new(EXIT_TIMEOUT, format!("读取启动器响应失败：{}", e)))?;
    parse_reply(reply.trim())
}

/// 把执行结果包成回给 CLI 的一行 JSON。
pub fn reply_line(result: Result<Value, CtlError>) -> String {
    match result {
        Ok(data) => reply_success(&data),
        Err(e) => reply_error(&e),
    }
}

pub fn reply_success(data: &Value) -> String {
    json!({ "ok": true, "data": data }).to_string()
}

pub fn reply_error(e: &CtlError) -> String {
    json!({ "ok": false, "error": { "code": e.code, "message": e.message } }).to_string()
}

pub fn parse_reply(line: &str) -> Result<Value, CtlError> {
    let v: Value = serde_json::from_str(line)
        .map_err(|e| CtlError::new(EXIT_TIMEOUT, format!("启动器响应无法解析：{}", e)))?;
    if v.get("ok").and_then(|x| x.as_bool()).unwrap_or(false) {
        return Ok(v.get("data").cloned().unwrap_or(Value::Null));
    }
    let code = v
        .pointer("/error/code")
        .and_then(|x| x.as_i64())
        .unwrap_or(EXIT_USAGE as i64) as i32;
    let msg = v
        .pointer("/error/message")
        .and_then(|x| x.as_str())
        .unwrap_or("未知错误")
        .to_string();
    Err(CtlError::new(code, msg))
}

// ------------------------------------------------------------------ CLI 入口

/// CLI 主流程：解析、执行（在线/离线）、按需等待、输出、退出。
pub fn run_cli(args: &[String]) -> ! {
    let mut json = args.iter().any(|a| a == "--json");
    let caller = config::env_nonempty("DSH_LAUNCH_CONSOLE_INSTANCE");
    let parsed = parse_invocation(args);
    let (cmd, mut result) = match parsed {
        Err(e) => (None, Err(e)),
        Ok(inv) => {
            json = inv.json;
            let cmd = inv.command.clone();
            let running = config::launcher_running();
            let result = match &cmd {
                Command::Help | Command::Version => execute(cmd.clone(), &mut SettingsBackendStub, caller.as_deref()),
                _ if running => send_request(&cmd, caller.as_deref()),
                _ => execute_offline(cmd.clone(), caller.clone()),
            };
            (Some(inv), result)
        }
    };
    // start/stop/wait 的等待在 CLI 侧做：GUI 处理命令必须是非阻塞的
    if let (Some(inv), Ok(_)) = (&cmd, &result) {
        let waiting = if inv.wait {
            match &inv.command {
                Command::Start { target, .. } => Some((target.clone(), "running")),
                Command::Stop { target, .. } => Some((target.clone(), "stopped")),
                Command::Wait { target, state } => Some((target.clone(), state.as_str())),
                _ => None,
            }
        } else {
            None
        };
        if let Some((target, want)) = waiting {
            result = wait_for_state(&target, want, inv.timeout_secs, caller.as_deref());
        }
    }
    let (text, code) = match &result {
        Ok(data) => {
            let body = if json {
                reply_success(data)
            } else {
                render_human(cmd.as_ref().map(|i| &i.command), data)
            };
            (body, EXIT_OK)
        }
        Err(e) => {
            let body = if json {
                reply_error(e)
            } else {
                format!("错误（{}）：{}", e.code, e.message)
            };
            (body, e.code)
        }
    };
    print_out(&text);
    std::process::exit(code);
}

/// 没有 settings 的 HELP/VERSION 占位后端（只执行只读命令）。
struct SettingsBackendStub;

impl Backend for SettingsBackendStub {
    fn settings(&self) -> &Settings {
        static S: std::sync::OnceLock<Settings> = std::sync::OnceLock::new();
        S.get_or_init(Settings::default)
    }
    fn settings_mut(&mut self) -> &mut Settings {
        unimplemented!("stub backend 只用于 help/version")
    }
    fn launcher_running(&self) -> bool {
        config::launcher_running()
    }
    fn running_ids(&self) -> Vec<String> {
        Vec::new()
    }
    fn is_running(&self, _id: &str) -> bool {
        false
    }
    fn state(&self, _id: &str) -> String {
        "stopped".into()
    }
    fn token(&self, _id: &str) -> Option<String> {
        None
    }
    fn url(&self, _id: &str) -> String {
        String::new()
    }
    fn start(&mut self, _id: &str, _no_browser: bool) -> Result<(), CtlError> {
        Err(CtlError::not_running())
    }
    fn stop(&mut self, _id: &str) -> Result<(), CtlError> {
        Err(CtlError::not_running())
    }
    fn open(&mut self, _id: &str) -> Result<(), CtlError> {
        Err(CtlError::not_running())
    }
    fn remove_instance(&mut self, _id: &str, _keep: bool) -> Result<(), CtlError> {
        Err(CtlError::not_running())
    }
    fn save_settings(&mut self) -> Result<(), CtlError> {
        Ok(())
    }
}

fn wait_for_state(
    target: &str,
    want: &str,
    timeout_secs: u64,
    caller: Option<&str>,
) -> Result<Value, CtlError> {
    let deadline = std::time::Instant::now() + Duration::from_secs(timeout_secs);
    loop {
        let v = send_request(
            &Command::Wait { target: target.to_string(), state: want.to_string() },
            caller,
        )?;
        let state = v.get("state").and_then(|x| x.as_str()).unwrap_or("");
        if state == want {
            // 状态到了：再取一次详情，把 url/token 一起带给调用方
            return send_request(
                &Command::Show { target: target.to_string() },
                caller,
            );
        }
        if state == "failed" && want == "running" {
            return Err(CtlError::conflict("实例启动失败（state=failed）"));
        }
        if state == "running" && want == "stopped" {
            // 还在跑，继续等
        }
        if std::time::Instant::now() >= deadline {
            return Err(CtlError::new(
                EXIT_TIMEOUT,
                format!("等待实例进入 {} 状态超时（{} 秒）", want, timeout_secs),
            ));
        }
        std::thread::sleep(Duration::from_millis(300));
    }
}

/// 输出到终端。GUI 子系统 exe 从 PowerShell 直接调用时没有控制台句柄，
/// Windows 下 attach 到父控制台并把输出写到 CONOUT$；都失败就落盘兜底。
fn print_out(text: &str) {
    let mut written = false;
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Console::{
            ATTACH_PARENT_PROCESS, AttachConsole, GetStdHandle, STD_OUTPUT_HANDLE,
        };
        let handle = unsafe { GetStdHandle(STD_OUTPUT_HANDLE) };
        if !handle.is_null() && handle != (-1isize as *mut std::ffi::c_void) {
            use std::io::Write as _;
            let mut out = std::io::stdout();
            if writeln!(out, "{}", text).and_then(|_| out.flush()).is_ok() {
                written = true;
            }
        }
        if !written {
            unsafe {
                AttachConsole(ATTACH_PARENT_PROCESS);
            }
            if let Ok(mut f) = std::fs::OpenOptions::new().write(true).open("CONOUT$") {
                use std::io::Write as _;
                if writeln!(f, "{}", text).and_then(|_| f.flush()).is_ok() {
                    written = true;
                }
            }
        }
    }
    #[cfg(not(windows))]
    {
        use std::io::Write as _;
        let mut out = std::io::stdout();
        if writeln!(out, "{}", text).and_then(|_| out.flush()).is_ok() {
            written = true;
        }
    }
    if !written {
        let _ = std::fs::write(config::last_cli_file(), text);
        #[cfg(not(windows))]
        eprintln!("{}", text);
    }
}

// ------------------------------------------------------------------ 人类可读输出

fn render_human(cmd: Option<&Command>, data: &Value) -> String {
    let cmd = cmd.cloned().unwrap_or(Command::Help);
    match cmd {
        Command::Help => help_text(),
        Command::Version => format!(
            "DSH Launch Console {}",
            data.get("version").and_then(|x| x.as_str()).unwrap_or(env!("CARGO_PKG_VERSION"))
        ),
        Command::Status => format!(
            "启动器：{}\n实例：{} 个（运行中 {}）\nURL：{}\nprofile：{}",
            data.get("launcher").and_then(|x| x.as_str()).unwrap_or("?"),
            data.get("instances").and_then(|x| x.as_u64()).unwrap_or(0),
            data.get("running").and_then(|x| x.as_u64()).unwrap_or(0),
            data.get("url").and_then(|x| x.as_str()).unwrap_or(""),
            data.get("profile").and_then(|x| x.as_str()).unwrap_or(""),
        ),
        Command::List { .. } => {
            let empty = Vec::new();
            let items = data
                .get("instances")
                .and_then(|x| x.as_array())
                .unwrap_or(&empty);
            let mut out = String::from("ID        名字                 端口    PROFILE   VERSION      状态\n");
            fn walk(items: &[Value], indent: usize, out: &mut String) {
                for it in items {
                    let id = it.get("id").and_then(|x| x.as_str()).unwrap_or("");
                    let name = it.get("name").and_then(|x| x.as_str()).unwrap_or("");
                    let port = it.get("port").and_then(|x| x.as_u64()).unwrap_or(0);
                    let profile = it.get("profile").and_then(|x| x.as_str()).unwrap_or("");
                    let version = it.get("version").and_then(|x| x.as_str());
                    let version = match version {
                        Some(v) if !v.is_empty() => v.to_string(),
                        _ => "global".to_string(),
                    };
                    let state = it.get("state").and_then(|x| x.as_str()).unwrap_or("");
                    out.push_str(&format!(
                        "{:10} {:>20}  {:5}  {:7} {:12} {}\n",
                        id,
                        format!("{}{}", "  ".repeat(indent), name),
                        port,
                        profile,
                        version,
                        state
                    ));
                    if let Some(children) = it.get("children").and_then(|x| x.as_array()) {
                        walk(children, indent + 1, out);
                    }
                }
            }
            walk(items, 0, &mut out);
            out.trim_end().to_string()
        }
        Command::Show { .. } | Command::Start { .. } => {
            let id = data.get("id").and_then(|x| x.as_str()).unwrap_or("");
            format!(
                "实例 {}（{}）\n  端口：{}   profile：{}   版本：{}\n  状态：{}   URL：{}\n  临时：{}   父实例：{}",
                id,
                data.get("name").and_then(|x| x.as_str()).unwrap_or(""),
                data.get("port").and_then(|x| x.as_u64()).unwrap_or(0),
                data.get("profile").and_then(|x| x.as_str()).unwrap_or(""),
                data.get("version").and_then(|x| x.as_str()).unwrap_or("global"),
                data.get("state").and_then(|x| x.as_str()).unwrap_or(""),
                data.get("url").and_then(|x| x.as_str()).unwrap_or(""),
                data.get("ephemeral").and_then(|x| x.as_bool()).unwrap_or(false),
                data.get("parent_name").and_then(|x| x.as_str()).unwrap_or("-"),
            )
        }
        Command::Create { .. } => format!(
            "已创建实例 {}（{}），端口 {}",
            data.get("id").and_then(|x| x.as_str()).unwrap_or(""),
            data.get("name").and_then(|x| x.as_str()).unwrap_or(""),
            data.get("port").and_then(|x| x.as_u64()).unwrap_or(0),
        ),
        Command::Update { .. } => format!(
            "已更新实例 {}（{}）",
            data.get("id").and_then(|x| x.as_str()).unwrap_or(""),
            data.get("name").and_then(|x| x.as_str()).unwrap_or(""),
        ),
        Command::Delete { .. } => {
            let ids = data
                .get("deleted")
                .and_then(|x| x.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|x| x.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .unwrap_or_default();
            format!(
                "已删除：{}\n自管目录：{}\n自定义 home：{}",
                ids,
                if data.get("managed_dir_removed").and_then(|x| x.as_bool()).unwrap_or(false) {
                    "已删除"
                } else if data.get("managed_dir_kept").and_then(|x| x.as_bool()).unwrap_or(false) {
                    "保留（--keep-data）"
                } else {
                    "不存在"
                },
                match data.get("custom_home").and_then(|x| x.as_str()) {
                    Some(p) => format!("保留（{}，不属于自管目录）", p),
                    None => "无".to_string(),
                },
            )
        }
        Command::Stop { .. } | Command::Wait { .. } => format!(
            "{}：{}",
            data.get("id").and_then(|x| x.as_str()).unwrap_or(""),
            data.get("state").and_then(|x| x.as_str()).unwrap_or("")
        ),
        Command::Open { .. } => format!(
            "已打开 {}",
            data.get("url").and_then(|x| x.as_str()).unwrap_or("")
        ),
        Command::SettingsGet => format!(
            "url: {}\nprofile: {}\nlanguage: {}\ntheme: {}\nclose_action: {}\nauto_open_browser: {}",
            data.get("url").and_then(|x| x.as_str()).unwrap_or(""),
            data.get("profile").and_then(|x| x.as_str()).unwrap_or(""),
            data.get("language").and_then(|x| x.as_str()).unwrap_or(""),
            data.get("theme").and_then(|x| x.as_str()).unwrap_or(""),
            data.get("close_action").and_then(|x| x.as_str()).unwrap_or(""),
            data.get("auto_open_browser").and_then(|x| x.as_bool()).unwrap_or(false),
        ),
        Command::SettingsSet { .. } => format!(
            "已设置 {} = {}",
            data.get("key").and_then(|x| x.as_str()).unwrap_or(""),
            data.get("value").and_then(|x| x.as_str()).unwrap_or("")
        ),
    }
}

pub fn help_text() -> String {
    r#"DSH Launch Console 控制命令

用法：DSH_Launch_Console.exe <命令> [参数] [--json]
默认输出人类可读；--json 输出 {"ok":true,"data":…} / {"ok":false,"error":{code,message}}

  status
  instance list [--tree]
  instance show <id|名字>
  instance create --name <名字> [--port N] [--profile P] [--dsh-version V]
                  [--home 目录] [--own-home] [--parent <id|名字>]
                  [--ephemeral] [--ttl 30m]
  instance update <id|名字> [--name N] [--port N] [--profile P] [--dsh-version V]
                  [--home 目录] [--own-home true|false]
  instance delete <id|名字> [--force] [--recursive] [--keep-data]
  instance start <id|名字> [--no-wait] [--no-browser] [--timeout 60s]
  instance stop <id|名字> [--no-wait]
  instance open <id|名字>
  instance wait <id|名字> --state running|stopped [--timeout 60s]
  settings get
  settings set <key> <value>
      key: url / profile / language(zh|en) / theme(light|dark)
           / close_action(tray|exit) / auto_open_browser(true|false)
  help          打印本清单
  --version     打印版本

子命令里的 --dsh-version 可简写为 --version（上下文内不会和查程序版本冲突）；
--version 只有作为**第一个参数**时才是"打印程序版本"。
空版本（--dsh-version ""）= 用全局安装那一份 DSH，配这个实例自己的 DSH_HOME。
--ttl 支持 s/m/h（如 30m），不支持 ms。嵌套最多三层（A→B→C，全局实例不算）。

退出码：0 成功 / 2 用法错 / 3 找不到实例 / 4 校验或冲突 /
        5 启动器未运行 / 6 超时

示例：
  cmd /c "`"$env:DSH_LAUNCH_CONSOLE_BIN`" instance create --name verify --dsh-version "" --ephemeral --json"
  cmd /c "`"$env:DSH_LAUNCH_CONSOLE_BIN`" instance start verify --no-browser --json"
  cmd /c "`"$env:DSH_LAUNCH_CONSOLE_BIN`" instance list --tree"
  cmd /c "`"$env:DSH_LAUNCH_CONSOLE_BIN`" instance delete verify --force --json"
"#
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestBackend {
        settings: Settings,
        running: Vec<String>,
        removed: Vec<String>,
        data_kept: Vec<bool>,
        save_count: usize,
        verified: Vec<String>,
        fail_save: bool,
    }

    impl TestBackend {
        fn new() -> Self {
            let mut settings = Settings::default();
            settings.instances = vec![Settings::global_instance(3080, "web")];
            Self {
                settings,
                running: Vec::new(),
                removed: Vec::new(),
                data_kept: Vec::new(),
                save_count: 0,
                verified: Vec::new(),
                fail_save: false,
            }
        }
    }

    impl Backend for TestBackend {
        fn settings(&self) -> &Settings {
            &self.settings
        }
        fn settings_mut(&mut self) -> &mut Settings {
            &mut self.settings
        }
        fn launcher_running(&self) -> bool {
            true
        }
        fn running_ids(&self) -> Vec<String> {
            self.running.clone()
        }
        fn is_running(&self, id: &str) -> bool {
            self.running.iter().any(|r| r == id)
        }
        fn state(&self, id: &str) -> String {
            if self.is_running(id) {
                "running".into()
            } else {
                "stopped".into()
            }
        }
        fn token(&self, _id: &str) -> Option<String> {
            Some("tok".into())
        }
        fn url(&self, id: &str) -> String {
            self.settings
                .find_instance(id)
                .map(|c| c.url("127.0.0.1"))
                .unwrap_or_default()
        }
        fn start(&mut self, id: &str, _no_browser: bool) -> Result<(), CtlError> {
            self.running.push(id.to_string());
            Ok(())
        }
        fn stop(&mut self, id: &str) -> Result<(), CtlError> {
            self.running.retain(|r| r != id);
            Ok(())
        }
        fn open(&mut self, _id: &str) -> Result<(), CtlError> {
            Ok(())
        }
        fn remove_instance(&mut self, id: &str, keep: bool) -> Result<(), CtlError> {
            self.settings.instances.retain(|i| i.id != id);
            self.removed.push(id.to_string());
            self.data_kept.push(keep);
            Ok(())
        }
        fn save_settings(&mut self) -> Result<(), CtlError> {
            if self.fail_save {
                return Err(CtlError::new(EXIT_CONFLICT, "写盘失败（测试）"));
            }
            self.save_count += 1;
            Ok(())
        }
        fn verify_deleted(&mut self, ids: &[String]) -> Result<(), CtlError> {
            for id in ids {
                if self.settings.instances.iter().any(|i| &i.id == id) {
                    return Err(CtlError::new(
                        EXIT_CONFLICT,
                        format!("删除后配置里仍有 {}", id),
                    ));
                }
            }
            self.verified.extend(ids.iter().cloned());
            Ok(())
        }
    }

    fn create_cmd(name: &str) -> Command {
        Command::Create {
            name: name.into(),
            port: None,
            profile: None,
            version: None,
            home: None,
            own_home: None,
            parent: None,
            ephemeral: false,
            ttl_secs: None,
        }
    }

    #[test]
    fn parse_rejects_unknown_command() {
        let e = parse_invocation(&["bogus".into()]).unwrap_err();
        assert_eq!(e.code, EXIT_USAGE);
    }

    #[test]
    fn parse_instance_create_and_json() {
        let inv = parse_invocation(&[
            "instance".into(),
            "create".into(),
            "--name".into(),
            "verify".into(),
            "--port".into(),
            "3090".into(),
            "--ephemeral".into(),
            "--ttl".into(),
            "30m".into(),
            "--json".into(),
        ])
        .unwrap();
        assert!(inv.json);
        match inv.command {
            Command::Create { port, ephemeral, ttl_secs, .. } => {
                assert_eq!(port, Some(3090));
                assert!(ephemeral);
                assert_eq!(ttl_secs, Some(1800));
            }
            _ => panic!("expected create"),
        }
    }

    #[test]
    fn subcommand_version_is_not_global_version() {
        // `instance update x --version 1.2.3` 必须改实例的版本，而不是打印程序版本
        let inv = parse_invocation(&[
            "instance".into(),
            "update".into(),
            "x".into(),
            "--version".into(),
            "1.2.3".into(),
        ])
        .unwrap();
        match inv.command {
            Command::Update { version, .. } => assert_eq!(version.as_deref(), Some("1.2.3")),
            _ => panic!("expected update"),
        }
        // create 的 --dsh-version（含空串 = 用全局安装）
        let inv = parse_invocation(&[
            "instance".into(),
            "create".into(),
            "--name".into(),
            "v".into(),
            "--dsh-version".into(),
            "".into(),
        ])
        .unwrap();
        match inv.command {
            Command::Create { version, .. } => assert_eq!(version.as_deref(), Some("")),
            _ => panic!("expected create"),
        }
        // 只有第一个参数是 --version 才是查程序版本
        let inv = parse_invocation(&["--version".into()]).unwrap();
        assert!(matches!(inv.command, Command::Version));
        let inv = parse_invocation(&["-V".into()]).unwrap();
        assert!(matches!(inv.command, Command::Version));
    }

    #[test]
    fn start_accepts_no_browser() {
        let inv = parse_invocation(&[
            "instance".into(),
            "start".into(),
            "inst2".into(),
            "--no-browser".into(),
            "--no-wait".into(),
        ])
        .unwrap();
        match inv.command {
            Command::Start { no_browser, no_wait, .. } => {
                assert!(no_browser);
                assert!(no_wait);
            }
            _ => panic!("expected start"),
        }
    }

    #[test]
    fn create_defaults_and_quota() {
        let mut b = TestBackend::new();
        let v = execute(create_cmd("verify"), &mut b, None).unwrap();
        assert_eq!(v["name"], "verify");
        assert!(v["port"].as_u64().unwrap() > 3080);
        // 名字大小写不敏感地唯一
        let e = execute(create_cmd("VERIFY"), &mut b, None).unwrap_err();
        assert_eq!(e.code, EXIT_CONFLICT);
        // 配额：再建到 8 个为止
        for i in 2..=settings::MAX_INSTANCES {
            execute(create_cmd(&format!("v{}", i)), &mut b, None).unwrap();
        }
        let e = execute(create_cmd("overflow"), &mut b, None).unwrap_err();
        assert_eq!(e.code, EXIT_CONFLICT);
    }

    #[test]
    fn create_depth_limit() {
        let mut b = TestBackend::new();
        let parent = execute(create_cmd("a"), &mut b, None).unwrap();
        let a = parent["id"].as_str().unwrap().to_string();
        let c = Command::Create {
            name: "b".into(),
            port: None,
            profile: None,
            version: None,
            home: None,
            own_home: None,
            parent: Some(a.clone()),
            ephemeral: false,
            ttl_secs: None,
        };
        let b_id = execute(c, &mut b, None).unwrap()["id"].as_str().unwrap().to_string();
        let c2 = Command::Create {
            name: "c".into(),
            port: None,
            profile: None,
            version: None,
            home: None,
            own_home: None,
            parent: Some(b_id.clone()),
            ephemeral: false,
            ttl_secs: None,
        };
        // 深度 0,1,2 还能建；再往下（深度 3）超 MAX_DEPTH
        let c_id = execute(c2, &mut b, None).unwrap()["id"].as_str().unwrap().to_string();
        let c3 = Command::Create {
            name: "d".into(),
            port: None,
            profile: None,
            version: None,
            home: None,
            own_home: None,
            parent: Some(c_id),
            ephemeral: false,
            ttl_secs: None,
        };
        let e = execute(c3, &mut b, None).unwrap_err();
        assert_eq!(e.code, EXIT_CONFLICT);
    }

    #[test]
    fn global_instance_is_protected() {
        let mut b = TestBackend::new();
        for cmd in [
            Command::Delete { target: "global".into(), force: true, recursive: true, keep_data: false },
            Command::Update {
                target: "global".into(),
                name: Some("x".into()),
                port: None,
                profile: None,
                version: None,
                home: None,
                own_home: None,
            },
        ] {
            let e = execute(cmd, &mut b, None).unwrap_err();
            assert_eq!(e.code, EXIT_CONFLICT);
        }
    }

    #[test]
    fn delete_requires_force_and_permission() {
        let mut b = TestBackend::new();
        let v = execute(create_cmd("a"), &mut b, Some("inst1")).unwrap();
        let id = v["id"].as_str().unwrap().to_string();
        // 运行中删除要 --force
        b.running.push(id.clone());
        let e = execute(
            Command::Delete { target: id.clone(), force: false, recursive: false, keep_data: false },
            &mut b,
            None,
        )
        .unwrap_err();
        assert_eq!(e.code, EXIT_CONFLICT);
        // 伪造/不存在的 caller 必须被拒绝（不能因为 env 里写了个不存在的 id 就提权）
        let e = execute(
            Command::Delete { target: id.clone(), force: true, recursive: false, keep_data: false },
            &mut b,
            Some("inst999"),
        )
        .unwrap_err();
        assert_eq!(e.code, EXIT_CONFLICT);
        // 无 caller（人工）可以删
        let v = execute(
            Command::Delete { target: id.clone(), force: true, recursive: false, keep_data: false },
            &mut b,
            None,
        )
        .unwrap();
        assert_eq!(v["deleted"][0], id);
        assert!(b.save_count > 0, "删除必须落盘");
        assert!(b.verified.contains(&id), "删除后必须自检");
    }

    #[test]
    fn settings_set_validates() {
        let mut b = TestBackend::new();
        let e = execute(
            Command::SettingsSet { key: "theme".into(), value: "blue".into() },
            &mut b,
            None,
        )
        .unwrap_err();
        assert_eq!(e.code, EXIT_CONFLICT);
        execute(
            Command::SettingsSet { key: "theme".into(), value: "dark".into() },
            &mut b,
            None,
        )
        .unwrap();
        assert_eq!(lang_str(b.settings.language), "zh");
        // url / profile 要同步到全局实例，避免 GUI 启动时被回写覆盖
        execute(
            Command::SettingsSet {
                key: "url".into(),
                value: "http://127.0.0.1:3999".into(),
            },
            &mut b,
            None,
        )
        .unwrap();
        assert_eq!(b.settings.url, "http://127.0.0.1:3999");
        assert_eq!(b.settings.instances[0].port, 3999);
        execute(
            Command::SettingsSet { key: "profile".into(), value: "tui".into() },
            &mut b,
            None,
        )
        .unwrap();
        assert_eq!(b.settings.profile, "tui");
        assert_eq!(b.settings.instances[0].profile, "tui");
    }

    #[test]
    fn json_envelope_shape() {
        let e = CtlError::new(EXIT_CONFLICT, "boom");
        let line = reply_error(&e);
        let v: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(v["ok"], false);
        assert_eq!(v["error"]["code"], 4);
        let ok = reply_success(&json!({"x": 1}));
        assert_eq!(serde_json::from_str::<Value>(&ok).unwrap()["ok"], true);
    }

    #[test]
    fn delete_permission_and_recursive_rules() {
        let mut b = TestBackend::new();
        let parent = execute(create_cmd("parent"), &mut b, None).unwrap();
        let pid = parent["id"].as_str().unwrap().to_string();
        let child = Command::Create {
            name: "child".into(),
            port: None,
            profile: None,
            version: None,
            home: None,
            own_home: None,
            parent: Some(pid.clone()),
            ephemeral: false,
            ttl_secs: None,
        };
        let cid = execute(child, &mut b, Some(&pid)).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();

        // 父有子实例：必须 --recursive
        let e = execute(
            Command::Delete { target: pid.clone(), force: true, recursive: false, keep_data: false },
            &mut b,
            None,
        )
        .unwrap_err();
        assert_eq!(e.code, EXIT_CONFLICT);

        // 子实例里的 agent 不能删父（祖先）
        let e = execute(
            Command::Delete { target: pid.clone(), force: true, recursive: true, keep_data: false },
            &mut b,
            Some(&cid),
        )
        .unwrap_err();
        assert_eq!(e.code, EXIT_CONFLICT);

        // 递归删除 + keep-data 透传
        let v = execute(
            Command::Delete { target: pid.clone(), force: true, recursive: true, keep_data: true },
            &mut b,
            None,
        )
        .unwrap();
        assert_eq!(v["managed_dir_kept"], true);
        assert_eq!(v["custom_home_kept"], false);
        assert_eq!(v["deleted"].as_array().unwrap().len(), 2);
        assert!(b.data_kept.iter().all(|k| *k));
        assert!(b.save_count > 0, "递归删除也要落盘");
        assert_eq!(b.verified.len(), 2, "两个 id 都要自检");
    }

    #[test]
    fn update_requires_descendant_caller() {
        let mut b = TestBackend::new();
        let parent = execute(create_cmd("parent"), &mut b, None).unwrap();
        let pid = parent["id"].as_str().unwrap().to_string();
        let child = Command::Create {
            name: "child".into(),
            port: None,
            profile: None,
            version: None,
            home: None,
            own_home: None,
            parent: Some(pid.clone()),
            ephemeral: false,
            ttl_secs: None,
        };
        let cid = execute(child, &mut b, Some(&pid)).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();
        // 子实例不能改祖先端口
        let e = execute(
            Command::Update {
                target: pid.clone(),
                name: None,
                port: Some(3999),
                profile: None,
                version: None,
                home: None,
                own_home: None,
            },
            &mut b,
            Some(&cid),
        )
        .unwrap_err();
        assert_eq!(e.code, EXIT_CONFLICT);
        // 伪造 caller 也不行
        let e = execute(
            Command::Update {
                target: pid.clone(),
                name: Some("hacked".into()),
                port: None,
                profile: None,
                version: None,
                home: None,
                own_home: None,
            },
            &mut b,
            Some("inst999"),
        )
        .unwrap_err();
        assert_eq!(e.code, EXIT_CONFLICT);
        // 父改子可以
        execute(
            Command::Update {
                target: cid.clone(),
                name: Some("child-2".into()),
                port: None,
                profile: None,
                version: None,
                home: None,
                own_home: None,
            },
            &mut b,
            Some(&pid),
        )
        .unwrap();
    }

    #[test]
    fn reserved_names_and_ms_ttl_are_rejected() {
        let mut b = TestBackend::new();
        for name in ["inst2", "INST3", "global"] {
            let e = execute(create_cmd(name), &mut b, None).unwrap_err();
            assert_eq!(e.code, EXIT_CONFLICT, "名字 {} 应被拒绝", name);
        }
        let e = parse_invocation(&[
            "instance".into(),
            "create".into(),
            "--name".into(),
            "x".into(),
            "--ttl".into(),
            "500ms".into(),
        ])
        .unwrap_err();
        assert_eq!(e.code, EXIT_USAGE);
    }

    #[test]
    fn update_global_mirrors_settings_url_profile() {
        let mut b = TestBackend::new();
        execute(
            Command::Update {
                target: "global".into(),
                name: None,
                port: Some(3999),
                profile: Some("tui".into()),
                version: None,
                home: None,
                own_home: None,
            },
            &mut b,
            None,
        )
        .unwrap();
        assert_eq!(b.settings.url, "http://127.0.0.1:3999");
        assert_eq!(b.settings.profile, "tui");
        assert_eq!(b.settings.instances[0].port, 3999);
        assert_eq!(b.settings.instances[0].profile, "tui");
    }
}
