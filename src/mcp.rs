//! MCP stdio 适配器（0.5.0 M2）。
//!
//! 启动：`DSH_Launch_Console.exe mcp [--allow-write]`
//! - 宿主以程序绝对路径 + 独立参数 `mcp` 启动，直接通过 stdin/stdout 管道通信；
//! - 在 GUI 互斥体、托盘、窗口、CLI 打印/退出分支之前分流（见 `main.rs`）；
//! - stdout 只输出 UTF-8 单行 JSON-RPC 协议消息（由 rmcp SDK 负责分帧与版本协商）；
//!   诊断只走 stderr，且同样脱敏。
//!
//! 授权模型（参数不能自授权）：
//! - 身份 `caller` 只来自可信启动环境 `DSH_LAUNCH_CONSOLE_INSTANCE`，工具参数里
//!   没有 caller/凭据/通道路径字段；未设置时视为“身份未知”。
//! - 只读非敏感工具：`status`、`instance_list`、`instance_show`、`instance_wait`、
//!   `settings_get`，任何启动形态都可用（返回值按工具白名单只留非敏感字段并脱敏，
//!   不返回本机目录、凭据等敏感信息）。
//! - 写/副作用工具：`instance_create`、`instance_update`、`instance_install`、
//!   `instance_delete`、`instance_start`、`instance_stop`、`instance_open`、`settings_set`，
//!   必须由宿主在启动时显式加 `--allow-write`；否则业务码 4 拒绝。
//! - 全局实例的 MCP 模式固定为允许写入并自动注册，且是所有非全局实例的母实例：
//!   作为调用者时（identity=global）可创建并管理任意非全局实例（update/install/delete/
//!   start/stop/open 等，不论其 `parent_id`），但不能操作全局实例自身。
//! - 非全局 caller 不会被放宽：`caller` 原样传给共享控制核心（update/install/delete/
//!   start/stop/open 只能操作自己 `parent_id` 链上的后代，由 `control::execute` 最终校验）；
//!   只读查看/等待（status/list/show/wait/settings_get）不受后代范围限制。无调用者身份、
//!   仅以 `mcp --allow-write` 启动的第三方宿主对应用户级操作，不受后代范围限制。
//! - `caller` 存在但在当前设置里已失效时，写工具分派前直接以业务码 4 拒绝
//!   （有效性判定在共享控制层 `control::caller_exists`，适配层不直接读写设置）。
//! - 托管注册（bundle 显式设置 `DSH_LAUNCH_CONSOLE_MANAGED`）额外要求身份存在：
//!   即使宿主以 `mcp --allow-write` 启动，缺少 `DSH_LAUNCH_CONSOLE_INSTANCE` 时写工具
//!   同样以业务码 4 拒绝（“托管身份丢失或失效拒写”）；手动 `mcp --allow-write` 的
//!   既有行为保持不变。
//!
//! 执行：强类型构造 [`Invocation`]，复用 `control::dispatch` / `control::wait_if_needed`
//! 与 `Command`/`Backend`/`execute`，不拼 argv、不复制业务规则。阻塞调用进有界
//! 线程池（并发闸门 4）；写操作串行，等待在写锁之外进行。

use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResult, Implementation, ServerCapabilities, ServerConfig};
use rmcp::service::{MaybeSendFuture, NotificationContext, RoleServer};
use rmcp::{tool, tool_handler, tool_router, ErrorData, ServerHandler, ServiceExt};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{json, Value};

use dsh_launch_console::config;
use dsh_launch_console::control::{self, Command, CtlError, Invocation};
use dsh_launch_console::integration;
use dsh_launch_console::settings::{DshInstallState, McpMode};

/// 阻塞工具调用的并发上限（有界线程池：tokio blocking 池 + 这个闸门）。
const MAX_CONCURRENT_TOOL_CALLS: usize = 4;

/// MCP 服务实现：携带启动时确定的授权状态与身份（不缓存设置）。
struct LauncherMcp {
    allow_write: bool,
    caller: Option<String>,
    /// 由托管注册的 bundle 显式设置（`DSH_LAUNCH_CONSOLE_MANAGED`）；无身份时拒绝写入。
    managed_id: Option<String>,
    /// M5.3：MCP 服务进程启动时间（秒），用于判定回执是否来自修复前的旧进程。
    proof_started_at: u64,
    /// 写操作串行锁（只包住短操作 dispatch；状态等待在锁外）。
    write_lock: Arc<Mutex<()>>,
    gate: Arc<tokio::sync::Semaphore>,
}

impl Clone for LauncherMcp {
    fn clone(&self) -> Self {
        Self {
            allow_write: self.allow_write,
            caller: self.caller.clone(),
            managed_id: self.managed_id.clone(),
            proof_started_at: self.proof_started_at,
            write_lock: self.write_lock.clone(),
            gate: self.gate.clone(),
        }
    }
}

impl LauncherMcp {
    fn new(allow_write: bool, caller: Option<String>, managed_id: Option<String>) -> Self {
        Self {
            allow_write,
            caller,
            managed_id,
            proof_started_at: unix_now(),
            write_lock: Arc::new(Mutex::new(())),
            gate: Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_TOOL_CALLS)),
        }
    }

    /// 写授权检查（纯函数，便于单测）：返回拒绝原因时直接以业务码 4 回复。
    fn write_authorization_error(&self, is_write: bool) -> Option<CtlError> {
        if !is_write {
            return None;
        }
        if !self.allow_write {
            return Some(CtlError::new(
                control::EXIT_CONFLICT,
                "未授权写入：需要宿主以 `mcp --allow-write` 启动",
            ));
        }
        if self.managed_id.is_some() && self.caller.is_none() {
            return Some(CtlError::new(
                control::EXIT_CONFLICT,
                "托管注册缺少实例身份（DSH_LAUNCH_CONSOLE_INSTANCE）：拒绝写入",
            ));
        }
        if let Some(caller) = &self.caller {
            // 每次写请求重新判定；共享控制层负责读取设置并沿用现有身份判定。
            if !control::caller_exists(caller) {
                return Some(CtlError::new(
                    control::EXIT_CONFLICT,
                    format!("调用者实例不存在或已失效（{}）：拒绝写入", caller),
                ));
            }
        }
        None
    }

    /// 统一的工具执行：授权检查 → 有界并发 → 共享控制核心路由/等待 → 白名单 + 脱敏封装。
    async fn run_invocation(&self, tool: &'static str, inv: Invocation) -> CallToolResult {
        let is_write = is_write_command(&inv.command);

        // 1) 写授权：先看宿主是否显式允许写入，再校验托管身份与 caller 是否仍然有效。
        if is_write {
            if let Some(error) = self.write_authorization_error(true) {
                return business_error(error);
            }
        }

        // 2) 有界并发闸门；阻塞逻辑放进 blocking 线程池，不堵 async 线程。
        let permit = match self.gate.clone().acquire_owned().await {
            Ok(p) => p,
            Err(_) => {
                return business_error(CtlError::new(
                    control::EXIT_CONFLICT,
                    "工具并发闸门已关闭",
                ))
            }
        };
        let caller = self.caller.clone();
        let write_lock = self.write_lock.clone();
        let joined = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let caller_ref = caller.as_deref();
            let result = if is_write {
                // 写入串行：锁只包住短操作 dispatch，不包住后续等待。
                let _guard = write_lock.lock().unwrap_or_else(|e| e.into_inner());
                control::dispatch(&inv, caller_ref)
            } else {
                control::dispatch(&inv, caller_ref)
            };
            // 等待（start/stop/wait 的轮询）在写锁之外进行。
            control::wait_if_needed(&inv, caller_ref, result)
        })
        .await;

        match joined {
            Ok(result) => outcome_to_result(tool, result),
            Err(e) => business_error(CtlError::new(
                control::EXIT_CONFLICT,
                format!("内部任务执行失败：{}", e),
            )),
        }
    }

    /// 记录只读 status 成功调用的事实（是否构成宿主连接证明由维护检查判定）。
    fn record_status_proof(&self) {
        if let (Some(caller), Some(registration_id)) = (&self.caller, &self.managed_id) {
            integration::record_mcp_status_success(caller, registration_id, self.proof_started_at);
        }
    }
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// 写/副作用工具：需要启动时显式 `--allow-write`。
fn is_write_command(cmd: &Command) -> bool {
    matches!(
        cmd,
        Command::Create { .. }
            | Command::Update { .. }
            | Command::Delete { .. }
            | Command::Start { .. }
            | Command::Stop { .. }
            | Command::Open { .. }
            | Command::SettingsSet { .. }
            | Command::Install { .. }
    )
}

fn inv(command: Command, wait: bool, timeout_secs: u64) -> Invocation {
    Invocation { command, json: false, wait, timeout_secs }
}

// ------------------------------------------------------------------ 参数模型
//
// 扁平 object、拒绝额外字段及显式 null：所有 struct 都带 `deny_unknown_fields`；
// 可选字段用 `de_opt_non_null` —— 缺省为 None，出现 null 时按反序列化失败处理
// （由 rmcp 作为协议层 invalid params 返回，区别于业务码）。

fn de_opt_non_null<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct EmptyParams {}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ListParams {
    #[serde(default)]
    tree: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct TargetParams {
    target: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct CreateParams {
    name: String,
    #[serde(default, deserialize_with = "de_opt_non_null")]
    port: Option<u16>,
    #[serde(default, deserialize_with = "de_opt_non_null")]
    profile: Option<String>,
    #[serde(default, deserialize_with = "de_opt_non_null")]
    home: Option<String>,
    #[serde(default, deserialize_with = "de_opt_non_null")]
    own_home: Option<bool>,
    #[serde(default, deserialize_with = "de_opt_non_null")]
    parent: Option<String>,
    #[serde(default)]
    ephemeral: bool,
    #[serde(default, deserialize_with = "de_opt_non_null")]
    ttl: Option<String>,
    /// 实例的 MCP 模式：off（默认）/ read_only / write。
    #[serde(default, deserialize_with = "de_opt_non_null")]
    mcp: Option<McpMode>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct InstallParams {
    /// 目标子实例（id 或名字）。带调用者身份时：全局调用者可操作任意非全局实例，
    /// 非全局调用者只能操作自己的后代。
    target: String,
    /// 要安装的具体非空 DSH 版本号。
    dsh_version: String,
    /// 可选超时（沿用 30s / 30m / 1h / 秒数，默认 600s）。同步等待安装完成。
    #[serde(default, deserialize_with = "de_opt_non_null")]
    timeout: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct UpdateParams {
    target: String,
    #[serde(default, deserialize_with = "de_opt_non_null")]
    name: Option<String>,
    #[serde(default, deserialize_with = "de_opt_non_null")]
    port: Option<u16>,
    #[serde(default, deserialize_with = "de_opt_non_null")]
    profile: Option<String>,
    #[serde(default, deserialize_with = "de_opt_non_null")]
    dsh_version: Option<String>,
    #[serde(default, deserialize_with = "de_opt_non_null")]
    home: Option<String>,
    #[serde(default, deserialize_with = "de_opt_non_null")]
    own_home: Option<bool>,
    /// 实例的 MCP 模式：off / read_only / write；全局实例固定为 write
    /// （传 off / read_only 返回业务码 4）。
    #[serde(default, deserialize_with = "de_opt_non_null")]
    mcp: Option<McpMode>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct DeleteParams {
    target: String,
    #[serde(default)]
    force: bool,
    #[serde(default)]
    recursive: bool,
    #[serde(default)]
    keep_data: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct StartParams {
    target: String,
    #[serde(default)]
    no_wait: bool,
    #[serde(default)]
    no_browser: bool,
    #[serde(default, deserialize_with = "de_opt_non_null")]
    timeout: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct StopParams {
    target: String,
    #[serde(default)]
    no_wait: bool,
}

#[derive(Debug, Clone, Copy, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
enum WaitState {
    Running,
    Stopped,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct WaitParams {
    target: String,
    #[serde(default, deserialize_with = "de_opt_non_null")]
    state: Option<WaitState>,
    #[serde(default, deserialize_with = "de_opt_non_null")]
    timeout: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SettingsSetParams {
    key: String,
    value: String,
}

// ------------------------------------------------------------------ 工具表（13 项）

#[tool_router]
impl LauncherMcp {
    #[tool(name = "status", description = "获取启动器状态与实例计数。", annotations(read_only_hint = true))]
    async fn status(
        &self,
        Parameters(_): Parameters<EmptyParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let result = self.run_invocation("status", inv(Command::Status, false, 60)).await;
        if result.is_error != Some(true) {
            self.record_status_proof();
        }
        Ok(result)
    }

    #[tool(name = "instance_list", description = "列出实例，可按父子关系显示（只读，不受后代范围限制）。", annotations(read_only_hint = true))]
    async fn instance_list(
        &self,
        Parameters(p): Parameters<ListParams>,
    ) -> Result<CallToolResult, ErrorData> {
        Ok(self.run_invocation("instance_list", inv(Command::List { tree: p.tree }, false, 60)).await)
    }

    #[tool(name = "instance_show", description = "查看指定实例配置与状态（只读，不受后代范围限制）。", annotations(read_only_hint = true))]
    async fn instance_show(
        &self,
        Parameters(p): Parameters<TargetParams>,
    ) -> Result<CallToolResult, ErrorData> {
        Ok(self.run_invocation("instance_show", inv(Command::Show { target: p.target }, false, 60)).await)
    }

    #[tool(name = "instance_create", description = "创建实例并返回新 ID。新实例默认未安装任何 DSH（不下载、不回落全局）；需要时随后调用 instance_install。带调用者身份时新实例挂在该调用者下；全局实例是所有非全局实例的母实例。旧参数 dsh_version 已移除。")]
    async fn instance_create(
        &self,
        Parameters(p): Parameters<CreateParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let ttl_secs = match &p.ttl {
            Some(s) => match control::parse_duration(s) {
                Ok(v) => Some(v),
                Err(e) => return Ok(business_error(e)),
            },
            None => None,
        };
        let cmd = Command::Create {
            name: p.name,
            port: p.port,
            profile: p.profile,
            version: None,
            // MCP 创建固定为显式「不安装」：不套推荐版本、不使用全局安装。
            install: Some(DshInstallState::None),
            home: p.home,
            own_home: p.own_home,
            parent: p.parent,
            ephemeral: p.ephemeral,
            ttl_secs,
            mcp: p.mcp,
        };
        Ok(self.run_invocation("instance_create", inv(cmd, false, 60)).await)
    }

    #[tool(name = "instance_install", description = "为指定子实例的自有目录安装具体 DSH 版本并选定它，随后可用 instance_start 启动。需写授权；全局实例调用者可操作任意非全局实例，非全局调用者仅可操作自己的后代；无调用者身份的第三方宿主 --allow-write 为用户级操作。同步等待并支持 timeout（默认 600s）；同版本幂等，超时业务码 6 并清理，可重试。")]
    async fn instance_install(
        &self,
        Parameters(p): Parameters<InstallParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let timeout_secs = match &p.timeout {
            Some(s) => match control::parse_duration(s) {
                Ok(v) => v,
                Err(e) => return Ok(business_error(e)),
            },
            None => dsh_launch_console::dsh::DEFAULT_INSTALL_TIMEOUT_SECS,
        };
        let cmd = Command::Install {
            target: p.target,
            version: p.dsh_version,
            timeout_secs,
        };
        // 安装是同步完成整个流程（在线时由调用进程按锁执行后短控制同步），无需再轮询。
        Ok(self.run_invocation("instance_install", inv(cmd, false, timeout_secs)).await)
    }

    #[tool(name = "instance_update", description = "修改至少一项实例配置。全局实例调用者可修改任意非全局实例；非全局调用者仅可修改自己的后代。全局实例自身固定字段受保护。")]
    async fn instance_update(
        &self,
        Parameters(p): Parameters<UpdateParams>,
    ) -> Result<CallToolResult, ErrorData> {
        if let Err(e) = control::ensure_update_fields(
            &p.name,
            &p.port,
            &p.profile,
            &p.dsh_version,
            &p.home,
            &p.own_home,
            &p.mcp,
        ) {
            return Ok(business_error(e));
        }
        let cmd = Command::Update {
            target: p.target,
            name: p.name,
            port: p.port,
            profile: p.profile,
            version: p.dsh_version,
            home: p.home,
            own_home: p.own_home,
            mcp: p.mcp,
        };
        Ok(self.run_invocation("instance_update", inv(cmd, false, 60)).await)
    }

    #[tool(name = "instance_delete", description = "删除实例，默认会清理自管数据。全局实例调用者可删除任意非全局实例；非全局调用者仅可删除自己的后代；全局实例自身不可删除。", annotations(destructive_hint = true))]
    async fn instance_delete(
        &self,
        Parameters(p): Parameters<DeleteParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let cmd = Command::Delete {
            target: p.target,
            force: p.force,
            recursive: p.recursive,
            keep_data: p.keep_data,
        };
        Ok(self.run_invocation("instance_delete", inv(cmd, false, 60)).await)
    }

    #[tool(name = "instance_start", description = "启动实例并按选项等待就绪。需写授权；全局实例调用者可启动任意非全局实例，非全局调用者仅可启动自己的后代；无调用者身份的第三方宿主 --allow-write 为用户级操作。")]
    async fn instance_start(
        &self,
        Parameters(p): Parameters<StartParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let timeout_secs = match &p.timeout {
            Some(s) => match control::parse_duration(s) {
                Ok(v) => v,
                Err(e) => return Ok(business_error(e)),
            },
            None => 60,
        };
        let wait = !p.no_wait;
        let cmd = Command::Start {
            target: p.target,
            no_wait: p.no_wait,
            no_browser: p.no_browser,
            timeout_secs: Some(timeout_secs),
        };
        Ok(self.run_invocation("instance_start", inv(cmd, wait, timeout_secs)).await)
    }

    #[tool(name = "instance_stop", description = "停止实例，可不等待。需写授权；全局实例调用者可停止任意非全局实例，非全局调用者仅可停止自己的后代；无调用者身份的第三方宿主 --allow-write 为用户级操作。")]
    async fn instance_stop(
        &self,
        Parameters(p): Parameters<StopParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let wait = !p.no_wait;
        let cmd = Command::Stop { target: p.target, no_wait: p.no_wait };
        Ok(self.run_invocation("instance_stop", inv(cmd, wait, 60)).await)
    }

    #[tool(name = "instance_open", description = "在本机默认浏览器打开实例。需写授权；全局实例调用者可打开任意非全局实例，非全局调用者仅可打开自己的后代；无调用者身份的第三方宿主 --allow-write 为用户级操作。", annotations(open_world_hint = true))]
    async fn instance_open(
        &self,
        Parameters(p): Parameters<TargetParams>,
    ) -> Result<CallToolResult, ErrorData> {
        Ok(self.run_invocation("instance_open", inv(Command::Open { target: p.target }, false, 60)).await)
    }

    #[tool(name = "instance_wait", description = "等待运行或停止（只读观察，不受后代范围限制，对所有存在实例可用）。", annotations(read_only_hint = true))]
    async fn instance_wait(
        &self,
        Parameters(p): Parameters<WaitParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let timeout_secs = match &p.timeout {
            Some(s) => match control::parse_duration(s) {
                Ok(v) => v,
                Err(e) => return Ok(business_error(e)),
            },
            None => 60,
        };
        let state = match p.state.unwrap_or(WaitState::Running) {
            WaitState::Running => "running",
            WaitState::Stopped => "stopped",
        };
        let cmd = Command::Wait { target: p.target, state: state.to_string() };
        Ok(self.run_invocation("instance_wait", inv(cmd, true, timeout_secs)).await)
    }

    #[tool(name = "settings_get", description = "读取启动器设置（只读，不受后代范围限制）。", annotations(read_only_hint = true))]
    async fn settings_get(
        &self,
        Parameters(_): Parameters<EmptyParams>,
    ) -> Result<CallToolResult, ErrorData> {
        Ok(self.run_invocation("settings_get", inv(Command::SettingsGet, false, 60)).await)
    }

    #[tool(name = "settings_set", description = "更新一项允许的设置。")]
    async fn settings_set(
        &self,
        Parameters(p): Parameters<SettingsSetParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let cmd = Command::SettingsSet { key: p.key, value: p.value };
        Ok(self.run_invocation("settings_set", inv(cmd, false, 60)).await)
    }
}

#[tool_handler(name = "dsh-launch-console", instructions = "本机 DSH Launch Console 控制工具（13 个工具）。只读工具（status/instance_list/instance_show/instance_wait/settings_get）始终可用且不受后代范围限制；写工具（instance_create/instance_update/instance_install/instance_delete/instance_start/instance_stop/instance_open/settings_set）需宿主以 `mcp --allow-write` 显式授权。全局实例的 MCP 模式固定为允许写入并自动注册，且是所有非全局实例的母实例：带调用实例身份时，全局调用者（identity=global）可创建并管理任意非全局实例（安装、修改、启动、停止、打开、删除，不论 parent_id），但不能操作全局实例自身（不可修改、删除、启停、打开自己）。非全局调用者只能创建并管理自己 parent_id 链上的后代；start/stop/open/update/install/delete 对自身、祖先、无关实例或 global 目标一律拒绝，身份失效拒写。无调用者身份的第三方宿主在 --allow-write 下为用户级操作。instance_create 默认创建未安装 DSH 的子实例（不回落全局）；需要时用 instance_install 指定版本安装。身份只来自启动环境，不能由工具参数指定；返回内容不含凭据。")]
impl ServerHandler for LauncherMcp {
    fn get_info(&self) -> ServerConfig {
        const INSTRUCTIONS: &str = "本机 DSH Launch Console 控制工具（13 个工具）。只读工具（status/instance_list/instance_show/instance_wait/settings_get）始终可用且不受后代范围限制；写工具（instance_create/instance_update/instance_install/instance_delete/instance_start/instance_stop/instance_open/settings_set）需宿主以 `mcp --allow-write` 显式授权。全局实例的 MCP 模式固定为允许写入并自动注册，且是所有非全局实例的母实例：带调用实例身份时，全局调用者（identity=global）可创建并管理任意非全局实例（安装、修改、启动、停止、打开、删除，不论 parent_id），但不能操作全局实例自身（不可修改、删除、启停、打开自己）。非全局调用者只能创建并管理自己 parent_id 链上的后代；start/stop/open/update/install/delete 对自身、祖先、无关实例或 global 目标一律拒绝，身份失效拒写。无调用者身份的第三方宿主在 --allow-write 下为用户级操作。instance_create 默认创建未安装 DSH 的子实例（不回落全局）；需要时用 instance_install 指定版本安装。身份只来自启动环境，不能由工具参数指定；返回内容不含凭据。";
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new(
                "dsh-launch-console",
                env!("CARGO_PKG_VERSION"),
            ))
            .with_instructions(INSTRUCTIONS)
    }

    fn on_initialized(
        &self,
        context: NotificationContext<RoleServer>,
    ) -> impl std::future::Future<Output = ()> + MaybeSendFuture + '_ {
        if let (Some(caller), Some(registration_id)) = (&self.caller, &self.managed_id) {
            let (name, version) = match context.peer.peer_info() {
                Some(peer) => (
                    Some(peer.client_info.name.clone()),
                    Some(peer.client_info.version.clone()),
                ),
                None => (None, None),
            };
            integration::record_mcp_handshake(
                caller,
                registration_id,
                self.proof_started_at,
                name.as_deref(),
                version.as_deref(),
            );
        }
        std::future::ready(())
    }
}

// ------------------------------------------------------------------ 结果信封与脱敏

/// 成功：`{ok:true,data:…}`；`structuredContent` 与 `content` 文本是同一个脱敏 JSON。
/// 输出先按工具白名单收敛字段，再递归脱敏（凭据与含认证参数的 URL 都不返回）。
fn outcome_to_result(tool: &str, result: Result<Value, CtlError>) -> CallToolResult {
    match result {
        Ok(data) => {
            let projected = project_result(tool, &data);
            let envelope = json!({ "ok": true, "data": redact_value(&projected) });
            CallToolResult::structured(envelope)
        }
        Err(e) => business_error(e),
    }
}

// ------------------------------------------------------------------ 逐工具输出白名单

/// 实例条目允许返回给模型的字段（不含 `home` 本机目录与 `token` 凭据）。
/// `children`（tree 模式）由 [`project_instance`] 递归处理。
const INSTANCE_FIELDS: &[&str] = &[
    "id",
    "name",
    "port",
    "profile",
    "version",
    "dsh_install",
    "dsh_installed",
    "mcp",
    "legacy_shared",
    "own_home",
    "parent_id",
    "parent_name",
    "ephemeral",
    "created_at",
    "ttl_secs",
    "running",
    "state",
    "url",
];

fn pick(data: &Value, keys: &[&str]) -> Value {
    let mut out = serde_json::Map::new();
    if let Some(obj) = data.as_object() {
        for k in keys {
            if let Some(v) = obj.get(*k) {
                out.insert((*k).to_string(), v.clone());
            }
        }
    }
    Value::Object(out)
}

fn project_instance(v: &Value) -> Value {
    let mut out = pick(v, INSTANCE_FIELDS);
    if let Some(r) = v.get("mcp_result") {
        if let Some(obj) = out.as_object_mut() {
            obj.insert(
                "mcp_result".to_string(),
                pick(
                    r,
                    &[
                        "code",
                        "ok",
                        "changed",
                        "timed_out",
                        "profile",
                        "authorization_mode",
                        "message",
                    ],
                ),
            );
        }
    }
    if let Some(r) = v.get("install_result") {
        if let Some(obj) = out.as_object_mut() {
            obj.insert(
                "install_result".to_string(),
                pick(
                    r,
                    &["ok", "version", "already_installed", "changed", "message"],
                ),
            );
        }
    }
    if let Some(children) = v.get("children").and_then(|c| c.as_array()) {
        if let Some(obj) = out.as_object_mut() {
            obj.insert(
                "children".to_string(),
                Value::Array(children.iter().map(project_instance).collect()),
            );
        }
    }
    out
}

/// MCP 逐工具输出白名单：只保留非敏感字段，不返回本机目录、凭据等敏感信息。
fn project_result(tool: &str, data: &Value) -> Value {
    match tool {
        "status" => pick(
            data,
            &[
                "launcher",
                "version",
                "instances",
                "running",
                "url",
                "profile",
                "language",
                "theme",
            ],
        ),
        "instance_list" => {
            let items: Vec<Value> = data
                .get("instances")
                .and_then(|x| x.as_array())
                .map(|a| a.iter().map(project_instance).collect())
                .unwrap_or_default();
            json!({ "instances": items })
        }
        "instance_show" | "instance_create" | "instance_update" | "instance_install"
        | "instance_start" | "instance_stop" => project_instance(data),
        "instance_delete" => pick(
            data,
            &[
                "deleted",
                "managed_dir_removed",
                "managed_dir_kept",
                "custom_home_kept",
            ],
        ),
        "instance_open" => pick(data, &["id", "url"]),
        "instance_wait" => pick(data, &["id", "state", "wanted"]),
        "settings_get" => pick(
            data,
            &[
                "url",
                "profile",
                "language",
                "theme",
                "close_action",
                "auto_open_browser",
            ],
        ),
        "settings_set" => pick(data, &["key", "value"]),
        _ => data.clone(),
    }
}

/// 业务错误：`isError=true`，`{ok:false,error:{code,message}}`。
fn business_error(e: CtlError) -> CallToolResult {
    let envelope = json!({
        "ok": false,
        "error": { "code": e.code, "message": redact_string(&e.message) }
    });
    CallToolResult::structured_error(envelope)
}

/// 认证相关字段名（大小写不敏感；递归移除，含嵌套）。
fn is_sensitive_key(k: &str) -> bool {
    let l = k.to_ascii_lowercase();
    matches!(
        l.as_str(),
        "auth"
            | "authorization"
            | "apikey"
            | "api_key"
            | "cookie"
            | "set-cookie"
            | "password"
            | "passwd"
            | "credential"
            | "credentials"
            | "session"
    ) || l.contains("token")
        || l.contains("secret")
}

/// URL 查询参数 / fragment 参数名是否属于认证类。
fn is_sensitive_param(name: &str) -> bool {
    let l = name.to_ascii_lowercase();
    if l.is_empty() {
        return false;
    }
    matches!(
        l.as_str(),
        "auth"
            | "authorization"
            | "key"
            | "api_key"
            | "apikey"
            | "code"
            | "sig"
            | "signature"
            | "session"
            | "password"
            | "passwd"
            | "credential"
            | "credentials"
    ) || l.contains("token")
        || l.contains("secret")
        || l.contains("cookie")
}

/// 递归脱敏：移除认证字段；字符串里含认证参数/用户信息的 URL 整体替换掉。
fn redact_value(v: &Value) -> Value {
    match v {
        Value::Object(map) => {
            let mut out = serde_json::Map::new();
            for (k, val) in map {
                if is_sensitive_key(k) {
                    continue;
                }
                out.insert(k.clone(), redact_value(val));
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(arr.iter().map(redact_value).collect()),
        Value::String(s) => Value::String(redact_string(s)),
        other => other.clone(),
    }
}

fn redact_string(s: &str) -> String {
    let urls = redact_urls(s);
    redact_kv(&urls)
}

/// 找出字符串里的 http(s) URL；带认证参数/用户信息的整体替换为 `[redacted-url]`。
fn redact_urls(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    loop {
        let http = rest.find("http://");
        let https = rest.find("https://");
        let pos = match (http, https) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
        let Some(pos) = pos else {
            out.push_str(rest);
            break;
        };
        out.push_str(&rest[..pos]);
        let after = &rest[pos..];
        let end = after
            .char_indices()
            .find(|(_, c)| {
                c.is_whitespace()
                    || matches!(c, '"' | '\'' | ')' | ']' | '}' | ',' | '<' | '>' | '`')
            })
            .map(|(i, _)| i)
            .unwrap_or(after.len());
        let url = &after[..end];
        if url_has_auth(url) {
            out.push_str("[redacted-url]");
        } else {
            out.push_str(url);
        }
        rest = &after[end..];
    }
    out
}

fn url_has_auth(u: &str) -> bool {
    let Some((_, rest)) = u.split_once("://") else {
        return false;
    };
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    if rest[..authority_end].contains('@') {
        return true;
    }
    if let Some(qi) = rest.find('?') {
        let q = rest[qi + 1..].split('#').next().unwrap_or("");
        if q.split('&')
            .any(|p| is_sensitive_param(p.split('=').next().unwrap_or("")))
        {
            return true;
        }
    }
    if let Some(fi) = rest.find('#') {
        let f = &rest[fi + 1..];
        if f.split('&')
            .any(|p| is_sensitive_param(p.split('=').next().unwrap_or("")))
        {
            return true;
        }
    }
    false
}

/// 兜底：把任意文本里残留的 `敏感名=值` 参数替换为 `敏感名=[redacted]`。
fn redact_kv(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut i = 0usize;
    while i < s.len() {
        let boundary = i == 0 || {
            let prev = s[..i].chars().next_back().unwrap_or(' ');
            prev.is_whitespace() || matches!(prev, '?' | '&' | ';' | '(' | '"' | '\'' | '[' | '{')
        };
        if boundary {
            let rest = &s[i..];
            let name_end = rest
                .char_indices()
                .take_while(|(_, c)| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
                .map(|(j, c)| j + c.len_utf8())
                .last()
                .unwrap_or(0);
            if name_end > 0 && rest[name_end..].starts_with('=') {
                let name = &rest[..name_end];
                if is_sensitive_param(name) {
                    out.push_str(name);
                    out.push_str("=[redacted]");
                    let val_start = i + name_end + 1;
                    let val_len = s[val_start..]
                        .char_indices()
                        .find(|(_, c)| {
                            c.is_whitespace()
                                || matches!(c, '&' | ';' | '"' | '\'' | ')' | '}' | ']')
                        })
                        .map(|(j, _)| j)
                        .unwrap_or(s.len() - val_start);
                    i = val_start + val_len;
                    continue;
                }
            }
        }
        let ch = s[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

// ------------------------------------------------------------------ stdio 入口

/// `mcp` 子命令入口：解析参数，启动 rmcp stdio 服务，结束后有界退出。
pub fn run(args: &[String]) -> i32 {
    let mut allow_write = false;
    for a in args {
        match a.as_str() {
            "--allow-write" => allow_write = true,
            other => {
                eprintln!(
                    "未知 mcp 参数：{}（用法：mcp [--allow-write]）",
                    redact_string(other)
                );
                return control::EXIT_USAGE;
            }
        }
    }

    let rt = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .max_blocking_threads(8)
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("启动 MCP 运行时失败：{}", redact_string(&e.to_string()));
            return 1;
        }
    };
    let code = rt.block_on(serve(allow_write));
    // 有界退出：tokio 的 stdin 阻塞读无法取消，不能让运行时 shutdown 去等它。
    // 服务已因 EOF/关闭结束时显式结束进程（stdout 每行协议消息已 Flush）。
    std::process::exit(code);
}

async fn serve(allow_write: bool) -> i32 {
    // MCP 进程按设置中的界面语言本地化 tr!/trf! 消息（含 install_result.message 与业务错误）。
    dsh_launch_console::i18n::set(
        dsh_launch_console::settings::Settings::load_language(),
    );
    let caller = config::env_nonempty("DSH_LAUNCH_CONSOLE_INSTANCE")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let managed_id = config::env_nonempty("DSH_LAUNCH_CONSOLE_MANAGED")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let server = LauncherMcp::new(allow_write, caller, managed_id);
    match server.serve(rmcp::transport::stdio()).await {
        Ok(service) => match service.waiting().await {
            Ok(_) => 0,
            Err(e) => {
                eprintln!("MCP 服务异常结束：{}", redact_string(&e.to_string()));
                1
            }
        },
        Err(e) => {
            eprintln!("MCP 初始化失败：{}", redact_string(&e.to_string()));
            1
        }
    }
}

// 保留给单元/未来使用的超时常量，避免 dead_code 警告。
#[allow(dead_code)]
const _DEFAULT_WAIT: Duration = Duration::from_secs(60);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_auth_fields_recursively_but_keeps_settings_key() {
        let v = json!({
            "id": "inst2",
            "token": "secret-token-value",
            "nested": {
                "access_token": "x",
                "inner": [{"secret": "s", "ok": 1}],
                "keep": true
            },
            "url": "http://127.0.0.1:3199/?token=abc&x=1",
            "plain": "http://127.0.0.1:3199/status",
            "key": "theme",
            "value": "dark",
            "message": "失败 token=abc123 请重试"
        });
        let out = redact_value(&v);
        let s = out.to_string();
        assert!(!s.contains("secret-token-value"));
        assert!(!s.contains("access_token"));
        assert!(!s.contains("\"token\""));
        assert!(!s.contains("token=abc"));
        assert!(!s.contains("abc123"));
        assert_eq!(out["key"], "theme");
        assert_eq!(out["value"], "dark");
        assert_eq!(out["plain"], "http://127.0.0.1:3199/status");
        assert_eq!(out["nested"]["keep"], true);
        assert_eq!(out["nested"]["inner"][0]["ok"], 1);
        assert!(out["url"].as_str().unwrap().contains("[redacted-url]"));
    }

    #[test]
    fn url_userinfo_is_redacted_and_plain_url_kept() {
        let out = redact_string("连接 http://user:pass@127.0.0.1:3080/ 失败");
        assert!(out.contains("[redacted-url]"));
        assert!(!out.contains("user:pass"));
        let ok = redact_string("连接 http://127.0.0.1:3080/ 失败");
        assert!(ok.contains("http://127.0.0.1:3080/"));
    }

    #[test]
    fn params_reject_unknown_fields_and_null_but_allow_omitted() {
        let ok: ListParams = serde_json::from_str("{}").unwrap();
        assert!(!ok.tree);
        let ok2: ListParams = serde_json::from_str(r#"{"tree":true}"#).unwrap();
        assert!(ok2.tree);
        assert!(serde_json::from_str::<ListParams>(r#"{"tree":null}"#).is_err());
        assert!(serde_json::from_str::<ListParams>(r#"{"bogus":1}"#).is_err());
        let u: UpdateParams = serde_json::from_str(r#"{"target":"x"}"#).unwrap();
        assert!(u.name.is_none() && u.port.is_none());
        assert!(serde_json::from_str::<UpdateParams>(r#"{"target":"x","profile":null}"#).is_err());
        let c: CreateParams = serde_json::from_str(r#"{"name":"a"}"#).unwrap();
        assert_eq!(c.name, "a");
        // 旧 dsh_version 已从 MCP create schema 移除：传入按协议参数错误（反序列化失败）。
        assert!(serde_json::from_str::<CreateParams>(
            r#"{"name":"a","dsh_version":"0.3.0"}"#
        )
        .is_err());
        let i: InstallParams =
            serde_json::from_str(r#"{"target":"x","dsh_version":"0.3.0"}"#).unwrap();
        assert_eq!(i.target, "x");
        assert_eq!(i.dsh_version, "0.3.0");
        assert!(serde_json::from_str::<InstallParams>(r#"{"target":"x"}"#).is_err());
        assert!(serde_json::from_str::<InstallParams>(
            r#"{"target":"x","dsh_version":"0.3.0","timeout":null}"#
        )
        .is_err());
        assert!(serde_json::from_str::<WaitParams>(r#"{"target":"x","state":"bogus"}"#).is_err());
    }

    #[test]
    fn envelope_shapes_match_contract() {
        let err = business_error(CtlError::new(control::EXIT_CONFLICT, "未授权 token=abc"));
        assert_eq!(err.is_error, Some(true));
        let sc = err.structured_content.clone().unwrap();
        assert_eq!(sc["ok"], false);
        assert_eq!(sc["error"]["code"], 4);
        assert!(!sc.to_string().contains("abc"));
        assert_eq!(err.content[0].as_text().map(|t| t.text.clone()), Some(sc.to_string()));

        let good = outcome_to_result(
            "instance_show",
            Ok(json!({"token": "t0k", "id": "i", "profile": "web", "home": "C:\\\\Users\\\\x"})),
        );
        assert_eq!(good.is_error, Some(false));
        let sc = good.structured_content.clone().unwrap();
        assert_eq!(sc["ok"], true);
        assert_eq!(sc["data"]["id"], "i");
        assert!(sc["data"].get("token").is_none());
        assert_eq!(good.content[0].as_text().map(|t| t.text.clone()), Some(sc.to_string()));
    }

    #[test]
    fn whitelists_drop_local_paths_and_keep_non_sensitive_fields() {
        // 实例详情：去掉 home 本机目录与 token；保留常用状态字段
        let shown = project_result(
            "instance_show",
            &json!({
                "id": "inst2",
                "name": "probe",
                "home": "C:\\Users\\someone\\.dsh\\instances\\inst2\\home",
                "token": "t0k",
                "profile": "web",
                "url": "http://127.0.0.1:3201",
                "children": [{"id": "inst3", "home": "C:\\secret", "state": "stopped"}]
            }),
        );
        assert!(shown.get("home").is_none());
        assert!(shown.get("token").is_none());
        assert_eq!(shown["id"], "inst2");
        assert_eq!(shown["profile"], "web");
        assert!(shown["children"][0].get("home").is_none());
        assert_eq!(shown["children"][0]["id"], "inst3");

        // 列表（tree）递归去掉 home，保留 children
        let listed = project_result(
            "instance_list",
            &json!({"instances": [{"id": "global", "home": "/x", "children": [{"id": "inst2", "home": "/y"}]}]}),
        );
        assert!(listed["instances"][0].get("home").is_none());
        assert!(listed["instances"][0]["children"][0].get("home").is_none());
        assert_eq!(listed["instances"][0]["children"][0]["id"], "inst2");

        // 删除结果不返回 custom_home 本机路径，只保留 kept 布尔
        let deleted = project_result(
            "instance_delete",
            &json!({"deleted": ["inst2"], "managed_dir_removed": true, "custom_home": "D:\\secret", "custom_home_kept": true}),
        );
        assert!(deleted.get("custom_home").is_none());
        assert_eq!(deleted["custom_home_kept"], true);
        assert_eq!(deleted["deleted"][0], "inst2");

        // status / settings_get 白名单完整保留约定字段
        let st = project_result(
            "status",
            &json!({"launcher": "stopped", "version": "0.5.0", "instances": 1, "running": 0, "url": "http://127.0.0.1:3199", "profile": "web", "language": "zh", "theme": "light", "secret": "x"}),
        );
        assert_eq!(st["version"], "0.5.0");
        assert!(st.get("secret").is_none());
        assert_eq!(st.as_object().unwrap().len(), 8);
    }

    #[test]
    fn managed_registration_requires_identity_for_writes() {
        // 手动 `mcp --allow-write`（非托管）仍按 M2 规则：宿主显式授权即可写。
        let manual = LauncherMcp::new(true, None, None);
        assert!(manual.write_authorization_error(true).is_none());

        // 托管注册 + 缺少 DSH_LAUNCH_CONSOLE_INSTANCE：写工具业务码 4 拒绝。
        let managed = LauncherMcp::new(true, None, Some("reg-test".into()));
        let err = managed
            .write_authorization_error(true)
            .expect("托管注册缺少身份时必须拒绝写入");
        assert_eq!(err.code, control::EXIT_CONFLICT);
        assert!(err.message.contains("托管注册"));
        assert!(err.message.contains("身份"));

        // 只读工具与只读模式不受影响；托管但未 --allow-write 仍是未授权写入。
        assert!(managed.write_authorization_error(false).is_none());
        let managed_read_only =
            LauncherMcp::new(false, Some("inst2".to_string()), Some("reg-test".into()));
        let err = managed_read_only.write_authorization_error(true).unwrap();
        assert_eq!(err.code, control::EXIT_CONFLICT);
        assert!(err.message.contains("未授权写入"));
    }

    #[test]
    fn tools_list_has_13_tools_and_install_schema_while_create_has_no_dsh_version() {
        let tools = LauncherMcp::tool_router().list_all();
        let names: std::collections::HashSet<String> =
            tools.iter().map(|t| t.name.to_string()).collect();
        for expected in [
            "status",
            "instance_list",
            "instance_show",
            "instance_create",
            "instance_update",
            "instance_install",
            "instance_delete",
            "instance_start",
            "instance_stop",
            "instance_open",
            "instance_wait",
            "settings_get",
            "settings_set",
        ] {
            assert!(names.contains(expected), "tools/list 缺少 {}", expected);
        }
        assert_eq!(tools.len(), 13, "tools/list 必须正好 13 个工具");

        let create = tools.iter().find(|t| t.name == "instance_create").unwrap();
        let cprops = create.input_schema["properties"].as_object().unwrap();
        assert!(cprops.contains_key("name"));
        assert!(!cprops.contains_key("dsh_version"), "MCP create 不再暴露 dsh_version");

        let install = tools.iter().find(|t| t.name == "instance_install").unwrap();
        let iprops = install.input_schema["properties"].as_object().unwrap();
        for k in ["target", "dsh_version", "timeout"] {
            assert!(iprops.contains_key(k), "instance_install 缺少参数 {}", k);
        }
        let required: Vec<&str> = install.input_schema["required"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        assert!(required.contains(&"target"));
        assert!(required.contains(&"dsh_version"));
        assert!(!required.contains(&"timeout"), "timeout 是可选参数");
        assert!(install.description.as_deref().unwrap_or("").contains("timeout"));
        assert!(is_write_command(&Command::Install {
            target: "x".into(),
            version: "1.2.3".into(),
            timeout_secs: 60
        }));
    }

    #[test]
    fn instructions_and_write_tools_describe_global_mother_semantics() {
        let server = LauncherMcp::new(true, Some("global".to_string()), None);
        let info = server.get_info();
        let instr = info.instructions.unwrap_or_default();
        for needle in [
            "只读工具（status/instance_list/instance_show/instance_wait/settings_get）始终可用且不受后代范围限制",
            "全局实例的 MCP 模式固定为允许写入并自动注册",
            "所有非全局实例的母实例",
            "全局调用者（identity=global）可创建并管理任意非全局实例",
            "但不能操作全局实例自身",
            "非全局调用者只能创建并管理自己 parent_id 链上的后代",
            "start/stop/open/update/install/delete 对自身、祖先、无关实例或 global 目标一律拒绝",
            "身份失效拒写",
        ] {
            assert!(instr.contains(needle), "MCP instructions 缺少要点 {needle}: {instr}");
        }
        assert!(
            !instr.contains("修改/安装/删除仅限自己的后代"),
            "旧的后代范围未覆盖 start/stop/open 的指令仍在: {instr}"
        );
        let tools = LauncherMcp::tool_router().list_all();
        for name in [
            "instance_create",
            "instance_update",
            "instance_delete",
            "instance_install",
            "instance_start",
            "instance_stop",
            "instance_open",
        ] {
            let tool = tools.iter().find(|t| t.name == name).unwrap();
            let desc = tool.description.as_deref().unwrap_or("");
            assert!(
                desc.contains("全局实例") && desc.contains("非全局"),
                "{name} 描述缺少全局/非全局权限说明: {desc}"
            );
        }
        let install = tools.iter().find(|t| t.name == "instance_install").unwrap();
        let desc = install.description.as_deref().unwrap_or("");
        assert!(desc.contains("全局实例调用者可操作任意非全局实例"), "{desc}");
        assert!(desc.contains("非全局调用者仅可操作自己的后代"), "{desc}");
        assert!(desc.contains("无调用者身份的第三方宿主"), "{desc}");
        assert!(desc.contains("用户级操作"), "{desc}");
        let wait = tools.iter().find(|t| t.name == "instance_wait").unwrap();
        let wait_desc = wait.description.as_deref().unwrap_or("");
        assert!(
            wait_desc.contains("只读观察") && wait_desc.contains("不受后代范围限制"),
            "{wait_desc}"
        );
        for name in ["instance_start", "instance_stop", "instance_open"] {
            let desc = tools.iter().find(|t| t.name == name).unwrap().description.as_deref().unwrap_or("");
            assert!(
                desc.contains("全局实例调用者可") && desc.contains("非全局调用者仅可") && desc.contains("用户级操作"),
                "{name}: {desc}"
            );
        }
    }

    #[test]
    fn install_projection_keeps_state_fields_and_drops_paths_and_tokens() {
        let data = json!({
            "id": "inst2",
            "name": "child",
            "version": "0.3.0-rc.4",
            "dsh_install": {"source": "managed", "version": "0.3.0-rc.4"},
            "dsh_installed": true,
            "state": "stopped",
            "token": "secret-token",
            "home": "C:\\Users\\someone\\secret",
            "install_result": {
                "ok": true,
                "version": "0.3.0-rc.4",
                "already_installed": false,
                "changed": true,
                "message": "installed",
                "log": "C:\\secret\\npm.log"
            }
        });
        let out = project_result("instance_install", &data);
        assert_eq!(out["id"], "inst2");
        assert_eq!(out["dsh_install"]["source"], "managed");
        assert_eq!(out["dsh_install"]["version"], "0.3.0-rc.4");
        assert_eq!(out["dsh_installed"], true);
        assert_eq!(out["version"], "0.3.0-rc.4");
        assert_eq!(out["install_result"]["ok"], true);
        assert_eq!(out["install_result"]["already_installed"], false);
        assert!(out.get("token").is_none());
        assert!(out.get("home").is_none());
        assert!(out["install_result"].get("log").is_none(), "安装日志/路径不返回 MCP");
        let text = out.to_string();
        assert!(!text.contains("secret-token"));
        assert!(!text.contains("Users"));
    }
}
