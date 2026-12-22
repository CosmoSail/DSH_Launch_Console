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
//!
//! 本模块位于共享 library target：只返回结果，不打印终端、不退出进程；
//! CLI 的渲染/输出/退出在二进制 `src/cli.rs`，GUI 重绘通过注入的 [`Notify`] 回调完成。

use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc::{channel, sync_channel, Receiver, Sender, SyncSender};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::config;
use crate::settings::{self, InstanceConfig, Settings};
use crate::{tr, trf};

fn default_install_timeout_secs() -> u64 {
    crate::dsh::DEFAULT_INSTALL_TIMEOUT_SECS
}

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
        /// 显式安装状态覆盖（MCP 创建固定为 None；CLI 显式 none/global/version）。
        /// 缺省时保持旧 CLI 行为（推荐版本/空版本=全局）。
        #[serde(default)]
        install: Option<settings::DshInstallState>,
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
        #[serde(default)]
        mcp: Option<settings::McpMode>,
    },
    /// 为某个子实例自有目录安装指定 DSH 版本，成功后把实例切换到该 managed 版本。
    Install {
        target: String,
        version: String,
        #[serde(default = "default_install_timeout_secs")]
        timeout_secs: u64,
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
        #[serde(default)]
        mcp: Option<settings::McpMode>,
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
        return Err(CtlError::usage("instance 需要子命令（list/show/create/update/install/delete/start/stop/open/wait）"));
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
            let mut mcp: Option<settings::McpMode> = None;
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
                    "--mcp" => {
                        let v = next("--mcp")?;
                        mcp = Some(settings::McpMode::parse(&v).ok_or_else(|| {
                            CtlError::usage("--mcp 只能是 off / read_only / write")
                        })?);
                    }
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
            // CLI 显式语义：--dsh-version none = 明确不安装；global / 空串 = 全局；
            // 具体版本 = Managed。省略 --dsh-version = 旧 CLI 默认（推荐版本）。
            let mut install = None;
            if let Some(v) = version.as_deref() {
                let t = v.trim();
                if t.is_empty() || t.eq_ignore_ascii_case("global") {
                    version = Some(String::new());
                    install = Some(settings::DshInstallState::Global);
                } else if t.eq_ignore_ascii_case("none") {
                    version = None;
                    install = Some(settings::DshInstallState::None);
                } else {
                    install = Some(settings::DshInstallState::Managed { version: t.to_string() });
                }
            }
            Ok(Command::Create {
                name,
                port,
                profile,
                version,
                install,
                home,
                own_home,
                parent,
                ephemeral,
                ttl_secs,
                mcp,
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
            let mut mcp: Option<settings::McpMode> = None;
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
                    "--mcp" => {
                        let v = next("--mcp")?;
                        mcp = Some(settings::McpMode::parse(&v).ok_or_else(|| {
                            CtlError::usage("--mcp 只能是 off / read_only / write")
                        })?);
                    }
                    other => return Err(CtlError::usage(format!("未知参数：{}", other))),
                }
                i += 1;
            }
            ensure_update_fields(&name, &port, &profile, &version, &home, &own_home, &mcp)?;
            Ok(Command::Update { target: first, name, port, profile, version, home, own_home, mcp })
        }
        "install" => {
            let Some(target) = rest.first().cloned() else {
                return Err(CtlError::usage("instance install 需要 <id|名字> --dsh-version <版本>"));
            };
            if target.starts_with("--") {
                return Err(CtlError::usage("instance install 需要 <id|名字> --dsh-version <版本>"));
            }
            let mut version: Option<String> = None;
            *timeout_secs = crate::dsh::DEFAULT_INSTALL_TIMEOUT_SECS;
            let mut i = 1;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--dsh-version" | "--version" => {
                        i += 1;
                        let v = rest
                            .get(i)
                            .ok_or_else(|| CtlError::usage("--dsh-version 缺少值"))?;
                        version = Some(v.clone());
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
            let version = version.ok_or_else(|| {
                CtlError::usage("instance install 需要 --dsh-version <具体版本号>")
            })?;
            if version.trim().is_empty()
                || version.trim().eq_ignore_ascii_case("none")
                || version.trim().eq_ignore_ascii_case("global")
            {
                return Err(CtlError::usage(
                    "instance install 的 --dsh-version 必须是具体非空版本号（不接受 none / global / 空串）",
                ));
            }
            Ok(Command::Install {
                target,
                version: version.trim().to_string(),
                timeout_secs: *timeout_secs,
            })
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

/// `instance update` 至少改一个字段（CLI 解析与 MCP 适配共用同一条规则）。
pub fn ensure_update_fields(
    name: &Option<String>,
    port: &Option<u16>,
    profile: &Option<String>,
    version: &Option<String>,
    home: &Option<String>,
    own_home: &Option<bool>,
    mcp: &Option<settings::McpMode>,
) -> Result<(), CtlError> {
    if name.is_none()
        && port.is_none()
        && profile.is_none()
        && version.is_none()
        && home.is_none()
        && own_home.is_none()
        && mcp.is_none()
    {
        return Err(CtlError::usage(
            "instance update 至少要给一个要改的字段（--name/--port/--profile/--version/--home/--own-home/--mcp）",
        ));
    }
    Ok(())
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

/// `30m` / `90s` / `1h` / 纯秒数（CLI 与 MCP 共用）。
pub fn parse_duration(v: &str) -> Result<u64, CtlError> {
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

/// `instance_install` 的共享核心返回给调用方的安装结果。
#[derive(Debug, Clone)]
pub struct InstallOutcome {
    pub already_installed: bool,
}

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
    /// 新建实例后、落盘前确保 Profile 可用（默认执行官方 DSH 初始化；测试后端可覆盖为 no-op）。
    fn ensure_profile_on_create(&self, cfg: &InstanceConfig) -> Result<(), CtlError> {
        crate::integration::ensure_profile_on_create(cfg)
            .map(|_| ())
            .map_err(CtlError::conflict)
    }
    fn on_update(&mut self, cfg: &InstanceConfig) {
        let _ = cfg;
    }
    fn on_delete(&mut self, id: &str) {
        let _ = id;
    }
    /// 按实例当前的 MCP 模式执行（或启动）自动注册/解除。默认同步执行（离线后端）；
    /// GUI 后端应改为后台任务，避免阻塞 UI 线程。返回的结果会附在 create/update 的 JSON 里。
    fn mcp_apply(
        &mut self,
        cfg: &InstanceConfig,
    ) -> Result<Option<crate::integration::RegistrationResult>, CtlError> {
        // 离线后端同步执行：Off 会解除已有受管注册；ReadOnly/Write 会按模式注册。
        Ok(Some(crate::integration::apply_mcp_mode(self.settings(), &cfg.id)))
    }
    /// 实际把版本装进实例自有目录（默认实现：调用 dsh 的带锁/暂存/超时/回滚安装核心）。
    /// 在线路径由调用进程执行文件操作；GUI 线程不会收到长阻塞的安装请求。
    fn install_dsh(
        &mut self,
        cfg: &InstanceConfig,
        version: &str,
        timeout_secs: u64,
    ) -> Result<InstallOutcome, CtlError> {
        let node = crate::dsh::resolve_node().ok_or_else(|| {
            CtlError::conflict(tr!(
                "未找到 Node.js。装指定版本的 DSH 需要 Node.js（自带 npm）。"
            ))
        })?;
        let timeout = Duration::from_secs(timeout_secs.max(1));
        match crate::dsh::install_managed_version_with_timeout(
            cfg.id.as_str(),
            &node,
            version,
            timeout,
            |_| {},
        ) {
            Ok(_) => Ok(InstallOutcome { already_installed: false }),
            Err(e) if e.timed_out => Err(CtlError::new(EXIT_TIMEOUT, e.message)),
            Err(e) => Err(CtlError::conflict(e.message)),
        }
    }
    /// 安装配置已保存后的钩子（离线后端用于同步注册意向/维护状态）。
    fn after_install(&mut self, _cfg: &InstanceConfig) {}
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
    let state = cfg.install_state();
    let version_json = match &state {
        // 未安装：version 明确为 null（不再用空串兼作全局）。
        settings::DshInstallState::None => Value::Null,
        _ => json!(cfg.version.trim()),
    };
    let mut v = json!({
        "id": cfg.id,
        "name": cfg.name,
        "port": cfg.port,
        "profile": cfg.profile_or_default(),
        "version": version_json,
        "dsh_install": state,
        "dsh_installed": crate::dsh::instance_dsh_installed(cfg),
        "mcp": cfg.mcp_mode().as_str(),
        "legacy_shared": s.shared_environment_with(cfg).is_some(),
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
        .ok_or_else(|| CtlError::not_found(trf!("找不到实例：{}", key)))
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
            install,
            home,
            own_home,
            parent,
            ephemeral,
            ttl_secs,
            mcp,
        } => cmd_create(
            b,
            caller,
            name,
            port,
            profile,
            version,
            install,
            home,
            own_home,
            parent,
            ephemeral,
            ttl_secs,
            mcp,
        ),
        Command::Install { target, version, timeout_secs } => {
            cmd_install(b, caller, target, version, timeout_secs)
        }
        Command::Update {
            target,
            name,
            port,
            profile,
            version,
            home,
            own_home,
            mcp,
        } => cmd_update(b, caller, target, name, port, profile, version, home, own_home, mcp),
        Command::Delete {
            target,
            force,
            recursive,
            keep_data,
        } => cmd_delete(b, caller, target, force, recursive, keep_data),
        Command::Start { target, no_browser, .. } => {
            let id = authorize_target_action(
                b.settings(),
                caller,
                &target,
                tr!("启动操作"),
            )?;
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
            let id = authorize_target_action(
                b.settings(),
                caller,
                &target,
                tr!("停止操作"),
            )?;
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
            let id = authorize_target_action(
                b.settings(),
                caller,
                &target,
                tr!("打开操作"),
            )?;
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
        Command::SettingsSet { key, value } => {
            ensure_caller_exists(b.settings(), caller, tr!("修改设置操作"))?;
            cmd_settings_set(b, &key, &value)
        }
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
    install: Option<settings::DshInstallState>,
    home: Option<String>,
    own_home: Option<bool>,
    parent: Option<String>,
    ephemeral: bool,
    ttl_secs: Option<u64>,
    mcp: Option<settings::McpMode>,
) -> Result<Value, CtlError> {
    // 身份有效性先于任何写入；失效 caller 不得被当作“没有 parent”悄悄绕过。
    ensure_caller_exists(b.settings(), caller, tr!("创建操作"))?;
    let mut port = port;
    let version = version;
    let custom_home = home.map(|h| h.trim().to_string()).unwrap_or_default();
    // `install == Some(...)` 是新的显式三态入口：
    // - MCP create 固定传 Some(None)（未安装，不套推荐版本）；
    // - CLI 的 --dsh-version none/global/V 在解析时映射成三态；
    // - `install == None` 保持旧 CLI/测试调用语义：省略版本则推荐版本，空版本=全局。
    let install_state: settings::DshInstallState = if let Some(s) = install {
        s
    } else if let Some(raw) = version.as_deref() {
        let t = raw.trim();
        if t.is_empty() || t.eq_ignore_ascii_case("global") {
            settings::DshInstallState::Global
        } else if t.eq_ignore_ascii_case("none") {
            settings::DshInstallState::None
        } else {
            settings::DshInstallState::Managed { version: t.to_string() }
        }
    } else {
        let rec = b.settings().recommended_version();
        let t = rec.trim();
        if t.is_empty() {
            settings::DshInstallState::Global
        } else {
            settings::DshInstallState::Managed { version: t.to_string() }
        }
    };
    if let settings::DshInstallState::Managed { version: v } = &install_state {
        if !config::is_safe_version(v) {
            return Err(CtlError::conflict(trf!("版本号不合法：{}", v)));
        }
    }
    let explicit_none = matches!(install_state, settings::DshInstallState::None);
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
        // 显式 Profile 先做语法校验；是否与同 HOME 的实例冲突要等实际 HOME 确定后再校验。
        if let Some(p) = profile.as_deref().map(str::trim).filter(|p| !p.is_empty()) {
            Settings::validate_profile_name(p).map_err(CtlError::conflict)?;
        }
        // 自定义 HOME 先做唯一性校验（含全局实例）；默认独立 HOME 在分配 id 后校验。
        if !custom_home.is_empty() {
            let hp = config::normalized_home_path(std::path::Path::new(&custom_home));
            s.validate_home_for_instance(&hp, None).map_err(CtlError::conflict)?;
        }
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
                    if let Some(agent) = caller {
                        let agent_cfg = s.find_instance(agent).expect("caller validated above");
                        if !agent_cfg.is_global()
                            && p.id != agent_cfg.id
                            && !s.is_descendant_of(&p.id, &agent_cfg.id)
                        {
                            return Err(CtlError::conflict(tr!(
                                "非全局调用者只能在自身或自己的后代下创建实例（不能选择祖先、global 或无关父实例）"
                            )));
                        }
                    }
                    parent_id = Some(p.id.clone());
                }
                // 显式 --parent 写错要报错；caller 已在上方校验存在，正常不会走到这里。
                None if explicit_parent.is_some() => {
                    return Err(CtlError::not_found(format!("找不到父实例：{}", key)))
                }
                None => {}
            }
        }
    }
    let (cfg, mcp_mode) = {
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
        // 默认：子实例使用启动器为该实例分配的独立 DSH_HOME（instances/<id>/home），
        // 不落在全局 ~/.dsh，也不与其它实例共享；显式 --own-home false 才回落到默认 DSH_HOME。
        let own_home_flag = own_home.unwrap_or(custom_home.is_empty());
        let home_path = if !custom_home.is_empty() {
            config::normalized_home_path(std::path::Path::new(&custom_home))
        } else if own_home_flag {
            config::normalized_home_path(&config::instance_home_dir(&id))
        } else {
            config::normalized_home_path(&config::dsh_home())
        };
        s.validate_home_for_instance(&home_path, None)
            .map_err(CtlError::conflict)?;
        let profile_value = match profile.as_deref().map(str::trim).filter(|p| !p.is_empty()) {
            Some(p) => s
                .validate_profile_for_home(&home_path, p, None)
                .map_err(CtlError::conflict)?,
            None => s.suggest_unique_profile(&home_path, &format!("lc-{}", id), None),
        };
        let mode = mcp.unwrap_or(settings::McpMode::Off);
        let mut cfg = InstanceConfig {
            id,
            name,
            version: String::new(),
            dsh_install: None,
            port: port.unwrap_or(0),
            profile: profile_value,
            own_home: own_home_flag,
            home: custom_home,
            mcp: Some(mode),
            parent_id,
            ephemeral,
            created_at: now_secs(),
            ttl_secs: if ephemeral { ttl_secs.unwrap_or(settings::DEFAULT_TTL_SECS) } else { 0 },
        };
        cfg.set_install_state(install_state.clone());
        (cfg, mode)
    };
    // 落盘前确保 Profile 存在（有可用 DSH 时用官方机制初始化；无可用入口/自定义 HOME 未初始化则延后）。
    // 真实初始化失败会中止创建，不留下半成品实例。
    // 明确「不安装」的创建保持快速：不跑 DSH/Profile 初始化，留待安装或首次启动自愈。
    if !explicit_none {
        b.ensure_profile_on_create(&cfg)?;
    }
    b.settings_mut().instances.push(cfg.clone());
    b.save_settings()?;
    b.on_create(&cfg);
    let mut data = item_json(b, &cfg, true);
    if mcp_mode != settings::McpMode::Off {
        if let Some(r) = b.mcp_apply(&cfg)? {
            data["mcp_result"] = serde_json::json!({
                "code": r.code,
                "ok": r.ok,
                "changed": r.changed,
                "timed_out": r.timed_out,
                "profile": r.profile,
                "authorization_mode": r.authorization_mode,
                "message": r.message,
            });
        }
    }
    Ok(data)
}


/// 调用者（若存在）必须是当前设置里仍存在的实例；用于写操作入口，失效身份拒绝写入。
fn ensure_caller_exists(
    s: &Settings,
    caller: Option<&str>,
    action: &str,
) -> Result<(), CtlError> {
    let Some(agent) = caller else { return Ok(()) };
    if s.find_instance(agent).is_none() {
        return Err(CtlError::conflict(trf!(
            "调用者实例不存在（{}）：不能执行{}",
            agent,
            action
        )));
    }
    Ok(())
}

/// 统一的实例操作权限：调用者（若存在）必须存在；全局实例是所有非全局实例的母实例，
/// 可操作任意非全局实例；非全局调用者只能操作自己 `parent_id` 链上的后代。
/// update / delete / install / start / stop / open 共用，避免规则漂移。
fn authorize_descendant_action(
    s: &Settings,
    caller: Option<&str>,
    target_id: &str,
    action: &str,
) -> Result<(), CtlError> {
    let Some(agent) = caller else { return Ok(()) };
    let Some(agent_cfg) = s.find_instance(agent) else {
        return Err(CtlError::conflict(trf!(
            "调用者实例不存在（{}）：不能执行{}",
            agent,
            action
        )));
    };
    if agent_cfg.id == target_id {
        if agent_cfg.is_global() {
            return Err(CtlError::conflict(trf!(
                "全局实例不能对自己执行{}（请操作非全局实例）",
                action
            )));
        }
        return Err(CtlError::conflict(trf!(
            "不能对自己执行{}（只能操作自己创建的后代实例）",
            action
        )));
    }
    if !s.is_descendant_of(target_id, &agent_cfg.id) {
        return Err(CtlError::conflict(trf!(
            "只能对自己创建的后代实例执行{}（不能操作祖先或无关实例）",
            action
        )));
    }
    Ok(())
}

/// 解析目标实例后复用同一后代授权 helper；用于 start/stop/open 的在线与离线预检。
fn authorize_target_action(
    s: &Settings,
    caller: Option<&str>,
    target: &str,
    action: &str,
) -> Result<String, CtlError> {
    let id = target_id(s, target)?;
    authorize_descendant_action(s, caller, &id, action)?;
    Ok(id)
}

/// 启动前的安装状态校验（GUI 在线启动与离线 CLI/MCP 预检共用，统一业务码 4 与文案）。
/// - `None`：明确未安装，绝不回落全局；
/// - `Managed`：必须已装在该实例自管目录里；
/// - `Global`：全局安装必须存在；全局实例固定按 `Global` 处理。
pub fn start_precondition_error(cfg: &InstanceConfig) -> Option<CtlError> {
    let state = if cfg.is_global() {
        settings::DshInstallState::Global
    } else {
        cfg.install_state()
    };
    match state {
        settings::DshInstallState::None => Some(CtlError::conflict(
            tr!("当前实例未安装 DSH（安装状态：不安装）。请先安装一个版本后再启动。").to_string(),
        )),
        settings::DshInstallState::Managed { version } => {
            let v = version.trim();
            if crate::dsh::installed_managed_version(&cfg.id, v).is_none() {
                Some(CtlError::conflict(trf!(
                    "版本 {} 还没装到这个实例的自管目录",
                    v
                )))
            } else {
                None
            }
        }
        settings::DshInstallState::Global => {
            if crate::dsh::instance_dsh_installed(cfg) {
                None
            } else {
                Some(CtlError::conflict(
                    tr!("当前实例未安装 DSH，请先到「版本」安装。").to_string(),
                ))
            }
        }
    }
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
    mcp: Option<settings::McpMode>,
) -> Result<Value, CtlError> {
    let id = target_id(b.settings(), &target)?;
    let is_global_target = b
        .settings()
        .find_instance(&id)
        .map(|c| c.is_global())
        .unwrap_or(false);
    // 全局实例固定允许写入：即使调用者就是 global（自身保护在前面也会拒写），
    // mcp=off/read_only 也优先给出明确的固定策略提示（业务码 4）。
    if is_global_target {
        if let Some(mode) = mcp {
            if mode != settings::McpMode::Write {
                return Err(CtlError::conflict(tr!(
                    "全局实例固定为允许写入 MCP，不能设为关闭或只读"
                )));
            }
        }
    }
    // 权限：agent 只能改自己创建的后代；caller 解析不到就拒绝
    authorize_descendant_action(b.settings(), caller, &id, tr!("修改操作"))?;
    let identity_changed;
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
            Settings::validate_profile_name(p).map_err(CtlError::conflict)?;
        }
        // 计算候选 HOME 与 Profile（用于唯一性校验；实际写入在下面）。
        let candidate_home = if let Some(h) = &home {
            let t = h.trim();
            if t.is_empty() {
                // 清空自定义 HOME：子实例回到启动器分配的独立 HOME（own_home=true），
                // 不再回落到与全局实例共享的 ~/.dsh。
                let want_own = own_home.unwrap_or(true);
                if cfg.is_global() || !want_own {
                    config::dsh_home()
                } else {
                    config::instance_home_dir(&id)
                }
            } else {
                config::normalized_home_path(std::path::Path::new(t))
            }
        } else if let Some(o) = own_home {
            if o {
                config::instance_home_dir(&id)
            } else if !cfg.has_custom_home() {
                config::dsh_home()
            } else {
                cfg.resolved_home()
            }
        } else {
            cfg.resolved_home()
        };
        let candidate_profile = profile
            .as_deref()
            .map(|p| p.trim().to_string())
            .unwrap_or_else(|| cfg.profile_or_default());
        let old_home_key = config::normalized_home_key(&cfg.resolved_home());
        let new_home_key = config::normalized_home_key(&candidate_home);
        let old_profile = cfg.profile_or_default().trim().to_lowercase();
        let new_profile = candidate_profile.trim().to_lowercase();
        let home_changed = old_home_key != new_home_key;
        identity_changed = home_changed || old_profile != new_profile;
        if (home.is_some() || own_home.is_some()) && home_changed {
            s.validate_home_for_instance(&candidate_home, Some(&id))
                .map_err(CtlError::conflict)?;
        }
        if profile.is_some() || home_changed {
            s.validate_profile_for_home(&candidate_home, &candidate_profile, Some(&id))
                .map_err(CtlError::conflict)?;
        }
        if identity_changed && crate::integration::has_registration_records(&id) {
            return Err(CtlError::conflict(
                "该实例已注册 MCP：请先解除注册，再修改 Profile 或 DSH_HOME",
            ));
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
            let t = v.trim();
            if t.is_empty() || t.eq_ignore_ascii_case("global") {
                cfg.set_install_global();
            } else if t.eq_ignore_ascii_case("none") {
                cfg.set_install_none();
            } else if !config::is_safe_version(t) {
                return Err(CtlError::conflict(trf!("版本号不合法：{}", t)));
            } else {
                cfg.set_managed_version(t);
            }
        }
        if let Some(h) = home {
            cfg.home = h.trim().to_string();
            if cfg.home.is_empty() && !cfg.is_global() {
                cfg.own_home = true;
            }
        }
        if let Some(o) = own_home {
            cfg.own_home = o;
        }
        if let Some(mode) = mcp {
            cfg.mcp = Some(mode);
        }
        // 全局实例的 MCP 固定 Write；即使本次未显式传 mcp，也顺手修复内存旧值。
        if cfg.is_global() {
            cfg.mcp = Some(settings::McpMode::Write);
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
    let _ = crate::integration::on_instance_config_changed(b.settings(), &cfg.id);
    let mut data = item_json(b, &cfg, true);
    if mcp.is_some() || identity_changed {
        if let Some(r) = b.mcp_apply(&cfg)? {
            data["mcp_result"] = serde_json::json!({
                "code": r.code,
                "ok": r.ok,
                "changed": r.changed,
                "timed_out": r.timed_out,
                "profile": r.profile,
                "authorization_mode": r.authorization_mode,
                "message": r.message,
            });
        }
    }
    Ok(data)
}

/// `instance_install` 的共享核心：权限校验→安装（或幂等）→选定 managed 版本→保存。
/// CLI、MCP（离线与在线）都只走这一份规则；在线时文件操作在调用进程执行，
/// 随后发一条短 `Update` 控制请求让 GUI 同步内存并合并配置（不阻塞 GUI 线程）。
fn cmd_install<B: Backend>(
    b: &mut B,
    caller: Option<&str>,
    target: String,
    version: String,
    timeout_secs: u64,
) -> Result<Value, CtlError> {
    let version = version.trim().to_string();
    if version.is_empty()
        || version.eq_ignore_ascii_case("none")
        || version.eq_ignore_ascii_case("global")
    {
        return Err(CtlError::usage(tr!(
            "instance_install 需要具体非空版本号（不接受 none / global / 空串）"
        )));
    }
    if !config::is_safe_version(&version) {
        return Err(CtlError::conflict(trf!("版本号不合法：{}", version)));
    }
    if !crate::dsh::is_concrete_version(&version) {
        return Err(CtlError::conflict(trf!(
            "版本号必须为具体版本号（如 0.3.0-rc.4），不接受 latest 或范围表达式：{}",
            version
        )));
    }
    let id = target_id(b.settings(), &target)?;
    let cfg = b.settings().find_instance(&id).cloned().unwrap();
    if cfg.is_global() {
        return Err(CtlError::conflict(tr!(
            "全局实例固定使用全局安装，不能为它安装自管版本"
        )));
    }
    // 与 update/delete 同级：caller 必须仍存在，且目标必须是它的后代（拒绝自己/祖先/无关）。
    authorize_descendant_action(b.settings(), caller, &id, tr!("安装版本操作"))?;

    let prev_state = cfg.install_state();
    let was_installed = crate::dsh::installed_managed_version(&id, &version).is_some();
    let already_installed = if was_installed {
        true
    } else {
        b.install_dsh(&cfg, &version, timeout_secs.max(1))?.already_installed
    };

    // 安装成功（或已是有效的同版本）后才切换配置；失败路径不会走到这里。
    let updated = {
        let s = b.settings_mut();
        let Some(c) = s.instances.iter_mut().find(|i| i.id == id) else {
            return Err(CtlError::not_found(trf!(
                "安装完成后目标实例已不存在：{}",
                id
            )));
        };
        c.set_managed_version(version.clone());
        c.clone()
    };
    let changed = prev_state
        != settings::DshInstallState::Managed { version: version.clone() };
    b.on_update(&updated);
    b.save_settings()?;
    b.after_install(&updated);

    let mut data = item_json(b, &updated, true);
    let message = if already_installed && !changed {
        trf!("DSH {} 已安装并已选定，无需重复下载。", version)
    } else if already_installed {
        trf!("DSH {} 已安装，已切换到该版本。", version)
    } else {
        trf!("DSH {} 已安装到该实例并已选定。", version)
    };
    data["install_result"] = json!({
        "ok": true,
        "version": version,
        "already_installed": already_installed,
        "changed": changed,
        "message": message,
    });
    Ok(data)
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
    authorize_descendant_action(b.settings(), caller, &id, tr!("删除操作"))?;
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
        // 删除生命周期：先处理本实例自己的 MCP 注册归属。
        // - 正常删除：只解除该实例自己的受管注册；失败则保留实例并提示待处理。
        // - 保留数据：保留档案与 Bundle/Profile，但标记停用并关闭自动维护。
        if keep_data {
            if let Err(e) = crate::integration::disable_managed_for_instance(c) {
                return Err(CtlError::new(
                    EXIT_CONFLICT,
                    format!("删除实例 {} 前停用 MCP 注册失败（待处理）：{}", c, e),
                ));
            }
        } else if let Err(e) = crate::integration::unregister_managed_for_instance(c) {
            return Err(CtlError::new(
                EXIT_CONFLICT,
                format!("删除实例 {} 前解除 MCP 注册失败（待处理）：{}", c, e),
            ));
        }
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
    /// 在线安装的调用进程先只做文件安装，不把快照写回（随后由 GUI 短 Update 合并配置）。
    defer_save: bool,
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
        if self.defer_save {
            return Ok(());
        }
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
    fn after_install(&mut self, cfg: &InstanceConfig) {
        if !self.defer_save {
            let _ = crate::integration::on_instance_config_changed(&self.settings, &cfg.id);
        }
    }
}

fn execute_offline(cmd: Command, caller: Option<String>) -> Result<Value, CtlError> {
    let settings = Settings::load();
    let caller_ref = caller.as_deref();
    // 运行类命令在离线也先做目标解析 + 后代授权，与在线共享控制核心一致；
    // Wait 是只读观察，不新增后代限制。授权通过但未安装仍返回 4（明确提示），
    // 其余离线运行命令保持既有“启动器未运行”业务码 5。
    match &cmd {
        Command::Start { target, .. } => {
            let id = authorize_target_action(&settings, caller_ref, target, tr!("启动操作"))?;
            if let Some(cfg) = settings.find_instance(&id) {
                if let Some(e) = start_precondition_error(cfg) {
                    return Err(e);
                }
            }
            return Err(CtlError::not_running());
        }
        Command::Stop { target, .. } => {
            let _ = authorize_target_action(&settings, caller_ref, target, tr!("停止操作"))?;
            return Err(CtlError::not_running());
        }
        Command::Open { target } => {
            let _ = authorize_target_action(&settings, caller_ref, target, tr!("打开操作"))?;
            return Err(CtlError::not_running());
        }
        Command::Wait { .. } => return Err(CtlError::not_running()),
        _ => {}
    }
    let mut backend = Offline { settings, defer_save: false };
    let result = execute(cmd, &mut backend, caller_ref);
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

/// GUI 唤醒回调：控制通道收到请求后调用它（GUI 注入 `request_repaint`）。
/// 库本身不依赖 egui；`Notify` 只负责“有请求到了，去唤醒 UI 线程”。
pub type Notify = std::sync::Arc<dyn Fn() + Send + Sync>;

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
    pub fn start(notify: Notify) -> Result<Self, String> {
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
                    let notify = notify.clone();
                    std::thread::spawn(move || handle_conn(stream, tx, token, notify));
                }
            })
            .map_err(|e| format!("控制通道线程启动失败: {}", e))?;
        let info = CtlInfo { port, token: token.clone(), pid: std::process::id() };
        let txt = serde_json::to_string(&info).map_err(|e| e.to_string())?;
        std::fs::write(config::ctl_file(), txt).map_err(|e| format!("写控制描述文件失败: {}", e))?;
        Ok(Self { port, rx })
    }
}

fn handle_conn(mut stream: TcpStream, tx: Sender<Incoming>, token: String, notify: Notify) {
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
    notify();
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
    match cmd {
        Command::Delete { .. } => Duration::from_secs(70),
        // 正常 dispatch 不会把 Install 发给 GUI（在调用进程按锁执行）：
        // 这里只给直接走控制通道的调用留足超时余量，避免请求被误判超时。
        Command::Install { timeout_secs, .. } => {
            Duration::from_secs(timeout_secs.saturating_add(15))
        }
        _ => Duration::from_secs(10),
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

// ------------------------------------------------------------------ 共享调用入口

/// caller 是否仍对应一份存在的实例（id 或名字，沿用现有 `find_instance` 判定）。
/// MCP 适配层在分派写操作前复用；每次重新读取设置，不缓存。CLI 行为不变。
pub fn caller_exists(caller: &str) -> bool {
    Settings::load().find_instance(caller).is_some()
}

/// 一次命令调用的结果：由调用方（CLI 渲染 / 后续协议适配）决定如何输出与退出。
pub struct CallOutcome {
    /// 解析出的命令；参数解析失败时为 `None`。
    pub command: Option<Command>,
    /// 是否请求 JSON 输出。
    pub json: bool,
    /// 执行结果（成功为 data，失败为业务码 + 消息）。
    pub result: Result<Value, CtlError>,
}

/// 解析 argv、按当前 GUI 状态路由（在线走本机控制通道、离线读写设置），
/// 必要时在调用侧等待状态，返回结果而不是打印或退出进程。
///
/// - 每次调用都重新判定 GUI 是否在运行，不缓存设置或认证信息；
/// - `caller` 由调用方提供（CLI 读 `DSH_LAUNCH_CONSOLE_INSTANCE`，
///   后续协议适配由可信启动上下文绑定）；
/// - 终端输出、渲染与退出码由调用方（`src/cli.rs`）处理。
pub fn call(args: &[String], caller: Option<&str>) -> CallOutcome {
    let mut json = args.iter().any(|a| a == "--json");
    match parse_invocation(args) {
        Err(e) => CallOutcome { command: None, json, result: Err(e) },
        Ok(inv) => {
            json = inv.json;
            let mut outcome = invoke(inv, caller);
            outcome.json = json;
            outcome
        }
    }
}

/// 执行一个已经构造好的调用规划：按当前 GUI 状态路由（在线优先，确认离线才走
/// 离线后端），然后按 `wait` 在调用侧轮询目标状态。返回结果，不打印、不退出。
///
/// MCP 适配器直接构造强类型 [`Invocation`] 走这里，不再拼 argv。
pub fn invoke(inv: Invocation, caller: Option<&str>) -> CallOutcome {
    let result = dispatch(&inv, caller);
    let result = wait_if_needed(&inv, caller, result);
    CallOutcome { command: Some(inv.command), json: inv.json, result }
}

/// 只做路由与执行（短操作，不含等待）：GUI 在线走本机控制通道，确认离线才读写
/// 设置；每次调用都重新判定 GUI 是否在运行。
pub fn dispatch(inv: &Invocation, caller: Option<&str>) -> Result<Value, CtlError> {
    let cmd = &inv.command;
    let running = config::launcher_running();
    match cmd {
        Command::Help | Command::Version => {
            execute(cmd.clone(), &mut SettingsBackendStub, caller)
        }
        // 安装可能持续数分钟：GUI 线程只处理短请求。在线时在**调用进程**里走同一份
        // Command/Backend/execute 做文件安装（自带实例锁/暂存/超时），完成后发一条
        // 很短的 Update 让 GUI 同步内存配置并落盘；GUI 线程始终不被安装阻塞。
        Command::Install { .. } if running => install_online_in_caller(cmd, caller),
        _ if running => send_request(cmd, caller),
        _ => execute_offline(cmd.clone(), caller.map(|s| s.to_string())),
    }
}

fn install_online_in_caller(cmd: &Command, caller: Option<&str>) -> Result<Value, CtlError> {
    let Command::Install { version, .. } = cmd else {
        unreachable!("install_online_in_caller only accepts Command::Install");
    };
    // 先以共享核心做校验/安装/幂等；此 backend 只 defer 落盘，不跳过任何校验。
    let mut local = Offline { settings: Settings::load(), defer_save: true };
    let local_data = execute(cmd.clone(), &mut local, caller)?;
    let id = local_data
        .get("id")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    let install_result = local_data
        .get("install_result")
        .cloned()
        .unwrap_or(Value::Null);

    // 短控制请求：让 GUI 按其当前内存设置重新校验并切换 managed 版本；
    // 不在调用进程直接保存旧快照，避免覆盖 GUI 在安装期间产生的其它设置改动。
    let commit = Command::Update {
        target: id.clone(),
        name: None,
        port: None,
        profile: None,
        version: Some(version.clone()),
        home: None,
        own_home: None,
        mcp: None,
    };
    match send_request(&commit, caller) {
        Ok(mut fresh) => {
            if let Some(obj) = fresh.as_object_mut() {
                obj.insert("install_result".to_string(), install_result);
            }
            Ok(fresh)
        }
        Err(e) if e.code == EXIT_NOT_RUNNING || !config::launcher_running() => {
            // GUI 已退出/控制通道不可用：回退到重新加载磁盘最新设置后的离线提交。
            let mut settings = Settings::load();
            let Some(cfg) = settings.instances.iter_mut().find(|i| i.id == id) else {
                return Err(CtlError::not_found(trf!(
                    "安装完成后目标实例已不存在：{}",
                    id
                )));
            };
            cfg.set_managed_version(version.clone());
            settings.save().map_err(|se| {
                CtlError::new(
                    EXIT_CONFLICT,
                    trf!("DSH {} 已安装，但保存设置失败：{}", version, se),
                )
            })?;
            let mut backend = Offline { settings, defer_save: false };
            let mut fresh = execute(Command::Show { target: id }, &mut backend, caller)?;
            if let Some(obj) = fresh.as_object_mut() {
                obj.insert("install_result".to_string(), install_result);
            }
            Ok(fresh)
        }
        Err(e) => {
            // 文件安装成功但短提交失败（极窄竞态：期间实例被删/父子关系变化等）：
            // 若本次是全新安装且配置未切换，清理刚装好的版本目录，保持原配置/状态。
            let newly_installed = local_data
                .pointer("/install_result/already_installed")
                .and_then(|v| v.as_bool())
                == Some(false);
            if newly_installed {
                let target = config::instance_version_dir(&id, version);
                let _ = std::fs::remove_dir_all(&target);
            }
            let detail = if newly_installed {
                trf!(
                    "DSH {} 已安装但未能切换到该版本（{}）；已回滚新安装的版本目录，原配置未改变，可重试。",
                    version, e.message
                )
            } else {
                trf!(
                    "DSH {} 已安装但未能切换到该版本（{}）；原配置未改变，可重试。",
                    version, e.message
                )
            };
            Err(CtlError::new(
                e.code,
                detail,
            ))
        }
    }
}

/// 按调用规划的 `wait` 等待目标状态（调用侧轮询，不持有任何写锁）。
/// 等待失败/超时返回对应业务码；执行本身失败时原样返回，不重复等待。
pub fn wait_if_needed(
    inv: &Invocation,
    caller: Option<&str>,
    result: Result<Value, CtlError>,
) -> Result<Value, CtlError> {
    if !inv.wait {
        return result;
    }
    let waiting = match &inv.command {
        Command::Start { target, .. } => Some((target.clone(), "running")),
        Command::Stop { target, .. } => Some((target.clone(), "stopped")),
        Command::Wait { target, state } => Some((target.clone(), state.as_str())),
        _ => None,
    };
    match (waiting, result) {
        (Some((target, want)), Ok(_)) => {
            wait_for_state(&target, want, inv.timeout_secs, caller)
        }
        (_, other) => other,
    }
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

// ------------------------------------------------------------------ 帮助文本

pub fn help_text() -> String {
    r#"DSH Launch Console 控制命令

用法：DSH_Launch_Console.exe <命令> [参数] [--json]
默认输出人类可读；--json 输出 {"ok":true,"data":…} / {"ok":false,"error":{code,message}}

  status
  instance list [--tree]
  instance show <id|名字>
  instance create --name <名字> [--port N] [--profile P] [--dsh-version V|none|global]
                  [--home 目录] [--mcp off|read_only|write] [--parent <id|名字>]
                  [--ephemeral] [--ttl 30m]
  instance update <id|名字> [--name N] [--port N] [--profile P] [--dsh-version V|none|global]
                  [--home 目录] [--own-home true|false] [--mcp off|read_only|write]
  instance install <id|名字> --dsh-version <具体版本号> [--timeout 600s]
                   （同步等待；安装到该实例自有 versions 目录并选定它）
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
DSH 安装状态为显式三态：none（不安装，不能启动，绝不回落全局）/ global（使用全局安装）/
managed version（实例自有目录里的指定版本）。CLI create 省略 --dsh-version 保持旧默认
（套用推荐版本；推荐版本为空时用全局）；--dsh-version "" 或 global = 全局；
--dsh-version none = 明确不安装。MCP instance_create 固定创建「不安装」状态，
旧 dsh_version 参数已移除；需要时调用 instance_install（13 个 MCP 工具之一）。
instance install 仅接受具体非空版本号；已装同版本幂等成功；失败/超时会终止 npm 进程树、
清理暂存并保持原配置与旧版本不变，超时退出码 6，可重试。在线（GUI 运行时）文件安装
在调用进程按实例锁执行，完成后经短控制请求同步 GUI，不阻塞 GUI 线程（同步语义不变）。
MCP 写操作（create/update/install/delete/start/stop/open/settings set）与 CLI 同级授权：
需要 mcp --allow-write、托管身份有效；带调用身份时 caller=global 可管理任意非全局实例，
非全局 caller 只能管理自己的后代；start/stop/open/update/install/delete 均拒绝自身、祖先、
无关或 global 目标（caller=global 对非 global 除外），目标不存在返回 3，失效 caller 拒绝。
无 caller 的第三方宿主在 --allow-write 下为用户级操作；只读观察（status/list/show/wait/
settings get）对所有存在实例可用，不受后代范围限制。
子实例默认使用启动器分配的独立 DSH_HOME（<数据目录>/instances/<id>/home），
不与全局实例或其它实例共享 HOME；--home 可指定自定义路径（不能与其它实例的 HOME 相同）。
--profile 省略时自动生成同一 DSH_HOME 下唯一的 Profile；显式指定时不能与同 HOME 的其它实例重复。
--mcp off（默认）| read_only | write：read_only / write 会在创建或更新后自动注册 MCP，
无需再次确认；write 让该 Profile 的 Agent 可创建/启停/删除实例、打开浏览器并修改设置。
全局实例的 MCP 固定为 write 并自动注册，不能设为 off / read_only（返回 4）；
被解除注册后下次启动仍自动恢复 write。全局实例可管理所有非全局实例，非全局实例仍只能管理
自己 parent_id 链上的后代。
自定义 DSH_HOME 必须已存在且已由 DSH 初始化（含 profiles 目录），否则不会写入配置。
--ttl 支持 s/m/h（如 30m），不支持 ms。嵌套最多三层（A→B→C，全局实例不算）。

退出码：0 成功 / 2 用法错 / 3 找不到实例 / 4 校验或冲突 /
        5 启动器未运行 / 6 超时

示例：
  cmd /c "`"$env:DSH_LAUNCH_CONSOLE_BIN`" instance create --name verify --dsh-version none --ephemeral --json"
  cmd /c "`"$env:DSH_LAUNCH_CONSOLE_BIN`" instance install verify --dsh-version 0.3.0-rc.4 --timeout 10m --json"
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
        profile_ensured: std::cell::Cell<usize>,
        install_calls: usize,
        fail_install: bool,
        install_timeout: bool,
        start_calls: usize,
        stop_calls: usize,
        open_calls: usize,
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
                profile_ensured: std::cell::Cell::new(0),
                install_calls: 0,
                fail_install: false,
                install_timeout: false,
                start_calls: 0,
                stop_calls: 0,
                open_calls: 0,
            }
        }
    }

impl Backend for TestBackend {
    fn ensure_profile_on_create(&self, _cfg: &InstanceConfig) -> Result<(), CtlError> {
        self.profile_ensured.set(self.profile_ensured.get() + 1);
        Ok(())
    }
    fn install_dsh(
        &mut self,
        _cfg: &InstanceConfig,
        _version: &str,
        _timeout_secs: u64,
    ) -> Result<InstallOutcome, CtlError> {
        self.install_calls += 1;
        if self.install_timeout {
            return Err(CtlError::new(EXIT_TIMEOUT, "fake install timeout"));
        }
        if self.fail_install {
            return Err(CtlError::conflict("fake install failure"));
        }
        Ok(InstallOutcome { already_installed: false })
    }
    /// 单元测试后端绝不触达真实集成后端（不读写真实 Profile / app data / ~/.dsh）。
    fn mcp_apply(
        &mut self,
        _cfg: &InstanceConfig,
    ) -> Result<Option<crate::integration::RegistrationResult>, CtlError> {
        Ok(None)
    }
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
            self.start_calls += 1;
            self.running.push(id.to_string());
            Ok(())
        }
        fn stop(&mut self, id: &str) -> Result<(), CtlError> {
            self.stop_calls += 1;
            self.running.retain(|r| r != id);
            Ok(())
        }
        fn open(&mut self, _id: &str) -> Result<(), CtlError> {
            self.open_calls += 1;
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
            install: None,
            home: None,
            own_home: None,
            parent: None,
            ephemeral: false,
            ttl_secs: None,
            mcp: None,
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
            install: None,
            home: None,
            own_home: None,
            parent: Some(a.clone()),
            ephemeral: false,
            ttl_secs: None,
            mcp: None,
        };
        let b_id = execute(c, &mut b, None).unwrap()["id"].as_str().unwrap().to_string();
        let c2 = Command::Create {
            name: "c".into(),
            port: None,
            profile: None,
            version: None,
            install: None,
            home: None,
            own_home: None,
            parent: Some(b_id.clone()),
            ephemeral: false,
            ttl_secs: None,
            mcp: None,
        };
        // 深度 0,1,2 还能建；再往下（深度 3）超 MAX_DEPTH
        let c_id = execute(c2, &mut b, None).unwrap()["id"].as_str().unwrap().to_string();
        let c3 = Command::Create {
            name: "d".into(),
            port: None,
            profile: None,
            version: None,
            install: None,
            home: None,
            own_home: None,
            parent: Some(c_id),
            ephemeral: false,
            ttl_secs: None,
            mcp: None,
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
                mcp: None,
            },
        ] {
            let e = execute(cmd, &mut b, None).unwrap_err();
            assert_eq!(e.code, EXIT_CONFLICT);
        }
    }

    #[test]
    fn delete_requires_force_and_permission() {
        let mut b = TestBackend::new();
        let v = execute(create_cmd("a"), &mut b, None).unwrap();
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
            install: None,
            home: None,
            own_home: None,
            parent: Some(pid.clone()),
            ephemeral: false,
            ttl_secs: None,
            mcp: None,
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
            install: None,
            home: None,
            own_home: None,
            parent: Some(pid.clone()),
            ephemeral: false,
            ttl_secs: None,
            mcp: None,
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
                mcp: None,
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
                mcp: None,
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
                mcp: None,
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
                mcp: None,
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

    fn create_with_install(name: &str, install: Option<settings::DshInstallState>) -> Command {
        Command::Create {
            name: name.into(),
            port: None,
            profile: None,
            version: None,
            install,
            home: None,
            own_home: None,
            parent: None,
            ephemeral: false,
            ttl_secs: None,
            mcp: None,
        }
    }

    #[test]
    fn cli_parse_install_and_create_three_state_syntax() {
        let args = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let inv = parse_invocation(&args(&[
            "instance",
            "install",
            "verify",
            "--dsh-version",
            "0.3.0-rc.4",
            "--timeout",
            "10m",
        ]))
        .unwrap();
        match inv.command {
            Command::Install { target, version, timeout_secs } => {
                assert_eq!(target, "verify");
                assert_eq!(version, "0.3.0-rc.4");
                assert_eq!(timeout_secs, 600);
            }
            _ => panic!("expected install"),
        }
        assert_eq!(inv.timeout_secs, 600);
        // 默认超时为 600s。
        let inv = parse_invocation(&args(&["instance", "install", "verify", "--dsh-version", "1.2.3"]))
            .unwrap();
        match inv.command {
            Command::Install { timeout_secs, .. } => {
                assert_eq!(timeout_secs, crate::dsh::DEFAULT_INSTALL_TIMEOUT_SECS)
            }
            _ => panic!("expected install"),
        }
        // 安装工具必须给具体非空版本号，不接受 none/global/空串。
        for v in ["", "none", "NONE", "global", " global "] {
            let e = parse_invocation(&args(&[
                "instance",
                "install",
                "verify",
                "--dsh-version",
                v,
            ]))
            .unwrap_err();
            assert_eq!(e.code, EXIT_USAGE, "value {:?}", v);
        }
        let e = parse_invocation(&args(&["instance", "install", "verify"])).unwrap_err();
        assert_eq!(e.code, EXIT_USAGE);

        // create: 省略 = 旧默认；none = 明确不安装；空串/global = 全局；具体版本 = Managed。
        let c = parse_invocation(&args(&["instance", "create", "--name", "a"])).unwrap();
        match c.command {
            Command::Create { version, install, .. } => {
                assert_eq!(version, None);
                assert_eq!(install, None);
            }
            _ => panic!("expected create"),
        }
        let c = parse_invocation(&args(&[
            "instance", "create", "--name", "a", "--dsh-version", "none",
        ]))
        .unwrap();
        match c.command {
            Command::Create { version, install, .. } => {
                assert_eq!(version, None);
                assert_eq!(install, Some(settings::DshInstallState::None));
            }
            _ => panic!("expected create"),
        }
        let c = parse_invocation(&args(&[
            "instance", "create", "--name", "a", "--dsh-version", "",
        ]))
        .unwrap();
        match c.command {
            Command::Create { version, install, .. } => {
                assert_eq!(version.as_deref(), Some(""));
                assert_eq!(install, Some(settings::DshInstallState::Global));
            }
            _ => panic!("expected create"),
        }
        let c = parse_invocation(&args(&[
            "instance", "create", "--name", "a", "--dsh-version", "0.3.0-rc.4",
        ]))
        .unwrap();
        match c.command {
            Command::Create { version, install, .. } => {
                assert_eq!(version.as_deref(), Some("0.3.0-rc.4"));
                assert_eq!(
                    install,
                    Some(settings::DshInstallState::Managed { version: "0.3.0-rc.4".into() })
                );
            }
            _ => panic!("expected create"),
        }
    }

    #[test]
    fn create_explicit_none_is_uninstalled_and_skips_profile_initialization() {
        let _lang = crate::i18n::test_language(crate::i18n::Lang::Zh);
        let mut b = TestBackend::new();
        let data = execute(
            create_with_install("none-child", Some(settings::DshInstallState::None)),
            &mut b,
            None,
        )
        .unwrap();
        assert_eq!(data["version"], Value::Null);
        assert_eq!(data["dsh_install"]["source"], "none");
        assert_eq!(data["dsh_installed"], false);
        let cfg = b.settings.find_instance(data["id"].as_str().unwrap()).unwrap();
        assert_eq!(cfg.install_state(), settings::DshInstallState::None);
        assert_eq!(b.profile_ensured.get(), 0, "明确不安装的创建不初始化 Profile/DSH");
        assert_eq!(b.install_calls, 0);
        // 三态启动前置校验：未安装返回业务码 4 且提示未安装（无任何全局回落）。
        let err = start_precondition_error(cfg).expect("none must not be startable");
        assert_eq!(err.code, EXIT_CONFLICT);
        assert!(err.message.contains("未安装"), "{}", err.message);

        // 旧 CLI 默认（install=None）仍执行原有 Profile 初始化尝试，不破坏旧行为。
        let before = b.profile_ensured.get();
        let data2 = execute(create_with_install("legacy-child", None), &mut b, None).unwrap();
        assert_ne!(data2["dsh_install"]["source"], "none");
        assert!(b.profile_ensured.get() > before);
    }

    #[test]
    fn install_authorization_and_rollback_retry_semantics() {
        let mut b = TestBackend::new();
        let parent = execute(create_cmd("parent"), &mut b, None).unwrap();
        let pid = parent["id"].as_str().unwrap().to_string();
        let mut child_cmd = create_cmd("child");
        if let Command::Create { parent, .. } = &mut child_cmd {
            *parent = Some(pid.clone());
        }
        let child = execute(child_cmd, &mut b, Some(&pid)).unwrap();
        let cid = child["id"].as_str().unwrap().to_string();
        let other = execute(create_cmd("other"), &mut b, None).unwrap();
        let oid = other["id"].as_str().unwrap().to_string();

        let install = |target: &str| Command::Install {
            target: target.into(),
            version: "0.3.0-rc.4".into(),
            timeout_secs: 60,
        };
        // 无效 caller / 自己 / 祖先 / 无关实例都拒绝（4）；目标不存在返回 3；全局实例拒绝。
        for (target, caller) in [
            (cid.as_str(), Some("inst999")),
            (pid.as_str(), Some(pid.as_str())),
            (pid.as_str(), Some(cid.as_str())),
            (cid.as_str(), Some(oid.as_str())),
        ] {
            let e = execute(install(target), &mut b, caller).unwrap_err();
            assert_eq!(e.code, EXIT_CONFLICT, "target {} caller {:?}: {}", target, caller, e.message);
        }
        let e = execute(install("no-such-target"), &mut b, None).unwrap_err();
        assert_eq!(e.code, EXIT_NOT_FOUND);
        let e = execute(install("global"), &mut b, None).unwrap_err();
        assert_eq!(e.code, EXIT_CONFLICT);
        let e = execute(
            Command::Install { target: cid.clone(), version: "latest".into(), timeout_secs: 60 },
            &mut b,
            None,
        )
        .unwrap_err();
        assert_eq!(e.code, EXIT_CONFLICT, "install 只接受具体版本号");
        assert_eq!(b.install_calls, 0, "无效版本不应调用安装后端");

        // 失败：配置不改、不保存，随后可重试。
        let before_state = b.settings.find_instance(&cid).unwrap().install_state();
        b.fail_install = true;
        let saves_before = b.save_count;
        let e = execute(install(&cid), &mut b, Some(&pid)).unwrap_err();
        assert_eq!(e.code, EXIT_CONFLICT);
        assert_eq!(b.install_calls, 1);
        assert_eq!(b.save_count, saves_before, "失败不能保存配置");
        assert_eq!(b.settings.find_instance(&cid).unwrap().install_state(), before_state);
        // 超时映射业务码 6，状态仍不变。
        b.fail_install = false;
        b.install_timeout = true;
        let e = execute(install(&cid), &mut b, Some(&pid)).unwrap_err();
        assert_eq!(e.code, EXIT_TIMEOUT);
        assert_eq!(b.settings.find_instance(&cid).unwrap().install_state(), before_state);
        b.install_timeout = false;

        // 重试成功：选定 managed，返回安装结果 + 实例状态；save 发生。
        let data = execute(install(&cid), &mut b, Some(&pid)).unwrap();
        assert_eq!(data["dsh_install"]["source"], "managed");
        assert_eq!(data["dsh_install"]["version"], "0.3.0-rc.4");
        assert_eq!(data["version"], "0.3.0-rc.4");
        assert_eq!(data["install_result"]["ok"], true);
        assert_eq!(data["install_result"]["version"], "0.3.0-rc.4");
        assert_eq!(data["install_result"]["changed"], true);
        assert_eq!(b.settings.find_instance(&cid).unwrap().install_state(), settings::DshInstallState::Managed { version: "0.3.0-rc.4".into() });
        assert!(b.save_count > saves_before);
    }

    #[test]
    fn install_and_start_messages_follow_selected_language() {
        let _lang = crate::i18n::test_language(crate::i18n::Lang::En);
        let mut b = TestBackend::new();
        let data = execute(
            create_with_install("en-child", Some(settings::DshInstallState::None)),
            &mut b,
            None,
        )
        .unwrap();
        let id = data["id"].as_str().unwrap().to_string();
        let cfg = b.settings.find_instance(&id).unwrap().clone();
        let start_err = start_precondition_error(&cfg).expect("none must not be startable");
        assert_eq!(start_err.code, EXIT_CONFLICT);
        assert!(start_err.message.contains("DSH is not installed"), "{}", start_err.message);
        assert!(!start_err.message.contains("未安装"), "{}", start_err.message);

        let data = execute(
            Command::Install { target: id.clone(), version: "0.3.0-rc.4".into(), timeout_secs: 60 },
            &mut b,
            None,
        )
        .unwrap();
        assert_eq!(
            data["install_result"]["message"].as_str().unwrap(),
            "DSH 0.3.0-rc.4 was installed for this instance and selected."
        );
        let e = execute(
            Command::Install { target: id, version: "latest".into(), timeout_secs: 60 },
            &mut b,
            None,
        )
        .unwrap_err();
        assert_eq!(e.code, EXIT_CONFLICT);
        assert!(e.message.contains("Version must be a concrete version"), "{}", e.message);
        assert!(!e.message.contains("版本号必须"), "{}", e.message);
    }

    fn create_none_with_parent(name: &str, parent: Option<String>) -> Command {
        let mut cmd = create_with_install(name, Some(settings::DshInstallState::None));
        if let Command::Create { parent: slot, .. } = &mut cmd {
            *slot = parent;
        }
        cmd
    }

    fn update_name(target: &str, name: &str, mcp: Option<settings::McpMode>) -> Command {
        Command::Update {
            target: target.into(),
            name: Some(name.into()),
            port: None,
            profile: None,
            version: None,
            home: None,
            own_home: None,
            mcp,
        }
    }

    fn start_cmd(target: &str) -> Command {
        Command::Start {
            target: target.into(),
            no_wait: false,
            no_browser: true,
            timeout_secs: Some(60),
        }
    }

    fn stop_cmd(target: &str) -> Command {
        Command::Stop { target: target.into(), no_wait: false }
    }

    fn open_cmd(target: &str) -> Command {
        Command::Open { target: target.into() }
    }

    #[test]
    fn global_mcp_update_is_fixed_write() {
        let _lang = crate::i18n::test_language(crate::i18n::Lang::Zh);
        let mut b = TestBackend::new();
        assert_eq!(b.settings.instances[0].mcp_mode(), settings::McpMode::Write);
        let saves_before = b.save_count;
        for mode in [settings::McpMode::Off, settings::McpMode::ReadOnly] {
            let e = execute(
                Command::Update {
                    target: "global".into(),
                    name: None,
                    port: None,
                    profile: None,
                    version: None,
                    home: None,
                    own_home: None,
                    mcp: Some(mode),
                },
                &mut b,
                None,
            )
            .unwrap_err();
            assert_eq!(e.code, EXIT_CONFLICT, "{}", e.message);
            assert!(e.message.contains("固定为允许写入"), "{}", e.message);
            assert_eq!(b.save_count, saves_before, "拒绝不能落盘");
            assert_eq!(b.settings.instances[0].mcp_mode(), settings::McpMode::Write);
        }

        // --mcp write 允许；即便未显式传 mcp，全局实例落盘/内存也保持 Write。
        let data = execute(update_name("global", "x", Some(settings::McpMode::Write)), &mut b, None)
            .unwrap_err();
        assert_eq!(data.code, EXIT_CONFLICT, "名字是全局固定字段，不能改名");
        let data = execute(
            Command::Update {
                target: "global".into(),
                name: None,
                port: None,
                profile: None,
                version: None,
                home: None,
                own_home: None,
                mcp: Some(settings::McpMode::Write),
            },
            &mut b,
            None,
        )
        .unwrap();
        assert_eq!(data["mcp"], "write");
        assert_eq!(b.settings.instances[0].mcp, Some(settings::McpMode::Write));

        // caller=global 对 global 自己一律拒绝（即使只写 mcp=write）。
        let e = execute(
            Command::Update {
                target: "global".into(),
                name: None,
                port: None,
                profile: None,
                version: None,
                home: None,
                own_home: None,
                mcp: Some(settings::McpMode::Write),
            },
            &mut b,
            Some("global"),
        )
        .unwrap_err();
        assert_eq!(e.code, EXIT_CONFLICT, "{}", e.message);
        assert!(e.message.contains("不能对自己"), "{}", e.message);

        b.settings.instances[0].mcp = Some(settings::McpMode::Off);
        let data = execute(
            Command::Update {
                target: "global".into(),
                name: None,
                port: Some(3999),
                profile: None,
                version: None,
                home: None,
                own_home: None,
                mcp: None,
            },
            &mut b,
            None,
        )
        .unwrap();
        assert_eq!(data["mcp"], "write");
        assert_eq!(b.settings.instances[0].mcp, Some(settings::McpMode::Write));
        assert_eq!(b.settings.url, "http://127.0.0.1:3999");
    }

    #[test]
    fn global_caller_manages_any_non_global_but_never_global_self() {
        let _lang = crate::i18n::test_language(crate::i18n::Lang::Zh);
        let mut b = TestBackend::new();
        let id = |v: &Value| v["id"].as_str().unwrap().to_string();
        let orphan = id(&execute(create_none_with_parent("orphan", None), &mut b, None).unwrap());
        let orphan_child = id(
            &execute(
                create_none_with_parent("orphan-child", Some(orphan.clone())),
                &mut b,
                None,
            )
            .unwrap(),
        );
        let global_child_data =
            execute(create_none_with_parent("global-child", None), &mut b, Some("global")).unwrap();
        assert_eq!(
            global_child_data["parent_id"], "global",
            "caller=global 未显式给 parent 时应记为全局实例的子实例"
        );
        let global_child = id(&global_child_data);
        assert_eq!(b.settings.depth_of(&global_child), 1, "全局实例作为父节点占一层");
        let global_grand = id(
            &execute(
                create_none_with_parent("global-grand", Some(global_child.clone())),
                &mut b,
                None,
            )
            .unwrap(),
        );
        assert_eq!(b.settings.depth_of(&global_grand), 2);
        let too_deep =
            execute(create_none_with_parent("too-deep", Some(global_grand.clone())), &mut b, None)
                .unwrap_err();
        assert_eq!(too_deep.code, EXIT_CONFLICT, "全局→A→B 后不能再建 C");

        // 非全局 caller 仍只能操作 parent_id 链上的后代；拒绝自身、祖先、全局、无关实例。
        let e = execute(update_name(&global_child, "hack-self", None), &mut b, Some(&global_child))
            .unwrap_err();
        assert_eq!(e.code, EXIT_CONFLICT);
        let e = execute(update_name("global", "hack-global", None), &mut b, Some(&global_child))
            .unwrap_err();
        assert_eq!(e.code, EXIT_CONFLICT);
        let e = execute(update_name(&orphan, "hack-unrelated", None), &mut b, Some(&global_child))
            .unwrap_err();
        assert_eq!(e.code, EXIT_CONFLICT);
        let descendant_update = execute(
            update_name(&global_grand, "grand-renamed", None),
            &mut b,
            Some(&global_child),
        )
        .unwrap();
        assert_eq!(descendant_update["name"], "grand-renamed");

        // caller=global 可 update 任意非全局实例（包括 parent_id=None 的根实例）。
        let data = execute(update_name(&orphan, "orphan-renamed", None), &mut b, Some("global"))
            .unwrap();
        assert_eq!(data["name"], "orphan-renamed");
        let data = execute(
            update_name(&orphan_child, "nested-renamed", None),
            &mut b,
            Some("global"),
        )
        .unwrap();
        assert_eq!(data["name"], "nested-renamed");

        // 全局调用者可 install 任意非全局实例，但不能 install 全局实例自身。
        let install_before = b.install_calls;
        let data = execute(
            Command::Install {
                target: orphan.clone(),
                version: "0.3.0-rc.4".into(),
                timeout_secs: 60,
            },
            &mut b,
            Some("global"),
        )
        .unwrap();
        assert_eq!(data["dsh_install"]["source"], "managed");
        assert_eq!(b.install_calls, install_before + 1);
        let e = execute(
            Command::Install {
                target: "global".into(),
                version: "0.3.0-rc.4".into(),
                timeout_secs: 60,
            },
            &mut b,
            Some("global"),
        )
        .unwrap_err();
        assert_eq!(e.code, EXIT_CONFLICT);
        assert_eq!(b.install_calls, install_before + 1, "global 被拒时不能调用安装");

        // 全局调用者能执行 start/stop/open/wait 与只读 / 设置命令。
        let started = execute(
            Command::Start {
                target: global_child.clone(),
                no_wait: false,
                no_browser: true,
                timeout_secs: Some(60),
            },
            &mut b,
            Some("global"),
        )
        .unwrap();
        assert_eq!(started["running"], true);
        let waited = execute(
            Command::Wait { target: global_child.clone(), state: "running".into() },
            &mut b,
            Some("global"),
        )
        .unwrap();
        assert_eq!(waited["wanted"], "running");
        let stopped = execute(
            Command::Stop { target: global_child.clone(), no_wait: false },
            &mut b,
            Some("global"),
        )
        .unwrap();
        assert_eq!(stopped["running"], false);
        execute(Command::Open { target: global_child.clone() }, &mut b, Some("global")).unwrap();
        execute(Command::Status, &mut b, Some("global")).unwrap();
        execute(Command::List { tree: true }, &mut b, Some("global")).unwrap();
        let shown = execute(Command::Show { target: global_child.clone() }, &mut b, Some("global"))
            .unwrap();
        assert_eq!(shown["id"], global_child.as_str());
        execute(Command::SettingsGet, &mut b, Some("global")).unwrap();
        execute(
            Command::SettingsSet { key: "theme".into(), value: "dark".into() },
            &mut b,
            Some("global"),
        )
        .unwrap();
        assert_eq!(b.settings.theme, settings::ThemeMode::Dark);

        // delete：全局调用者可任意非全局，但仍必须遵守 recursive / 运行中 force 保护。
        b.running.push(orphan_child.clone());
        let e = execute(
            Command::Delete {
                target: orphan.clone(),
                force: true,
                recursive: false,
                keep_data: false,
            },
            &mut b,
            Some("global"),
        )
        .unwrap_err();
        assert_eq!(e.code, EXIT_CONFLICT, "有子实例必须 recursive");
        let e = execute(
            Command::Delete {
                target: orphan.clone(),
                force: false,
                recursive: true,
                keep_data: false,
            },
            &mut b,
            Some("global"),
        )
        .unwrap_err();
        assert_eq!(e.code, EXIT_CONFLICT, "运行中的后代需要 force");
        let deleted = execute(
            Command::Delete {
                target: orphan.clone(),
                force: true,
                recursive: true,
                keep_data: false,
            },
            &mut b,
            Some("global"),
        )
        .unwrap();
        let deleted_ids: Vec<&str> = deleted["deleted"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert!(deleted_ids.contains(&orphan.as_str()));
        assert!(deleted_ids.contains(&orphan_child.as_str()));

        // 全局实例自身：caller=global 的 update/delete 仍被拒绝（固定字段也受保护）。
        let e = execute(update_name("global", "still-global", None), &mut b, Some("global"))
            .unwrap_err();
        assert_eq!(e.code, EXIT_CONFLICT);
        let e = execute(
            Command::Delete {
                target: "global".into(),
                force: true,
                recursive: true,
                keep_data: false,
            },
            &mut b,
            Some("global"),
        )
        .unwrap_err();
        assert_eq!(e.code, EXIT_CONFLICT);
        let e = execute(update_name("global", "fixed-name", None), &mut b, None).unwrap_err();
        assert_eq!(e.code, EXIT_CONFLICT, "全局固定字段仍受保护");
    }

    #[test]
    fn invalid_caller_is_rejected_for_all_write_commands() {
        let _lang = crate::i18n::test_language(crate::i18n::Lang::Zh);
        let mut b = TestBackend::new();
        let child = execute(create_none_with_parent("child", None), &mut b, None).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();
        let saves_before = b.save_count;
        let install_before = b.install_calls;
        let commands = vec![
            create_none_with_parent("nope", None),
            update_name(&child, "nope", None),
            Command::Delete {
                target: child.clone(),
                force: true,
                recursive: true,
                keep_data: false,
            },
            Command::Install {
                target: child.clone(),
                version: "0.3.0-rc.4".into(),
                timeout_secs: 60,
            },
            Command::Start {
                target: child.clone(),
                no_wait: false,
                no_browser: true,
                timeout_secs: Some(60),
            },
            Command::Stop { target: child.clone(), no_wait: false },
            Command::Open { target: child.clone() },
            Command::SettingsSet { key: "theme".into(), value: "dark".into() },
        ];
        for cmd in commands {
            let label = format!("{cmd:?}");
            let e = execute(cmd, &mut b, Some("inst999")).unwrap_err();
            assert_eq!(e.code, EXIT_CONFLICT, "{label}: {}", e.message);
            assert!(e.message.contains("调用者实例不存在"), "{label}: {}", e.message);
        }
        assert_eq!(b.save_count, saves_before);
        assert_eq!(b.install_calls, install_before);
        assert!(b.running.is_empty());
        assert!(b.settings.find_instance(&child).is_some());
        assert_eq!(b.settings.theme, settings::ThemeMode::Light);

        // 只读命令仍可用（与 MCP 只读工具始终可用一致）。
        execute(Command::Status, &mut b, Some("inst999")).unwrap();
        execute(Command::List { tree: false }, &mut b, Some("inst999")).unwrap();
        execute(Command::Show { target: child.clone() }, &mut b, Some("inst999")).unwrap();
        execute(Command::Wait { target: child, state: "stopped".into() }, &mut b, Some("inst999"))
            .unwrap();
        execute(Command::SettingsGet, &mut b, Some("inst999")).unwrap();
    }

    #[test]
    fn runtime_write_commands_enforce_descendant_scope() {
        let _lang = crate::i18n::test_language(crate::i18n::Lang::Zh);
        let mut b = TestBackend::new();
        let id = |v: &Value| v["id"].as_str().unwrap().to_string();
        let root = id(&execute(create_none_with_parent("rt-root", None), &mut b, None).unwrap());
        let root_child = id(
            &execute(
                create_none_with_parent("rt-root-child", Some(root.clone())),
                &mut b,
                None,
            )
            .unwrap(),
        );
        let root_grand = id(
            &execute(
                create_none_with_parent("rt-root-grand", Some(root_child.clone())),
                &mut b,
                None,
            )
            .unwrap(),
        );
        let other = id(&execute(create_none_with_parent("rt-other", None), &mut b, None).unwrap());
        let g_child = id(
            &execute(
                create_none_with_parent("rt-global-child", None),
                &mut b,
                Some("global"),
            )
            .unwrap(),
        );

        // caller=global 可 start/stop/open 任意非全局实例：顶层 parent=None、多层后代、
        // parent_id=global 的子实例都允许。
        for target in [&other, &root_grand, &g_child] {
            let started = execute(start_cmd(target), &mut b, Some("global")).unwrap();
            assert_eq!(started["running"], true, "global caller start {target}");
            assert!(b.running.iter().any(|r| r == target));
            let stopped = execute(stop_cmd(target), &mut b, Some("global")).unwrap();
            assert_eq!(stopped["running"], false, "global caller stop {target}");
            assert!(!b.running.iter().any(|r| r == target));
            execute(open_cmd(target), &mut b, Some("global")).unwrap();
        }
        assert_eq!((b.start_calls, b.stop_calls, b.open_calls), (3, 3, 3));
        assert!(b.running.is_empty());

        // caller=global 不能 start/stop/open 全局实例自身（自身保护）。
        let before = (b.start_calls, b.stop_calls, b.open_calls);
        for cmd in [start_cmd("global"), stop_cmd("global"), open_cmd("global")] {
            let e = execute(cmd, &mut b, Some("global")).unwrap_err();
            assert_eq!(e.code, EXIT_CONFLICT, "{}", e.message);
            assert!(e.message.contains("不能对自己"), "{}", e.message);
        }
        assert_eq!((b.start_calls, b.stop_calls, b.open_calls), before);

        // 非全局 caller：自身、祖先、无关实例、global 一律拒 4；即使目标已经在运行也不能绕过。
        b.running.push(other.clone());
        let before = (b.start_calls, b.stop_calls, b.open_calls);
        let running_before = b.running.clone();
        for target in [
            root_child.as_str(),
            root.as_str(),
            root_grand.as_str(),
            other.as_str(),
            g_child.as_str(),
            "global",
        ] {
            for cmd in [start_cmd(target), stop_cmd(target), open_cmd(target)] {
                let e = execute(cmd, &mut b, Some(&root_grand)).unwrap_err();
                assert_eq!(e.code, EXIT_CONFLICT, "target={target}: {}", e.message);
            }
        }
        assert_eq!(
            (b.start_calls, b.stop_calls, b.open_calls),
            before,
            "被拒的 start/stop/open 不得产生调用或状态变化"
        );
        assert_eq!(b.running, running_before, "被拒的 stop 不得改变运行状态");
        b.running.clear();

        // 合法后代允许：直接父实例、祖先链上层都可操作自己的后代。
        let started = execute(start_cmd(&root_grand), &mut b, Some(&root_child)).unwrap();
        assert_eq!(started["running"], true);
        let stopped = execute(stop_cmd(&root_grand), &mut b, Some(&root_child)).unwrap();
        assert_eq!(stopped["running"], false);
        execute(open_cmd(&root_grand), &mut b, Some(&root_child)).unwrap();
        execute(open_cmd(&root_grand), &mut b, Some(&root)).unwrap();

        // 无 caller 的第三方/人工调用保持用户级操作，允许任意非全局目标。
        let before = b.start_calls;
        execute(start_cmd(&other), &mut b, None).unwrap();
        assert_eq!(b.start_calls, before + 1);
        execute(stop_cmd(&other), &mut b, None).unwrap();
        execute(open_cmd(&other), &mut b, None).unwrap();

        // wait/只读观察不受后代范围限制：无关 caller 可观察 global/其它实例。
        for target in [root.as_str(), other.as_str(), g_child.as_str(), "global"] {
            let v = execute(
                Command::Wait { target: target.into(), state: "stopped".into() },
                &mut b,
                Some(&root_grand),
            )
            .unwrap();
            assert_eq!(v["wanted"], "stopped", "wait must stay read-only for {target}");
        }
    }

    #[test]
    fn runtime_start_preserves_running_quota() {
        let _lang = crate::i18n::test_language(crate::i18n::Lang::Zh);
        let mut b = TestBackend::new();
        let root = execute(create_none_with_parent("quota-root", None), &mut b, None)
            .unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();
        b.running = vec!["slot1".into(), "slot2".into(), "slot3".into(), "slot4".into()];
        let starts_before = b.start_calls;
        let e = execute(start_cmd(&root), &mut b, Some("global")).unwrap_err();
        assert_eq!(e.code, EXIT_CONFLICT, "{}", e.message);
        assert!(e.message.contains("上限"), "{}", e.message);
        assert_eq!(b.start_calls, starts_before, "超过同时运行配额不得调用后端 start");
        assert_eq!(b.running.len(), settings::MAX_RUNNING);

        b.running.clear();
        let started = execute(start_cmd(&root), &mut b, Some("global")).unwrap();
        assert_eq!(started["running"], true);
        assert_eq!(b.start_calls, starts_before + 1);
    }

    #[test]
    fn non_global_create_parent_must_stay_in_scope() {
        let _lang = crate::i18n::test_language(crate::i18n::Lang::Zh);
        let mut b = TestBackend::new();
        let id = |v: &Value| v["id"].as_str().unwrap().to_string();
        let root = id(&execute(create_none_with_parent("cp-root", None), &mut b, None).unwrap());
        let child = id(
            &execute(
                create_none_with_parent("cp-child", Some(root.clone())),
                &mut b,
                None,
            )
            .unwrap(),
        );
        let other = id(&execute(create_none_with_parent("cp-other", None), &mut b, None).unwrap());

        for (label, parent) in [
            ("ancestor", root.clone()),
            ("global", "global".to_string()),
            ("unrelated", other.clone()),
        ] {
            let e = execute(
                create_none_with_parent("cp-forbidden", Some(parent)),
                &mut b,
                Some(&child),
            )
            .unwrap_err();
            assert_eq!(e.code, EXIT_CONFLICT, "child caller create under {label}: {}", e.message);
        }
        // 非全局 caller 在自身或自己的后代下创建（结果仍是自己的后代）允许。
        let under_self =
            execute(create_none_with_parent("cp-under-self", Some(root.clone())), &mut b, Some(&root))
                .unwrap();
        assert_eq!(under_self["parent_id"], root.as_str());
        let under_descendant = execute(
            create_none_with_parent("cp-under-desc", Some(child.clone())),
            &mut b,
            Some(&root),
        )
        .unwrap();
        assert_eq!(under_descendant["parent_id"], child.as_str());
        // caller=global 可管理任意非全局，允许在任意非全局父实例下创建。
        let global_under_other = execute(
            create_none_with_parent("cp-global-under-other", Some(other.clone())),
            &mut b,
            Some("global"),
        )
        .unwrap();
        assert_eq!(global_under_other["parent_id"], other.as_str());
    }

    #[test]
    fn offline_runtime_commands_authorize_before_not_running() {
        let _lang = crate::i18n::test_language(crate::i18n::Lang::Zh);
        let mut b = TestBackend::new();
        let id = |v: &Value| v["id"].as_str().unwrap().to_string();
        let root = id(&execute(create_none_with_parent("off-root", None), &mut b, None).unwrap());
        let child = id(
            &execute(
                create_none_with_parent("off-child", Some(root.clone())),
                &mut b,
                None,
            )
            .unwrap(),
        );
        b.settings.save().unwrap();
        let start = |target: &str| Command::Start {
            target: target.into(),
            no_wait: true,
            no_browser: true,
            timeout_secs: Some(60),
        };
        let stop = |target: &str| Command::Stop { target: target.into(), no_wait: true };
        let open = |target: &str| Command::Open { target: target.into() };

        // 非全局 caller 操作祖先：离线也先拒绝为业务码 4，而不是落入未安装/未运行。
        let e = execute_offline(start(&root), Some(child.clone())).unwrap_err();
        assert_eq!(e.code, EXIT_CONFLICT, "{}", e.message);
        assert!(e.message.contains("后代"), "{}", e.message);
        for cmd in [stop(&root), open(&root)] {
            let e = execute_offline(cmd, Some(child.clone())).unwrap_err();
            assert_eq!(e.code, EXIT_CONFLICT, "{}", e.message);
        }
        let e = execute_offline(stop(&root), Some("inst999".into())).unwrap_err();
        assert_eq!(e.code, EXIT_CONFLICT, "{}", e.message);
        assert!(e.message.contains("调用者实例不存在"), "{}", e.message);
        let e = execute_offline(start("global"), Some("global".into())).unwrap_err();
        assert_eq!(e.code, EXIT_CONFLICT, "{}", e.message);
        assert!(e.message.contains("不能对自己"), "{}", e.message);

        // 授权通过后：未安装的 Start 仍返回清晰的未安装业务码 4；已授权 Stop/Open 返回既有离线 5。
        let e = execute_offline(start(&root), Some("global".into())).unwrap_err();
        assert_eq!(e.code, EXIT_CONFLICT, "{}", e.message);
        assert!(e.message.contains("未安装"), "{}", e.message);
        for cmd in [stop(&root), open(&root)] {
            let e = execute_offline(cmd, Some("global".into())).unwrap_err();
            assert_eq!(e.code, EXIT_NOT_RUNNING, "{}", e.message);
        }
        for cmd in [stop(&root), open(&root)] {
            let e = execute_offline(cmd, None).unwrap_err();
            assert_eq!(e.code, EXIT_NOT_RUNNING, "{}", e.message);
        }
        // Wait 是只读观察：即便 caller 与目标无关也不做后代授权，保持既有离线 5。
        let e = execute_offline(
            Command::Wait { target: root.clone(), state: "stopped".into() },
            Some(child),
        )
        .unwrap_err();
        assert_eq!(e.code, EXIT_NOT_RUNNING, "{}", e.message);
        let _ = std::fs::remove_file(config::settings_file());
    }

    #[test]
    fn permission_error_copy_is_natural_in_english_and_clear_in_chinese() {
        let _lang = crate::i18n::test_language(crate::i18n::Lang::En);
        let mut b = TestBackend::new();
        let id = |v: &Value| v["id"].as_str().unwrap().to_string();
        let root = id(&execute(create_none_with_parent("msg-root", None), &mut b, None).unwrap());
        let child = id(
            &execute(
                create_none_with_parent("msg-child", Some(root.clone())),
                &mut b,
                None,
            )
            .unwrap(),
        );
        let msg = |b: &mut TestBackend, cmd: Command, caller: Option<&str>| {
            execute(cmd, b, caller).unwrap_err().message
        };

        assert_eq!(
            msg(&mut b, update_name(&root, "x", None), Some("inst999")),
            "Caller instance does not exist (inst999). Cannot perform this action: modifying an instance."
        );
        assert_eq!(
            msg(&mut b, create_none_with_parent("x", None), Some("inst999")),
            "Caller instance does not exist (inst999). Cannot perform this action: creating an instance."
        );
        assert_eq!(
            msg(&mut b, Command::SettingsSet { key: "theme".into(), value: "dark".into() }, Some("inst999")),
            "Caller instance does not exist (inst999). Cannot perform this action: changing settings."
        );
        assert_eq!(
            msg(&mut b, update_name("global", "x", None), Some("global")),
            "Cannot perform this action on the global instance itself: modifying an instance. Operate on a non-global instance instead."
        );
        assert_eq!(
            msg(&mut b, start_cmd(&child), Some(&child)),
            "Cannot perform this action on yourself: starting an instance. You may only act on descendant instances you created."
        );
        assert_eq!(
            msg(&mut b, stop_cmd(&root), Some(&child)),
            "Cannot perform this action on ancestors or unrelated instances: stopping an instance. You may only act on descendant instances you created."
        );
        assert_eq!(
            msg(&mut b, open_cmd(&root), Some(&child)),
            "Cannot perform this action on ancestors or unrelated instances: opening an instance. You may only act on descendant instances you created."
        );
        assert_eq!(
            msg(&mut b, Command::Delete {
                target: root.clone(),
                force: true,
                recursive: true,
                keep_data: false,
            }, Some(&child)),
            "Cannot perform this action on ancestors or unrelated instances: deleting an instance. You may only act on descendant instances you created."
        );
        assert_eq!(
            msg(&mut b, Command::Install {
                target: root.clone(),
                version: "0.3.0-rc.4".into(),
                timeout_secs: 60,
            }, Some(&child)),
            "Cannot perform this action on ancestors or unrelated instances: installing a version. You may only act on descendant instances you created."
        );
        // settings_set 行为保持不变：有效非全局 caller（在写授权路径下）可修改设置，
        // 不按后代范围限制（校验仅要求 caller 存在）。
        let ok = execute(
            Command::SettingsSet { key: "theme".into(), value: "dark".into() },
            &mut b,
            Some(&child),
        )
        .unwrap();
        assert_eq!(ok["value"], "dark");
        assert_eq!(b.settings.theme, settings::ThemeMode::Dark);

        // 中文模板保持原语义与清晰度。
        crate::i18n::set(crate::i18n::Lang::Zh);
        assert_eq!(
            msg(&mut b, start_cmd(&child), Some(&child)),
            "不能对自己执行启动操作（只能操作自己创建的后代实例）"
        );
        assert_eq!(
            msg(&mut b, update_name(&root, "x", None), Some("inst999")),
            "调用者实例不存在（inst999）：不能执行修改操作"
        );
    }
}
