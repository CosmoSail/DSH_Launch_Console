//! M5.1：实例级 MCP 注册 / 撤销后端（子实例默认关闭、用户显式触发、默认只读；
//! 全局实例的 MCP 固定为允许写入并自动注册）。
//!
//! 支持范围（其余一律只提示、不写）：
//! Windows + Profile `web` + 独立自管 home 的非全局实例。
//! 目标 DSH 版本不绑定固定版本：运行时读取目标实例实际解析到的 DSH package.json 版本，
//! 探测目标 CLI 的 `plugin` / `--dump-config` 能力（Node engines 不匹配只记警告，不硬阻断）；
//! 版本无效/缺失或实际 CLI 能力不满足时只提示、不写。
//! 共享或自定义 home、全局实例、其他 Profile、其他平台、
//! 旧条目 / 手改 / 重复 / 归属不明一律返回提示，不覆盖、不创建重复项。
//!
//! 存储（随实例，不随安装目录或 DSH 版本共用）：
//! - `<app_data>/instances/<id>/integration/mcp-registration.json`（按 Profile 保存记录）
//! - `<app_data>/instances/<id>/integration/bundles/<profile-key>/`（配置型 Bundle 源）
//!
//! 安装 / 卸载只调用目标 DSH 自己的官方 `dsh plugin --profile <p> add|remove`
//! （本地目录、pnpm `offline` 模式），不手改在线 Profile；并发/超时/失败不写记录。
//! 返回给界面/日志的消息与子进程输出尾行统一脱敏（绝对路径、token 等凭据样式）。

use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config;
use crate::dsh;
use crate::procs;
use crate::settings::{InstanceConfig, McpMode, Settings};
use crate::{tr, trf};

/// 唯一支持的 Profile。
pub const VERIFIED_PROFILE: &str = "web";
/// 注册记录格式版本。
pub const RECORD_FORMAT_VERSION: u32 = 1;
/// 新建实例自动注册意向文件格式版本（M5.2）。
pub const INTENT_FORMAT_VERSION: u32 = 1;
/// M5.3 维护档案/宿主证明文件格式版本。
pub const MAINTENANCE_FORMAT_VERSION: u32 = 1;

const INTEGRATION_DIR: &str = "integration";
const BUNDLES_DIR: &str = "bundles";
const RECORD_FILE: &str = "mcp-registration.json";
const INTENT_FILE: &str = "mcp-registration-intent.json";
const HOST_RUN_FILE: &str = "mcp-host-run.json";
const RECEIPTS_DIR: &str = "mcp-receipts";
const HANDSHAKES_DIR: &str = "mcp-handshakes";
const EVENTS_FILE: &str = "mcp-maintenance-events.jsonl";
/// 由启动器在启动宿主进程时注入、由 MCP 子进程继承的运行标识。
/// 名称刻意不匹配 DSH 子进程的敏感变量/`DSH_*` 清理规则。
pub const HOST_RUN_ENV: &str = "LC_HOST_RUN";
const MAX_EVENTS: usize = 200;
const EVENT_DEDUPE_SECS: u64 = 30;
const MAX_EVENT_MESSAGE_CHARS: usize = 500;
const BUNDLE_PACKAGE_VERSION: &str = "1.0.0";
const TOOL_CALL_TIMEOUT_MS: u64 = 90_000;
const STARTUP_TIMEOUT_MS: u64 = 30_000;
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_TIMEOUT: Duration = Duration::from_secs(600);
const PROBE_TIMEOUT: Duration = Duration::from_secs(15);
const DUMP_CONFIG_TIMEOUT: Duration = Duration::from_secs(30);
const MIN_PNPM_MAJOR: u64 = 10;
const MAX_TAIL_LINES: usize = 12;
const MAX_TAIL_LINE_CHARS: usize = 400;
const MAX_TAIL_TOTAL_CHARS: usize = 2000;
const MAX_CAPTURE_BYTES: u64 = 256 * 1024;

static OP_LOCK: Mutex<()> = Mutex::new(());
/// 串行化同一进程内的 Profile 初始化（启动前的自愈、MCP 自动注册、创建路径可能并发）。
static PROFILE_INIT_LOCK: Mutex<()> = Mutex::new(());
static INTENT_LOCK: Mutex<()> = Mutex::new(());
static EVENT_LOCK: Mutex<()> = Mutex::new(());
static SEQ: AtomicU64 = AtomicU64::new(0);

// ------------------------------------------------------------------ 公共类型

/// 注册后的 MCP 权限模式：只读（默认）或宿主显式允许写入。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthorizationMode {
    ReadOnly,
    Write,
}

impl AuthorizationMode {
    pub fn is_write(self) -> bool {
        matches!(self, Self::Write)
    }
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ReadOnly => "read_only",
            Self::Write => "write",
        }
    }
}

/// 不能执行注册/撤销的原因代码（只提示，不写）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BlockReason {
    UnsupportedPlatform,
    InstanceNotFound,
    GlobalInstance,
    SharedOrCustomHome,
    UnsupportedProfile,
    ProgramPathUnavailable,
    DshEntryUnavailable,
    UnsupportedDshVersion,
    /// 目标 DSH CLI 缺少受管注册/维护依赖的命令能力（plugin / --profile / --dump-config）。
    UnsupportedDshCli,
    /// Node 可执行文件缺失或版本无法读取（engines.node 声明不匹配只记警告，不再使用此阻断）。
    NodeIncompatible,
    /// 旧配置与其它实例共用 DSH_HOME（或共用同一 HOME 下的 Profile）：遗留共享环境。
    LegacySharedEnvironment,
    /// 显式自定义的 DSH_HOME 不存在或尚未被 DSH 初始化。
    HomeNotInitialized,
    PnpmUnavailable,
    PnpmIncompatible,
    RecordUnreadable,
    ProfileUnreadable,
}

/// 只读预检结果（不写盘、不改 Profile）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnvironmentCheck {
    pub instance_id: String,
    pub profile: String,
    pub eligible: bool,
    pub block_reason: Option<BlockReason>,
    /// 已脱敏；不含绝对路径/凭据。
    pub message: String,
}

/// 注册选项：默认只读；`allow_write` 必须由用户显式开启。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegisterOptions {
    pub allow_write: bool,
    pub timeout: Duration,
}

impl Default for RegisterOptions {
    fn default() -> Self {
        Self { allow_write: false, timeout: DEFAULT_TIMEOUT }
    }
}

impl RegisterOptions {
    /// 默认：只读、120 秒超时。
    pub fn read_only() -> Self {
        Self::default()
    }
    /// 显式允许托管 MCP 写入（仍需调用方在界面/代码里明确选择）。
    pub fn with_write() -> Self {
        Self { allow_write: true, ..Self::default() }
    }
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }
    fn effective_timeout(&self) -> Duration {
        if self.timeout.is_zero() {
            DEFAULT_TIMEOUT
        } else if self.timeout > MAX_TIMEOUT {
            MAX_TIMEOUT
        } else {
            self.timeout
        }
    }
    fn authorization(&self) -> AuthorizationMode {
        if self.allow_write {
            AuthorizationMode::Write
        } else {
            AuthorizationMode::ReadOnly
        }
    }
}

/// 正常注册入口对全局实例强制 Write（保留超时）；只有权限升级失败后的旧注册回滚
/// 才允许恢复旧只读权限。子实例始终按调用方选项。
fn effective_register_options(
    instance: &InstanceConfig,
    options: &RegisterOptions,
    allow_legacy_restore: bool,
) -> RegisterOptions {
    if instance.is_global() && !allow_legacy_restore {
        RegisterOptions::with_write().with_timeout(options.timeout)
    } else {
        options.clone()
    }
}

/// 注册/撤销结果代码。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RegistrationCode {
    /// 本次完成注册。
    Registered,
    /// 已注册且配置一致（幂等，无改动）。
    AlreadyRegistered,
    /// 本次完成撤销。
    Unregistered,
    /// 未注册（幂等，无改动）。
    AlreadyUnregistered,
    /// 环境未验证 / 不满足：只提示，不写。
    Blocked,
    /// 旧条目 / 手改 / 重复 / 归属不明 / 不一致：只提示，不写。
    Conflict,
    /// 找不到实例。
    NotFound,
    /// 子进程或 IO 失败（未覆盖既有记录/Bundle）。
    Failed,
}

impl RegistrationCode {
    pub fn ok(self) -> bool {
        matches!(
            self,
            Self::Registered | Self::AlreadyRegistered | Self::Unregistered | Self::AlreadyUnregistered
        )
    }
}

/// 注册/撤销结果（给界面、日志、后续 MCP/CLI 均可用；全部字段可 JSON 序列化）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegistrationResult {
    pub code: RegistrationCode,
    pub ok: bool,
    /// 是否改动了注册记录 / Profile / Bundle。
    pub changed: bool,
    pub timed_out: bool,
    pub instance_id: String,
    pub profile: String,
    pub registration_id: Option<String>,
    pub server_name: Option<String>,
    pub authorization_mode: Option<AuthorizationMode>,
    /// 已脱敏、不含绝对路径/凭据。
    pub message: String,
    /// 官方 plugin 子进程输出尾行（已脱敏、有界）。
    pub log_tail: Vec<String>,
}

/// M5.1 轻量状态（不启动子进程、不写盘）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RegistrationState {
    NotRegistered,
    /// 配置已登记且本地一致；M5.1 不表示宿主已调用成功（连接验证在 M5.3）。
    Registered,
    /// 旧条目 / 手改 / 摘要不一致 / 记录损坏。
    Conflict,
    /// 环境未验证或前置条件不满足。
    Blocked,
}

/// 最近一次检查结果摘要（记录与状态共用）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckSummary {
    /// 机器可读状态：`registered` / `unregistered` / `conflict` / `failed` 等。
    pub status: String,
    pub at: u64,
    pub message: String,
}

/// 当前实例/Profile 的注册状态摘要（不含绝对路径与凭据）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegistrationStatus {
    pub instance_id: String,
    pub profile: String,
    pub state: RegistrationState,
    /// 本地可判定的阻塞原因（平台/global/共享或自定义 home/Profile/DSH 版本）；
    /// Node/pnpm 的完整检查见 [`check_environment`]。
    pub block_reason: Option<BlockReason>,
    pub registration_id: Option<String>,
    pub server_name: Option<String>,
    pub authorization_mode: Option<AuthorizationMode>,
    pub auto_maintenance: bool,
    pub launcher_version: Option<String>,
    pub dsh_version: Option<String>,
    pub last_check: Option<CheckSummary>,
    pub last_verified_at: Option<u64>,
    pub message: String,
}

/// 非阻塞任务句柄：在工作线程执行注册/撤销，界面每帧 [`RegistrationJob::poll`]。
#[derive(Debug)]
pub struct RegistrationJob {
    rx: Receiver<RegistrationResult>,
}

impl RegistrationJob {
    /// 非阻塞轮询；完成时返回一次结果（之后返回 `None`）。
    pub fn poll(&self) -> Option<RegistrationResult> {
        match self.rx.try_recv() {
            Ok(result) => Some(result),
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => Some(
                RegistrationResult::base(RegistrationCode::Failed, "", "")
                    .with_message(tr!("注册任务异常结束")),
            ),
        }
    }

    /// 阻塞等待结果（测试或后台线程使用；界面请用 [`Self::poll`]）。
    pub fn wait(self) -> RegistrationResult {
        self.rx.recv().unwrap_or_else(|_| {
            RegistrationResult::base(RegistrationCode::Failed, "", "")
                .with_message(tr!("注册任务异常结束"))
        })
    }
}

// ------------------------------------------------------------------ M5.2 注册意向

/// 新建实例时绑定的自动注册意向状态（只读、默认关闭、一次尝试）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IntentState {
    /// 已绑定，等待环境/安装可用后触发。
    Pending,
    /// 已触发，后台注册任务进行中。
    InFlight,
    /// 已尝试一次（成功、冲突、失败或目标不受支持），不再自动重试。
    Done,
}

/// 自动注册一次尝试的结果摘要（脱敏、可序列化）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IntentResultSummary {
    pub code: RegistrationCode,
    pub ok: bool,
    pub timed_out: bool,
    pub registration_id: Option<String>,
    pub server_name: Option<String>,
    /// 已脱敏；不含绝对路径/凭据。
    pub message: String,
    pub at: u64,
}

/// 当前实例的自动注册意向状态（只读查询，不含绝对路径与凭据）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegistrationIntentStatus {
    pub instance_id: String,
    pub profile: String,
    /// 是否存在且与当前实例（Profile / home / 版本选择）绑定的意向。
    pub bound: bool,
    pub state: Option<IntentState>,
    /// 意向固定为只读；绑定与否都会如实反映（已绑定恒为 true）。
    pub read_only: bool,
    pub created_at: Option<u64>,
    pub target_version: Option<String>,
    pub last_result: Option<IntentResultSummary>,
    /// 已脱敏；不含绝对路径/凭据。
    pub message: String,
}

/// 创建/触发接口的返回值：状态摘要 + 可选的后台注册任务句柄。
///
/// `job` 为 `Some` 时表示本次触发已启动一次非阻塞注册（UI 可轮询/等待并据此提示）；
/// 完成时后台会把意向状态更新为 `Done` 并再次调用传入的 `notify`。
pub struct IntentTriggerOutcome {
    pub status: RegistrationIntentStatus,
    pub job: Option<RegistrationJob>,
}

impl IntentTriggerOutcome {
    pub fn started(&self) -> bool {
        self.job.is_some()
    }
}

// ------------------------------------------------------------------ 记录模型

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct RegistrationIntentIndex {
    format_version: u32,
    #[serde(default)]
    profiles: BTreeMap<String, RegistrationIntent>,
}

impl Default for RegistrationIntentIndex {
    fn default() -> Self {
        Self { format_version: INTENT_FORMAT_VERSION, profiles: BTreeMap::new() }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct RegistrationIntent {
    format_version: u32,
    instance_id: String,
    profile: String,
    dsh_home: String,
    /// 创建时实例的版本选择（空串 = 全局安装）。
    target_version: String,
    /// 固定为只读；篡改成其它值即拒绝复用。
    authorization_mode: AuthorizationMode,
    created_at: u64,
    state: IntentState,
    last_result: Option<IntentResultSummary>,
    updated_at: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct RegistrationIndex {
    format_version: u32,
    #[serde(default)]
    profiles: BTreeMap<String, ProfileRegistration>,
}

impl Default for RegistrationIndex {
    fn default() -> Self {
        Self { format_version: RECORD_FORMAT_VERSION, profiles: BTreeMap::new() }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct ProfileRegistration {
    format_version: u32,
    registration_id: String,
    instance_id: String,
    profile: String,
    dsh_home: String,
    package_name: String,
    row_id: String,
    server_name: String,
    program_path: String,
    launcher_version: String,
    dsh_version: String,
    transport: String,
    authorization_mode: AuthorizationMode,
    auto_maintenance: bool,
    managed_digest: String,
    /// M5.3：只对受管字段规范化摘要（不含注释/启动器版本文本）。
    #[serde(default)]
    managed_fields_digest: String,
    /// M5.3：受管配置最后一次成功写入的时间；修复前的 MCP 进程回执不算当前连接。
    #[serde(default)]
    config_updated_at: u64,
    last_check: CheckSummary,
    last_verified_at: Option<u64>,
    /// 保留数据删除后停用：保留档案与 Bundle/Profile，不再自动维护或连接计数。
    #[serde(default)]
    disabled: bool,
    #[serde(default)]
    disabled_at: u64,
}

#[derive(Debug, Clone)]
struct Layout {
    app_data: PathBuf,
    program: PathBuf,
    ctl_file: PathBuf,
    mutex_name: String,
}

impl Layout {
    fn from_env() -> Result<Self, String> {
        let app_data = config::app_data_dir();
        let program = std::env::current_exe()
            .map_err(|e| trf!("无法解析当前程序路径：{}", sanitize_text(&e.to_string())))?;
        let program = fs::canonicalize(&program).unwrap_or(program);
        if !program.is_absolute() {
            return Err(tr!("当前程序路径不是绝对路径").to_string());
        }
        Ok(Self { app_data, program, ctl_file: config::ctl_file(), mutex_name: config::mutex_name() })
    }

    fn instance_dir(&self, id: &str) -> PathBuf {
        self.app_data.join("instances").join(config::safe_slug(id))
    }
    fn integration_dir(&self, id: &str) -> PathBuf {
        self.instance_dir(id).join(INTEGRATION_DIR)
    }
    fn record_file(&self, id: &str) -> PathBuf {
        self.integration_dir(id).join(RECORD_FILE)
    }
    fn intent_file(&self, id: &str) -> PathBuf {
        self.integration_dir(id).join(INTENT_FILE)
    }
    fn host_run_file(&self, id: &str) -> PathBuf {
        self.integration_dir(id).join(HOST_RUN_FILE)
    }
    fn events_file(&self, id: &str) -> PathBuf {
        self.integration_dir(id).join(EVENTS_FILE)
    }
    fn receipt_file(&self, id: &str, registration_id: &str) -> PathBuf {
        self.integration_dir(id)
            .join(RECEIPTS_DIR)
            .join(format!("{:016x}.json", fnv1a64(registration_id.as_bytes())))
    }
    fn handshake_file(&self, id: &str, registration_id: &str) -> PathBuf {
        self.integration_dir(id)
            .join(HANDSHAKES_DIR)
            .join(format!("{:016x}.json", fnv1a64(registration_id.as_bytes())))
    }
    fn bundle_dir(&self, id: &str, profile_key: &str) -> PathBuf {
        self.integration_dir(id).join(BUNDLES_DIR).join(profile_key)
    }
}

// ------------------------------------------------------------------ M5.3 宿主证明

/// 启动器启动宿主时写入的运行标识状态（只存哈希，不存原始运行标识）。
#[derive(Debug, Clone, Serialize, Deserialize)]
struct HostRunState {
    format_version: u32,
    instance_id: String,
    profile: String,
    home: String,
    host_pid: u32,
    run_hash: String,
    started_at: u64,
    launcher_version: String,
}

/// MCP 服务在 `status` 成功返回后写下的回执事实（是否算宿主证明由维护检查判定）。
#[derive(Debug, Clone, Serialize, Deserialize)]
struct McpProofReceipt {
    format_version: u32,
    instance_id: String,
    registration_id: String,
    profile: String,
    mcp_pid: u32,
    mcp_started_at: u64,
    status_at: u64,
    ok: bool,
    host_pid: Option<u32>,
    host_run_hash: Option<String>,
    host_linked: bool,
}

/// MCP 握手（initialize）事实；单独存在只代表握手，不代表连接已证明。
#[derive(Debug, Clone, Serialize, Deserialize)]
struct McpHandshakeRecord {
    format_version: u32,
    instance_id: String,
    registration_id: String,
    profile: String,
    mcp_pid: u32,
    mcp_started_at: u64,
    at: u64,
    client_name: Option<String>,
    client_version: Option<String>,
    host_pid: Option<u32>,
    host_run_hash: Option<String>,
    host_linked: bool,
}

fn host_run_hash(raw: &str) -> String {
    format!("{:016x}", fnv1a64(raw.as_bytes()))
}

/// 生成一次宿主启动的运行标识（只放入宿主环境，不写入磁盘原文）。
pub fn new_host_run_token() -> String {
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let pid = std::process::id();
    let hash = fnv1a64(format!("{}|{}|{}", nanos, pid, seq).as_bytes());
    format!("{:x}{:x}{:016x}", nanos as u64, pid, hash)
}

/// 记录宿主已启动：保存运行标识哈希、宿主 PID 与启动时间（供 MCP 回执比对）。
pub fn note_host_started(
    instance_id: &str,
    profile: &str,
    home: &Path,
    host_pid: u32,
    host_run: &str,
) -> Result<(), String> {
    let layout = Layout::from_env()?;
    if instance_id.trim().is_empty() || host_pid == 0 || host_run.trim().is_empty() {
        return Err(tr!("宿主运行标识无效").to_string());
    }
    let state = HostRunState {
        format_version: MAINTENANCE_FORMAT_VERSION,
        instance_id: instance_id.to_string(),
        profile: profile.to_string(),
        home: config::normalized_home_path(home).to_string_lossy().to_string(),
        host_pid,
        run_hash: host_run_hash(host_run),
        started_at: now_secs(),
        launcher_version: env!("CARGO_PKG_VERSION").to_string(),
    };
    let mut text = serde_json::to_string_pretty(&state)
        .map_err(|e| trf!("序列化宿主运行状态失败：{}", sanitize_text(&e.to_string())))?;
    text.push('\n');
    atomic_write(&layout.host_run_file(instance_id), text.as_bytes())
}

/// 宿主停止时清理本次运行状态；若已经被更新的运行覆盖则不动新状态。
pub fn note_host_stopped(instance_id: &str, host_pid: u32, host_run: &str) {
    let Ok(layout) = Layout::from_env() else { return };
    let Some(state) = load_host_run(&layout, instance_id) else { return };
    if state.host_pid != host_pid || state.run_hash != host_run_hash(host_run) {
        return;
    }
    let _ = fs::remove_file(layout.host_run_file(instance_id));
}

fn load_host_run(layout: &Layout, instance_id: &str) -> Option<HostRunState> {
    let text = fs::read_to_string(layout.host_run_file(instance_id)).ok()?;
    let state: HostRunState = serde_json::from_str(&text).ok()?;
    if state.format_version != MAINTENANCE_FORMAT_VERSION || state.instance_id != instance_id {
        return None;
    }
    Some(state)
}

#[cfg(windows)]
fn process_has_ancestor_pid(pid: u32) -> bool {
    crate::winproc::process_has_ancestor(pid)
}

#[cfg(not(windows))]
fn process_has_ancestor_pid(_pid: u32) -> bool {
    false
}

/// 当前 MCP 子进程是否与宿主运行状态匹配（哈希一致且宿主 PID 在祖先进程链上）。
fn current_mcp_host_link(
    layout: &Layout,
    instance_id: &str,
    profile: &str,
) -> (Option<String>, Option<u32>, bool) {
    let raw = config::env_nonempty(HOST_RUN_ENV);
    let run_hash = raw.as_deref().map(host_run_hash);
    let state = load_host_run(layout, instance_id);
    let host_pid = state.as_ref().map(|s| s.host_pid);
    let linked = state
        .as_ref()
        .map(|s| {
            s.instance_id == instance_id
                && s.profile == profile
                && run_hash.as_deref() == Some(s.run_hash.as_str())
                && process_has_ancestor_pid(s.host_pid)
        })
        .unwrap_or(false);
    (run_hash, host_pid, linked)
}

fn find_record_by_registration(
    layout: &Layout,
    instance_id: &str,
    registration_id: &str,
) -> Option<ProfileRegistration> {
    let (index, _) = load_index(layout, instance_id).ok()?;
    index
        .profiles
        .values()
        .find(|r| r.registration_id == registration_id && !r.disabled)
        .cloned()
}

fn proof_brief(input: Option<&str>) -> Option<String> {
    let s = input?.trim();
    if s.is_empty() {
        return None;
    }
    let safe = sanitize_text(s);
    Some(safe.chars().take(120).collect())
}

/// MCP 子进程完成 initialize 后记录握手事实（仅用于区分"握手"与"宿主实际调用"）。
pub fn record_mcp_handshake(
    instance_id: &str,
    registration_id: &str,
    mcp_started_at: u64,
    client_name: Option<&str>,
    client_version: Option<&str>,
) {
    let Ok(layout) = Layout::from_env() else { return };
    let id = instance_id.trim();
    let reg = registration_id.trim();
    if id.is_empty() || reg.is_empty() {
        return;
    }
    let Some(record) = find_record_by_registration(&layout, id, reg) else { return };
    let profile = record.profile.clone();
    let (host_run_hash, host_pid, host_linked) = current_mcp_host_link(&layout, id, &profile);
    let handshake = McpHandshakeRecord {
        format_version: MAINTENANCE_FORMAT_VERSION,
        instance_id: id.to_string(),
        registration_id: reg.to_string(),
        profile,
        mcp_pid: std::process::id(),
        mcp_started_at,
        at: now_secs(),
        client_name: proof_brief(client_name),
        client_version: proof_brief(client_version),
        host_pid,
        host_run_hash,
        host_linked,
    };
    if let Ok(mut text) = serde_json::to_string_pretty(&handshake) {
        text.push('\n');
        let _ = atomic_write(&layout.handshake_file(id, reg), text.as_bytes());
    }
}

/// MCP 的只读 `status` 工具成功返回后记录回执；维护检查再按当前宿主/配置判断它是否
/// 构成"本次目标宿主实际成功调用 status"的连接证明。直接探测不会因此自动算已连接。
pub fn record_mcp_status_success(instance_id: &str, registration_id: &str, mcp_started_at: u64) {
    let Ok(layout) = Layout::from_env() else { return };
    let id = instance_id.trim();
    let reg = registration_id.trim();
    if id.is_empty() || reg.is_empty() {
        return;
    }
    let Some(record) = find_record_by_registration(&layout, id, reg) else { return };
    let profile = record.profile.clone();
    let (host_run_hash, host_pid, host_linked) = current_mcp_host_link(&layout, id, &profile);
    let at = now_secs();
    let receipt = McpProofReceipt {
        format_version: MAINTENANCE_FORMAT_VERSION,
        instance_id: id.to_string(),
        registration_id: reg.to_string(),
        profile: profile.clone(),
        mcp_pid: std::process::id(),
        mcp_started_at,
        status_at: at,
        ok: true,
        host_pid,
        host_run_hash,
        host_linked,
    };
    if let Ok(mut text) = serde_json::to_string_pretty(&receipt) {
        text.push('\n');
        let _ = atomic_write(&layout.receipt_file(id, reg), text.as_bytes());
    }
}

// ------------------------------------------------------------------ M5.3 维护 API

/// UI 使用的六态。检查结果只属于当前实例 + Profile。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MaintenanceState {
    /// 未启用：没有受管注册记录（或保留数据删除后已停用）。
    Disabled,
    /// 正在检测：同一实例/Profile 的检查或修复任务在运行。
    Checking,
    /// 等待连接：配置通过，但还没有"本次目标宿主成功调用只读 status"的证据。
    WaitingConnection,
    /// 已连接：当前宿主本次运行实际成功调用过只读 status。
    Connected,
    /// 需要修复：归属可证、仅受支持的项目（如启动器路径）需要更新/确认。
    NeedsRepair,
    /// 配置冲突：手改、异主、重复、权限变化、归属不明等，不自动写。
    Conflict,
    /// 外部启动的 DSH 正在运行（没有启动器注入的 host-run 标识），配置改动等待宿主重启。
    WaitingRestart,
    /// 旧配置与其它实例共用 HOME/Profile：可运行，但禁止自动注册/维护/修复。
    LegacyShared,
}

/// 连接证据级别，严格区分"握手/直连/过期回执/宿主实际调用"。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConnectionEvidence {
    None,
    /// 只看到 MCP initialize/握手，不能证明宿主调用过工具。
    Handshake,
    /// 看到了直接探测的 status 成功，但不是当前宿主运行上下文。
    DirectProbe,
    /// 回执来自旧的宿主运行、旧 MCP 进程、旧注册或修复前的进程。
    StaleReceipt,
    /// 当前宿主运行上下文中的 MCP 服务实际成功返回过只读 status。
    HostStatus,
}

/// 结构化事件的级别：普通/进行中/成功/警告/失败（UI 分别映射灰/蓝/绿/橙/红）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MaintenanceEventLevel {
    Info,
    Progress,
    Success,
    Warning,
    Error,
}

/// 结构化事件来源。目前只有 MCP 集成后端；UI 可与运行日志中的其它来源合并。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MaintenanceEventSource {
    McpIntegration,
}

/// 按实例/Profile 归属、已脱敏、限长且限频的结构化事件（供 UI 并入运行日志）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MaintenanceEvent {
    pub at: u64,
    pub instance_id: String,
    pub profile: String,
    pub registration_id: Option<String>,
    pub source: MaintenanceEventSource,
    pub level: MaintenanceEventLevel,
    /// 机器可读结果，如 `checked` / `waiting` / `host_status_called` / `repair_ok`。
    pub outcome: String,
    /// 已脱敏，长度有界。
    pub message: String,
    /// 需要的下一步（已脱敏，可空）。
    pub next_step: Option<String>,
}

/// 当前实例 + 当前 Profile 的 M5.3 维护状态（已脱敏，不含绝对路径/凭据）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MaintenanceStatus {
    pub instance_id: String,
    pub profile: String,
    pub state: MaintenanceState,
    pub auto_maintenance: bool,
    pub disabled: bool,
    pub evidence: ConnectionEvidence,
    pub host_running: bool,
    pub registration_id: Option<String>,
    pub server_name: Option<String>,
    pub authorization_mode: Option<AuthorizationMode>,
    pub launcher_version: Option<String>,
    pub dsh_version: Option<String>,
    pub last_verified_at: Option<u64>,
    pub last_check: Option<CheckSummary>,
    /// 是否允许尝试"修复注册"（例如仅启动器路径变化且旧路径已不可用）。
    pub can_repair: bool,
    /// 是否需要用户明确处理（冲突/两份程序并存等）。
    pub needs_user_action: bool,
    /// 已脱敏。
    pub message: String,
    /// 已脱敏的下一步提示。
    pub next_step: Option<String>,
}

/// 维护操作结果码。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MaintenanceCode {
    /// 检查完成；具体状态看 `status.state`。
    Checked,
    /// 修复完成（或修复后已无差异）。
    Repaired,
    /// 自动维护开关已设置。
    Toggled,
    NotFound,
    NotRegistered,
    NeedsRepair,
    Conflict,
    /// 并发期间目标/配置已变，旧结果已丢弃。
    Superseded,
    TimedOut,
    Failed,
}

impl MaintenanceCode {
    pub fn ok(self) -> bool {
        matches!(self, Self::Checked | Self::Repaired | Self::Toggled)
    }
}

/// 维护检查/修复结果（同步返回或从 [`MaintenanceJob`] 取出）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MaintenanceResult {
    pub code: MaintenanceCode,
    pub ok: bool,
    /// 是否改动了注册记录/Profile/Bundle。
    pub changed: bool,
    pub timed_out: bool,
    pub status: MaintenanceStatus,
    pub message: String,
    pub log_tail: Vec<String>,
}

/// 维护操作选项：后台任务限时；默认不允许在旧程序仍存在时擅自切换路径。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MaintenanceOptions {
    pub timeout: Duration,
    /// 用户明确确认后，才允许在旧程序仍存在/暂不可访问时改用当前程序。
    /// 自动维护始终不允许。
    pub allow_program_switch: bool,
}

impl Default for MaintenanceOptions {
    fn default() -> Self {
        Self { timeout: DEFAULT_TIMEOUT, allow_program_switch: false }
    }
}

impl MaintenanceOptions {
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }
    pub fn user_confirmed_program_switch(mut self) -> Self {
        self.allow_program_switch = true;
        self
    }
    fn effective_timeout(&self) -> Duration {
        if self.timeout.is_zero() {
            DEFAULT_TIMEOUT
        } else if self.timeout > MAX_TIMEOUT {
            MAX_TIMEOUT
        } else {
            self.timeout
        }
    }
}

/// 后台维护任务句柄。同一实例/Profile 的重复检查会合并到同一个共享结果。
#[derive(Debug)]
pub struct MaintenanceJob {
    flight: Arc<MaintFlight>,
    seen: AtomicBool,
}

impl MaintenanceJob {
    pub fn poll(&self) -> Option<MaintenanceResult> {
        if self.seen.load(Ordering::SeqCst) {
            return None;
        }
        let result = self.flight.get()?;
        self.seen.store(true, Ordering::SeqCst);
        Some(result)
    }
    pub fn wait(self) -> MaintenanceResult {
        self.flight.wait()
    }
}

#[derive(Debug, Default)]
struct MaintFlight {
    result: Mutex<Option<MaintenanceResult>>,
    cv: Condvar,
}

impl MaintFlight {
    fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }
    fn complete(&self, result: MaintenanceResult) {
        let mut guard = self.result.lock().unwrap_or_else(|e| e.into_inner());
        if guard.is_none() {
            *guard = Some(result);
        }
        self.cv.notify_all();
    }
    fn get(&self) -> Option<MaintenanceResult> {
        self.result.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
    fn wait(&self) -> MaintenanceResult {
        let mut guard = self.result.lock().unwrap_or_else(|e| e.into_inner());
        while guard.is_none() {
            guard = self.cv.wait(guard).unwrap_or_else(|e| e.into_inner());
        }
        guard.clone().expect("maintenance result present")
    }
}

#[derive(Debug)]
struct MaintSlot {
    generation: u64,
    flight: Arc<MaintFlight>,
}

#[derive(Debug, Default)]
struct MaintState {
    generations: HashMap<String, u64>,
    inflight: HashMap<String, MaintSlot>,
}

static MAINT_STATE: Mutex<Option<MaintState>> = Mutex::new(None);

fn maint_state<R>(f: impl FnOnce(&mut MaintState) -> R) -> R {
    let mut guard = MAINT_STATE.lock().unwrap_or_else(|e| e.into_inner());
    let state = guard.get_or_insert_with(MaintState::default);
    f(state)
}

fn maint_key(instance_id: &str, profile_key_value: &str) -> String {
    format!("{}\u{0}{}", instance_id, profile_key_value)
}

fn maint_generation(key: &str) -> u64 {
    maint_state(|s| *s.generations.get(key).unwrap_or(&0))
}

fn bump_maint_generation(key: &str) -> u64 {
    maint_state(|s| {
        let slot = s.generations.entry(key.to_string()).or_insert(0);
        *slot = slot.saturating_add(1);
        *slot
    })
}

fn bump_maint_generation_for_instance(instance_id: &str) {
    let prefix = format!("{}\u{0}", instance_id);
    maint_state(|s| {
        for (key, gen) in s.generations.iter_mut() {
            if key.starts_with(&prefix) {
                *gen = gen.saturating_add(1);
            }
        }
    });
}

fn bump_maint_generation_for(instance_id: &str, profile: &str) {
    bump_maint_generation(&maint_key(instance_id, &profile_key(profile)));
}

fn maintenance_base_status(instance_id: &str, profile: &str) -> MaintenanceStatus {
    MaintenanceStatus {
        instance_id: instance_id.to_string(),
        profile: profile.to_string(),
        state: MaintenanceState::Disabled,
        auto_maintenance: false,
        disabled: false,
        evidence: ConnectionEvidence::None,
        host_running: false,
        registration_id: None,
        server_name: None,
        authorization_mode: None,
        launcher_version: None,
        dsh_version: None,
        last_verified_at: None,
        last_check: None,
        can_repair: false,
        needs_user_action: false,
        message: String::new(),
        next_step: None,
    }
}

fn sanitize_event_text(input: &str) -> String {
    let safe = sanitize_text(input);
    let mut out: String = safe.chars().take(MAX_EVENT_MESSAGE_CHARS).collect();
    if safe.chars().count() > MAX_EVENT_MESSAGE_CHARS {
        out.push('…');
    }
    out
}

fn read_events(layout: &Layout, instance_id: &str) -> Vec<MaintenanceEvent> {
    let text = fs::read_to_string(layout.events_file(instance_id)).unwrap_or_default();
    text.lines()
        .filter_map(|line| serde_json::from_str::<MaintenanceEvent>(line.trim()).ok())
        .filter(|e| e.instance_id == instance_id)
        .collect()
}

/// 追加一条结构化事件：去重/限频、限长、最多保留最近 [`MAX_EVENTS`] 条。
fn push_event(
    layout: &Layout,
    instance_id: &str,
    profile: &str,
    registration_id: Option<&str>,
    level: MaintenanceEventLevel,
    outcome: &str,
    message: String,
    next_step: Option<String>,
) -> Result<(), String> {
    let _guard = EVENT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let now = now_secs();
    let mut events = read_events(layout, instance_id);
    let message = sanitize_event_text(&message);
    let next_step = next_step.map(|s| sanitize_event_text(&s));
    if let Some(last) = events.last() {
        if last.instance_id == instance_id
            && last.profile == profile
            && last.level == level
            && last.outcome == outcome
            && last.message == message
            && now.saturating_sub(last.at) < EVENT_DEDUPE_SECS
        {
            return Ok(());
        }
    }
    events.push(MaintenanceEvent {
        at: now,
        instance_id: instance_id.to_string(),
        profile: profile.to_string(),
        registration_id: registration_id.map(|s| s.to_string()),
        source: MaintenanceEventSource::McpIntegration,
        level,
        outcome: outcome.to_string(),
        message,
        next_step,
    });
    if events.len() > MAX_EVENTS {
        let drop = events.len() - MAX_EVENTS;
        events.drain(0..drop);
    }
    let mut text = String::new();
    for event in &events {
        text.push_str(&serde_json::to_string(event).map_err(|e| {
            trf!("序列化维护事件失败：{}", sanitize_text(&e.to_string()))
        })?);
        text.push('\n');
    }
    atomic_write(&layout.events_file(instance_id), text.as_bytes())
}

#[derive(Debug, Clone)]
struct Names {
    profile_key: String,
    package_name: String,
    row_id: String,
    server_name: String,
}

fn names_for(instance_id: &str, profile: &str) -> Names {
    let profile_key = profile_key(profile);
    Names {
        package_name: format!("@dsh-launch-console/mcp-{}", profile_key),
        row_id: format!(
            "dsh-launcher-mcp-{:016x}",
            fnv1a64(format!("{}\0{}", instance_id, profile_key).as_bytes())
        ),
        server_name: server_name_for_instance(instance_id),
        profile_key,
    }
}

/// 受控映射：Profile 名 → 安全目录/包名键（不直接拼接用户输入）。
pub fn profile_key(profile: &str) -> String {
    let lower = profile.to_ascii_lowercase();
    let mut safe: String = lower
        .chars()
        .map(|c| if c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_' { c } else { '_' })
        .collect();
    safe.truncate(24);
    if safe.is_empty() {
        safe.push_str("profile");
    }
    format!("p-{}-{:016x}", safe, fnv1a64(profile.as_bytes()))
}

/// 受控映射：实例 id → 合法且唯一的 MCP `serverName`（`[A-Za-z0-9_-]{1,32}`）。
pub fn server_name_for_instance(instance_id: &str) -> String {
    let safe: String = instance_id
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '_' })
        .collect();
    let prefix: String = safe.chars().take(10).collect();
    let short = (fnv1a64(instance_id.as_bytes()) & 0xffff_ffff) as u32;
    if prefix.is_empty() {
        format!("dsh_launcher_{:08x}", short)
    } else {
        format!("dsh_launcher_{}_{:08x}", prefix, short)
    }
}

#[derive(Debug, Clone)]
struct BundleSpec {
    package_name: String,
    row_id: String,
    server_name: String,
    program_path: String,
    launcher_version: String,
    authorization_mode: AuthorizationMode,
    registration_id: String,
    instance_id: String,
    ctl_file: String,
    data_dir: String,
    mutex_name: String,
}

impl BundleSpec {
    fn from_layout(
        layout: &Layout,
        instance: &InstanceConfig,
        names: &Names,
        registration_id: &str,
        authorization_mode: AuthorizationMode,
    ) -> Self {
        Self {
            package_name: names.package_name.clone(),
            row_id: names.row_id.clone(),
            server_name: names.server_name.clone(),
            program_path: layout.program.to_string_lossy().to_string(),
            launcher_version: env!("CARGO_PKG_VERSION").to_string(),
            authorization_mode,
            registration_id: registration_id.to_string(),
            instance_id: instance.id.clone(),
            ctl_file: layout.ctl_file.to_string_lossy().to_string(),
            data_dir: layout.app_data.to_string_lossy().to_string(),
            mutex_name: layout.mutex_name.clone(),
        }
    }

    fn from_record(
        record: &ProfileRegistration,
        layout: &Layout,
        instance_id: &str,
    ) -> Self {
        Self {
            package_name: record.package_name.clone(),
            row_id: record.row_id.clone(),
            server_name: record.server_name.clone(),
            program_path: record.program_path.clone(),
            launcher_version: record.launcher_version.clone(),
            authorization_mode: record.authorization_mode,
            registration_id: record.registration_id.clone(),
            instance_id: instance_id.to_string(),
            ctl_file: layout.ctl_file.to_string_lossy().to_string(),
            data_dir: layout.app_data.to_string_lossy().to_string(),
            mutex_name: layout.mutex_name.clone(),
        }
    }

    fn args(&self) -> Vec<&'static str> {
        match self.authorization_mode {
            AuthorizationMode::ReadOnly => vec!["mcp"],
            AuthorizationMode::Write => vec!["mcp", "--allow-write"],
        }
    }

    fn env_pairs(&self) -> Vec<(&'static str, &str)> {
        vec![
            ("DSH_LAUNCH_CONSOLE_INSTANCE", self.instance_id.as_str()),
            ("DSH_LAUNCH_CONSOLE_CTL", self.ctl_file.as_str()),
            ("DSH_LAUNCH_CONSOLE_DATA", self.data_dir.as_str()),
            ("DSH_LAUNCH_CONSOLE_MUTEX", self.mutex_name.as_str()),
            ("DSH_LAUNCH_CONSOLE_MANAGED", self.registration_id.as_str()),
        ]
    }

    fn package_json(&self) -> Result<String, String> {
        let pkg = serde_json::json!({
            "name": self.package_name,
            "version": BUNDLE_PACKAGE_VERSION,
            "private": true,
            "dsh": { "bundle": { "patch": "./cordis.patch.yml" } }
        });
        let mut text = serde_json::to_string_pretty(&pkg)
            .map_err(|e| trf!("生成 Bundle 清单失败：{}", sanitize_text(&e.to_string())))?;
        text.push('\n');
        Ok(text)
    }

    fn cordis_patch(&self) -> Result<String, String> {
        for value in [&self.program_path, &self.instance_id, &self.ctl_file, &self.data_dir, &self.mutex_name, &self.registration_id] {
            if value.chars().any(|c| c.is_control()) {
                return Err(tr!("受管配置包含控制字符或换行，无法安全写入").to_string());
            }
        }
        let mut out = String::new();
        out.push_str(&format!(
            "# Managed by DSH Launch Console {} (MCP registration). Do not edit by hand.\n",
            self.launcher_version
        ));
        out.push_str("- insert:\n");
        out.push_str(&format!("    - id: {}\n", self.row_id));
        out.push_str("      name: '@deepseek-ai/dsh-mcp-client'\n");
        out.push_str("      config:\n");
        out.push_str(&format!("        serverName: {}\n", self.server_name));
        out.push_str("        transport: stdio\n");
        out.push_str(&format!("        command: {}\n", yaml_quote(&self.program_path)?));
        out.push_str("        args:\n");
        for arg in self.args() {
            out.push_str(&format!("          - {}\n", yaml_quote(arg)?));
        }
        out.push_str("        env:\n");
        for (key, value) in self.env_pairs() {
            out.push_str(&format!("          {}: {}\n", key, yaml_quote(value)?));
        }
        out.push_str(&format!("        toolCallTimeoutMs: {}\n", TOOL_CALL_TIMEOUT_MS));
        out.push_str(&format!("        startupTimeoutMs: {}\n", STARTUP_TIMEOUT_MS));
        out.push_str("        failOnStartupError: false\n");
        Ok(out)
    }
}

fn yaml_quote(value: &str) -> Result<String, String> {
    if value.chars().any(|c| c.is_control()) {
        return Err(tr!("受管配置包含控制字符或换行，无法安全写入").to_string());
    }
    Ok(format!("'{}'", value.replace('\'', "''")))
}

fn bundle_digest(package_json: &str, patch: &str) -> String {
    let mut hasher = Fnv1a64::new();
    hasher.write(b"package.json\0");
    hasher.write(package_json.as_bytes());
    hasher.write(b"\0cordis.patch.yml\0");
    hasher.write(patch.as_bytes());
    format!("{:016x}", hasher.finish())
}

// ------------------------------------------------------------------ 哈希/语义版本

struct Fnv1a64(u64);
impl Fnv1a64 {
    fn new() -> Self {
        Self(0xcbf2_9ce4_8422_2325)
    }
    fn write(&mut self, bytes: &[u8]) {
        for b in bytes {
            self.0 ^= *b as u64;
            self.0 = self.0.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    fn finish(&self) -> u64 {
        self.0
    }
}

fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut h = Fnv1a64::new();
    h.write(bytes);
    h.finish()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct SemVer {
    major: u64,
    minor: u64,
    patch: u64,
}

fn format_semver(v: SemVer) -> String {
    format!("{}.{}.{}", v.major, v.minor, v.patch)
}

fn parse_semver(text: &str) -> Option<SemVer> {
    let s = text.trim().trim_start_matches(['v', 'V']);
    let core = s.split(['-', '+']).next()?;
    let mut parts = core.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next().unwrap_or("0").parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some(SemVer { major, minor, patch })
}

fn first_semver(text: &str) -> Option<SemVer> {
    for line in text.lines() {
        for token in line.split_whitespace() {
            let t = token.trim_matches(|c: char| {
                !(c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '+')
            });
            if let Some(v) = parse_semver(t) {
                return Some(v);
            }
        }
    }
    None
}

/// 只实现 Node engines 常用的范围语法（`||`、空格与、`^`/`~`/`>=`/`<=`/`>`/`<`/`=`）；
/// 不认识的语法一律返回 false（未验证 → 不写）。
fn satisfies_range(version: SemVer, range: &str) -> bool {
    let mut saw_alt = false;
    for alt in range.split("||") {
        let alt = alt.trim();
        if alt.is_empty() {
            continue;
        }
        saw_alt = true;
        if satisfies_all(version, alt) {
            return true;
        }
    }
    let _ = saw_alt;
    false
}

fn satisfies_all(version: SemVer, alt: &str) -> bool {
    let normalized = alt.replace(',', " ");
    let parts: Vec<String> = normalized.split_whitespace().map(|s| s.to_string()).collect();
    let mut comps: Vec<String> = Vec::new();
    let mut i = 0;
    while i < parts.len() {
        let p = &parts[i];
        if matches!(p.as_str(), ">=" | "<=" | ">" | "<" | "=" | "^" | "~") && i + 1 < parts.len() {
            comps.push(format!("{}{}", p, parts[i + 1]));
            i += 2;
        } else {
            comps.push(p.clone());
            i += 1;
        }
    }
    if comps.is_empty() {
        return false;
    }
    comps.iter().all(|c| satisfies_comparator(version, c))
}

fn satisfies_comparator(version: SemVer, comp: &str) -> bool {
    let comp = comp.trim();
    let (op, rest) = if let Some(r) = comp.strip_prefix(">=") {
        (">=", r)
    } else if let Some(r) = comp.strip_prefix("<=") {
        ("<=", r)
    } else if let Some(r) = comp.strip_prefix('>') {
        (">", r)
    } else if let Some(r) = comp.strip_prefix('<') {
        ("<", r)
    } else if let Some(r) = comp.strip_prefix('^') {
        ("^", r)
    } else if let Some(r) = comp.strip_prefix('~') {
        ("~", r)
    } else if let Some(r) = comp.strip_prefix('=') {
        ("=", r)
    } else {
        ("=", comp)
    };
    let Some(base) = parse_semver(rest) else {
        return false;
    };
    match op {
        ">=" => version >= base,
        "<=" => version <= base,
        ">" => version > base,
        "<" => version < base,
        "=" => version == base,
        "^" => {
            if version < base {
                return false;
            }
            if base.major > 0 {
                version.major == base.major
            } else if base.minor > 0 {
                version.major == 0 && version.minor == base.minor
            } else {
                version.major == 0 && version.minor == 0 && version.patch == base.patch
            }
        }
        "~" => version >= base && version.major == base.major && version.minor == base.minor,
        _ => false,
    }
}

// ------------------------------------------------------------------ 脱敏

fn is_path_stop(c: char) -> bool {
    c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>' | '|' | ',' | ';' | ')' | ']' | '}' | '`')
}

fn redact_paths(input: &str) -> String {
    let chars: Vec<char> = input.chars().collect();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    // Absorb space-separated path continuations (e.g. `C:\Program Files\nodejs\node.exe`).
    fn absorb_space_continuations(chars: &[char], mut i: usize) -> usize {
        loop {
            if i >= chars.len() || chars[i] != ' ' {
                break;
            }
            let mut j = i + 1;
            let mut has_sep = false;
            while j < chars.len() && !is_path_stop(chars[j]) {
                if chars[j] == '\\' || chars[j] == '/' {
                    has_sep = true;
                }
                j += 1;
            }
            if j > i + 1 && has_sep {
                i = j;
            } else {
                break;
            }
        }
        i
    }
    while i < chars.len() {
        let c = chars[i];
        let boundary = i == 0
            || !(chars[i - 1].is_ascii_alphanumeric()
                || matches!(chars[i - 1], '_' | ':' | '/' | '\\'));
        if boundary
            && c.is_ascii_alphabetic()
            && i + 2 < chars.len()
            && chars[i + 1] == ':'
            && (chars[i + 2] == '\\' || chars[i + 2] == '/')
        {
            i += 3;
            while i < chars.len() && !is_path_stop(chars[i]) {
                i += 1;
            }
            i = absorb_space_continuations(&chars, i);
            out.push_str("[path]");
            continue;
        }
        if boundary
            && ((c == '\\' && i + 1 < chars.len() && chars[i + 1] == '\\')
                || (c == '/' && i + 1 < chars.len() && chars[i + 1] == '/'))
        {
            i += 2;
            while i < chars.len() && !is_path_stop(chars[i]) {
                i += 1;
            }
            i = absorb_space_continuations(&chars, i);
            out.push_str("[path]");
            continue;
        }
        out.push(c);
        i += 1;
    }
    out
}

fn key_boundary(chars: &[char], i: usize) -> bool {
    i == 0 || !(chars[i - 1].is_ascii_alphanumeric() || chars[i - 1] == '_')
}

fn is_key_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '-'
}

fn redact_sensitive_values(input: &str) -> String {
    const KEYS: &[&str] = &[
        "token", "access_token", "refresh_token", "auth", "authorization", "password", "passwd",
        "secret", "api_key", "apikey", "credential", "cookie", "session",
    ];
    let chars: Vec<char> = input.chars().collect();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if !(c.is_ascii_alphabetic() || c == '_') || !key_boundary(&chars, i) {
            out.push(c);
            i += 1;
            continue;
        }
        let start = i;
        let mut j = i;
        while j < chars.len() && is_key_char(chars[j]) {
            j += 1;
        }
        let key: String = chars[start..j].iter().collect();
        let lower = key.to_ascii_lowercase();
        let sensitive = KEYS.contains(&lower.as_str())
            || lower.ends_with("_token")
            || lower.ends_with("_secret")
            || lower.ends_with("_password")
            || lower.ends_with("_key");
        let mut k = j;
        while k < chars.len() && chars[k] == ' ' {
            k += 1;
        }
        let sep_ok = k < chars.len() && (chars[k] == '=' || chars[k] == ':');
        if sensitive && sep_ok {
            let sep = chars[k];
            let mut v = k + 1;
            while v < chars.len() && (chars[v] == ' ' || chars[v] == '"' || chars[v] == '\'') {
                v += 1;
            }
            let quoted = k + 1 < chars.len()
                && matches!(chars[v.saturating_sub(1)], '"' | '\'');
            while v < chars.len() {
                let ch = chars[v];
                if quoted {
                    if ch == '"' || ch == '\'' {
                        break;
                    }
                } else if ch.is_whitespace()
                    || matches!(ch, '&' | '"' | '\'' | ',' | ';' | ')' | ']' | '}')
                {
                    break;
                }
                v += 1;
            }
            out.push_str(&key);
            out.push(sep);
            out.push_str(" [redacted]");
            i = v;
            continue;
        }
        out.push_str(&key);
        i = j;
    }
    out
}

fn redact_bearer(input: &str) -> String {
    let lower = input.to_ascii_lowercase();
    if !lower.contains("bearer") {
        return input.to_string();
    }
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < input.len() {
        let Some(rel) = lower[i..].find("bearer") else {
            out.push_str(&input[i..]);
            break;
        };
        let pos = i + rel;
        let before_ok = pos == 0
            || !(bytes[pos - 1].is_ascii_alphanumeric() || bytes[pos - 1] == b'_');
        let after = pos + "bearer".len();
        let after_ok = after >= input.len()
            || !(bytes[after].is_ascii_alphanumeric() || bytes[after] == b'_');
        if !(before_ok && after_ok) {
            out.push_str(&input[i..after]);
            i = after;
            continue;
        }
        out.push_str(&input[i..pos]);
        out.push_str("bearer");
        let mut j = after;
        let mut spaces = 0;
        while j < input.len() && bytes[j] == b' ' {
            j += 1;
            spaces += 1;
        }
        if spaces > 0 {
            let mut k = j;
            while k < input.len()
                && !bytes[k].is_ascii_whitespace()
                && !matches!(bytes[k], b'"' | b'\'' | b',' | b';' | b')' | b']' | b'}')
            {
                k += 1;
            }
            out.push(' ');
            out.push_str("[redacted]");
            i = k;
        } else {
            i = after;
        }
    }
    out
}

/// 对外消息/日志统一脱敏：凭据样式赋值、Bearer、绝对路径。
fn sanitize_text(input: &str) -> String {
    let s = redact_sensitive_values(input);
    let s = redact_bearer(&s);
    redact_paths(&s)
}

fn sanitize_io(error: &std::io::Error) -> String {
    sanitize_text(&error.to_string())
}

fn make_log_tail(output: &str) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    for line in output.lines() {
        let trimmed = line.trim_end_matches('\r').trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut s = sanitize_text(trimmed);
        if s.chars().count() > MAX_TAIL_LINE_CHARS {
            s = s.chars().take(MAX_TAIL_LINE_CHARS).collect::<String>();
            s.push('…');
        }
        lines.push(s);
    }
    if lines.len() > MAX_TAIL_LINES {
        lines = lines.split_off(lines.len() - MAX_TAIL_LINES);
    }
    let mut total: usize = lines.iter().map(|l| l.chars().count()).sum();
    while total > MAX_TAIL_TOTAL_CHARS && lines.len() > 1 {
        let removed = lines.remove(0);
        total = total.saturating_sub(removed.chars().count());
    }
    lines
}

// ------------------------------------------------------------------ 子进程

#[derive(Debug, Clone)]
struct CmdOutcome {
    status: Option<i32>,
    timed_out: bool,
    output: String,
    spawn_error: Option<String>,
}

impl CmdOutcome {
    fn ok(&self) -> bool {
        self.status == Some(0) && !self.timed_out && self.spawn_error.is_none()
    }
}

fn exit_text(status: Option<i32>) -> String {
    status.map(|c| c.to_string()).unwrap_or_else(|| tr!("未知").to_string())
}

fn read_tail_bounded(path: &Path) -> Result<String, std::io::Error> {
    let mut file = File::open(path)?;
    let len = file.metadata()?.len();
    if len > MAX_CAPTURE_BYTES {
        file.seek(SeekFrom::Start(len - MAX_CAPTURE_BYTES))?;
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

fn run_capture(
    program: &Path,
    args: &[String],
    envs: &[(String, String)],
    cwd: Option<&Path>,
    timeout: Duration,
) -> CmdOutcome {
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let scratch = config::data_dir().join(format!(
        "DSH-Launch-Console-mcp-op-{}-{}.log",
        std::process::id(),
        seq
    ));
    let file = match OpenOptions::new().create(true).write(true).truncate(true).open(&scratch) {
        Ok(f) => f,
        Err(e) => {
            return CmdOutcome {
                status: None,
                timed_out: false,
                output: String::new(),
                spawn_error: Some(trf!("无法创建临时输出文件：{}", sanitize_io(&e))),
            }
        }
    };
    let file_err = match file.try_clone() {
        Ok(f) => f,
        Err(e) => {
            let _ = fs::remove_file(&scratch);
            return CmdOutcome {
                status: None,
                timed_out: false,
                output: String::new(),
                spawn_error: Some(sanitize_io(&e)),
            };
        }
    };
    let mut cmd = procs::hidden_command(program);
    cmd.args(args);
    if let Some(cwd) = cwd {
        cmd.current_dir(cwd);
    }
    for (key, value) in envs {
        cmd.env(key, value);
    }
    cmd.stdout(Stdio::from(file));
    cmd.stderr(Stdio::from(file_err));
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(e) => {
            let _ = fs::remove_file(&scratch);
            return CmdOutcome {
                status: None,
                timed_out: false,
                output: String::new(),
                spawn_error: Some(sanitize_io(&e)),
            };
        }
    };
    let started = Instant::now();
    let mut timed_out = false;
    let mut status: Option<i32> = None;
    loop {
        match child.try_wait() {
            Ok(Some(st)) => {
                status = st.code();
                break;
            }
            Ok(None) => {
                if started.elapsed() >= timeout {
                    timed_out = true;
                    let pid = child.id();
                    dsh::kill_tree(pid);
                    let grace = Instant::now();
                    loop {
                        match child.try_wait() {
                            Ok(Some(st)) => {
                                status = st.code();
                                break;
                            }
                            Ok(None) if grace.elapsed() < Duration::from_secs(3) => {
                                std::thread::sleep(Duration::from_millis(25));
                            }
                            _ => {
                                let _ = child.kill();
                                let _ = child.wait();
                                break;
                            }
                        }
                    }
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(_) => break,
        }
    }
    let output = read_tail_bounded(&scratch).unwrap_or_default();
    let _ = fs::remove_file(&scratch);
    CmdOutcome { status, timed_out, output, spawn_error: None }
}

fn probe_semver(program: &Path, args: &[&str]) -> Result<SemVer, String> {
    let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
    let out = run_capture(program, &args, &[], None, PROBE_TIMEOUT);
    if let Some(err) = out.spawn_error {
        return Err(err);
    }
    if out.timed_out {
        return Err(tr!("版本探测超时").to_string());
    }
    if out.status != Some(0) {
        return Err(trf!("版本探测失败（退出码 {}）", exit_text(out.status)));
    }
    first_semver(&out.output).ok_or_else(|| tr!("无法解析版本号").to_string())
}

fn dsh_package_metadata(entry: &Path) -> Result<(String, Option<String>), String> {
    let mut dir = entry.parent().ok_or_else(|| tr!("DSH 入口缺少父目录").to_string())?.to_path_buf();
    for _ in 0..6 {
        let pkg = dir.join("package.json");
        if let Ok(text) = fs::read_to_string(&pkg) {
            if let Ok(doc) = serde_json::from_str::<Value>(&text) {
                if doc.get("name").and_then(|v| v.as_str()) == Some(config::DSH_PACKAGE) {
                    let version = doc.get("version").and_then(|v| v.as_str()).unwrap_or("").to_string();
                    let engines = doc
                        .get("engines")
                        .and_then(|e| e.get("node"))
                        .and_then(|n| n.as_str())
                        .map(|s| s.to_string());
                    return Ok((version, engines));
                }
            }
        }
        match dir.parent() {
            Some(parent) => dir = parent.to_path_buf(),
            None => break,
        }
    }
    Err(tr!("未找到目标 DSH 的版本信息").to_string())
}

struct Toolchain {
    entry: dsh::DshEntry,
    dsh_version: String,
    node_version: String,
    node_dir: PathBuf,
    pnpm_version: String,
    pnpm_dir: PathBuf,
}

fn check_shape(instance: &InstanceConfig) -> Result<(), BlockReason> {
    if !cfg!(windows) {
        return Err(BlockReason::UnsupportedPlatform);
    }
    if Settings::validate_profile_name(&instance.profile_or_default()).is_err() {
        return Err(BlockReason::UnsupportedProfile);
    }
    Ok(())
}

/// 自定义 DSH_HOME 必须已存在且已由 DSH 初始化（含 profiles 目录）——
/// 不在未准备的环境里写入半成品。默认/启动器为该实例分配的 home 允许由 DSH 首次初始化。
fn check_home_ready(instance: &InstanceConfig) -> Result<(), BlockReason> {
    if !instance.has_custom_home() {
        return Ok(());
    }
    let home = instance.resolved_home();
    if !home.is_dir() || !home.join("profiles").is_dir() {
        return Err(BlockReason::HomeNotInitialized);
    }
    Ok(())
}

/// 本实例是否可以作为注册/维护目标：
/// 平台、Profile 合法、不是遗留共享环境（与其它实例共用 HOME/Profile）、自定义 HOME 已就绪。
fn check_target(settings: &Settings, instance: &InstanceConfig) -> Result<(), BlockReason> {
    check_shape(instance)?;
    if settings.shared_environment_with(instance).is_some() {
        return Err(BlockReason::LegacySharedEnvironment);
    }
    check_home_ready(instance)?;
    Ok(())
}

fn profile_dir_for(home: &Path, profile: &str) -> PathBuf {
    home.join("profiles").join(profile)
}

fn shape_block_message(reason: BlockReason) -> String {
    match reason {
        BlockReason::UnsupportedPlatform => tr!("当前平台不受支持；仅支持 Windows").to_string(),
        BlockReason::UnsupportedProfile => tr!("Profile 名不合法；请使用字母、数字、连字符、下划线和 ASCII 点号 .（点号不能在开头或结尾）")
            .to_string(),
        BlockReason::LegacySharedEnvironment => tr!(
            "与其它实例共用 HOME 或 Profile，请改为独立环境后再注册。"
        )
        .to_string(),
        BlockReason::HomeNotInitialized => tr!(
            "自定义 DSH_HOME 不存在或尚未由 DSH 初始化（缺少 profiles 目录）；请先在该目录启动一次 DSH，或改用默认路径"
        )
        .to_string(),
        _ => tr!("当前环境不满足注册条件").to_string(),
    }
}

/// Profile 初始化结果（供启动、创建、注册与测试共用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProfileEnsure {
    /// Profile 已存在（`profiles/<profile>/package.json` 存在）。
    Ready,
    /// 自带模板 Profile（web 等），由 DSH 首次启动时自行初始化，这里不写入。
    Shipped,
    /// 本次通过官方 DSH CLI 从 web 模板创建。
    Initialized,
    /// 创建阶段暂时无法初始化（尚无可用 DSH 或自定义 HOME 未初始化），留待安装/启动/注册前重试。
    Deferred,
}

const PROFILE_INIT_TIMEOUT: Duration = Duration::from_secs(90);

/// DSH 自带模板 Profile 名称（rc.4 的 PROFILE_TEMPLATES；其它版本的 shipped 名称由 CLI 报错兜底识别）。
fn is_shipped_profile_name(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "acp" | "web" | "headless" | "sdk" | "sdk-preset" | "sdk-minimal" | "cua-mcp"
    )
}

/// 使用指定 DSH 入口确保 `home/profiles/<profile>` 可用。
///
/// - 只有在 Profile **完全不存在**（`profiles/<profile>` 目录不存在）时，才运行
///   `dsh <profile> --from-default-profile web --dump-config` 由官方机制创建；
/// - 已有 `package.json` 直接视为就绪；目录存在但缺清单一律不覆盖并返回原因；
/// - 失败时清理本次新建的目录并返回可操作原因；不写半成品；
/// - `allow_create_home=false`（自定义 DSH_HOME）要求 HOME 已存在且含 `profiles` 目录。
pub fn ensure_profile_with_entry(
    entry: &dsh::DshEntry,
    home: &Path,
    profile: &str,
    allow_create_home: bool,
) -> Result<ProfileEnsure, String> {
    let _guard = PROFILE_INIT_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let profile = profile.trim();
    if Settings::validate_profile_name(profile).is_err() {
        return Err(tr!("Profile 名不合法；请使用字母、数字、连字符、下划线和 ASCII 点号 .（点号不能在开头或结尾）").to_string());
    }
    if is_shipped_profile_name(profile) {
        return Ok(ProfileEnsure::Shipped);
    }
    let dir = profile_dir_for(home, profile);
    if dir.join("package.json").is_file() {
        return Ok(ProfileEnsure::Ready);
    }
    if dir.exists() {
        return Err(trf!(
            "Profile 目录已存在但缺少 package.json（{}）；不会覆盖，请手动检查或删除该目录后重试",
            dir.display()
        ));
    }
    if !home.exists() {
        if !allow_create_home {
            return Err(tr!(
                "自定义 DSH_HOME 不存在或尚未由 DSH 初始化（缺少 profiles 目录）；请先在该目录启动一次 DSH，或改用默认路径"
            )
            .to_string());
        }
        std::fs::create_dir_all(home)
            .map_err(|e| trf!("创建 DSH_HOME 目录失败：{}", sanitize_io(&e)))?;
    } else if !home.is_dir() {
        return Err(trf!("DSH_HOME 不是目录：{}", home.display()));
    }
    if !allow_create_home && !home.join("profiles").is_dir() {
        return Err(tr!(
            "自定义 DSH_HOME 不存在或尚未由 DSH 初始化（缺少 profiles 目录）；请先在该目录启动一次 DSH，或改用默认路径"
        )
        .to_string());
    }

    let args = vec![
        entry.entry.to_string_lossy().to_string(),
        profile.to_string(),
        "--from-default-profile".to_string(),
        "web".to_string(),
        "--dump-config".to_string(),
    ];
    let envs = vec![("DSH_HOME".to_string(), home.to_string_lossy().to_string())];
    crate::config::log(&format!(
        "initializing DSH profile '{}' in {} via {}",
        profile,
        home.display(),
        entry.entry.display()
    ));
    let out = run_capture(&entry.node, &args, &envs, Some(home), PROFILE_INIT_TIMEOUT);
    let manifest = dir.join("package.json");
    if out.spawn_error.is_none()
        && !out.timed_out
        && out.status == Some(0)
        && manifest.is_file()
    {
        crate::config::log(&format!(
            "initialized DSH profile '{}' in {}",
            profile,
            home.display()
        ));
        return Ok(ProfileEnsure::Initialized);
    }
    let output = sanitize_text(&out.output);
    // 老版本/未知版本自带模板：DSH 会拒绝把它当自定义 Profile 创建，首次启动时由 DSH 自行初始化。
    if output.contains("names shipped profile")
        || output.contains("cannot be a custom profile target")
    {
        crate::config::log(&format!(
            "DSH profile '{}' is a shipped template; skipping init (DSH creates it on boot)",
            profile
        ));
        return Ok(ProfileEnsure::Shipped);
    }
    if dir.exists() {
        let _ = std::fs::remove_dir_all(&dir);
        crate::config::log(&format!(
            "profile init failed; removed newly created profile dir {}",
            dir.display()
        ));
    }
    let detail = if let Some(err) = out.spawn_error {
        trf!("无法启动 DSH 初始化 Profile：{}", sanitize_text(&err))
    } else if out.timed_out {
        tr!("初始化 Profile 超时；未写入半成品").to_string()
    } else if out.status != Some(0) {
        let tail = output
            .lines()
            .rev()
            .take(8)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect::<Vec<_>>()
            .join("\n");
        trf!(
            "初始化 Profile 失败（退出码 {}）：{}",
            exit_text(out.status),
            tail
        )
    } else {
        tr!("DSH 初始化命令成功但未找到 Profile 清单").to_string()
    };
    crate::config::log(&format!(
        "profile init failed for '{}' in {}: {}",
        profile,
        home.display(),
        detail
    ));
    Err(detail)
}

/// 严格确保实例的 Profile 可用（启动、MCP 注册/维护前）：必须已解析到可用 DSH 入口。
pub fn ensure_profile_ready(
    entry: &dsh::DshEntry,
    instance: &InstanceConfig,
) -> Result<ProfileEnsure, String> {
    let home = instance.resolved_home();
    let profile = instance.profile_or_default();
    ensure_profile_with_entry(entry, &home, &profile, !instance.has_custom_home())
}

/// 严格初始化实例 Profile（入口按「自管已装版本优先，其次全局安装」解析）。
/// 没有可用 DSH 入口时返回明确错误。
pub fn ensure_instance_profile(instance: &InstanceConfig) -> Result<ProfileEnsure, String> {
    let profile = instance.profile_or_default();
    if is_shipped_profile_name(&profile) {
        return Ok(ProfileEnsure::Shipped);
    }
    let entry = dsh::resolve_profile_init_entry(instance)
        .ok_or_else(|| tr!("未找到可用的 DSH，无法初始化 Profile；请先安装 DSH。").to_string())?;
    ensure_profile_ready(&entry, instance)
}

/// 新建实例时尽力初始化 Profile：
/// - 自带模板 Profile / 尚无可用 DSH / 自定义 HOME 不存在或未初始化 → 延后（返回 `Deferred`）；
/// - 有可用入口且可以初始化时执行官方初始化；真实失败返回带上下文的错误（调用方中止创建）。
pub fn ensure_profile_on_create(instance: &InstanceConfig) -> Result<ProfileEnsure, String> {
    let profile = instance.profile_or_default();
    if is_shipped_profile_name(&profile) {
        return Ok(ProfileEnsure::Shipped);
    }
    let home = instance.resolved_home();
    if instance.has_custom_home() && (!home.is_dir() || !home.join("profiles").is_dir()) {
        crate::config::log(&format!(
            "profile init deferred for {}: custom DSH_HOME is missing or not initialized",
            instance.id
        ));
        return Ok(ProfileEnsure::Deferred);
    }
    let Some(entry) = dsh::resolve_profile_init_entry(instance) else {
        crate::config::log(&format!(
            "profile init deferred for {}: no usable DSH entry yet",
            instance.id
        ));
        return Ok(ProfileEnsure::Deferred);
    };
    ensure_profile_with_entry(&entry, &home, &profile, !instance.has_custom_home())
        .map_err(|e| trf!("初始化实例 Profile 失败：{}", e))
}

/// 目标 DSH 版本号是否是合法的语义化版本（不绑定具体版本；Node/CLI 能力在运行时另行探测）。
/// 只做语法校验：`major.minor.patch` 可带 `-prerelease` / `+build`，不接受空白或其它杂项。
fn valid_dsh_version(version: &str) -> bool {
    let s = version.trim().trim_start_matches(['v', 'V']);
    if s.is_empty() || s.chars().any(|c| c.is_whitespace()) {
        return false;
    }
    let core_end = s.find(['-', '+']).unwrap_or(s.len());
    let core = &s[..core_end];
    let parts: Vec<&str> = core.split('.').collect();
    if parts.len() != 3
        || parts
            .iter()
            .any(|p| p.is_empty() || !p.chars().all(|c| c.is_ascii_digit()))
    {
        return false;
    }
    let rest = &s[core_end..];
    if let Some(r) = rest.strip_prefix('-') {
        let (pre, build) = match r.split_once('+') {
            Some((pre, build)) => (pre, Some(build)),
            None => (r, None),
        };
        return valid_semver_ident(pre) && build.map_or(true, valid_semver_ident);
    }
    if let Some(build) = rest.strip_prefix('+') {
        return valid_semver_ident(build);
    }
    rest.is_empty()
}

fn valid_semver_ident(text: &str) -> bool {
    !text.is_empty()
        && text
            .split('.')
            .all(|seg| !seg.is_empty() && seg.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'))
}

fn invalid_dsh_version_message(version: &str) -> String {
    let shown = if version.trim().is_empty() {
        tr!("未知").to_string()
    } else {
        sanitize_text(version.trim())
    };
    trf!("目标 DSH 版本无效或缺失（{}）；只提示、不写入", shown)
}

fn check_local_prereqs(settings: &Settings, instance: &InstanceConfig) -> Result<String, (BlockReason, String)> {
    if let Err(reason) = check_target(settings, instance) {
        return Err((reason, shape_block_message(reason)));
    }
    let entry = dsh::resolve_entry_for_instance(instance)
        .map_err(|e| (BlockReason::DshEntryUnavailable, sanitize_text(&e)))?;
    check_entry_version(&entry.entry)
}

/// 已解析到目标入口后的轻量版本检查（读 package.json，不启动子进程）：
/// 只要求版本存在且可解析，不绑定具体版本；实际 CLI 能力在 [`resolve_toolchain`] 里探测
/// （Node engines 不匹配只记警告，不阻断）。
fn check_entry_version(entry: &Path) -> Result<String, (BlockReason, String)> {
    let (version, _engines) = dsh_package_metadata(entry)
        .map_err(|e| (BlockReason::DshEntryUnavailable, sanitize_text(&e)))?;
    if !valid_dsh_version(&version) {
        return Err((
            BlockReason::UnsupportedDshVersion,
            invalid_dsh_version_message(&version),
        ));
    }
    Ok(version)
}

/// 运行时探测目标 DSH CLI 是否具备受管注册依赖的能力：只读 `--help`（临时空 DSH_HOME），
/// 要求帮助文本声明 `plugin`、`--profile` 与 `--dump-config`。不绑定任何 DSH 版本号。
fn probe_registration_cli(entry: &dsh::DshEntry) -> Result<(), String> {
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let scratch = config::data_dir().join(format!(
        "DSH-Launch-Console-cli-probe-{}-{}",
        std::process::id(),
        seq
    ));
    let _ = fs::create_dir_all(&scratch);
    let args = vec![
        entry.entry.to_string_lossy().to_string(),
        "--help".to_string(),
    ];
    let envs = vec![(
        "DSH_HOME".to_string(),
        scratch.to_string_lossy().to_string(),
    )];
    let out = run_capture(&entry.node, &args, &envs, Some(&scratch), PROBE_TIMEOUT);
    let _ = fs::remove_dir_all(&scratch);
    if let Some(err) = out.spawn_error {
        return Err(trf!("无法启动目标 DSH 命令行：{}", sanitize_text(&err)));
    }
    if out.timed_out {
        return Err(tr!("目标 DSH 命令行 --help 探测超时").to_string());
    }
    if out.status != Some(0) {
        return Err(trf!(
            "目标 DSH 命令行 --help 退出码异常（{}）",
            exit_text(out.status)
        ));
    }
    if !cli_help_supports_registration(&out.output) {
        return Err(tr!(
            "目标 DSH 命令行帮助中缺少 plugin / --profile / --dump-config"
        )
        .to_string());
    }
    Ok(())
}

/// 帮助文本是否声明了受管注册/维护依赖的命令能力（只比较能力关键字，不比较 DSH 版本号）。
fn cli_help_supports_registration(help: &str) -> bool {
    help.contains("plugin") && help.contains("--profile") && help.contains("--dump-config")
}

/// Node engines 不匹配/缺失只产生警告文本（用于日志），不再作为注册/维护的硬阻断条件。
fn node_engines_warning(
    node: SemVer,
    dsh_version: &str,
    engines: Option<&str>,
) -> Option<String> {
    match engines {
        Some(range) if !satisfies_range(node, range) => Some(format!(
            "Node {} does not satisfy DSH {} engines.node {}; continuing with actual CLI preflight",
            format_semver(node),
            dsh_version,
            range
        )),
        None => Some(format!(
            "DSH {} does not declare engines.node; continuing with actual CLI preflight",
            dsh_version
        )),
        _ => None,
    }
}

fn resolve_toolchain(instance: &InstanceConfig) -> Result<Toolchain, (BlockReason, String)> {
    if let Err(reason) = check_shape(instance) {
        return Err((reason, shape_block_message(reason)));
    }
    let entry = dsh::resolve_entry_for_instance(instance)
        .map_err(|e| (BlockReason::DshEntryUnavailable, sanitize_text(&e)))?;
    let (dsh_version, engines_node) = dsh_package_metadata(&entry.entry)
        .map_err(|e| (BlockReason::DshEntryUnavailable, sanitize_text(&e)))?;
    if !valid_dsh_version(&dsh_version) {
        return Err((
            BlockReason::UnsupportedDshVersion,
            invalid_dsh_version_message(&dsh_version),
        ));
    }
    if entry.node.as_os_str().is_empty() {
        return Err((
            BlockReason::NodeIncompatible,
            tr!("未找到 Node.js；请先安装 Node.js").to_string(),
        ));
    }
    let node_semver = probe_semver(&entry.node, &["--version"]).map_err(|e| {
        (
            BlockReason::NodeIncompatible,
            trf!("无法读取 Node 版本：{}", sanitize_text(&e)),
        )
    })?;
    // Node engines 只记录警告，不再硬阻断：以实际启动该 DSH 的 Node 走官方 CLI 预检与事务流程，
    // 真实失败才阻断（实测 Node 24.16 可运行声明 ^24.22.3 的 DSH 0.3.0-rc.4）。
    if let Some(warning) = node_engines_warning(node_semver, &dsh_version, engines_node.as_deref()) {
        crate::config::log(&format!("mcp preflight warning: {}", sanitize_text(&warning)));
    }
    probe_registration_cli(&entry).map_err(|detail| {
        (
            BlockReason::UnsupportedDshCli,
            trf!(
                "目标 DSH 命令行能力不满足 MCP 注册要求（{}）；只提示、不写入",
                detail
            ),
        )
    })?;
    let pnpm_path = dsh::which("pnpm").ok_or_else(|| {
        (
            BlockReason::PnpmUnavailable,
            tr!("未找到 pnpm；请安装 pnpm（≥10）并确保在 PATH 中").to_string(),
        )
    })?;
    let pnpm_semver = probe_semver(&pnpm_path, &["--version"]).map_err(|e| {
        (
            BlockReason::PnpmUnavailable,
            trf!("无法读取 pnpm 版本：{}", sanitize_text(&e)),
        )
    })?;
    if pnpm_semver.major < MIN_PNPM_MAJOR {
        return Err((
            BlockReason::PnpmIncompatible,
            trf!("pnpm 版本 {} 过低（需要 ≥10）；请升级 pnpm", format_semver(pnpm_semver)),
        ));
    }
    let node_dir = entry.node.parent().map(|p| p.to_path_buf()).unwrap_or_default();
    let pnpm_dir = pnpm_path.parent().map(|p| p.to_path_buf()).unwrap_or_default();
    Ok(Toolchain {
        entry,
        dsh_version,
        node_version: format_semver(node_semver),
        node_dir,
        pnpm_version: format_semver(pnpm_semver),
        pnpm_dir,
    })
}

fn toolchain_path(tc: &Toolchain) -> String {
    let base = std::env::var_os("PATH").unwrap_or_default();
    let mut paths: Vec<PathBuf> = Vec::new();
    if !tc.node_dir.as_os_str().is_empty() {
        paths.push(tc.node_dir.clone());
    }
    if !tc.pnpm_dir.as_os_str().is_empty() {
        paths.push(tc.pnpm_dir.clone());
    }
    paths.extend(std::env::split_paths(&base));
    std::env::join_paths(&paths)
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|_| base.to_string_lossy().to_string())
}

fn run_dsh(
    tc: &Toolchain,
    home: &Path,
    args: &[String],
    timeout: Duration,
    cwd: Option<&Path>,
) -> CmdOutcome {
    let envs = vec![
        ("DSH_HOME".to_string(), home.to_string_lossy().to_string()),
        ("PATH".to_string(), toolchain_path(tc)),
    ];
    run_capture(&tc.entry.node, args, &envs, cwd, timeout)
}

fn plugin_args(tc: &Toolchain, profile: &str, rest: &[&str]) -> Vec<String> {
    let mut args = vec![tc.entry.entry.to_string_lossy().to_string()];
    args.push("plugin".into());
    args.push("--profile".into());
    args.push(profile.to_string());
    args.extend(rest.iter().map(|s| s.to_string()));
    args
}

fn run_plugin_add(
    tc: &Toolchain,
    home: &Path,
    profile: &str,
    bundle_dir: &Path,
    timeout: Duration,
) -> CmdOutcome {
    let bundle = bundle_dir.to_string_lossy().to_string();
    let args = plugin_args(tc, profile, &["add", bundle.as_str(), "--offline"]);
    run_dsh(tc, home, &args, timeout, Some(home))
}

fn run_plugin_remove(
    tc: &Toolchain,
    home: &Path,
    profile: &str,
    package_name: &str,
    timeout: Duration,
) -> CmdOutcome {
    let args = plugin_args(tc, profile, &["remove", package_name, "--config.offline=true"]);
    run_dsh(tc, home, &args, timeout, Some(home))
}

fn run_dump_config(tc: &Toolchain, home: &Path, profile: &str) -> CmdOutcome {
    run_dump_config_with_timeout(tc, home, profile, DUMP_CONFIG_TIMEOUT)
}

fn run_dump_config_with_timeout(
    tc: &Toolchain,
    home: &Path,
    profile: &str,
    timeout: Duration,
) -> CmdOutcome {
    let args = vec![
        tc.entry.entry.to_string_lossy().to_string(),
        "--profile".into(),
        profile.to_string(),
        "--dump-config".into(),
    ];
    run_dsh(tc, home, &args, timeout.min(DUMP_CONFIG_TIMEOUT), Some(home))
}

// ------------------------------------------------------------------ 文件与记录

fn atomic_write(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let dir = path.parent().ok_or_else(|| tr!("目标路径没有父目录").to_string())?;
    fs::create_dir_all(dir).map_err(|e| trf!("创建目录失败：{}", sanitize_io(&e)))?;
    let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("record");
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = dir.join(format!(".{}.tmp-{}-{}", name, std::process::id(), seq));
    let result = (|| -> std::io::Result<()> {
        let mut f = File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        drop(f);
        fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result.map_err(|e| trf!("写文件失败：{}", sanitize_io(&e)))
}

fn load_index(layout: &Layout, instance_id: &str) -> Result<(RegistrationIndex, bool), String> {
    let path = layout.record_file(instance_id);
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok((RegistrationIndex::default(), false))
        }
        Err(e) => return Err(trf!("注册记录无法读取：{}", sanitize_io(&e))),
    };
    let doc: Value = serde_json::from_str(&text)
        .map_err(|_| tr!("注册记录不是合法 JSON；不覆盖").to_string())?;
    let format_version = doc.get("format_version").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    if format_version != RECORD_FORMAT_VERSION {
        return Err(trf!("不支持的注册记录格式版本：{}；不覆盖", format_version));
    }
    let index: RegistrationIndex = serde_json::from_value(doc)
        .map_err(|_| tr!("注册记录字段不完整或类型不对；不覆盖").to_string())?;
    if index.format_version != RECORD_FORMAT_VERSION {
        return Err(tr!("注册记录格式版本不匹配；不覆盖").to_string());
    }
    for (key, record) in &index.profiles {
        if record.format_version != RECORD_FORMAT_VERSION {
            return Err(tr!("注册记录条目的格式版本不匹配；不覆盖").to_string());
        }
        if record.instance_id != instance_id {
            return Err(tr!("注册记录属于其它实例，归属不明；不覆盖").to_string());
        }
        if *key != profile_key(&record.profile) {
            return Err(tr!("注册记录的 Profile 键不匹配；不覆盖").to_string());
        }
    }
    Ok((index, true))
}

fn store_index(layout: &Layout, instance_id: &str, index: &RegistrationIndex) -> Result<(), String> {
    let path = layout.record_file(instance_id);
    if index.profiles.is_empty() {
        match fs::remove_file(&path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(trf!("删除注册记录失败：{}", sanitize_io(&e))),
        }
        let _ = fs::remove_dir(layout.integration_dir(instance_id).join(BUNDLES_DIR));
        let _ = fs::remove_dir(layout.integration_dir(instance_id));
        return Ok(());
    }
    let mut copy = index.clone();
    copy.format_version = RECORD_FORMAT_VERSION;
    let mut text = serde_json::to_string_pretty(&copy)
        .map_err(|e| trf!("序列化注册记录失败：{}", sanitize_text(&e.to_string())))?;
    text.push('\n');
    atomic_write(&path, text.as_bytes())
}

#[derive(Debug, Clone, Default)]
struct ProfileManifestInfo {
    exists: bool,
    dependencies: BTreeMap<String, String>,
    bundles: Vec<String>,
}

fn read_profile_manifest(profile_dir: &Path) -> Result<ProfileManifestInfo, String> {
    let path = profile_dir.join("package.json");
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(ProfileManifestInfo::default())
        }
        Err(e) => return Err(trf!("Profile 配置无法读取：{}", sanitize_io(&e))),
    };
    let doc: Value = serde_json::from_str(&text)
        .map_err(|_| tr!("Profile 配置不是合法 JSON；不覆盖").to_string())?;
    let mut info = ProfileManifestInfo { exists: true, ..Default::default() };
    if let Some(deps) = doc.get("dependencies").and_then(|d| d.as_object()) {
        for (name, value) in deps {
            info.dependencies.insert(
                name.clone(),
                value.as_str().map(|s| s.to_string()).unwrap_or_default(),
            );
        }
    }
    if let Some(bundles) = doc.pointer("/dsh/profile/bundles").and_then(|b| b.as_array()) {
        info.bundles = bundles
            .iter()
            .filter_map(|v| v.as_str().map(|s| s.to_string()))
            .collect();
    }
    Ok(info)
}

// ------------------------------------------------------------------ 事务保护：快照 / 演练 / 回滚

/// 启动器写 Profile 之前备份的受管文件快照（只含官方 plugin 命令可能改动的配置/锁文件）。
#[derive(Debug, Clone, PartialEq, Eq)]
struct ProfileSnapshot {
    package_json: Option<Vec<u8>>,
    cordis_patch: Option<Vec<u8>>,
    cordis_yml: Option<Vec<u8>>,
    pnpm_lock: Option<Vec<u8>>,
    pnpm_workspace: Option<Vec<u8>>,
}

const PROFILE_SNAPSHOT_FILES: [&str; 5] = [
    "package.json",
    "cordis.patch.yml",
    "cordis.yml",
    "pnpm-lock.yaml",
    "pnpm-workspace.yaml",
];

fn read_profile_snapshot(profile_dir: &Path) -> ProfileSnapshot {
    let read = |name: &str| fs::read(profile_dir.join(name)).ok();
    ProfileSnapshot {
        package_json: read(PROFILE_SNAPSHOT_FILES[0]),
        cordis_patch: read(PROFILE_SNAPSHOT_FILES[1]),
        cordis_yml: read(PROFILE_SNAPSHOT_FILES[2]),
        pnpm_lock: read(PROFILE_SNAPSHOT_FILES[3]),
        pnpm_workspace: read(PROFILE_SNAPSHOT_FILES[4]),
    }
}

fn snapshot_files(snapshot: &ProfileSnapshot) -> [&Option<Vec<u8>>; 5] {
    [
        &snapshot.package_json,
        &snapshot.cordis_patch,
        &snapshot.cordis_yml,
        &snapshot.pnpm_lock,
        &snapshot.pnpm_workspace,
    ]
}

/// 回滚本次写入：恢复启动器写前的配置/锁文件，移除本次安装的受管 Bundle 链接。
fn restore_profile_snapshot(profile_dir: &Path, snapshot: &ProfileSnapshot) -> Result<(), String> {
    for (name, original) in PROFILE_SNAPSHOT_FILES.iter().zip(snapshot_files(snapshot)) {
        let path = profile_dir.join(name);
        match original {
            Some(bytes) => atomic_write(&path, bytes)?,
            None => match fs::remove_file(&path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(trf!("删除 {} 失败：{}", name, sanitize_io(&e))),
            },
        }
    }
    Ok(())
}

/// 删除 node_modules 下的受管包链接（不跟随链接目标）。
fn remove_package_link(profile_dir: &Path, package_name: &str) {
    let link = profile_dir.join("node_modules").join(package_name);
    let Ok(meta) = fs::symlink_metadata(&link) else { return };
    if meta.file_type().is_dir() {
        if fs::remove_dir(&link).is_err() {
            let _ = fs::remove_dir_all(&link);
        }
    } else {
        let _ = fs::remove_file(&link);
    }
}

/// 原子写失败/校验失败时，只回滚启动器自己的修改：
/// 优先用官方 plugin remove 撤回，再用写入前的快照恢复配置文件并清理受管包链接。
fn rollback_registration_write(
    tc: &Toolchain,
    home: &Path,
    profile: &str,
    profile_dir: &Path,
    bundle_dir: &Path,
    package_name: &str,
    snapshot: &ProfileSnapshot,
    timeout: Duration,
) -> bool {
    let _ = run_plugin_remove(tc, home, profile, package_name, timeout);
    let restored = restore_profile_snapshot(profile_dir, snapshot).is_ok();
    remove_package_link(profile_dir, package_name);
    let manifest = read_profile_manifest(profile_dir).unwrap_or_default();
    let clean = restored
        && !manifest.dependencies.contains_key(package_name)
        && !manifest.bundles.iter().any(|b| b == package_name);
    if clean {
        let _ = fs::remove_dir_all(bundle_dir);
    }
    clean
}

/// 在 Windows/Unix 上建立目录链接（Windows 用目录联接，避免需要符号链接权限）。
fn make_dir_link(link: &Path, target: &Path) -> Result<(), String> {
    if let Some(parent) = link.parent() {
        fs::create_dir_all(parent).map_err(|e| sanitize_io(&e))?;
    }
    #[cfg(windows)]
    {
        let status = crate::procs::hidden_command(Path::new("cmd"))
            .args(["/C", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map_err(|e| sanitize_io(&e))?;
        if !status.success() {
            return Err(tr!("创建目录联接失败").to_string());
        }
    }
    #[cfg(not(windows))]
    {
        std::os::unix::fs::symlink(target, link).map_err(|e| sanitize_io(&e))?;
    }
    Ok(())
}

/// 清理临时演练目录（先移除目录链接，避免递归删除跟随链接进入真实目录）。
fn remove_rehearsal_dir(root: &Path) {
    #[cfg(windows)]
    {
        let _ = crate::procs::hidden_command(Path::new("cmd"))
            .args(["/C", "rmdir", "/S", "/Q"])
            .arg(root)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(not(windows))]
    {
        let _ = fs::remove_dir_all(root);
    }
}

/// 在临时副本里演练「把本启动器的 Bundle 加入目标 Profile」并用目标 DSH 的
/// `--dump-config` 校验组合配置。**不改动真实 Profile 的 manifest / node_modules**：
/// 只在临时 DSH_HOME 里复制清单与配置、并为真实 node_modules 下的各个包建立只读目录链接。
fn rehearse_registration_profile(
    tc: &Toolchain,
    layout: &Layout,
    instance: &InstanceConfig,
    names: &Names,
    bundle_dir: &Path,
    expected_fields: &ManagedFields,
    timeout: Duration,
) -> Result<(), String> {
    let home = instance.resolved_home();
    let profile = instance.profile_or_default();
    let real_profile_dir = profile_dir_for(&home, &profile);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_root = layout
        .integration_dir(&instance.id)
        .join(".rehearsal")
        .join(format!("{}-{}", std::process::id(), seq));
    let tmp_home = tmp_root.join("home");
    let tmp_profile = profile_dir_for(&tmp_home, &profile);
    let cleanup = |root: &Path| remove_rehearsal_dir(root);
    let build = (|| -> Result<(), String> {
        fs::create_dir_all(&tmp_profile).map_err(|e| sanitize_io(&e))?;
        // 清单：真实 profile 存在时以其为蓝本；不存在（DSH 首次初始化）时用最小模板。
        let mut manifest: Value = match fs::read_to_string(real_profile_dir.join("package.json"))
            .ok()
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        {
            Some(v) if v.is_object() => v,
            _ => serde_json::json!({
                "name": format!("dsh-profile-{}", profile),
                "private": true,
                "dsh": { "profile": { "bundles": ["@deepseek-ai/dsh-base", "@deepseek-ai/dsh-web-app"] } },
                "dependencies": {}
            }),
        };
        let bundle_spec = format!("link:{}", bundle_dir.to_string_lossy().replace('\\', "/"));
        if let Some(obj) = manifest.as_object_mut() {
            let deps = obj
                .entry("dependencies".to_string())
                .or_insert_with(|| serde_json::json!({}));
            if let Some(deps) = deps.as_object_mut() {
                deps.insert(names.package_name.clone(), Value::String(bundle_spec));
            } else {
                *deps = serde_json::json!({ names.package_name.clone(): bundle_spec });
            }
            let dsh = obj.entry("dsh".to_string()).or_insert_with(|| serde_json::json!({}));
            let profile_obj = dsh
                .as_object_mut()
                .ok_or_else(|| tr!("Profile 清单格式不正确").to_string())?
                .entry("profile".to_string())
                .or_insert_with(|| serde_json::json!({}));
            let bundles = profile_obj
                .as_object_mut()
                .ok_or_else(|| tr!("Profile 清单格式不正确").to_string())?
                .entry("bundles".to_string())
                .or_insert_with(|| serde_json::json!([]));
            if let Some(list) = bundles.as_array_mut() {
                if !list.iter().any(|v| v.as_str() == Some(names.package_name.as_str())) {
                    list.push(Value::String(names.package_name.clone()));
                }
            }
        }
        let text = serde_json::to_string_pretty(&manifest)
            .map_err(|e| trf!("生成演练 Profile 清单失败：{}", sanitize_text(&e.to_string())))?;
        fs::write(tmp_profile.join("package.json"), text).map_err(|e| sanitize_io(&e))?;
        // 复制与组合配置相关的配置文件（只读副本）。
        for name in ["cordis.patch.yml", "cordis.yml", "pnpm-workspace.yaml", "pnpm-lock.yaml"] {
            let src = real_profile_dir.join(name);
            if src.is_file() {
                let _ = fs::copy(&src, tmp_profile.join(name));
            }
        }
        // 把真实 profile 的 node_modules 顶层条目以目录链接方式挂进临时目录（只读组合用）。
        let real_nm = real_profile_dir.join("node_modules");
        let tmp_nm = tmp_profile.join("node_modules");
        fs::create_dir_all(&tmp_nm).map_err(|e| sanitize_io(&e))?;
        if let Ok(rd) = fs::read_dir(&real_nm) {
            for entry in rd.flatten() {
                let name = entry.file_name();
                let name_str = name.to_string_lossy().to_string();
                if name_str == "@dsh-launch-console" {
                    continue; // 由下面单独构造：其它受管包链接 + 本次演练 bundle
                }
                let src = entry.path();
                let dst = tmp_nm.join(&name);
                let meta = fs::symlink_metadata(&src).map_err(|e| sanitize_io(&e))?;
                if meta.file_type().is_dir() {
                    make_dir_link(&dst, &src)?;
                } else {
                    let _ = fs::copy(&src, &dst);
                }
            }
        }
        // 其它启动器受管包（如有）链接到原位置；本次 bundle 链接到已生成的 Bundle 源。
        let real_scope = real_nm.join("@dsh-launch-console");
        let tmp_scope = tmp_nm.join("@dsh-launch-console");
        fs::create_dir_all(&tmp_scope).map_err(|e| sanitize_io(&e))?;
        if let Ok(rd) = fs::read_dir(&real_scope) {
            for entry in rd.flatten() {
                let name = entry.file_name();
                if name.to_string_lossy() == names.package_name.rsplit('/').next().unwrap_or("") {
                    continue;
                }
                let _ = make_dir_link(&tmp_scope.join(&name), &entry.path());
            }
        }
        let pkg_leaf = names.package_name.rsplit('/').next().unwrap_or(&names.package_name);
        make_dir_link(&tmp_scope.join(pkg_leaf), bundle_dir)?;
        // 运行目标 DSH 的 --dump-config（DSH_HOME 指向临时副本，真实 Profile 完全不动）。
        let out = run_dump_config_with_timeout(tc, &tmp_home, &profile, timeout.min(DUMP_CONFIG_TIMEOUT));
        if out.timed_out {
            return Err(tr!("临时副本 --dump-config 演练超时；未写入真实 Profile").to_string());
        }
        if !out.ok() {
            let tail = make_log_tail(&out.output).join(" | ");
            return Err(if tail.is_empty() {
                tr!("临时副本 --dump-config 演练失败；未写入真实 Profile").to_string()
            } else {
                trf!(
                    "临时副本 --dump-config 演练失败（{}）；未写入真实 Profile",
                    tail
                )
            });
        }
        match parse_composed_managed(&out.output, &names.row_id, &names.server_name) {
            ComposedManagedOutcome::Ok(fields) if &fields == expected_fields => Ok(()),
            ComposedManagedOutcome::Ok(_) => {
                Err(tr!("临时副本演练的受管字段与生成内容不一致；未写入真实 Profile").to_string())
            }
            ComposedManagedOutcome::Disabled => {
                Err(tr!("临时副本演练中受管条目被禁用；未写入真实 Profile").to_string())
            }
            ComposedManagedOutcome::Missing => {
                Err(tr!("临时副本演练中未找到受管条目；未写入真实 Profile").to_string())
            }
            ComposedManagedOutcome::Conflict(message) => Err(message),
        }
    })();
    cleanup(&tmp_root);
    build
}

/// 只比较 profile 清单中「启动器受管部分之外」的内容是否与写入前一致。
/// 用于证明官方 plugin add 只改了启动器自己的依赖条目与 bundle 选择。
fn manifest_only_managed_changed(
    before: Option<&[u8]>,
    after: &[u8],
    package_name: &str,
) -> Result<(), String> {
    let after_doc: Value = serde_json::from_slice(after)
        .map_err(|_| tr!("Profile 配置不是合法 JSON；不覆盖").to_string())?;
    let Some(before_bytes) = before else {
        return Ok(()); // 首次初始化：没有可比较的旧清单
    };
    let Ok(before_doc) = serde_json::from_slice::<Value>(before_bytes) else {
        return Ok(());
    };
    fn strip(mut doc: Value, package_name: &str) -> Value {
        if let Some(obj) = doc.as_object_mut() {
            if let Some(deps) = obj.get_mut("dependencies").and_then(|d| d.as_object_mut()) {
                deps.remove(package_name);
                if deps.is_empty() {
                    obj.remove("dependencies");
                }
            }
            if let Some(dsh) = obj.get_mut("dsh").and_then(|d| d.as_object_mut()) {
                if let Some(profile) = dsh.get_mut("profile").and_then(|p| p.as_object_mut()) {
                    if let Some(bundles) = profile.get_mut("bundles").and_then(|b| b.as_array_mut()) {
                        bundles.retain(|v| v.as_str() != Some(package_name));
                        if bundles.is_empty() {
                            profile.remove("bundles");
                        }
                    }
                    if profile.is_empty() {
                        dsh.remove("profile");
                    }
                }
                if dsh.is_empty() {
                    obj.remove("dsh");
                }
            }
        }
        doc
    }
    if strip(before_doc, package_name) != strip(after_doc, package_name) {
        return Err(tr!(
            "Profile 配置中除启动器受管条目外还有其它变化；不覆盖，按失败回滚"
        )
        .to_string());
    }
    Ok(())
}

fn normalized_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        out.push(comp.as_os_str());
    }
    out
}

fn path_equals(a: &Path, b: &Path) -> bool {
    let ca = fs::canonicalize(a).unwrap_or_else(|_| normalized_path(a));
    let cb = fs::canonicalize(b).unwrap_or_else(|_| normalized_path(b));
    #[cfg(windows)]
    {
        ca.to_string_lossy().eq_ignore_ascii_case(&cb.to_string_lossy())
    }
    #[cfg(not(windows))]
    {
        ca == cb
    }
}

fn spec_matches_bundle(spec: &str, bundle_dir: &Path, profile_dir: &Path) -> bool {
    let raw = spec
        .strip_prefix("link:")
        .or_else(|| spec.strip_prefix("file:"))
        .unwrap_or(spec);
    let path = Path::new(raw);
    let resolved = if path.is_absolute() { path.to_path_buf() } else { profile_dir.join(path) };
    path_equals(&resolved, bundle_dir)
}

fn composed_counts(text: &str, server_name: &str, row_id: &str) -> (usize, usize) {
    let mut servers = 0usize;
    let mut rows = 0usize;
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("serverName:") {
            if rest.trim().trim_matches(['\'', '"']) == server_name {
                servers += 1;
            }
        } else if let Some(rest) = trimmed.strip_prefix("- id:") {
            if rest.trim().trim_matches(['\'', '"']) == row_id {
                rows += 1;
            }
        }
    }
    (servers, rows)
}

fn composed_check(
    tc: &Toolchain,
    _layout: &Layout,
    instance: &InstanceConfig,
    names: &Names,
    expect_present: bool,
) -> Result<(), (RegistrationCode, String)> {
    let home = instance.resolved_home();
    let profile = instance.profile_or_default();
    let out = run_dump_config(tc, &home, &profile);
    if !out.ok() {
        let tail = make_log_tail(&out.output);
        let detail = tail.join(" | ");
        let message = if out.timed_out {
            if detail.is_empty() {
                tr!("读取 Profile 组合配置超时").to_string()
            } else {
                trf!("读取 Profile 组合配置超时：{}", detail)
            }
        } else if out.spawn_error.is_some() {
            if detail.is_empty() {
                tr!("无法启动 DSH 读取 Profile 组合配置").to_string()
            } else {
                trf!("无法启动 DSH 读取 Profile 组合配置：{}", detail)
            }
        } else if detail.is_empty() {
            trf!("读取 Profile 组合配置失败（退出码 {}）", exit_text(out.status))
        } else {
            trf!("读取 Profile 组合配置失败（退出码 {}）：{}", exit_text(out.status), detail)
        };
        return Err((RegistrationCode::Failed, message));
    }
    let (servers, rows) = composed_counts(&out.output, &names.server_name, &names.row_id);
    if expect_present {
        if servers == 1 && rows == 1 {
            Ok(())
        } else if servers > 1 || rows > 1 {
            Err((
                RegistrationCode::Conflict,
                tr!("组合配置中出现重复的受管条目或服务名；不覆盖").to_string(),
            ))
        } else {
            Err((
                RegistrationCode::Failed,
                tr!("组合配置中未找到受管条目，复核未通过").to_string(),
            ))
        }
    } else if servers > 0 || rows > 0 {
        Err((
            RegistrationCode::Conflict,
            tr!("Profile 中已有同名 MCP 服务或条目（旧条目/手改/重复）；不覆盖").to_string(),
        ))
    } else {
        Ok(())
    }
}

impl RegistrationResult {
    fn base(code: RegistrationCode, instance_id: &str, profile: &str) -> Self {
        Self {
            code,
            ok: code.ok(),
            changed: false,
            timed_out: false,
            instance_id: instance_id.to_string(),
            profile: profile.to_string(),
            registration_id: None,
            server_name: None,
            authorization_mode: None,
            message: String::new(),
            log_tail: Vec::new(),
        }
    }

    fn with_message(mut self, message: impl AsRef<str>) -> Self {
        self.message = sanitize_text(message.as_ref());
        self
    }

    fn with_record(mut self, record: &ProfileRegistration) -> Self {
        self.registration_id = Some(record.registration_id.clone());
        self.server_name = Some(record.server_name.clone());
        self.authorization_mode = Some(record.authorization_mode);
        self
    }
}

impl ProfileRegistration {
    #[allow(clippy::too_many_arguments)]
    fn new(
        layout: &Layout,
        instance: &InstanceConfig,
        names: &Names,
        registration_id: String,
        authorization_mode: AuthorizationMode,
        digest: String,
        dsh_version: String,
        now: u64,
        check_message: String,
    ) -> Self {
        Self {
            format_version: RECORD_FORMAT_VERSION,
            registration_id,
            instance_id: instance.id.clone(),
            profile: instance.profile_or_default(),
            dsh_home: config::normalized_home_path(&instance.resolved_home())
                .to_string_lossy()
                .to_string(),
            package_name: names.package_name.clone(),
            row_id: names.row_id.clone(),
            server_name: names.server_name.clone(),
            program_path: layout.program.to_string_lossy().to_string(),
            launcher_version: env!("CARGO_PKG_VERSION").to_string(),
            dsh_version,
            transport: "stdio".to_string(),
            authorization_mode,
            auto_maintenance: false,
            managed_digest: digest,
            managed_fields_digest: String::new(),
            config_updated_at: now,
            last_check: CheckSummary {
                status: "registered".to_string(),
                at: now,
                message: sanitize_text(&check_message),
            },
            last_verified_at: None,
            disabled: false,
            disabled_at: 0,
        }
    }
}

fn new_registration_id(instance_id: &str, profile: &str) -> String {
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let pid = std::process::id();
    let hash = fnv1a64(
        format!("{}|{}|{}|{}|{}", instance_id, profile, nanos, pid, seq).as_bytes(),
    );
    format!("reg-{:x}-{:x}-{:016x}", nanos as u64, pid, hash)
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn verify_record_files(
    record: &ProfileRegistration,
    layout: &Layout,
    instance: &InstanceConfig,
    names: &Names,
    require_current_program: bool,
) -> Result<(), String> {
    if record.format_version != RECORD_FORMAT_VERSION {
        return Err(tr!("注册记录格式版本不匹配").to_string());
    }
    if record.instance_id != instance.id {
        return Err(tr!("注册记录属于其它实例，归属不明").to_string());
    }
    let profile = instance.profile_or_default();
    if record.profile != profile {
        return Err(tr!("注册记录的 Profile 与当前不一致").to_string());
    }
    if config::normalized_home_key(Path::new(&record.dsh_home))
        != config::normalized_home_key(&instance.resolved_home())
    {
        return Err(tr!("注册记录绑定的 DSH_HOME 与当前实例不一致").to_string());
    }
    if record.package_name != names.package_name
        || record.row_id != names.row_id
        || record.server_name != names.server_name
    {
        return Err(tr!("注册记录的受管标识与当前实例不一致").to_string());
    }
    if record.registration_id.trim().is_empty()
        || record.registration_id.chars().any(|c| c.is_control())
        || record.launcher_version.trim().is_empty()
    {
        return Err(tr!("注册记录字段不完整").to_string());
    }
    if record.transport != "stdio" {
        return Err(tr!("注册记录的传输类型不是 stdio").to_string());
    }
    if !valid_dsh_version(&record.dsh_version) {
        return Err(tr!("注册记录的 DSH 版本无效").to_string());
    }
    if !Path::new(&record.program_path).is_absolute() {
        return Err(tr!("注册记录中的程序路径不是绝对路径").to_string());
    }
    if require_current_program && !path_equals(Path::new(&record.program_path), &layout.program) {
        return Err(tr!(
            "启动器路径已变化，现有注册指向旧程序；请先解除注册，再重新注册"
        )
        .to_string());
    }
    let spec = BundleSpec::from_record(record, layout, &instance.id);
    let expected_pkg = spec.package_json()?;
    let expected_patch = spec.cordis_patch()?;
    let bundle_dir = layout.bundle_dir(&instance.id, &names.profile_key);
    let disk_pkg = fs::read_to_string(bundle_dir.join("package.json"))
        .map_err(|_| tr!("注册的 Bundle 清单缺失或无法读取").to_string())?;
    let disk_patch = fs::read_to_string(bundle_dir.join("cordis.patch.yml"))
        .map_err(|_| tr!("注册的 Bundle 补丁缺失或无法读取").to_string())?;
    if disk_pkg != expected_pkg || disk_patch != expected_patch {
        return Err(tr!("受管 Bundle 源文件被改动或与记录不一致，不自动覆盖").to_string());
    }
    if record.managed_digest != bundle_digest(&expected_pkg, &expected_patch) {
        return Err(tr!("受管字段摘要不匹配，不自动覆盖").to_string());
    }
    if !record.managed_fields_digest.is_empty()
        && record.managed_fields_digest != managed_fields_digest(&spec.managed_fields())
    {
        return Err(tr!("受管字段摘要不匹配，不自动覆盖").to_string());
    }
    Ok(())
}

fn check_installed(
    record: &ProfileRegistration,
    layout: &Layout,
    instance: &InstanceConfig,
    names: &Names,
) -> Result<(), String> {
    let profile_dir = profile_dir_for(&instance.resolved_home(), &instance.profile_or_default());
    let bundle_dir = layout.bundle_dir(&instance.id, &names.profile_key);
    let manifest = read_profile_manifest(&profile_dir)?;
    if !manifest.exists {
        return Err(tr!("Profile 尚未初始化或配置缺失").to_string());
    }
    match manifest.dependencies.get(&record.package_name) {
        Some(dep) if spec_matches_bundle(dep, &bundle_dir, &profile_dir) => {}
        Some(_) => return Err(tr!("Profile 中该注册的依赖路径已被修改").to_string()),
        None => return Err(tr!("Profile 中缺少该注册的依赖条目").to_string()),
    }
    if !manifest.bundles.iter().any(|b| b == &record.package_name) {
        return Err(tr!("Profile 的 bundle 选择中缺少该注册").to_string());
    }
    let nm_dir = profile_dir.join("node_modules").join(&record.package_name);
    let nm_pkg = nm_dir.join("package.json");
    let nm_text = fs::read_to_string(&nm_pkg)
        .map_err(|_| tr!("Profile 中找不到该注册的已安装 Bundle").to_string())?;
    let doc: Value = serde_json::from_str(&nm_text)
        .map_err(|_| tr!("已安装 Bundle 的清单无法解析").to_string())?;
    if doc.get("name").and_then(|v| v.as_str()) != Some(record.package_name.as_str()) {
        return Err(tr!("已安装 Bundle 的归属不一致").to_string());
    }
    if !path_equals(&nm_dir, &bundle_dir) {
        return Err(tr!("已安装 Bundle 未指向本实例的 Bundle 源目录").to_string());
    }
    Ok(())
}

fn verify_record(
    record: &ProfileRegistration,
    layout: &Layout,
    instance: &InstanceConfig,
    names: &Names,
    require_current_program: bool,
) -> Result<(), String> {
    verify_record_files(record, layout, instance, names, require_current_program)?;
    check_installed(record, layout, instance, names)
}

fn finish_unregister(
    layout: &Layout,
    instance: &InstanceConfig,
    names: &Names,
    mut index: RegistrationIndex,
    record: &ProfileRegistration,
    message: String,
) -> RegistrationResult {
    let profile = instance.profile_or_default();
    let bundle_dir = layout.bundle_dir(&instance.id, &names.profile_key);
    index.profiles.remove(&names.profile_key);
    if let Err(e) = store_index(layout, &instance.id, &index) {
        return RegistrationResult::base(RegistrationCode::Failed, &instance.id, &profile)
            .with_record(record)
            .with_message(trf!("Profile 中的注册已解除，但注册记录保存失败：{}", e));
    }
    let mut warning: Option<String> = None;
    if bundle_dir.exists() {
        if let Err(e) = fs::remove_dir_all(&bundle_dir) {
            warning = Some(trf!("本地 Bundle 缓存清理未完成：{}", sanitize_io(&e)));
        } else {
            let _ = fs::remove_dir(layout.integration_dir(&instance.id).join(BUNDLES_DIR));
            let _ = fs::remove_dir(layout.integration_dir(&instance.id));
        }
    }
    let final_message = match warning {
        Some(warning) => trf!("{}；{}", message, warning),
        None => message,
    };
    clear_proof_files(layout, &instance.id, &record.registration_id);
    let _ = push_event(
        layout,
        &instance.id,
        &profile,
        Some(&record.registration_id),
        MaintenanceEventLevel::Info,
        "unregistered",
        final_message.clone(),
        None,
    );
    let mut result = RegistrationResult::base(RegistrationCode::Unregistered, &instance.id, &profile)
        .with_record(record)
        .with_message(final_message);
    result.changed = true;
    result
}

// ------------------------------------------------------------------ M5.2 注册意向（存储、绑定与触发）

fn load_intent_index(
    layout: &Layout,
    instance_id: &str,
) -> Result<(RegistrationIntentIndex, bool), String> {
    let path = layout.intent_file(instance_id);
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok((RegistrationIntentIndex::default(), false))
        }
        Err(e) => return Err(trf!("注册意向无法读取：{}", sanitize_io(&e))),
    };
    let doc: Value = serde_json::from_str(&text)
        .map_err(|_| tr!("注册意向不是合法 JSON；拒绝复用").to_string())?;
    let format_version = doc.get("format_version").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    if format_version != INTENT_FORMAT_VERSION {
        return Err(trf!("不支持的注册意向格式版本：{}；拒绝复用", format_version));
    }
    let index: RegistrationIntentIndex = serde_json::from_value(doc)
        .map_err(|_| tr!("注册意向字段不完整或类型不对；拒绝复用").to_string())?;
    if index.format_version != INTENT_FORMAT_VERSION {
        return Err(tr!("注册意向格式版本不匹配；拒绝复用").to_string());
    }
    for (key, intent) in &index.profiles {
        if intent.format_version != INTENT_FORMAT_VERSION {
            return Err(tr!("注册意向条目的格式版本不匹配；拒绝复用").to_string());
        }
        if intent.instance_id != instance_id {
            return Err(tr!("注册意向属于其它实例，拒绝复用").to_string());
        }
        if *key != profile_key(&intent.profile) {
            return Err(tr!("注册意向的 Profile 键不匹配，拒绝复用").to_string());
        }
        if intent.authorization_mode != AuthorizationMode::ReadOnly {
            return Err(tr!("注册意向权限不是只读，拒绝复用").to_string());
        }
    }
    Ok((index, true))
}

fn store_intent_index(
    layout: &Layout,
    instance_id: &str,
    index: &RegistrationIntentIndex,
) -> Result<(), String> {
    let path = layout.intent_file(instance_id);
    if index.profiles.is_empty() {
        match fs::remove_file(&path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(trf!("删除注册意向失败：{}", sanitize_io(&e))),
        }
        let _ = fs::remove_dir(layout.integration_dir(instance_id).join(BUNDLES_DIR));
        let _ = fs::remove_dir(layout.integration_dir(instance_id));
        return Ok(());
    }
    let mut copy = index.clone();
    copy.format_version = INTENT_FORMAT_VERSION;
    let mut text = serde_json::to_string_pretty(&copy)
        .map_err(|e| trf!("序列化注册意向失败：{}", sanitize_text(&e.to_string())))?;
    text.push('\n');
    atomic_write(&path, text.as_bytes())
}

fn intent_status_none(
    instance_id: &str,
    profile: &str,
    message: impl AsRef<str>,
) -> RegistrationIntentStatus {
    RegistrationIntentStatus {
        instance_id: instance_id.to_string(),
        profile: profile.to_string(),
        bound: false,
        state: None,
        read_only: false,
        created_at: None,
        target_version: None,
        last_result: None,
        message: sanitize_text(message.as_ref()),
    }
}

fn intent_status_bound(
    instance: &InstanceConfig,
    intent: &RegistrationIntent,
    message: Option<String>,
) -> RegistrationIntentStatus {
    let default_message = match intent.state {
        IntentState::Pending => tr!("等待安装/环境可用后自动注册只读 MCP（仅尝试一次）").to_string(),
        IntentState::InFlight => tr!("只读 MCP 自动注册任务进行中").to_string(),
        IntentState::Done => intent
            .last_result
            .as_ref()
            .map(|r| r.message.clone())
            .unwrap_or_else(|| tr!("自动注册已完成一次尝试（不再自动重试）").to_string()),
    };
    RegistrationIntentStatus {
        instance_id: instance.id.clone(),
        profile: instance.profile_or_default(),
        bound: true,
        state: Some(intent.state),
        read_only: true,
        created_at: Some(intent.created_at),
        target_version: Some(intent.target_version.clone()),
        last_result: intent.last_result.clone(),
        message: sanitize_text(&message.unwrap_or(default_message)),
    }
}

fn intent_summary_from_result(result: &RegistrationResult) -> IntentResultSummary {
    IntentResultSummary {
        code: result.code,
        ok: result.ok,
        timed_out: result.timed_out,
        registration_id: result.registration_id.clone(),
        server_name: result.server_name.clone(),
        message: sanitize_text(&result.message),
        at: now_secs(),
    }
}

/// 校验意向是否仍与当前实例绑定（instance / Profile / DSH_HOME / 版本选择 / 只读）。
/// 任何不一致都视为失效：不登记、不复用；调用方负责删除失效意向。
fn intent_binding_matches(
    intent: &RegistrationIntent,
    _layout: &Layout,
    instance: &InstanceConfig,
) -> Result<(), String> {
    if intent.format_version != INTENT_FORMAT_VERSION {
        return Err(tr!("注册意向格式版本不匹配，拒绝复用").to_string());
    }
    if intent.authorization_mode != AuthorizationMode::ReadOnly {
        return Err(tr!("注册意向不是只读，拒绝复用").to_string());
    }
    if intent.instance_id != instance.id {
        return Err(tr!("注册意向属于其它实例，拒绝复用").to_string());
    }
    if instance.is_uninstalled() {
        // 「不安装」不是旧语义的“空版本=用全局”；不得复用历史上绑定全局安装的意向。
        return Err(tr!("实例 DSH 版本选择已变化，注册意向已失效且不复用").to_string());
    }
    let profile = instance.profile_or_default();
    if intent.profile != profile {
        return Err(tr!("实例 Profile 已变化，注册意向已失效且不复用").to_string());
    }
    if let Err(reason) = check_shape(instance) {
        return Err(shape_block_message(reason));
    }
    if config::normalized_home_key(Path::new(&intent.dsh_home))
        != config::normalized_home_key(&instance.resolved_home())
    {
        return Err(tr!("实例 DSH_HOME 或自管设置已变化，注册意向已失效且不复用").to_string());
    }
    if intent.target_version != instance.version.trim() {
        return Err(tr!("实例 DSH 版本选择已变化，注册意向已失效且不复用").to_string());
    }
    Ok(())
}

/// 锁内清空某实例的全部注册意向；返回是否确实删除了意向。
fn clear_intents_locked(layout: &Layout, instance_id: &str) -> Result<bool, String> {
    let path = layout.intent_file(instance_id);
    if !path.exists() {
        return Ok(false);
    }
    let (mut index, existed) = load_intent_index(layout, instance_id)?;
    if !existed {
        return Ok(false);
    }
    if index.profiles.is_empty() {
        let _ = fs::remove_file(&path);
        return Ok(false);
    }
    index.profiles.clear();
    store_intent_index(layout, instance_id, &index)?;
    Ok(true)
}

fn clear_intents_at(layout: &Layout, instance_id: &str) -> Result<bool, String> {
    let _guard = INTENT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    clear_intents_locked(layout, instance_id)
}

/// 手动注册成功后占用的待处理意向：标记 Done，避免之后自动再触发一次。
fn note_manual_registration(
    layout: &Layout,
    instance_id: &str,
    profile_key: &str,
    result: &RegistrationResult,
) {
    let _guard = INTENT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let Ok((mut index, existed)) = load_intent_index(layout, instance_id) else {
        return;
    };
    if !existed {
        return;
    }
    let Some(entry) = index.profiles.get_mut(profile_key) else {
        return;
    };
    if entry.state != IntentState::Pending {
        return;
    }
    entry.state = IntentState::Done;
    entry.last_result = Some(intent_summary_from_result(result));
    entry.updated_at = now_secs();
    let _ = store_intent_index(layout, instance_id, &index);
}

/// 后台注册任务完成：仅更新仍为 InFlight 的同一意向；被撤销/删除的意向不复活。
fn finish_intent_after_attempt(
    layout: &Layout,
    instance_id: &str,
    profile_key: &str,
    result: &RegistrationResult,
) {
    let _guard = INTENT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let Ok((mut index, existed)) = load_intent_index(layout, instance_id) else {
        crate::config::log(&tr!("MCP 注册意向：完成后的结果无法更新（意图文件不可读）"));
        return;
    };
    if !existed {
        return;
    }
    let Some(entry) = index.profiles.get_mut(profile_key) else {
        return;
    };
    if entry.instance_id != instance_id || entry.state != IntentState::InFlight {
        return;
    }
    entry.state = IntentState::Done;
    entry.last_result = Some(intent_summary_from_result(result));
    entry.updated_at = now_secs();
    if let Err(e) = store_intent_index(layout, instance_id, &index) {
        crate::config::log(&trf!("MCP 注册意向：保存结果失败：{}", sanitize_text(&e)));
    }
}

/// 锁内按当前实例配置重整意向：删除所有 Profile 键不匹配或绑定失效的意向（禁止复用）。
fn reconcile_intent_status_locked(
    layout: &Layout,
    instance: &InstanceConfig,
) -> RegistrationIntentStatus {
    let profile = instance.profile_or_default();
    let names = names_for(&instance.id, &profile);
    match load_intent_index(layout, &instance.id) {
        Ok((mut index, existed)) => {
            if !existed {
                return intent_status_none(
                    &instance.id,
                    &profile,
                    tr!("未绑定自动注册意向（默认关闭）"),
                );
            }
            let keys: Vec<String> = index.profiles.keys().cloned().collect();
            let mut invalidated = false;
            for k in keys {
                let stale = k != names.profile_key
                    || index
                        .profiles
                        .get(&k)
                        .map(|rec| intent_binding_matches(rec, layout, instance).is_err())
                        .unwrap_or(false);
                if stale {
                    index.profiles.remove(&k);
                    invalidated = true;
                }
            }
            if invalidated {
                let _ = store_intent_index(layout, &instance.id, &index);
            }
            match index.profiles.get(&names.profile_key) {
                Some(intent) => intent_status_bound(instance, intent, None),
                None => intent_status_none(
                    &instance.id,
                    &profile,
                    if invalidated {
                        tr!("实例配置已变化，注册意向已失效且不复用").to_string()
                    } else {
                        tr!("未绑定自动注册意向（默认关闭）").to_string()
                    },
                ),
            }
        }
        Err(e) => intent_status_none(&instance.id, &profile, e),
    }
}

fn reconcile_intent_status(layout: &Layout, instance: &InstanceConfig) -> RegistrationIntentStatus {
    let _guard = INTENT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    reconcile_intent_status_locked(layout, instance)
}

/// 读取当前实例的自动注册意向状态（轻量、不启动子进程）。
/// 若发现绑定已失效（Profile / home / 版本选择变化等），会删除失效意向，之后即使切回原配置也不复用。
pub fn intent_status(settings: &Settings, instance_key: &str) -> RegistrationIntentStatus {
    let key = instance_key.trim();
    let Some(instance) = settings.find_instance(key) else {
        return intent_status_none(key, "", tr!("找不到实例"));
    };
    let profile = instance.profile_or_default();
    let layout = match Layout::from_env() {
        Ok(layout) => layout,
        Err(e) => return intent_status_none(&instance.id, &profile, e),
    };
    reconcile_intent_status(&layout, instance)
}

/// UI 在修改实例配置（尤其 Profile / DSH_HOME / 自管开关 / 版本选择）并保存后调用。
/// 绑定关系变化时删除注册意向（禁止之后切回原配置时复用旧意向）；其它无关字段变化保留意向。
pub fn on_instance_config_changed(settings: &Settings, instance_key: &str) -> RegistrationIntentStatus {
    let key = instance_key.trim();
    let Some(instance) = settings.find_instance(key) else {
        // 实例已不存在：按 id 尽力清理遗留意向（不新建目录/文件）。
        if let Ok(layout) = Layout::from_env() {
            let _ = clear_intents_at(&layout, key);
        }
        return intent_status_none(key, "", tr!("找不到实例"));
    };
    bump_maint_generation_for_instance(&instance.id);
    let profile = instance.profile_or_default();
    let layout = match Layout::from_env() {
        Ok(layout) => layout,
        Err(e) => return intent_status_none(&instance.id, &profile, e),
    };
    reconcile_intent_status(&layout, instance)
}

/// 用户/调用方显式撤销自动注册意向（例如取消勾选、显式撤销或实例删除后按 id 清理）。
/// 只删除意向文件，不改动已注册条目；已注册条目的移除仍由 [`unregister`] 负责。
pub fn revoke_create_intent(settings: &Settings, instance_key: &str) -> RegistrationIntentStatus {
    let key = instance_key.trim();
    let (instance_id, profile) = match settings.find_instance(key) {
        Some(instance) => (instance.id.clone(), instance.profile_or_default()),
        None => (key.to_string(), String::new()),
    };
    let layout = match Layout::from_env() {
        Ok(layout) => layout,
        Err(e) => return intent_status_none(&instance_id, &profile, e),
    };
    match clear_intents_at(&layout, &instance_id) {
        Ok(true) => intent_status_none(
            &instance_id,
            &profile,
            tr!("已撤销自动注册意向；后续不再复用"),
        ),
        Ok(false) => intent_status_none(&instance_id, &profile, tr!("未绑定自动注册意向")),
        Err(e) => intent_status_none(&instance_id, &profile, e),
    }
}

/// 新建实例时由 UI 在用户**显式勾选**后调用（`opt_in=false` 即默认关闭，不绑定意向）。
///
/// 创建阶段**只记录用户的选择并检查条件**：绑定只读意向（`Pending`）、不注册、不改 Profile、
/// 不启动后台任务（返回值 `job` 恒为 `None`）。实际注册延后到所选 DSH 版本安装完成、
/// 或实例首次可用/启动前，由 UI 调用 [`trigger_pending_registration`] 触发一次非阻塞任务。
///
/// 若创建时发现目标版本无效或 Profile/home 等不满足支持条件，则不绑定意向；若只是缺少安装或
/// 环境暂未就绪，仍保留 `Pending` 意向以便条件满足后再触发。
/// 版本不绑定具体版本号：只拒绝无效/缺失的版本，实际能力在触发时按目标实例运行时探测。
fn intent_version_block(target_version: &str, global_version: Option<&str>) -> Option<String> {
    let target_version = target_version.trim();
    if target_version.is_empty() {
        global_version
            .map(str::trim)
            .filter(|version| !valid_dsh_version(version))
            .map(|version| {
                trf!(
                    "全局 DSH 版本 {} 无效；不绑定自动注册意向",
                    sanitize_text(version)
                )
            })
    } else if !valid_dsh_version(target_version) {
        Some(trf!(
            "目标 DSH 版本 {} 无效；不绑定自动注册意向",
            sanitize_text(target_version)
        ))
    } else {
        None
    }
}

pub fn on_instance_created(
    settings: &Settings,
    instance_key: &str,
    opt_in: bool,
    _notify: impl Fn() + Send + 'static,
) -> IntentTriggerOutcome {
    let key = instance_key.trim();
    let Some(instance) = settings.find_instance(key) else {
        return IntentTriggerOutcome {
            status: intent_status_none(key, "", tr!("找不到实例")),
            job: None,
        };
    };
    bump_maint_generation_for_instance(&instance.id);
    let profile = instance.profile_or_default();
    if !opt_in {
        let message = match Layout::from_env() {
            Ok(layout) => {
                let _ = clear_intents_at(&layout, &instance.id);
                tr!("未选择自动注册只读 MCP（默认关闭）").to_string()
            }
            Err(e) => e,
        };
        return IntentTriggerOutcome {
            status: intent_status_none(&instance.id, &profile, message),
            job: None,
        };
    }
    let layout = match Layout::from_env() {
        Ok(layout) => layout,
        Err(e) => {
            return IntentTriggerOutcome {
                status: intent_status_none(&instance.id, &profile, e),
                job: None,
            }
        }
    };
    if let Err(reason) = check_target(settings, instance) {
        return IntentTriggerOutcome {
            status: intent_status_none(&instance.id, &profile, shape_block_message(reason)),
            job: None,
        };
    }
    if instance.is_uninstalled() {
        return IntentTriggerOutcome {
            status: intent_status_none(
                &instance.id,
                &profile,
                tr!("当前实例未安装 DSH，请先到「版本」安装。"),
            ),
            job: None,
        };
    }
    let target_version = instance.version.trim();
    let global_version = if target_version.is_empty() {
        dsh::global_version().ok().flatten()
    } else {
        None
    };
    if let Some(message) = intent_version_block(target_version, global_version.as_deref()) {
        return IntentTriggerOutcome {
            status: intent_status_none(&instance.id, &profile, message),
            job: None,
        };
    }
    let names = names_for(&instance.id, &profile);
    let now = now_secs();
    let bind_result: Result<RegistrationIntent, String> = {
        let _guard = INTENT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        match load_intent_index(&layout, &instance.id) {
            Ok((mut index, _)) => {
                if let Some(existing) = index.profiles.get(&names.profile_key) {
                    if intent_binding_matches(existing, &layout, instance).is_ok() {
                        Ok(existing.clone()) // 幂等：保留已有意向（Pending/InFlight/Done）
                    } else {
                        Err(tr!("已存在不同绑定的注册意向；不覆盖").to_string())
                    }
                } else {
                    let intent = RegistrationIntent {
                        format_version: INTENT_FORMAT_VERSION,
                        instance_id: instance.id.clone(),
                        profile: profile.clone(),
                        dsh_home: config::normalized_home_path(&instance.resolved_home())
                            .to_string_lossy()
                            .to_string(),
                        target_version: target_version.to_string(),
                        authorization_mode: AuthorizationMode::ReadOnly,
                        created_at: now,
                        state: IntentState::Pending,
                        last_result: None,
                        updated_at: now,
                    };
                    index.profiles.insert(names.profile_key.clone(), intent.clone());
                    match store_intent_index(&layout, &instance.id, &index) {
                        Ok(()) => Ok(intent),
                        Err(e) => Err(e),
                    }
                }
            }
            Err(e) => Err(e),
        }
    };
    let intent = match bind_result {
        Ok(intent) => intent,
        Err(e) => {
            return IntentTriggerOutcome {
                status: intent_status_none(&instance.id, &profile, e),
                job: None,
            }
        }
    };
    // 只做创建时的轻量条件检查（读入口/版本信息，不启动子进程、不写 Profile）。
    // 缺少安装或环境未就绪时保留 Pending 意向，等安装完成或首次可用时再触发。
    let condition_message = check_local_prereqs(settings, instance).err().map(|(_, message)| message);
    IntentTriggerOutcome {
        status: intent_status_bound(instance, &intent, condition_message),
        job: None,
    }
}

/// 仅当存在与当前实例 + Profile + home + 版本选择绑定的 `Pending` 只读意向，且环境检查通过时，
/// 才触发**一次**非阻塞注册任务（后台复用 [`spawn_register`]，固定只读）。
///
/// UI 调用时机（满足其一即可，重复调用安全）：
/// - 实例所选 DSH 版本安装完成（成功或失败）后；
/// - 实例首次可用/首次启动前（“首次可用时”；创建阶段只记录选择，不在这里自动触发）。
///
/// - 未绑定 / 已 `InFlight` / 已 `Done`：不重复触发；
/// - 绑定已变化（Profile / home / 版本选择 / 共享或自定义 home 等）：删除意向，返回失效提示；
/// - 缺安装或环境暂不可用：保持 `Pending`，不登记、不阻塞；
/// - 不受支持的版本/Profile/平台等终态：标记 `Done`（只提示，不写注册）。
pub fn trigger_pending_registration(
    settings: &Settings,
    instance_key: &str,
    notify: impl Fn() + Send + 'static,
) -> IntentTriggerOutcome {
    let key = instance_key.trim();
    let Some(instance) = settings.find_instance(key) else {
        return IntentTriggerOutcome {
            status: intent_status_none(key, "", tr!("找不到实例")),
            job: None,
        };
    };
    let profile = instance.profile_or_default();
    let layout = match Layout::from_env() {
        Ok(layout) => layout,
        Err(e) => {
            return IntentTriggerOutcome {
                status: intent_status_none(&instance.id, &profile, e),
                job: None,
            }
        }
    };
    let names = names_for(&instance.id, &profile);

    // 1) 锁内检查意向与绑定；非 Pending 一律不重复触发。
    {
        let _guard = INTENT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (mut index, existed) = match load_intent_index(&layout, &instance.id) {
            Ok(v) => v,
            Err(e) => {
                return IntentTriggerOutcome {
                    status: intent_status_none(&instance.id, &profile, e),
                    job: None,
                }
            }
        };
        if !existed {
            return IntentTriggerOutcome {
                status: intent_status_none(
                    &instance.id,
                    &profile,
                    tr!("未绑定自动注册意向（默认关闭）"),
                ),
                job: None,
            };
        }
        let Some(entry) = index.profiles.get(&names.profile_key).cloned() else {
            return IntentTriggerOutcome {
                status: intent_status_none(
                    &instance.id,
                    &profile,
                    tr!("未绑定自动注册意向（默认关闭）"),
                ),
                job: None,
            };
        };
        if let Err(reason) = intent_binding_matches(&entry, &layout, instance) {
            index.profiles.remove(&names.profile_key);
            let _ = store_intent_index(&layout, &instance.id, &index);
            return IntentTriggerOutcome {
                status: intent_status_none(&instance.id, &profile, reason),
                job: None,
            };
        }
        match entry.state {
            IntentState::Pending => {}
            IntentState::InFlight | IntentState::Done => {
                return IntentTriggerOutcome {
                    status: intent_status_bound(instance, &entry, None),
                    job: None,
                }
            }
        }
    }

    // 2) 锁外做本地条件检查（不启动子进程、不写 Profile）：缺安装则保持 Pending。
    //    Node/pnpm 版本等较重检查放到后台任务里做，触发调用本身保持非阻塞。
    if let Err((reason, message)) = check_local_prereqs(settings, instance) {
        let terminal = matches!(
            reason,
            BlockReason::UnsupportedPlatform
                | BlockReason::GlobalInstance
                | BlockReason::SharedOrCustomHome
                | BlockReason::UnsupportedProfile
                | BlockReason::UnsupportedDshVersion
                | BlockReason::UnsupportedDshCli
        );
        let _guard = INTENT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (mut index, existed) = match load_intent_index(&layout, &instance.id) {
            Ok(v) => v,
            Err(e) => {
                return IntentTriggerOutcome {
                    status: intent_status_none(&instance.id, &profile, e),
                    job: None,
                }
            }
        };
        if !existed {
            return IntentTriggerOutcome {
                status: intent_status_none(&instance.id, &profile, tr!("注册意向已撤销")),
                job: None,
            };
        }
        let Some(entry_snapshot) = index.profiles.get(&names.profile_key).cloned() else {
            return IntentTriggerOutcome {
                status: intent_status_none(&instance.id, &profile, tr!("注册意向已撤销")),
                job: None,
            };
        };
        if intent_binding_matches(&entry_snapshot, &layout, instance).is_err() {
            index.profiles.remove(&names.profile_key);
            let _ = store_intent_index(&layout, &instance.id, &index);
            return IntentTriggerOutcome {
                status: intent_status_none(
                    &instance.id,
                    &profile,
                    tr!("实例配置已变化，注册意向已失效且不复用"),
                ),
                job: None,
            };
        }
        if entry_snapshot.state != IntentState::Pending {
            return IntentTriggerOutcome {
                status: intent_status_bound(instance, &entry_snapshot, None),
                job: None,
            };
        }
        if terminal {
            let summary = IntentResultSummary {
                code: RegistrationCode::Blocked,
                ok: false,
                timed_out: false,
                registration_id: None,
                server_name: None,
                message: sanitize_text(&message),
                at: now_secs(),
            };
            let mut updated = entry_snapshot.clone();
            updated.state = IntentState::Done;
            updated.last_result = Some(summary);
            updated.updated_at = now_secs();
            index.profiles.insert(names.profile_key.clone(), updated.clone());
            if let Err(e) = store_intent_index(&layout, &instance.id, &index) {
                return IntentTriggerOutcome {
                    status: intent_status_bound(instance, &updated, Some(e)),
                    job: None,
                };
            }
            return IntentTriggerOutcome {
                status: intent_status_bound(instance, &updated, None),
                job: None,
            };
        }
        // 缺安装 / Node/pnpm 暂未就绪：保持 Pending，等安装完成或首次可用再触发。
        return IntentTriggerOutcome {
            status: intent_status_bound(instance, &entry_snapshot, Some(message)),
            job: None,
        };
    }

    // 3) 就绪：锁内把 Pending 标为 InFlight（持久化去重），锁外启动后台任务。
    let status_after_claim = {
        let _guard = INTENT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (mut index, existed) = match load_intent_index(&layout, &instance.id) {
            Ok(v) => v,
            Err(e) => {
                return IntentTriggerOutcome {
                    status: intent_status_none(&instance.id, &profile, e),
                    job: None,
                }
            }
        };
        if !existed {
            return IntentTriggerOutcome {
                status: intent_status_none(&instance.id, &profile, tr!("注册意向已撤销")),
                job: None,
            };
        }
        let Some(entry_snapshot) = index.profiles.get(&names.profile_key).cloned() else {
            return IntentTriggerOutcome {
                status: intent_status_none(&instance.id, &profile, tr!("注册意向已撤销")),
                job: None,
            };
        };
        if let Err(reason) = intent_binding_matches(&entry_snapshot, &layout, instance) {
            index.profiles.remove(&names.profile_key);
            let _ = store_intent_index(&layout, &instance.id, &index);
            return IntentTriggerOutcome {
                status: intent_status_none(&instance.id, &profile, reason),
                job: None,
            };
        }
        if entry_snapshot.state != IntentState::Pending {
            return IntentTriggerOutcome {
                status: intent_status_bound(instance, &entry_snapshot, None),
                job: None,
            };
        }
        let mut updated = entry_snapshot.clone();
        updated.state = IntentState::InFlight;
        updated.updated_at = now_secs();
        index.profiles.insert(names.profile_key.clone(), updated.clone());
        if let Err(e) = store_intent_index(&layout, &instance.id, &index) {
            updated.state = IntentState::Pending;
            return IntentTriggerOutcome {
                status: intent_status_bound(instance, &updated, Some(e)),
                job: None,
            };
        }
        intent_status_bound(
            instance,
            &updated,
            Some(tr!("正在后台注册只读 MCP（仅尝试一次）").to_string()),
        )
    };

    // 4) 后台任务：复用 spawn_register（固定只读），完成后更新意向为 Done 并通知。
    let (tx, rx) = mpsc::channel();
    let worker_settings = settings.clone();
    let worker_instance_key = instance.id.clone();
    let worker_layout = layout.clone();
    let worker_instance_id = instance.id.clone();
    let worker_profile_key = names.profile_key.clone();
    let worker_profile = profile.clone();
    let spawned = std::thread::Builder::new()
        .name("mcp-intent-registration".to_string())
        .spawn(move || {
            // 完整环境检查（Node/pnpm 版本等）在后台做，不阻塞创建/启动调用。
            let env_check = check_environment(&worker_settings, &worker_instance_id);
            if !env_check.eligible {
                let terminal = matches!(
                    env_check.block_reason,
                    Some(BlockReason::UnsupportedPlatform)
                        | Some(BlockReason::GlobalInstance)
                        | Some(BlockReason::SharedOrCustomHome)
                        | Some(BlockReason::UnsupportedProfile)
                        | Some(BlockReason::UnsupportedDshVersion)
                        | Some(BlockReason::UnsupportedDshCli)
                );
                let result = RegistrationResult::base(
                    RegistrationCode::Blocked,
                    &worker_instance_id,
                    &worker_profile,
                )
                .with_message(env_check.message.clone());
                {
                    let _guard = INTENT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
                    if let Ok((mut index, existed)) =
                        load_intent_index(&worker_layout, &worker_instance_id)
                    {
                        if existed {
                            if let Some(entry) = index.profiles.get_mut(&worker_profile_key) {
                                if entry.instance_id == worker_instance_id
                                    && entry.state == IntentState::InFlight
                                {
                                    if terminal {
                                        entry.state = IntentState::Done;
                                        entry.last_result = Some(intent_summary_from_result(&result));
                                    } else {
                                        // 环境暂不可用（Node/pnpm/Path 等）：退回 Pending，等下次“可用”事件再试。
                                        entry.state = IntentState::Pending;
                                    }
                                    entry.updated_at = now_secs();
                                    let _ =
                                        store_intent_index(&worker_layout, &worker_instance_id, &index);
                                }
                            }
                        }
                    }
                }
                let _ = tx.send(result);
                notify();
                return;
            }
            let inner = spawn_register(
                worker_settings,
                worker_instance_key,
                RegisterOptions::read_only(),
                || {},
            );
            let result = inner.wait();
            finish_intent_after_attempt(
                &worker_layout,
                &worker_instance_id,
                &worker_profile_key,
                &result,
            );
            let _ = tx.send(result);
            notify();
        });
    if spawned.is_err() {
        // 线程启动失败：尽量把 InFlight 退回 Pending（仅当仍是同一 InFlight）。
        {
            let _guard = INTENT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            if let Ok((mut index, _)) = load_intent_index(&layout, &instance.id) {
                if let Some(entry) = index.profiles.get_mut(&names.profile_key) {
                    if entry.state == IntentState::InFlight {
                        entry.state = IntentState::Pending;
                        entry.updated_at = now_secs();
                        let _ = store_intent_index(&layout, &instance.id, &index);
                    }
                }
            }
        }
        let status = intent_status(settings, &instance.id);
        let message = if status.bound {
            status.message.clone()
        } else {
            tr!("无法启动后台注册任务").to_string()
        };
        return IntentTriggerOutcome {
            status: intent_status_none(&instance.id, &profile, message),
            job: None,
        };
    }
    IntentTriggerOutcome { status: status_after_claim, job: Some(RegistrationJob { rx }) }
}

// ------------------------------------------------------------------ 只读查询

/// 只读预检：完整判断目标是否满足注册/维护环境（目标 DSH 版本、实际 CLI 能力与
/// Node/pnpm 版本探测；Node engines 不匹配仅记警告；不写盘）。
pub fn check_environment(settings: &Settings, instance_key: &str) -> EnvironmentCheck {
    let key = instance_key.trim();
    let Some(instance) = settings.find_instance(key) else {
        return EnvironmentCheck {
            instance_id: key.to_string(),
            profile: String::new(),
            eligible: false,
            block_reason: Some(BlockReason::InstanceNotFound),
            message: sanitize_text(&tr!("找不到实例")),
        };
    };
    let profile = instance.profile_or_default();
    let fail = |reason: BlockReason, message: String| EnvironmentCheck {
        instance_id: instance.id.clone(),
        profile: profile.clone(),
        eligible: false,
        block_reason: Some(reason),
        message: sanitize_text(&message),
    };
    if let Err(reason) = check_target(settings, instance) {
        return fail(reason, shape_block_message(reason));
    }
    if let Err(e) = Layout::from_env() {
        return fail(BlockReason::ProgramPathUnavailable, e);
    }
    match resolve_toolchain(instance) {
        Ok(tc) => EnvironmentCheck {
            instance_id: instance.id.clone(),
            profile,
            eligible: true,
            block_reason: None,
            message: sanitize_text(&trf!(
                "环境可用：DSH {}，Node {}，pnpm {}",
                tc.dsh_version,
                tc.node_version,
                tc.pnpm_version
            )),
        },
        Err((reason, message)) => fail(reason, message),
    }
}

/// 轻量状态：只读记录/Profile/Bundle 与本地版本解析，不启动子进程、不写盘。
pub fn status(settings: &Settings, instance_key: &str) -> RegistrationStatus {
    let key = instance_key.trim();
    let base_status = |instance_id: &str, profile: &str| RegistrationStatus {
        instance_id: instance_id.to_string(),
        profile: profile.to_string(),
        state: RegistrationState::NotRegistered,
        block_reason: None,
        registration_id: None,
        server_name: None,
        authorization_mode: None,
        auto_maintenance: false,
        launcher_version: None,
        dsh_version: None,
        last_check: None,
        last_verified_at: None,
        message: String::new(),
    };
    let Some(instance) = settings.find_instance(key) else {
        let mut s = base_status(key, "");
        s.state = RegistrationState::Blocked;
        s.block_reason = Some(BlockReason::InstanceNotFound);
        s.message = sanitize_text(&tr!("找不到实例"));
        return s;
    };
    let profile = instance.profile_or_default();
    let mut out = base_status(&instance.id, &profile);
    let layout = match Layout::from_env() {
        Ok(layout) => layout,
        Err(e) => {
            out.state = RegistrationState::Blocked;
            out.block_reason = Some(BlockReason::ProgramPathUnavailable);
            out.message = sanitize_text(&e);
            return out;
        }
    };
    // 记录摘要（即使环境被阻塞也尽量给出已有的注册标识）
    let names = names_for(&instance.id, &profile);
    let loaded = load_index(&layout, &instance.id);
    let mut record: Option<ProfileRegistration> = None;
    match &loaded {
        Ok((index, _)) => {
            if let Some(rec) = index.profiles.get(&names.profile_key) {
                record = Some(rec.clone());
                out.registration_id = Some(rec.registration_id.clone());
                out.server_name = Some(rec.server_name.clone());
                out.authorization_mode = Some(rec.authorization_mode);
                out.auto_maintenance = rec.auto_maintenance;
                out.launcher_version = Some(rec.launcher_version.clone());
                out.dsh_version = Some(rec.dsh_version.clone());
                out.last_check = Some(rec.last_check.clone());
                out.last_verified_at = rec.last_verified_at;
            }
        }
        Err(e) => {
            out.state = RegistrationState::Conflict;
            out.message = sanitize_text(&e);
            return out;
        }
    }
    if let Err((reason, message)) = check_local_prereqs(settings, instance) {
        out.state = RegistrationState::Blocked;
        out.block_reason = Some(reason);
        out.message = sanitize_text(&message);
        return out;
    }
    if let Some(rec) = &record {
        return match verify_record(rec, &layout, instance, &names, true) {
            Ok(()) => {
                out.state = RegistrationState::Registered;
                out.message = sanitize_text(&tr!(
                    "已登记且本地配置一致；M5.1 尚未验证宿主连接"
                ));
                out
            }
            Err(reason) => {
                out.state = RegistrationState::Conflict;
                out.message = sanitize_text(&reason);
                out
            }
        };
    }
    // 无记录：提示未登记的旧条目/残留
    let profile_dir = profile_dir_for(&instance.resolved_home(), &profile);
    let bundle_dir = layout.bundle_dir(&instance.id, &names.profile_key);
    if bundle_dir.exists() {
        out.state = RegistrationState::Conflict;
        out.message = sanitize_text(&tr!("发现未登记的旧 Bundle 源目录，归属不明；不自动处理"));
        return out;
    }
    match read_profile_manifest(&profile_dir) {
        Ok(manifest)
            if manifest.dependencies.contains_key(&names.package_name)
                || manifest.bundles.iter().any(|b| b == &names.package_name) =>
        {
            out.state = RegistrationState::Conflict;
            out.message = sanitize_text(&tr!("Profile 中已有同名条目但没有归属记录；不擅自处理"));
        }
        Ok(_) => {
            out.message = sanitize_text(&tr!("未注册"));
        }
        Err(e) => {
            out.state = RegistrationState::Conflict;
            out.message = sanitize_text(&e);
        }
    }
    out
}

// ------------------------------------------------------------------ M5.3 受管字段与三方比对

#[derive(Debug, Clone, PartialEq, Eq)]
struct ManagedFields {
    row_id: String,
    plugin_name: String,
    server_name: String,
    transport: String,
    command: String,
    args: Vec<String>,
    env: BTreeMap<String, String>,
    cwd: Option<String>,
    tool_call_timeout_ms: Option<u64>,
    startup_timeout_ms: Option<u64>,
    fail_on_startup_error: Option<bool>,
}

impl BundleSpec {
    fn managed_fields(&self) -> ManagedFields {
        ManagedFields {
            row_id: self.row_id.clone(),
            plugin_name: "@deepseek-ai/dsh-mcp-client".to_string(),
            server_name: self.server_name.clone(),
            transport: "stdio".to_string(),
            command: self.program_path.clone(),
            args: self.args().into_iter().map(|s| s.to_string()).collect(),
            env: self
                .env_pairs()
                .into_iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            cwd: None,
            tool_call_timeout_ms: Some(TOOL_CALL_TIMEOUT_MS),
            startup_timeout_ms: Some(STARTUP_TIMEOUT_MS),
            fail_on_startup_error: Some(false),
        }
    }
}

fn managed_path_key(value: &str) -> String {
    let path = Path::new(value);
    let resolved = fs::canonicalize(path).unwrap_or_else(|_| normalized_path(path));
    let mut out = resolved.to_string_lossy().replace('\\', "/");
    while out.len() > 1 && out.ends_with('/') {
        out.pop();
    }
    if cfg!(windows) {
        out.make_ascii_lowercase();
    }
    out
}

fn digest_part(out: &mut String, name: &str, value: &str) {
    out.push_str(name);
    out.push(':');
    out.push_str(&value.len().to_string());
    out.push(':');
    out.push_str(value);
    out.push('\n');
}

/// 受管字段规范化摘要：不含注释、启动器版本说明或文件排版差异。
fn managed_fields_digest(fields: &ManagedFields) -> String {
    let mut out = String::new();
    digest_part(&mut out, "row_id", &fields.row_id);
    digest_part(&mut out, "plugin_name", &fields.plugin_name);
    digest_part(&mut out, "server_name", &fields.server_name);
    digest_part(&mut out, "transport", &fields.transport);
    digest_part(&mut out, "command", &managed_path_key(&fields.command));
    for (i, arg) in fields.args.iter().enumerate() {
        digest_part(&mut out, &format!("arg[{}]", i), arg);
    }
    for (key, value) in &fields.env {
        let normalized = if key == "DSH_LAUNCH_CONSOLE_CTL" || key == "DSH_LAUNCH_CONSOLE_DATA" {
            managed_path_key(value)
        } else {
            value.clone()
        };
        digest_part(&mut out, &format!("env[{}]", key), &normalized);
    }
    digest_part(
        &mut out,
        "cwd",
        &fields.cwd.as_deref().map(managed_path_key).unwrap_or_default(),
    );
    digest_part(
        &mut out,
        "tool_call_timeout_ms",
        &fields.tool_call_timeout_ms.map(|v| v.to_string()).unwrap_or_default(),
    );
    digest_part(
        &mut out,
        "startup_timeout_ms",
        &fields.startup_timeout_ms.map(|v| v.to_string()).unwrap_or_default(),
    );
    digest_part(
        &mut out,
        "fail_on_startup_error",
        &fields.fail_on_startup_error.map(|v| v.to_string()).unwrap_or_default(),
    );
    format!("{:016x}", fnv1a64(out.as_bytes()))
}

fn managed_fields_without_command(fields: &ManagedFields) -> ManagedFields {
    let mut copy = fields.clone();
    copy.command.clear();
    copy
}

fn managed_fields_only_command_differs(a: &ManagedFields, b: &ManagedFields) -> bool {
    a.command != b.command && managed_fields_without_command(a) == managed_fields_without_command(b)
}

fn leading_spaces(line: &str) -> usize {
    line.chars().take_while(|c| *c == ' ').count()
}

fn yaml_scalar(raw: &str) -> String {
    let s = raw.trim();
    if s.starts_with("!!js") {
        return s.to_string();
    }
    if s.len() >= 2 && s.starts_with('\'') && s.ends_with('\'') {
        return s[1..s.len() - 1].replace("''", "'");
    }
    if s.len() >= 2 && s.starts_with('"') && s.ends_with('"') {
        if let Ok(value) = serde_json::from_str::<String>(s) {
            return value;
        }
        return s[1..s.len() - 1].replace("\\\"", "\"").replace("\\\\", "\\");
    }
    s.to_string()
}

fn parse_bool_scalar(raw: &str) -> Option<bool> {
    match yaml_scalar(raw).as_str() {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    }
}

#[derive(Debug, Clone, Default)]
struct ParsedComposedEntry {
    id: String,
    name: Option<String>,
    disabled: bool,
    server_name: Option<String>,
    transport: Option<String>,
    command: Option<String>,
    args: Vec<String>,
    env: BTreeMap<String, String>,
    cwd: Option<String>,
    tool_call_timeout_ms: Option<u64>,
    startup_timeout_ms: Option<u64>,
    fail_on_startup_error: Option<bool>,
    unknown_config: bool,
}

fn split_composed_entries(text: &str) -> Vec<Vec<&str>> {
    let mut blocks: Vec<Vec<&str>> = Vec::new();
    let mut current: Vec<&str> = Vec::new();
    for raw in text.lines() {
        let line = raw.trim_end_matches('\r');
        let trimmed = line.trim_start();
        if leading_spaces(line) == 0 && trimmed.starts_with("- id:") {
            if !current.is_empty() {
                blocks.push(current);
            }
            current = vec![line];
        } else if !current.is_empty() {
            current.push(line);
        }
    }
    if !current.is_empty() {
        blocks.push(current);
    }
    blocks
}

fn parse_composed_entry(lines: &[&str]) -> Option<ParsedComposedEntry> {
    let first = lines.first()?.trim();
    let id_raw = first.strip_prefix("- id:")?;
    let mut entry = ParsedComposedEntry {
        id: yaml_scalar(id_raw),
        ..Default::default()
    };
    let mut in_config = false;
    let mut config_indent = 0usize;
    let mut section: Option<(&'static str, usize)> = None;
    for line in &lines[1..] {
        let ind = leading_spaces(line);
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if ind == 0 {
            break;
        }
        if let Some((sec, sec_indent)) = section {
            if ind > sec_indent {
                match sec {
                    "args" => {
                        if let Some(value) = trimmed.strip_prefix("- ") {
                            entry.args.push(yaml_scalar(value));
                        }
                    }
                    "env" => {
                        if let Some((key, value)) = trimmed.split_once(':') {
                            entry.env.insert(yaml_scalar(key), yaml_scalar(value));
                        }
                    }
                    _ => {}
                }
                continue;
            }
            section = None;
        }
        if in_config && ind <= config_indent {
            in_config = false;
        }
        if in_config {
            if let Some((key, value)) = trimmed.split_once(':') {
                let key = key.trim();
                let value = value.trim();
                if key == "args" && value.is_empty() {
                    section = Some(("args", ind));
                } else if key == "env" && value.is_empty() {
                    section = Some(("env", ind));
                } else {
                    match key {
                        "serverName" => entry.server_name = Some(yaml_scalar(value)),
                        "transport" => entry.transport = Some(yaml_scalar(value)),
                        "command" => entry.command = Some(yaml_scalar(value)),
                        "cwd" => entry.cwd = Some(yaml_scalar(value)),
                        "toolCallTimeoutMs" => entry.tool_call_timeout_ms = value.parse().ok(),
                        "startupTimeoutMs" => entry.startup_timeout_ms = value.parse().ok(),
                        "failOnStartupError" => {
                            entry.fail_on_startup_error = parse_bool_scalar(value)
                        }
                        _ => entry.unknown_config = true,
                    }
                }
            }
            continue;
        }
        if let Some(value) = trimmed.strip_prefix("name:") {
            entry.name = Some(yaml_scalar(value));
        } else if trimmed == "config:" {
            in_config = true;
            config_indent = ind;
            section = None;
        } else if let Some(value) = trimmed.strip_prefix("disabled:") {
            let value = value.trim();
            entry.disabled =
                value != "false" && value != "null" && !value.is_empty();
        }
    }
    Some(entry)
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ComposedManagedOutcome {
    Ok(ManagedFields),
    Disabled,
    Missing,
    Conflict(String),
}

fn parse_composed_managed(
    text: &str,
    row_id: &str,
    server_name: &str,
) -> ComposedManagedOutcome {
    let blocks = split_composed_entries(text);
    let parsed: Vec<ParsedComposedEntry> =
        blocks.iter().filter_map(|block| parse_composed_entry(block)).collect();
    let row_matches: Vec<usize> = parsed
        .iter()
        .enumerate()
        .filter(|(_, entry)| entry.id == row_id)
        .map(|(i, _)| i)
        .collect();
    let name_matches: Vec<usize> = parsed
        .iter()
        .enumerate()
        .filter(|(_, entry)| entry.server_name.as_deref() == Some(server_name))
        .map(|(i, _)| i)
        .collect();
    if row_matches.len() > 1 || name_matches.len() > 1 {
        return ComposedManagedOutcome::Conflict(
            tr!("组合配置中出现重复的受管条目或服务名；不自动处理").to_string(),
        );
    }
    if row_matches.is_empty() && name_matches.is_empty() {
        return ComposedManagedOutcome::Missing;
    }
    if row_matches.len() != 1 || name_matches.len() != 1 || row_matches[0] != name_matches[0] {
        return ComposedManagedOutcome::Conflict(
            tr!("受管条目与受管服务名不匹配或存在同名异主；不自动处理").to_string(),
        );
    }
    let entry = &parsed[row_matches[0]];
    if entry.disabled {
        return ComposedManagedOutcome::Disabled;
    }
    if entry.unknown_config {
        return ComposedManagedOutcome::Conflict(
            tr!("受管条目包含未知或额外的配置字段；不自动处理").to_string(),
        );
    }
    if entry.name.as_deref() != Some("@deepseek-ai/dsh-mcp-client") {
        return ComposedManagedOutcome::Conflict(
            tr!("受管条目指向的客户端插件不是已验证版本；不自动处理").to_string(),
        );
    }
    let fields = ManagedFields {
        row_id: entry.id.clone(),
        plugin_name: entry.name.clone().unwrap_or_default(),
        server_name: entry.server_name.clone().unwrap_or_default(),
        transport: entry.transport.clone().unwrap_or_default(),
        command: entry.command.clone().unwrap_or_default(),
        args: entry.args.clone(),
        env: entry.env.clone(),
        cwd: entry.cwd.clone(),
        tool_call_timeout_ms: entry.tool_call_timeout_ms,
        startup_timeout_ms: entry.startup_timeout_ms,
        fail_on_startup_error: entry.fail_on_startup_error,
    };
    if fields.transport.is_empty() || fields.command.is_empty() {
        return ComposedManagedOutcome::Conflict(
            tr!("受管条目缺少必要的传输或程序字段；不自动处理").to_string(),
        );
    }
    ComposedManagedOutcome::Ok(fields)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OldProgramPath {
    Missing,
    Exists,
    Inaccessible,
}

fn old_program_path_state(path: &str) -> OldProgramPath {
    match fs::metadata(path) {
        Ok(meta) if meta.is_file() => OldProgramPath::Exists,
        Ok(_) => OldProgramPath::Inaccessible,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => OldProgramPath::Missing,
        Err(_) => OldProgramPath::Inaccessible,
    }
}

#[cfg(windows)]
fn pid_alive_any(pid: u32) -> bool {
    crate::winproc::pid_alive(pid)
}

#[cfg(not(windows))]
fn pid_alive_any(_pid: u32) -> bool {
    false
}

fn classify_connection(
    layout: &Layout,
    instance_id: &str,
    profile: &str,
    home: &Path,
    record: &ProfileRegistration,
) -> (ConnectionEvidence, bool, Option<u64>) {
    let host = load_host_run(layout, instance_id).filter(|h| {
        h.instance_id == instance_id
            && h.profile == profile
            && config::normalized_home_key(Path::new(&h.home))
                == config::normalized_home_key(home)
    });
    let host_running = host
        .as_ref()
        .map(|h| pid_alive_any(h.host_pid))
        .unwrap_or(false);
    let receipt = fs::read_to_string(layout.receipt_file(instance_id, &record.registration_id))
        .ok()
        .and_then(|text| serde_json::from_str::<McpProofReceipt>(&text).ok());
    let handshake = fs::read_to_string(layout.handshake_file(instance_id, &record.registration_id))
        .ok()
        .and_then(|text| serde_json::from_str::<McpHandshakeRecord>(&text).ok());

    let receipt_belongs = receipt.as_ref().map(|r| {
        r.instance_id == instance_id
            && r.registration_id == record.registration_id
            && r.profile == profile
    });
    let host_matches_receipt = |r: &McpProofReceipt| {
        r.ok
            && receipt_belongs == Some(true)
            && r.host_linked
            && host_running
            && host.as_ref().is_some_and(|h| {
                r.host_run_hash.as_deref() == Some(h.run_hash.as_str())
                    && r.status_at >= h.started_at
            })
            && r.mcp_started_at >= record.config_updated_at
            && pid_alive_any(r.mcp_pid)
    };
    if let Some(receipt) = &receipt {
        if host_matches_receipt(receipt) {
            return (ConnectionEvidence::HostStatus, true, Some(receipt.status_at));
        }
    }
    // 有回执但不是当前宿主运行的实际调用：优先区分直接探测与过期回执。
    if let Some(receipt) = &receipt {
        if receipt_belongs == Some(true) && !receipt.host_linked {
            return (ConnectionEvidence::DirectProbe, host_running, None);
        }
    }
    let handshake_current = handshake.as_ref().is_some_and(|hs| {
        hs.instance_id == instance_id
            && hs.registration_id == record.registration_id
            && hs.profile == profile
            && hs.host_linked
            && host_running
            && host
                .as_ref()
                .is_some_and(|h| hs.host_run_hash.as_deref() == Some(h.run_hash.as_str()))
            && hs.mcp_started_at >= record.config_updated_at
    });
    if handshake_current {
        return (ConnectionEvidence::Handshake, host_running, None);
    }
    if receipt.is_some() || handshake.is_some() {
        return (ConnectionEvidence::StaleReceipt, host_running, None);
    }
    (ConnectionEvidence::None, host_running, None)
}

/// 启动器本次拉起的宿主是否仍在运行（有匹配的 host-run 状态且 PID 存活）。
fn launcher_host_running(layout: &Layout, instance: &InstanceConfig, profile: &str) -> bool {
    load_host_run(layout, &instance.id).is_some_and(|h| {
        h.profile == profile
            && config::normalized_home_key(Path::new(&h.home))
                == config::normalized_home_key(&instance.resolved_home())
            && pid_alive_any(h.host_pid)
    })
}

/// 是否有外部启动的宿主在监听该实例端口（没有启动器注入的 host-run 状态）。
/// 外部宿主永远不能被判定为「已连接」，运行期间也不自动修改配置。
fn external_host_running(settings: &Settings, layout: &Layout, instance: &InstanceConfig) -> bool {
    let (host, _) = config::url_host_port(&settings.url);
    let listening = crate::webui::listening(&host, instance.port);
    listening && !launcher_host_running(layout, instance, &instance.profile_or_default())
}

fn maintenance_state_key(state: MaintenanceState) -> &'static str {
    match state {
        MaintenanceState::Disabled => "disabled",
        MaintenanceState::Checking => "checking",
        MaintenanceState::WaitingConnection => "waiting_connection",
        MaintenanceState::Connected => "connected",
        MaintenanceState::NeedsRepair => "needs_repair",
        MaintenanceState::Conflict => "conflict",
        MaintenanceState::WaitingRestart => "waiting_restart",
        MaintenanceState::LegacyShared => "legacy_shared",
    }
}

fn maintenance_not_found(instance_key: &str, message: impl AsRef<str>) -> MaintenanceResult {
    let mut status = maintenance_base_status(instance_key, "");
    status.state = MaintenanceState::Disabled;
    status.needs_user_action = true;
    status.message = sanitize_text(message.as_ref());
    MaintenanceResult {
        code: MaintenanceCode::NotFound,
        ok: false,
        changed: false,
        timed_out: false,
        message: status.message.clone(),
        status,
        log_tail: Vec::new(),
    }
}

fn maintenance_result(
    code: MaintenanceCode,
    status: MaintenanceStatus,
    message: impl AsRef<str>,
    changed: bool,
    timed_out: bool,
    log_tail: Vec<String>,
) -> MaintenanceResult {
    let message = sanitize_text(message.as_ref());
    MaintenanceResult {
        code,
        ok: code.ok(),
        changed,
        timed_out,
        message: message.clone(),
        status,
        log_tail,
    }
}

/// 轻量状态（不启动子进程、不写盘）：路径/版本/记录/本地 Bundle/Profile 与连接证据。
/// 若同一实例 + Profile 的维护任务在运行则返回 `Checking`。
pub fn maintenance_status(settings: &Settings, instance_key: &str) -> MaintenanceStatus {
    maintenance_status_inner(settings, instance_key, true)
}

fn maintenance_status_inner(
    settings: &Settings,
    instance_key: &str,
    allow_checking: bool,
) -> MaintenanceStatus {
    let key = instance_key.trim();
    let Some(instance) = settings.find_instance(key) else {
        let mut status = maintenance_base_status(key, "");
        status.state = MaintenanceState::Disabled;
        status.needs_user_action = true;
        status.message = sanitize_text(&tr!("找不到实例"));
        return status;
    };
    let profile = instance.profile_or_default();
    let mut out = maintenance_base_status(&instance.id, &profile);
    let layout = match Layout::from_env() {
        Ok(layout) => layout,
        Err(e) => {
            out.state = MaintenanceState::Conflict;
            out.message = sanitize_text(&e);
            out.needs_user_action = true;
            return out;
        }
    };
    let names = names_for(&instance.id, &profile);
    let scope = maint_key(&instance.id, &names.profile_key);
    // 遗留共享环境 / 非法 Profile / 自定义 HOME 未就绪：即使没有注册记录也要显示阻断状态。
    if let Err(reason) = check_target(settings, instance) {
        out.state = if reason == BlockReason::LegacySharedEnvironment {
            MaintenanceState::LegacyShared
        } else {
            MaintenanceState::Conflict
        };
        out.message = sanitize_text(&shape_block_message(reason));
        out.needs_user_action = true;
        return out;
    }
    let checking = allow_checking
        && maint_state(|s| {
            s.inflight
                .get(&scope)
                .map(|slot| {
                    slot.generation == *s.generations.get(&scope).unwrap_or(&0)
                        && slot.flight.get().is_none()
                })
                .unwrap_or(false)
        });
    let (index, _) = match load_index(&layout, &instance.id) {
        Ok(v) => v,
        Err(e) => {
            out.state = MaintenanceState::Conflict;
            out.message = sanitize_text(&e);
            out.needs_user_action = true;
            return out;
        }
    };
    let home = instance.resolved_home();
    let profile_dir = profile_dir_for(&home, &profile);
    let Some(record) = index.profiles.get(&names.profile_key).cloned() else {
        let bundle_dir = layout.bundle_dir(&instance.id, &names.profile_key);
        let untracked_bundle = bundle_dir.exists();
        let untracked_profile = read_profile_manifest(&profile_dir)
            .map(|m| {
                m.dependencies.contains_key(&names.package_name)
                    || m.bundles.iter().any(|b| b == &names.package_name)
            })
            .unwrap_or(false);
        if untracked_bundle || untracked_profile {
            out.state = MaintenanceState::Conflict;
            out.message = sanitize_text(&tr!(
                "发现没有归属记录的注册或 Bundle 残留；不推断所有权"
            ));
            out.needs_user_action = true;
            out.next_step = Some(tr!("请人工核实并清理，或显式解除后重新注册").to_string());
        } else {
            out.state = MaintenanceState::Disabled;
            out.message = sanitize_text(&tr!("未启用受管 MCP 注册"));
        }
        if checking {
            out.state = MaintenanceState::Checking;
            out.message = sanitize_text(&tr!("正在检测注册连接…"));
        }
        return out;
    };
    out.auto_maintenance = record.auto_maintenance;
    out.disabled = record.disabled;
    out.registration_id = Some(record.registration_id.clone());
    out.server_name = Some(record.server_name.clone());
    out.authorization_mode = Some(record.authorization_mode);
    out.launcher_version = Some(record.launcher_version.clone());
    out.dsh_version = Some(record.dsh_version.clone());
    out.last_verified_at = record.last_verified_at;
    out.last_check = Some(record.last_check.clone());
    if record.disabled {
        out.state = MaintenanceState::Disabled;
        out.message = sanitize_text(&tr!("注册档案已停用（保留数据删除）"));
        if checking {
            out.state = MaintenanceState::Checking;
            out.message = sanitize_text(&tr!("正在检测注册连接…"));
        }
        return out;
    }
    if let Err((reason, message)) = check_local_prereqs(settings, instance) {
        out.state = if reason == BlockReason::LegacySharedEnvironment {
            MaintenanceState::LegacyShared
        } else {
            MaintenanceState::Conflict
        };
        out.message = sanitize_text(&message);
        out.needs_user_action = true;
        return out;
    }
    if let Err(reason) = verify_record_files(&record, &layout, instance, &names, false) {
        out.state = MaintenanceState::Conflict;
        out.message = sanitize_text(&reason);
        out.needs_user_action = true;
        return out;
    }
    if let Err(reason) = check_installed(&record, &layout, instance, &names) {
        out.state = MaintenanceState::Conflict;
        out.message = sanitize_text(&reason);
        out.needs_user_action = true;
        return out;
    }
    let record_spec = BundleSpec::from_record(&record, &layout, &instance.id);
    let expected_spec = BundleSpec::from_layout(
        &layout,
        instance,
        &names,
        &record.registration_id,
        record.authorization_mode,
    );
    let record_fields = record_spec.managed_fields();
    let expected_fields = expected_spec.managed_fields();
    let record_digest = managed_fields_digest(&record_fields);
    if !record.managed_fields_digest.is_empty() && record.managed_fields_digest != record_digest {
        out.state = MaintenanceState::Conflict;
        out.message = sanitize_text(&tr!("受管字段摘要与归属记录不一致；不自动覆盖"));
        out.needs_user_action = true;
        return out;
    }
    if record_fields != expected_fields {
        if managed_fields_only_command_differs(&record_fields, &expected_fields) {
            let old_state = old_program_path_state(&record.program_path);
            out.evidence = ConnectionEvidence::None;
            out.host_running = false;
            out.state = MaintenanceState::NeedsRepair;
            out.can_repair = old_state == OldProgramPath::Missing
                || old_state == OldProgramPath::Exists
                || old_state == OldProgramPath::Inaccessible;
            out.needs_user_action = !(old_state == OldProgramPath::Missing
                && record.auto_maintenance);
            out.message = sanitize_text(&match old_state {
                OldProgramPath::Missing => tr!(
                    "启动器路径已变化且旧程序已不存在；可在授权后修复注册"
                ),
                OldProgramPath::Exists => tr!(
                    "检测到两份启动器程序并存；请确认使用当前程序后再修复注册"
                ),
                OldProgramPath::Inaccessible => tr!(
                    "旧启动器路径暂时无法访问；请确认后再修复注册"
                ),
            });
            out.next_step = Some(tr!("运行“修复注册”，必要时先确认使用当前启动器").to_string());
        } else {
            out.state = MaintenanceState::Conflict;
            out.message = sanitize_text(&tr!(
                "当前程序/授权生成的受管配置与上次成功维护不一致；不自动覆盖"
            ));
            out.needs_user_action = true;
        }
        if checking {
            out.state = MaintenanceState::Checking;
            out.message = sanitize_text(&tr!("正在检测注册连接…"));
        }
        return out;
    }
    let (evidence, host_running, verified_at) =
        classify_connection(&layout, &instance.id, &profile, &home, &record);
    out.evidence = evidence;
    out.host_running = host_running;
    if let Some(at) = verified_at {
        out.last_verified_at = Some(at);
    }
    let external = external_host_running(settings, &layout, instance);
    out.state = if evidence == ConnectionEvidence::HostStatus {
        MaintenanceState::Connected
    } else if external {
        MaintenanceState::WaitingRestart
    } else {
        MaintenanceState::WaitingConnection
    };
    let msg = if evidence == ConnectionEvidence::HostStatus {
        connection_message(evidence, host_running)
    } else if external {
        tr!("检测到外部启动的 DSH 正在运行；重启宿主后生效。运行期间只检查、不自动修改配置。")
            .to_string()
    } else {
        connection_message(evidence, host_running)
    };
    out.message = sanitize_text(&msg);
    if record.launcher_version != env!("CARGO_PKG_VERSION") {
        let upgrade = trf!(
            "启动器已升级（{} → {}）；受管配置格式兼容，未重写，旧进程请重连或下次启动生效",
            record.launcher_version,
            env!("CARGO_PKG_VERSION")
        );
        out.message = sanitize_text(&format!("{}；{}", out.message, upgrade));
    }
    if checking {
        out.state = MaintenanceState::Checking;
        out.message = sanitize_text(&tr!("正在检测注册连接…"));
    }
    out
}

fn connection_message(evidence: ConnectionEvidence, host_running: bool) -> String {
    match evidence {
        ConnectionEvidence::HostStatus => {
            tr!("本次宿主已实际成功调用只读 status，连接已验证").to_string()
        }
        ConnectionEvidence::Handshake => {
            tr!("仅看到 MCP 握手；等待宿主实际调用只读 status").to_string()
        }
        ConnectionEvidence::DirectProbe => {
            tr!("仅看到直接探测 status；等待目标宿主实际调用").to_string()
        }
        ConnectionEvidence::StaleReceipt => {
            tr!("只看到过期回执；等待本次宿主重新调用只读 status").to_string()
        }
        ConnectionEvidence::None if host_running => {
            tr!("宿主运行中；等待宿主实际调用只读 status").to_string()
        }
        ConnectionEvidence::None => tr!("宿主未运行；等待连接").to_string(),
    }
}

/// 轻量启动检查：遍历全部实例的当前 Profile 状态（不启动子进程、不写盘）。
pub fn maintenance_overview(settings: &Settings) -> Vec<MaintenanceStatus> {
    settings
        .instances
        .iter()
        .map(|instance| maintenance_status(settings, &instance.id))
        .collect()
}

/// 读取当前实例 + 当前 Profile 的结构化事件（按时间升序，只返回最近 `limit` 条）。
pub fn maintenance_events(
    settings: &Settings,
    instance_key: &str,
    limit: usize,
) -> Vec<MaintenanceEvent> {
    let Some(instance) = settings.find_instance(instance_key.trim()) else {
        return Vec::new();
    };
    maintenance_events_for_profile(settings, &instance.id, &instance.profile_or_default(), limit)
}

/// 按实例 + 显式 Profile 读取结构化事件（不会混入其它 Profile/实例）。
pub fn maintenance_events_for_profile(
    settings: &Settings,
    instance_key: &str,
    profile: &str,
    limit: usize,
) -> Vec<MaintenanceEvent> {
    let Some(instance) = settings.find_instance(instance_key.trim()) else {
        return Vec::new();
    };
    let Ok(layout) = Layout::from_env() else {
        return Vec::new();
    };
    let limit = if limit == 0 { 100 } else { limit.min(MAX_EVENTS) };
    let mut events: Vec<MaintenanceEvent> = read_events(&layout, &instance.id)
        .into_iter()
        .filter(|e| e.profile == profile)
        .map(|mut e| {
            e.message = sanitize_event_text(&e.message);
            e.next_step = e.next_step.as_deref().map(sanitize_event_text);
            e
        })
        .collect();
    if events.len() > limit {
        events.drain(0..events.len() - limit);
    }
    events
}

fn apply_record_to_status(status: &mut MaintenanceStatus, record: &ProfileRegistration) {
    status.auto_maintenance = record.auto_maintenance;
    status.disabled = record.disabled;
    status.registration_id = Some(record.registration_id.clone());
    status.server_name = Some(record.server_name.clone());
    status.authorization_mode = Some(record.authorization_mode);
    status.launcher_version = Some(record.launcher_version.clone());
    status.dsh_version = Some(record.dsh_version.clone());
    status.last_verified_at = record.last_verified_at;
    status.last_check = Some(record.last_check.clone());
}

fn persist_check_record(
    layout: &Layout,
    index: &mut RegistrationIndex,
    record: &mut ProfileRegistration,
    profile_key: &str,
    status: &mut MaintenanceStatus,
    message: &str,
) -> Result<(), String> {
    let now = now_secs();
    record.last_check = CheckSummary {
        status: maintenance_state_key(status.state).to_string(),
        at: now,
        message: sanitize_text(message),
    };
    if status.evidence == ConnectionEvidence::HostStatus {
        if let Some(at) = status.last_verified_at {
            record.last_verified_at = Some(at);
        }
    }
    index.profiles.insert(profile_key.to_string(), record.clone());
    store_index(layout, &record.instance_id, index)?;
    status.last_check = Some(record.last_check.clone());
    Ok(())
}

fn clear_proof_files(layout: &Layout, instance_id: &str, registration_id: &str) {
    let _ = fs::remove_file(layout.receipt_file(instance_id, registration_id));
    let _ = fs::remove_file(layout.handshake_file(instance_id, registration_id));
}

fn maintenance_superseded(settings: &Settings, instance_id: &str) -> MaintenanceResult {
    let mut status = maintenance_status_inner(settings, instance_id, false);
    let message = sanitize_text(&tr!("配置已变化，较早的检查结果已丢弃"));
    status.message = message.clone();
    maintenance_result(
        MaintenanceCode::Superseded,
        status,
        message,
        false,
        false,
        Vec::new(),
    )
}

fn maintenance_dump_failure(out: &CmdOutcome) -> String {
    let detail = make_log_tail(&out.output).join(" | ");
    if out.timed_out {
        if detail.is_empty() {
            tr!("读取宿主实际配置超时").to_string()
        } else {
            trf!("读取宿主实际配置超时：{}", sanitize_text(&detail))
        }
    } else if let Some(err) = &out.spawn_error {
        trf!("无法启动 DSH 读取宿主实际配置：{}", sanitize_text(err))
    } else if detail.is_empty() {
        trf!("读取宿主实际配置失败（退出码 {}）", exit_text(out.status))
    } else {
        trf!(
            "读取宿主实际配置失败（退出码 {}）：{}",
            exit_text(out.status),
            sanitize_text(&detail)
        )
    }
}

#[allow(clippy::too_many_arguments)]
fn finish_check_record(
    layout: &Layout,
    index: &mut RegistrationIndex,
    record: &mut ProfileRegistration,
    profile_key: &str,
    mut status: MaintenanceStatus,
    code: MaintenanceCode,
    message: String,
    changed: bool,
    timed_out: bool,
    log_tail: Vec<String>,
    level: MaintenanceEventLevel,
    outcome: &str,
    next_step: Option<String>,
    generation: Option<u64>,
    scope: &str,
) -> MaintenanceResult {
    let message = sanitize_text(&message);
    if let Some(gen) = generation {
        if maint_generation(scope) != gen {
            let message = sanitize_text(&tr!("配置已变化，较早的检查结果已丢弃"));
            status.message = message.clone();
            return maintenance_result(
                MaintenanceCode::Superseded,
                status,
                message,
                false,
                false,
                Vec::new(),
            );
        }
    }
    let event_id = record.registration_id.clone();
    if let Err(e) = persist_check_record(layout, index, record, profile_key, &mut status, &message) {
        status.state = MaintenanceState::Conflict;
        status.needs_user_action = true;
        let message = sanitize_text(&trf!("保存检查结果失败：{}", e));
        status.message = message.clone();
        return maintenance_result(
            MaintenanceCode::Failed,
            status,
            message,
            false,
            false,
            Vec::new(),
        );
    }
    let _ = push_event(
        layout,
        &record.instance_id,
        &record.profile,
        Some(&event_id),
        level,
        outcome,
        message.clone(),
        next_step,
    );
    maintenance_result(code, status, message, changed, timed_out, log_tail)
}

/// 完整检查（阻塞；UI 请用 [`spawn_check_registration`]）：核对归属、三方受管配置、
/// 程序路径与宿主连接证据；若记录已开启自动维护且是受支持的路径迁移，会自动修复。
pub fn check_registration(settings: &Settings, instance_key: &str) -> MaintenanceResult {
    check_registration_with(settings, instance_key, &MaintenanceOptions::default())
}

pub fn check_registration_with(
    settings: &Settings,
    instance_key: &str,
    options: &MaintenanceOptions,
) -> MaintenanceResult {
    let _guard = OP_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let key = instance_key.trim();
    let Some(instance) = settings.find_instance(key) else {
        return maintenance_not_found(key, tr!("找不到实例"));
    };
    let scope = maint_key(&instance.id, &profile_key(&instance.profile_or_default()));
    let generation = maint_generation(&scope);
    check_locked(settings, &instance.id, options, Some(generation), true)
}

fn check_locked(
    settings: &Settings,
    instance_key: &str,
    options: &MaintenanceOptions,
    generation: Option<u64>,
    allow_auto_repair: bool,
) -> MaintenanceResult {
    let key = instance_key.trim();
    let Some(instance) = settings.find_instance(key) else {
        return maintenance_not_found(key, tr!("找不到实例"));
    };
    let profile = instance.profile_or_default();
    let names = names_for(&instance.id, &profile);
    let scope = maint_key(&instance.id, &names.profile_key);
    let layout = match Layout::from_env() {
        Ok(layout) => layout,
        Err(e) => {
            let mut status = maintenance_base_status(&instance.id, &profile);
            status.state = MaintenanceState::Conflict;
            let message = sanitize_text(&e);
            status.message = message.clone();
            status.needs_user_action = true;
            return maintenance_result(
                MaintenanceCode::Conflict,
                status,
                message,
                false,
                false,
                Vec::new(),
            );
        }
    };
    if let Some(gen) = generation {
        if maint_generation(&scope) != gen {
            return maintenance_superseded(settings, &instance.id);
        }
    }
    let (mut index, _) = match load_index(&layout, &instance.id) {
        Ok(value) => value,
        Err(e) => {
            let mut status = maintenance_base_status(&instance.id, &profile);
            status.state = MaintenanceState::Conflict;
            let message = sanitize_text(&e);
            status.message = message.clone();
            status.needs_user_action = true;
            let _ = push_event(
                &layout,
                &instance.id,
                &profile,
                None,
                MaintenanceEventLevel::Warning,
                "record_unreadable",
                message.clone(),
                None,
            );
            return maintenance_result(
                MaintenanceCode::Conflict,
                status,
                message,
                false,
                false,
                Vec::new(),
            );
        }
    };
    let home = instance.resolved_home();
    let profile_dir = profile_dir_for(&home, &profile);
    let Some(mut record) = index.profiles.get(&names.profile_key).cloned() else {
        let mut status = maintenance_base_status(&instance.id, &profile);
        let bundle_dir = layout.bundle_dir(&instance.id, &names.profile_key);
        let untracked_bundle = bundle_dir.exists();
        let untracked_profile = read_profile_manifest(&profile_dir)
            .map(|m| {
                m.dependencies.contains_key(&names.package_name)
                    || m.bundles.iter().any(|b| b == &names.package_name)
            })
            .unwrap_or(false);
        if untracked_bundle || untracked_profile {
            status.state = MaintenanceState::Conflict;
            let message = sanitize_text(&tr!("发现没有归属记录的注册或 Bundle 残留；不推断所有权"));
            status.message = message.clone();
            status.needs_user_action = true;
            status.next_step = Some(tr!("请人工核实并清理，或显式解除后重新注册").to_string());
            let _ = push_event(
                &layout,
                &instance.id,
                &profile,
                None,
                MaintenanceEventLevel::Warning,
                "untracked",
                message.clone(),
                status.next_step.clone(),
            );
            return maintenance_result(
                MaintenanceCode::Conflict,
                status,
                message,
                false,
                false,
                Vec::new(),
            );
        }
        status.state = MaintenanceState::Disabled;
        let message = sanitize_text(&tr!("未启用受管 MCP 注册"));
        status.message = message.clone();
        return maintenance_result(
            MaintenanceCode::NotRegistered,
            status,
            message,
            false,
            false,
            Vec::new(),
        );
    };
    let mut status = maintenance_base_status(&instance.id, &profile);
    apply_record_to_status(&mut status, &record);
    if record.disabled {
        status.state = MaintenanceState::Disabled;
        let message = sanitize_text(&tr!("注册档案已停用（保留数据删除）"));
        status.message = message.clone();
        return maintenance_result(
            MaintenanceCode::NotRegistered,
            status,
            message,
            false,
            false,
            Vec::new(),
        );
    }
    let finish_conflict = |status: &mut MaintenanceStatus,
                           index: &mut RegistrationIndex,
                           record: &mut ProfileRegistration,
                           message: String| {
        status.state = MaintenanceState::Conflict;
        status.needs_user_action = true;
        status.message = sanitize_text(&message);
        finish_check_record(
            &layout,
            index,
            record,
            &names.profile_key,
            status.clone(),
            MaintenanceCode::Conflict,
            message,
            false,
            false,
            Vec::new(),
            MaintenanceEventLevel::Warning,
            "conflict",
            Some(tr!("查看实例 MCP 配置或运行日志，确认差异后再处理").to_string()),
            generation,
            &scope,
        )
    };

    if let Err((reason, message)) = check_local_prereqs(settings, instance) {
        if reason == BlockReason::LegacySharedEnvironment {
            status.state = MaintenanceState::LegacyShared;
            status.needs_user_action = true;
            status.message = sanitize_text(&message);
            return maintenance_result(
                MaintenanceCode::Conflict,
                status,
                message,
                false,
                false,
                Vec::new(),
            );
        }
        return finish_conflict(&mut status, &mut index, &mut record, message);
    }
    let tc = match resolve_toolchain(instance) {
        Ok(tc) => tc,
        Err((_reason, message)) => {
            return finish_conflict(&mut status, &mut index, &mut record, message)
        }
    };
    if let Err(reason) = verify_record_files(&record, &layout, instance, &names, false) {
        return finish_conflict(&mut status, &mut index, &mut record, reason);
    }
    if let Err(reason) = check_installed(&record, &layout, instance, &names) {
        return finish_conflict(&mut status, &mut index, &mut record, reason);
    }
    let record_spec = BundleSpec::from_record(&record, &layout, &instance.id);
    let expected_spec = BundleSpec::from_layout(
        &layout,
        instance,
        &names,
        &record.registration_id,
        record.authorization_mode,
    );
    let record_fields = record_spec.managed_fields();
    let expected_fields = expected_spec.managed_fields();
    let record_digest = managed_fields_digest(&record_fields);
    if !record.managed_fields_digest.is_empty() && record.managed_fields_digest != record_digest {
        return finish_conflict(
            &mut status,
            &mut index,
            &mut record,
            tr!("受管字段摘要与归属记录不一致；不自动覆盖").to_string(),
        );
    }
    let out = run_dump_config_with_timeout(
        &tc,
        &home,
        &profile,
        options.effective_timeout(),
    );
    if out.timed_out {
        let message = maintenance_dump_failure(&out);
        status.state = MaintenanceState::Conflict;
        status.needs_user_action = true;
        status.message = sanitize_text(&message);
        return finish_check_record(
            &layout,
            &mut index,
            &mut record,
            &names.profile_key,
            status,
            MaintenanceCode::TimedOut,
            message,
            false,
            true,
            make_log_tail(&out.output),
            MaintenanceEventLevel::Error,
            "timeout",
            Some(tr!("稍后重试检查；不要在超时后盲目重复写入").to_string()),
            generation,
            &scope,
        );
    }
    if !out.ok() {
        let message = maintenance_dump_failure(&out);
        status.state = MaintenanceState::Conflict;
        status.needs_user_action = true;
        status.message = sanitize_text(&message);
        return finish_check_record(
            &layout,
            &mut index,
            &mut record,
            &names.profile_key,
            status,
            MaintenanceCode::Failed,
            message,
            false,
            false,
            make_log_tail(&out.output),
            MaintenanceEventLevel::Error,
            "config_read_failed",
            Some(tr!("确认目标 DSH 与 Profile 能正常读取组合配置后再试").to_string()),
            generation,
            &scope,
        );
    }
    let actual_fields = match parse_composed_managed(&out.output, &names.row_id, &names.server_name)
    {
        ComposedManagedOutcome::Ok(fields) => fields,
        ComposedManagedOutcome::Disabled => {
            status.state = MaintenanceState::NeedsRepair;
            status.can_repair = false;
            status.needs_user_action = true;
            status.message =
                sanitize_text(&tr!("受管条目已被禁用；不自动恢复，请重新启用或重新注册"));
            return finish_check_record(
                &layout,
                &mut index,
                &mut record,
                &names.profile_key,
                status,
                MaintenanceCode::NeedsRepair,
                tr!("受管条目已被禁用；不自动恢复，请重新启用或重新注册").to_string(),
                false,
                false,
                Vec::new(),
                MaintenanceEventLevel::Warning,
                "entry_disabled",
                Some(tr!("查看实例 MCP 配置，确认后手动重新注册").to_string()),
                generation,
                &scope,
            );
        }
        ComposedManagedOutcome::Missing => {
            status.state = MaintenanceState::NeedsRepair;
            status.can_repair = false;
            status.needs_user_action = true;
            status.message = sanitize_text(&tr!(
                "受管条目已从组合配置消失；不自动恢复，请重新注册或解除注册"
            ));
            return finish_check_record(
                &layout,
                &mut index,
                &mut record,
                &names.profile_key,
                status,
                MaintenanceCode::NeedsRepair,
                tr!("受管条目已从组合配置消失；不自动恢复，请重新注册或解除注册").to_string(),
                false,
                false,
                Vec::new(),
                MaintenanceEventLevel::Warning,
                "entry_missing",
                Some(tr!("查看实例 MCP 配置，确认后手动重新注册").to_string()),
                generation,
                &scope,
            );
        }
        ComposedManagedOutcome::Conflict(message) => {
            return finish_conflict(&mut status, &mut index, &mut record, message)
        }
    };
    if actual_fields != record_fields {
        return finish_conflict(
            &mut status,
            &mut index,
            &mut record,
            tr!("宿主当前实际配置与上次成功维护不一致；保留用户配置，不自动覆盖").to_string(),
        );
    }
    if record_fields != expected_fields {
        if managed_fields_only_command_differs(&record_fields, &expected_fields) {
            let old_state = old_program_path_state(&record.program_path);
            let auto_eligible = old_state == OldProgramPath::Missing && record.auto_maintenance;
            let external_waiting = external_host_running(settings, &layout, &instance);
            if allow_auto_repair && auto_eligible && !external_waiting {
                return repair_locked(
                    settings,
                    &instance.id,
                    options,
                    generation,
                    RepairMode::Auto,
                );
            }
            status.state = MaintenanceState::NeedsRepair;
            status.can_repair = true;
            status.needs_user_action = !(auto_eligible && !external_waiting);
            let repair_msg = if external_waiting {
                tr!("检测到外部启动的 DSH 正在运行；重启宿主后生效。运行期间只检查、不自动修改配置。")
                    .to_string()
            } else {
                match old_state {
                OldProgramPath::Missing => tr!(
                    "启动器路径已变化且旧程序已不存在；可在授权后修复注册"
                ),
                OldProgramPath::Exists => tr!(
                    "检测到两份启动器程序并存；自动维护不会擅自切换，请确认后再修复"
                ),
                OldProgramPath::Inaccessible => tr!(
                    "旧启动器路径暂时无法访问；自动维护不会擅自切换，请确认后再修复"
                ),
                }
                .to_string()
            };
            status.message = sanitize_text(&repair_msg);
            return finish_check_record(
                &layout,
                &mut index,
                &mut record,
                &names.profile_key,
                status.clone(),
                MaintenanceCode::NeedsRepair,
                status.message.clone(),
                false,
                false,
                Vec::new(),
                MaintenanceEventLevel::Warning,
                "needs_repair",
                Some(tr!("运行“修复注册”，必要时先确认使用当前启动器").to_string()),
                generation,
                &scope,
            );
        }
        return finish_conflict(
            &mut status,
            &mut index,
            &mut record,
            tr!("当前程序/授权生成的受管配置与上次成功维护不一致；不自动覆盖").to_string(),
        );
    }
    let (evidence, host_running, verified_at) =
        classify_connection(&layout, &instance.id, &profile, &home, &record);
    status.evidence = evidence;
    status.host_running = host_running;
    if let Some(at) = verified_at {
        status.last_verified_at = Some(at);
    }
    let external = external_host_running(settings, &layout, &instance);
    status.state = if evidence == ConnectionEvidence::HostStatus {
        MaintenanceState::Connected
    } else if external {
        MaintenanceState::WaitingRestart
    } else {
        MaintenanceState::WaitingConnection
    };
    let msg = if evidence == ConnectionEvidence::HostStatus {
        connection_message(evidence, host_running)
    } else if external {
        tr!("检测到外部启动的 DSH 正在运行；重启宿主后生效。运行期间只检查、不自动修改配置。")
            .to_string()
    } else {
        connection_message(evidence, host_running)
    };
    status.message = sanitize_text(&msg);
    if record.launcher_version != env!("CARGO_PKG_VERSION") {
        let upgrade = trf!(
            "启动器已升级（{} → {}）；受管配置格式兼容，未重写，旧进程请重连或下次启动生效",
            record.launcher_version,
            env!("CARGO_PKG_VERSION")
        );
        status.message = sanitize_text(&format!("{}；{}", status.message, upgrade));
    }
    if record.managed_fields_digest.is_empty() {
        record.managed_fields_digest = record_digest;
    }
    if record.config_updated_at == 0 {
        record.config_updated_at = record.last_check.at.max(1);
    }
    let (level, outcome) = if status.state == MaintenanceState::Connected {
        (MaintenanceEventLevel::Success, "connected")
    } else {
        (MaintenanceEventLevel::Info, "waiting_connection")
    };
    let next_step = if status.state == MaintenanceState::Connected {
        None
    } else {
        Some(tr!("在目标宿主中实际成功调用一次只读 status 完成连接验证").to_string())
    };
    finish_check_record(
        &layout,
        &mut index,
        &mut record,
        &names.profile_key,
        status.clone(),
        MaintenanceCode::Checked,
        status.message.clone(),
        false,
        false,
        make_log_tail(&out.output),
        level,
        outcome,
        next_step,
        generation,
        &scope,
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RepairMode {
    Auto,
    Manual,
}

/// 显式修复注册（阻塞；UI 请用 [`spawn_repair_registration`]）。
/// 默认不允许在旧程序仍存在/暂不可访问时切换；用户确认后使用
/// [`MaintenanceOptions::user_confirmed_program_switch`]。
pub fn repair_registration(settings: &Settings, instance_key: &str) -> MaintenanceResult {
    repair_registration_with(settings, instance_key, &MaintenanceOptions::default())
}

pub fn repair_registration_with(
    settings: &Settings,
    instance_key: &str,
    options: &MaintenanceOptions,
) -> MaintenanceResult {
    let _guard = OP_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let key = instance_key.trim();
    let Some(instance) = settings.find_instance(key) else {
        return maintenance_not_found(key, tr!("找不到实例"));
    };
    let scope = maint_key(&instance.id, &profile_key(&instance.profile_or_default()));
    let generation = maint_generation(&scope);
    repair_locked(settings, &instance.id, options, Some(generation), RepairMode::Manual)
}

fn restore_bundle_files(
    bundle_dir: &Path,
    package_json: &str,
    patch: &str,
) -> Result<(), String> {
    atomic_write(&bundle_dir.join("package.json"), package_json.as_bytes())?;
    atomic_write(&bundle_dir.join("cordis.patch.yml"), patch.as_bytes())?;
    Ok(())
}

fn repair_locked(
    settings: &Settings,
    instance_key: &str,
    options: &MaintenanceOptions,
    generation: Option<u64>,
    mode: RepairMode,
) -> MaintenanceResult {
    let key = instance_key.trim();
    let Some(instance) = settings.find_instance(key) else {
        return maintenance_not_found(key, tr!("找不到实例"));
    };
    let profile = instance.profile_or_default();
    let names = names_for(&instance.id, &profile);
    let scope = maint_key(&instance.id, &names.profile_key);
    let layout = match Layout::from_env() {
        Ok(layout) => layout,
        Err(e) => {
            let mut status = maintenance_base_status(&instance.id, &profile);
            status.state = MaintenanceState::Conflict;
            let message = sanitize_text(&e);
            status.message = message.clone();
            status.needs_user_action = true;
            return maintenance_result(
                MaintenanceCode::Conflict,
                status,
                message,
                false,
                false,
                Vec::new(),
            );
        }
    };
    if let Some(gen) = generation {
        if maint_generation(&scope) != gen {
            return maintenance_superseded(settings, &instance.id);
        }
    }
    let (mut index, _) = match load_index(&layout, &instance.id) {
        Ok(value) => value,
        Err(e) => {
            let mut status = maintenance_base_status(&instance.id, &profile);
            status.state = MaintenanceState::Conflict;
            let message = sanitize_text(&e);
            status.message = message.clone();
            status.needs_user_action = true;
            return maintenance_result(
                MaintenanceCode::Conflict,
                status,
                message,
                false,
                false,
                Vec::new(),
            );
        }
    };
    let home = instance.resolved_home();
    let Some(mut record) = index.profiles.get(&names.profile_key).cloned() else {
        let mut status = maintenance_base_status(&instance.id, &profile);
        status.state = MaintenanceState::Disabled;
        let message = sanitize_text(&tr!("未启用受管 MCP 注册"));
        status.message = message.clone();
        return maintenance_result(
            MaintenanceCode::NotRegistered,
            status,
            message,
            false,
            false,
            Vec::new(),
        );
    };
    let mut status = maintenance_base_status(&instance.id, &profile);
    apply_record_to_status(&mut status, &record);
    if record.disabled {
        status.state = MaintenanceState::Disabled;
        let message = sanitize_text(&tr!("注册档案已停用（保留数据删除）"));
        status.message = message.clone();
        return maintenance_result(
            MaintenanceCode::NotRegistered,
            status,
            message,
            false,
            false,
            Vec::new(),
        );
    }
    let finish_conflict = |status: &mut MaintenanceStatus,
                           index: &mut RegistrationIndex,
                           record: &mut ProfileRegistration,
                           message: String| {
        status.state = MaintenanceState::Conflict;
        status.needs_user_action = true;
        status.message = sanitize_text(&message);
        finish_check_record(
            &layout,
            index,
            record,
            &names.profile_key,
            status.clone(),
            MaintenanceCode::Conflict,
            message,
            false,
            false,
            Vec::new(),
            MaintenanceEventLevel::Warning,
            "repair_conflict",
            Some(tr!("保留现场；请查看实例 MCP 配置或运行日志后人工处理").to_string()),
            generation,
            &scope,
        )
    };
    let finish_needs_repair = |status: &mut MaintenanceStatus,
                                index: &mut RegistrationIndex,
                                record: &mut ProfileRegistration,
                                message: String,
                                outcome: &str,
                                next_step: String| {
        finish_check_record(
            &layout,
            index,
            record,
            &names.profile_key,
            status.clone(),
            MaintenanceCode::NeedsRepair,
            message,
            false,
            false,
            Vec::new(),
            MaintenanceEventLevel::Warning,
            outcome,
            Some(next_step),
            generation,
            &scope,
        )
    };

    if let Err((reason, message)) = check_local_prereqs(settings, instance) {
        if reason == BlockReason::LegacySharedEnvironment {
            status.state = MaintenanceState::LegacyShared;
            status.needs_user_action = true;
            status.message = sanitize_text(&message);
            return maintenance_result(
                MaintenanceCode::Conflict,
                status,
                message,
                false,
                false,
                Vec::new(),
            );
        }
        return finish_conflict(&mut status, &mut index, &mut record, message);
    }
    let tc = match resolve_toolchain(instance) {
        Ok(tc) => tc,
        Err((_reason, message)) => {
            return finish_conflict(&mut status, &mut index, &mut record, message)
        }
    };
    if let Err(reason) = verify_record_files(&record, &layout, instance, &names, false) {
        return finish_conflict(&mut status, &mut index, &mut record, reason);
    }
    if let Err(reason) = check_installed(&record, &layout, instance, &names) {
        return finish_conflict(&mut status, &mut index, &mut record, reason);
    }
    let record_spec = BundleSpec::from_record(&record, &layout, &instance.id);
    let expected_spec = BundleSpec::from_layout(
        &layout,
        instance,
        &names,
        &record.registration_id,
        record.authorization_mode,
    );
    let record_fields = record_spec.managed_fields();
    let expected_fields = expected_spec.managed_fields();
    let record_digest = managed_fields_digest(&record_fields);
    if !record.managed_fields_digest.is_empty() && record.managed_fields_digest != record_digest {
        return finish_conflict(
            &mut status,
            &mut index,
            &mut record,
            tr!("受管字段摘要与归属记录不一致；不自动覆盖").to_string(),
        );
    }
    let out = run_dump_config_with_timeout(
        &tc,
        &home,
        &profile,
        options.effective_timeout(),
        );
    if out.timed_out {
        let message = maintenance_dump_failure(&out);
        status.state = MaintenanceState::Conflict;
        status.needs_user_action = true;
        status.message = sanitize_text(&message);
        return finish_check_record(
            &layout,
            &mut index,
            &mut record,
            &names.profile_key,
            status,
            MaintenanceCode::TimedOut,
            message,
            false,
            true,
            make_log_tail(&out.output),
            MaintenanceEventLevel::Error,
            "timeout",
            Some(tr!("稍后重试检查；不要在超时后盲目重复写入").to_string()),
            generation,
            &scope,
        );
    }
    if !out.ok() {
        let message = maintenance_dump_failure(&out);
        status.state = MaintenanceState::Conflict;
        status.needs_user_action = true;
        status.message = sanitize_text(&message);
        return finish_check_record(
            &layout,
            &mut index,
            &mut record,
            &names.profile_key,
            status,
            MaintenanceCode::Failed,
            message,
            false,
            false,
            make_log_tail(&out.output),
            MaintenanceEventLevel::Error,
            "config_read_failed",
            Some(tr!("确认目标 DSH 与 Profile 能正常读取组合配置后再试").to_string()),
            generation,
            &scope,
        );
    }
    let actual_fields = match parse_composed_managed(&out.output, &names.row_id, &names.server_name)
    {
        ComposedManagedOutcome::Ok(fields) => fields,
        ComposedManagedOutcome::Disabled => {
            status.state = MaintenanceState::NeedsRepair;
            status.can_repair = false;
            status.needs_user_action = true;
            return finish_needs_repair(
                &mut status,
                &mut index,
                &mut record,
                tr!("受管条目已被禁用；不自动恢复，请重新启用或重新注册").to_string(),
                "entry_disabled",
                tr!("查看实例 MCP 配置，确认后手动重新注册").to_string(),
            );
        }
        ComposedManagedOutcome::Missing => {
            status.state = MaintenanceState::NeedsRepair;
            status.can_repair = false;
            status.needs_user_action = true;
            return finish_needs_repair(
                &mut status,
                &mut index,
                &mut record,
                tr!("受管条目已从组合配置消失；不自动恢复，请重新注册或解除注册").to_string(),
                "entry_missing",
                tr!("查看实例 MCP 配置，确认后手动重新注册").to_string(),
            );
        }
        ComposedManagedOutcome::Conflict(message) => {
            return finish_conflict(&mut status, &mut index, &mut record, message)
        }
    };
    if actual_fields != record_fields {
        return finish_conflict(
            &mut status,
            &mut index,
            &mut record,
            tr!("宿主当前实际配置与上次成功维护不一致；保留用户配置，不自动覆盖").to_string(),
        );
    }
    if record_fields == expected_fields {
        if record.managed_fields_digest.is_empty() {
            record.managed_fields_digest = record_digest;
        }
        if record.config_updated_at == 0 {
            record.config_updated_at = record.last_check.at.max(1);
        }
        let (evidence, host_running, verified_at) =
            classify_connection(&layout, &instance.id, &profile, &home, &record);
        status.evidence = evidence;
        status.host_running = host_running;
        if let Some(at) = verified_at {
            status.last_verified_at = Some(at);
        }
        status.state = if evidence == ConnectionEvidence::HostStatus {
            MaintenanceState::Connected
        } else {
            MaintenanceState::WaitingConnection
        };
        let message = tr!("配置一致，无需修复").to_string();
        status.message = sanitize_text(&message);
        return finish_check_record(
            &layout,
            &mut index,
            &mut record,
            &names.profile_key,
            status.clone(),
            MaintenanceCode::Checked,
            message,
            false,
            false,
            Vec::new(),
            MaintenanceEventLevel::Info,
            "no_change",
            None,
            generation,
            &scope,
        );
    }
    if !managed_fields_only_command_differs(&record_fields, &expected_fields) {
        return finish_conflict(
            &mut status,
            &mut index,
            &mut record,
            tr!("当前程序/授权生成的受管配置与上次成功维护不一致；不自动覆盖").to_string(),
        );
    }
    let old_state = old_program_path_state(&record.program_path);
    let auto_allowed = mode == RepairMode::Auto
        && record.auto_maintenance
        && old_state == OldProgramPath::Missing;
    let manual_allowed = mode == RepairMode::Manual
        && (old_state == OldProgramPath::Missing || options.allow_program_switch);
    if !(auto_allowed || manual_allowed) {
        status.state = MaintenanceState::NeedsRepair;
        status.can_repair = true;
        status.needs_user_action = true;
        let message = match old_state {
            OldProgramPath::Missing => {
                tr!("启动器路径需要修复；当前模式未授权自动维护").to_string()
            }
            OldProgramPath::Exists => {
                tr!("检测到两份启动器程序并存；请确认使用当前程序后再修复注册").to_string()
            }
            OldProgramPath::Inaccessible => {
                tr!("旧启动器路径暂时无法访问；请确认后再修复注册").to_string()
            }
        };
        status.message = sanitize_text(&message);
        return finish_needs_repair(
            &mut status,
            &mut index,
            &mut record,
            message,
            "needs_repair",
            tr!("运行“修复注册”，必要时先确认使用当前启动器").to_string(),
        );
    }
    if let Some(gen) = generation {
        if maint_generation(&scope) != gen {
            return maintenance_superseded(settings, &instance.id);
        }
    }
    let bundle_dir = layout.bundle_dir(&instance.id, &names.profile_key);
    let old_pkg = match fs::read_to_string(bundle_dir.join("package.json")) {
        Ok(text) => text,
        Err(_) => {
            return finish_conflict(
                &mut status,
                &mut index,
                &mut record,
                tr!("注册的 Bundle 清单缺失或无法读取").to_string(),
            )
        }
    };
    let old_patch = match fs::read_to_string(bundle_dir.join("cordis.patch.yml")) {
        Ok(text) => text,
        Err(_) => {
            return finish_conflict(
                &mut status,
                &mut index,
                &mut record,
                tr!("注册的 Bundle 补丁缺失或无法读取").to_string(),
            )
        }
    };
    let new_pkg = match expected_spec.package_json() {
        Ok(text) => text,
        Err(e) => return finish_conflict(&mut status, &mut index, &mut record, e),
    };
    let new_patch = match expected_spec.cordis_patch() {
        Ok(text) => text,
        Err(e) => return finish_conflict(&mut status, &mut index, &mut record, e),
    };
    let write_new = (|| -> Result<(), String> {
        atomic_write(&bundle_dir.join("package.json"), new_pkg.as_bytes())?;
        atomic_write(&bundle_dir.join("cordis.patch.yml"), new_patch.as_bytes())?;
        Ok(())
    })();
    if let Err(e) = write_new {
        let _ = restore_bundle_files(&bundle_dir, &old_pkg, &old_patch);
        return finish_conflict(
            &mut status,
            &mut index,
            &mut record,
            trf!("写入修复后的 Bundle 失败（{}）；已尝试恢复原受管字段", e),
        );
    }
    let add_out = run_plugin_add(
        &tc,
        &home,
        &profile,
        &bundle_dir,
        options.effective_timeout(),
    );
    // 超时/失败都先查询实际状态，不盲目重放写入。
    let inspect_out = run_dump_config_with_timeout(
        &tc,
        &home,
        &profile,
        options.effective_timeout(),
    );
    let inspected = if inspect_out.ok() {
        Some(parse_composed_managed(
            &inspect_out.output,
            &names.row_id,
            &names.server_name,
        ))
    } else {
        None
    };
    let new_ok = matches!(
        &inspected,
        Some(ComposedManagedOutcome::Ok(fields)) if *fields == expected_fields
    );
    let old_ok = matches!(
        &inspected,
        Some(ComposedManagedOutcome::Ok(fields)) if *fields == record_fields
    );
    if new_ok {
        let now = now_secs();
        let success_message = if add_out.timed_out {
            tr!("修复超时，但复核配置已更新成功；请让旧进程重连或下次启动后再验证连接")
                .to_string()
        } else {
            tr!("已修复启动器路径；权限模式未变，旧进程请重连或下次启动后验证连接").to_string()
        };
        let mut new_record = record.clone();
        new_record.program_path = expected_spec.program_path.clone();
        new_record.launcher_version = env!("CARGO_PKG_VERSION").to_string();
        new_record.managed_digest = bundle_digest(&new_pkg, &new_patch);
        new_record.managed_fields_digest = managed_fields_digest(&expected_fields);
        new_record.config_updated_at = now;
        new_record.last_verified_at = None;
        new_record.disabled = false;
        new_record.last_check = CheckSummary {
            status: "waiting_connection".to_string(),
            at: now,
            message: sanitize_text(&success_message),
        };
        if let Err(reason) = verify_record(&new_record, &layout, instance, &names, true) {
            let _ = restore_bundle_files(&bundle_dir, &old_pkg, &old_patch);
            return finish_conflict(
                &mut status,
                &mut index,
                &mut record,
                trf!(
                    "修复后复核 Profile/Bundle 未通过（{}）；已尝试恢复原受管字段",
                    reason
                ),
            );
        }
        index.profiles.insert(names.profile_key.clone(), new_record.clone());
        if let Err(e) = store_index(&layout, &instance.id, &index) {
            let _ = restore_bundle_files(&bundle_dir, &old_pkg, &old_patch);
            let mut st = maintenance_status_inner(settings, &instance.id, false);
            st.state = MaintenanceState::Conflict;
            st.needs_user_action = true;
            let st_message = sanitize_text(&trf!(
                "修复后保存注册记录失败：{}；已尝试恢复原受管 Bundle，请人工复核",
                e
            ));
            st.message = st_message.clone();
            let _ = push_event(
                &layout,
                &instance.id,
                &profile,
                Some(&new_record.registration_id),
                MaintenanceEventLevel::Error,
                "repair_record_failed",
                st.message.clone(),
                Some(tr!("人工检查 Bundle 与注册记录").to_string()),
            );
            return maintenance_result(
                MaintenanceCode::Failed,
                st,
                st_message,
                false,
                add_out.timed_out,
                make_log_tail(&add_out.output),
            );
        }
        clear_proof_files(&layout, &instance.id, &record.registration_id);
        let mut new_status = maintenance_status_inner(settings, &instance.id, false);
        new_status.last_check = Some(new_record.last_check.clone());
        let _ = push_event(
            &layout,
            &instance.id,
            &profile,
            Some(&new_record.registration_id),
            MaintenanceEventLevel::Success,
            "repair_ok",
            success_message.clone(),
            None,
        );
        return maintenance_result(
            MaintenanceCode::Repaired,
            new_status,
            success_message,
            true,
            add_out.timed_out,
            make_log_tail(&add_out.output),
        );
    }
    if old_ok {
        let restore_ok = restore_bundle_files(&bundle_dir, &old_pkg, &old_patch);
        let verify_out = run_dump_config_with_timeout(
            &tc,
            &home,
            &profile,
            options.effective_timeout(),
        );
        let rolled_back = restore_ok.is_ok()
            && verify_out.ok()
            && matches!(
                parse_composed_managed(&verify_out.output, &names.row_id, &names.server_name),
                ComposedManagedOutcome::Ok(fields) if fields == record_fields
            );
        if rolled_back {
            status.state = MaintenanceState::NeedsRepair;
            status.can_repair = true;
            status.needs_user_action = true;
            let message = if add_out.timed_out {
                tr!("修复超时；已查询实际状态并回滚本次受管字段修改，未改变注册记录").to_string()
            } else {
                tr!("修复未生效；已查询并恢复原受管字段，未改变注册记录").to_string()
            };
            status.message = sanitize_text(&message);
            return finish_check_record(
                &layout,
                &mut index,
                &mut record,
                &names.profile_key,
                status.clone(),
                MaintenanceCode::Failed,
                message,
                false,
                add_out.timed_out,
                make_log_tail(&add_out.output),
                MaintenanceEventLevel::Error,
                "repair_rolled_back",
                Some(tr!("稍后重试；不要重复提交写入").to_string()),
                generation,
                &scope,
            );
        }
        status.state = MaintenanceState::Conflict;
        status.needs_user_action = true;
        let message = if let Err(e) = restore_ok {
            trf!("修复未生效且恢复原受管字段失败（{}）；保留现场，请人工检查", e)
        } else {
            tr!("修复回滚后复核不一致；保留现场，请人工检查").to_string()
        };
        status.message = sanitize_text(&message);
        return finish_check_record(
            &layout,
            &mut index,
            &mut record,
            &names.profile_key,
            status.clone(),
            MaintenanceCode::Conflict,
            message,
            false,
            add_out.timed_out,
            make_log_tail(&add_out.output),
            MaintenanceEventLevel::Error,
            "repair_rollback_unverified",
            Some(tr!("人工检查 Bundle 与 Profile 中的受管条目").to_string()),
            generation,
            &scope,
        );
    }
    status.state = MaintenanceState::Conflict;
    status.needs_user_action = true;
    let message = if inspected.is_none() {
        tr!("修复后无法读取宿主实际配置；未回滚，保留现场，请人工检查").to_string()
    } else {
        tr!("修复后宿主实际配置与预期/原状都不一致（可能被第三方改动）；未回滚，保留现场，请人工检查")
            .to_string()
    };
    status.message = sanitize_text(&message);
    finish_check_record(
        &layout,
        &mut index,
        &mut record,
        &names.profile_key,
        status.clone(),
        MaintenanceCode::Conflict,
        message,
        false,
        add_out.timed_out,
        make_log_tail(&add_out.output),
        MaintenanceEventLevel::Error,
        "repair_third_party",
        Some(tr!("人工检查 Bundle 与 Profile 中的受管条目").to_string()),
        generation,
        &scope,
    )
}

/// 切换当前实例 + 当前 Profile 的自动维护开关（默认关闭；写归属记录）。
pub fn set_auto_maintenance(
    settings: &Settings,
    instance_key: &str,
    enabled: bool,
) -> MaintenanceResult {
    let _guard = OP_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let key = instance_key.trim();
    let Some(instance) = settings.find_instance(key) else {
        return maintenance_not_found(key, tr!("找不到实例"));
    };
    let profile = instance.profile_or_default();
    let names = names_for(&instance.id, &profile);
    let layout = match Layout::from_env() {
        Ok(layout) => layout,
        Err(e) => {
            let mut status = maintenance_base_status(&instance.id, &profile);
            status.state = MaintenanceState::Conflict;
            let message = sanitize_text(&e);
            status.message = message.clone();
            status.needs_user_action = true;
            return maintenance_result(
                MaintenanceCode::Conflict,
                status,
                message,
                false,
                false,
                Vec::new(),
            );
        }
    };
    let (mut index, _) = match load_index(&layout, &instance.id) {
        Ok(value) => value,
        Err(e) => {
            let mut status = maintenance_base_status(&instance.id, &profile);
            status.state = MaintenanceState::Conflict;
            let message = sanitize_text(&e);
            status.message = message.clone();
            status.needs_user_action = true;
            return maintenance_result(
                MaintenanceCode::Conflict,
                status,
                message,
                false,
                false,
                Vec::new(),
            );
        }
    };
    let Some(mut record) = index.profiles.get(&names.profile_key).cloned() else {
        let mut status = maintenance_status_inner(settings, &instance.id, false);
        let message = sanitize_text(&tr!("尚未注册受管 MCP，无法设置自动维护"));
        status.message = message.clone();
        return maintenance_result(
            MaintenanceCode::NotRegistered,
            status,
            message,
            false,
            false,
            Vec::new(),
        );
    };
    if record.disabled {
        let mut status = maintenance_status_inner(settings, &instance.id, false);
        let message = sanitize_text(&tr!("注册档案已停用，无法设置自动维护"));
        status.message = message.clone();
        return maintenance_result(
            MaintenanceCode::NotRegistered,
            status,
            message,
            false,
            false,
            Vec::new(),
        );
    }
    let changed = record.auto_maintenance != enabled;
    if changed {
        record.auto_maintenance = enabled;
        index.profiles.insert(names.profile_key.clone(), record.clone());
        if let Err(e) = store_index(&layout, &instance.id, &index) {
            let mut status = maintenance_status_inner(settings, &instance.id, false);
            status.state = MaintenanceState::Conflict;
            let message = sanitize_text(&trf!("保存自动维护开关失败：{}", e));
            status.message = message.clone();
            status.needs_user_action = true;
            return maintenance_result(
                MaintenanceCode::Failed,
                status,
                message,
                false,
                false,
                Vec::new(),
            );
        }
        bump_maint_generation_for(&instance.id, &profile);
        let message = if enabled {
            tr!("已开启自动维护：仅在可证明归属且不扩大权限时修复受支持的路径变化").to_string()
        } else {
            tr!("已关闭自动维护；仍会检查并提示，不会自动写入").to_string()
        };
        let _ = push_event(
            &layout,
            &instance.id,
            &profile,
            Some(&record.registration_id),
            MaintenanceEventLevel::Progress,
            if enabled { "auto_maintenance_on" } else { "auto_maintenance_off" },
            message.clone(),
            None,
        );
        let status = maintenance_status_inner(settings, &instance.id, false);
        return maintenance_result(
            MaintenanceCode::Toggled,
            status,
            message,
            true,
            false,
            Vec::new(),
        );
    }
    let status = maintenance_status_inner(settings, &instance.id, false);
    let message = if enabled {
        tr!("自动维护已开启（未改动）").to_string()
    } else {
        tr!("自动维护已关闭（未改动）").to_string()
    };
    maintenance_result(
        MaintenanceCode::Toggled,
        status,
        message,
        false,
        false,
        Vec::new(),
    )
}

fn maintenance_spawn_failure(
    instance_id: &str,
    profile: &str,
    message: impl AsRef<str>,
) -> MaintenanceResult {
    let mut status = maintenance_base_status(instance_id, profile);
    status.state = MaintenanceState::Conflict;
    let message = sanitize_text(message.as_ref());
    status.message = message.clone();
    status.needs_user_action = true;
    maintenance_result(
        MaintenanceCode::Failed,
        status,
        message,
        false,
        false,
        Vec::new(),
    )
}

/// 非阻塞检查：同一实例 + Profile 的重复检查合并为同一个结果；返回的句柄可 poll/wait。
pub fn spawn_check_registration(
    settings: Settings,
    instance_key: impl Into<String>,
    notify: impl Fn() + Send + 'static,
) -> MaintenanceJob {
    let key = instance_key.into();
    let Some(instance) = settings.find_instance(key.trim()) else {
        let flight = MaintFlight::new();
        flight.complete(maintenance_not_found(key.trim(), tr!("找不到实例")));
        return MaintenanceJob { flight, seen: AtomicBool::new(false) };
    };
    let profile = instance.profile_or_default();
    let scope = maint_key(&instance.id, &profile_key(&profile));
    let instance_id = instance.id.clone();
    let profile_for_error = profile.clone();
    let (flight, should_spawn, generation) = maint_state(|state| {
        let generation = *state.generations.entry(scope.clone()).or_insert(0);
        if let Some(slot) = state.inflight.get(&scope) {
            if slot.generation == generation && slot.flight.get().is_none() {
                return (slot.flight.clone(), false, generation);
            }
        }
        let flight = MaintFlight::new();
        state.inflight.insert(
            scope.clone(),
            MaintSlot { generation, flight: flight.clone() },
        );
        (flight, true, generation)
    });
    if should_spawn {
        let worker_flight = flight.clone();
        let worker_scope = scope.clone();
        let worker_id = instance_id.clone();
        let spawned = std::thread::Builder::new()
            .name("mcp-maintenance-check".to_string())
            .spawn(move || {
                let result = {
                    let _guard = OP_LOCK.lock().unwrap_or_else(|e| e.into_inner());
                    check_locked(
                        &settings,
                        &worker_id,
                        &MaintenanceOptions::default(),
                        Some(generation),
                        true,
                    )
                };
                worker_flight.complete(result);
                let flight_for_remove = worker_flight.clone();
                maint_state(|state| {
                    if state
                        .inflight
                        .get(&worker_scope)
                        .map(|slot| Arc::ptr_eq(&slot.flight, &flight_for_remove))
                        .unwrap_or(false)
                    {
                        state.inflight.remove(&worker_scope);
                    }
                });
                notify();
            });
        if spawned.is_err() {
            let result =
                maintenance_spawn_failure(&instance_id, &profile_for_error, tr!("无法启动维护检查任务"));
            flight.complete(result);
            let flight_for_remove = flight.clone();
            maint_state(|state| {
                if state
                    .inflight
                    .get(&scope)
                    .map(|slot| Arc::ptr_eq(&slot.flight, &flight_for_remove))
                    .unwrap_or(false)
                {
                    state.inflight.remove(&scope);
                }
            });
        }
    }
    MaintenanceJob { flight, seen: AtomicBool::new(false) }
}

/// 非阻塞修复：串行执行；用户确认两份程序并存/旧路径不可访问时使用
/// [`MaintenanceOptions::user_confirmed_program_switch`]。
pub fn spawn_repair_registration(
    settings: Settings,
    instance_key: impl Into<String>,
    options: MaintenanceOptions,
    notify: impl Fn() + Send + 'static,
) -> MaintenanceJob {
    let key = instance_key.into();
    let Some(instance) = settings.find_instance(key.trim()) else {
        let flight = MaintFlight::new();
        flight.complete(maintenance_not_found(key.trim(), tr!("找不到实例")));
        return MaintenanceJob { flight, seen: AtomicBool::new(false) };
    };
    let profile = instance.profile_or_default();
    let scope = maint_key(&instance.id, &profile_key(&profile));
    let instance_id = instance.id.clone();
    let profile_for_error = profile.clone();
    let (flight, generation) = maint_state(|state| {
        let generation = *state.generations.entry(scope.clone()).or_insert(0);
        let flight = MaintFlight::new();
        state.inflight.insert(
            scope.clone(),
            MaintSlot { generation, flight: flight.clone() },
        );
        (flight, generation)
    });
    let worker_flight = flight.clone();
    let worker_scope = scope.clone();
    let worker_id = instance_id.clone();
    let spawned = std::thread::Builder::new()
        .name("mcp-maintenance-repair".to_string())
        .spawn(move || {
            let result = {
                let _guard = OP_LOCK.lock().unwrap_or_else(|e| e.into_inner());
                repair_locked(
                    &settings,
                    &worker_id,
                    &options,
                    Some(generation),
                    RepairMode::Manual,
                )
            };
            worker_flight.complete(result);
            let flight_for_remove = worker_flight.clone();
            maint_state(|state| {
                if state
                    .inflight
                    .get(&worker_scope)
                    .map(|slot| Arc::ptr_eq(&slot.flight, &flight_for_remove))
                    .unwrap_or(false)
                {
                    state.inflight.remove(&worker_scope);
                }
            });
            notify();
        });
    if spawned.is_err() {
        let result =
            maintenance_spawn_failure(&instance_id, &profile_for_error, tr!("无法启动维护修复任务"));
        flight.complete(result);
        let flight_for_remove = flight.clone();
        maint_state(|state| {
            if state
                .inflight
                .get(&scope)
                .map(|slot| Arc::ptr_eq(&slot.flight, &flight_for_remove))
                .unwrap_or(false)
            {
                state.inflight.remove(&scope);
            }
        });
    }
    MaintenanceJob { flight, seen: AtomicBool::new(false) }
}

/// 正常删除实例前调用：仅解除该实例自己的受管注册（逐个 Profile），不碰其它实例。
/// 归属不明/手改/解除失败时返回错误，调用方应保留实例并提示待处理。
pub fn unregister_managed_for_instance(instance_id: &str) -> Result<usize, String> {
    let _guard = OP_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let id = instance_id.trim();
    if id.is_empty() {
        return Ok(0);
    }
    let layout = Layout::from_env()?;
    let (index, existed) = load_index(&layout, id)?;
    if !existed {
        return Ok(0);
    }
    let records: Vec<ProfileRegistration> = index.profiles.values().cloned().collect();
    let mut done = 0usize;
    for record in records {
        let mut s = Settings::default();
        s.instances.push(InstanceConfig {
            id: id.to_string(),
            name: id.to_string(),
            profile: record.profile.clone(),
            own_home: false,
            home: record.dsh_home.clone(),
            version: record.dsh_version.clone(),
            ..Default::default()
        });
        let result = unregister_locked(&s, id);
        if !result.ok {
            return Err(format!(
                "实例 {} 的 MCP 注册尚未解除（待处理）：{}",
                id,
                sanitize_text(&result.message)
            ));
        }
        done += 1;
    }
    Ok(done)
}

/// 保留数据删除后调用：保留注册档案与 Bundle/Profile，但全部标记停用、关闭自动维护，
/// 清理运行回执与宿主运行状态。之后不会再自动维护或计为已连接。
pub fn disable_managed_for_instance(instance_id: &str) -> Result<usize, String> {
    let _guard = OP_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let id = instance_id.trim();
    if id.is_empty() {
        return Ok(0);
    }
    let layout = Layout::from_env()?;
    let (mut index, existed) = load_index(&layout, id)?;
    if !existed {
        return Ok(0);
    }
    let now = now_secs();
    let message = sanitize_text(&tr!("保留数据删除：注册档案已停用，不再自动维护"));
    let mut entries: Vec<(String, String)> = Vec::new();
    for record in index.profiles.values_mut() {
        record.disabled = true;
        record.disabled_at = now;
        record.auto_maintenance = false;
        record.last_verified_at = None;
        record.last_check = CheckSummary {
            status: "disabled".to_string(),
            at: now,
            message: message.clone(),
        };
        entries.push((record.profile.clone(), record.registration_id.clone()));
    }
    let count = index.profiles.len();
    store_index(&layout, id, &index)?;
    for (profile, registration_id) in entries {
        clear_proof_files(&layout, id, &registration_id);
        let _ = push_event(
            &layout,
            id,
            &profile,
            Some(&registration_id),
            MaintenanceEventLevel::Info,
            "disabled_kept_data",
            message.clone(),
            None,
        );
    }
    let _ = fs::remove_file(layout.host_run_file(id));
    let _ = clear_intents_at(&layout, id);
    bump_maint_generation_for_instance(id);
    Ok(count)
}

// ------------------------------------------------------------------ 注册

/// 用户显式注册（阻塞调用；界面请用 [`spawn_register`]）。默认只读，可写需
/// `options.allow_write == true`。失败/冲突/环境不满足都不会写注册记录或覆盖既有条目。
pub fn register(
    settings: &Settings,
    instance_key: &str,
    options: &RegisterOptions,
) -> RegistrationResult {
    let _guard = OP_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    register_locked(settings, instance_key, options)
}

fn register_locked(
    settings: &Settings,
    instance_key: &str,
    options: &RegisterOptions,
) -> RegistrationResult {
    register_locked_inner(settings, instance_key, options, false)
}

/// 权限变更事务失败回滚专用：允许按旧注册的原权限恢复（全局实例的旧只读记录），
/// 仅用于 `apply_mcp_mode` 的“升级 Write 失败后恢复旧注册”，正常注册入口始终强制 Write。
fn register_locked_legacy_restore(
    settings: &Settings,
    instance_key: &str,
    options: &RegisterOptions,
) -> RegistrationResult {
    register_locked_inner(settings, instance_key, options, true)
}

fn register_locked_inner(
    settings: &Settings,
    instance_key: &str,
    options: &RegisterOptions,
    allow_legacy_restore: bool,
) -> RegistrationResult {
    let key = instance_key.trim();
    let Some(instance) = settings.find_instance(key) else {
        return RegistrationResult::base(RegistrationCode::NotFound, key, "")
            .with_message(tr!("找不到实例"));
    };
    let effective_options =
        effective_register_options(instance, options, allow_legacy_restore);
    let options = &effective_options;
    let profile = instance.profile_or_default();
    bump_maint_generation_for(&instance.id, &profile);
    let mk = |code: RegistrationCode, changed: bool| {
        let mut result = RegistrationResult::base(code, &instance.id, &profile);
        result.changed = changed;
        result
    };
    let layout = match Layout::from_env() {
        Ok(layout) => layout,
        Err(e) => return mk(RegistrationCode::Blocked, false).with_message(e),
    };
    // 注册是写入路径：遗留共享环境 / 非法 Profile / 自定义 HOME 未就绪一律阻断。
    if let Err(reason) = check_target(settings, instance) {
        return mk(RegistrationCode::Blocked, false).with_message(shape_block_message(reason));
    }
    let tc = match resolve_toolchain(instance) {
        Ok(tc) => tc,
        Err((_reason, message)) => {
            return mk(RegistrationCode::Blocked, false).with_message(message)
        }
    };
    let names = names_for(&instance.id, &profile);
    let (index, _existed) = match load_index(&layout, &instance.id) {
        Ok(value) => value,
        Err(e) => return mk(RegistrationCode::Conflict, false).with_message(e),
    };
    let home = instance.resolved_home();
    let profile_dir = profile_dir_for(&home, &profile);
    let bundle_dir = layout.bundle_dir(&instance.id, &names.profile_key);

    // 已存在归属记录：只做一致性校验（幂等）或冲突提示，不覆盖。
    if let Some(record) = index.profiles.get(&names.profile_key) {
        if record.disabled {
            return mk(RegistrationCode::Conflict, false).with_record(record).with_message(
                tr!("注册档案已停用（保留数据删除）；请先解除注册后再重新授权").to_string(),
            );
        }
        let conflict = |message: String| {
            mk(RegistrationCode::Conflict, false).with_record(record).with_message(message)
        };
        if let Err(reason) = verify_record(record, &layout, instance, &names, true) {
            return conflict(reason);
        }
        if let Err((code, message)) = composed_check(&tc, &layout, instance, &names, true) {
            return if code == RegistrationCode::Failed {
                mk(RegistrationCode::Failed, false).with_record(record).with_message(message)
            } else {
                conflict(message)
            };
        }
        if record.authorization_mode != options.authorization() {
            return conflict(tr!(
                "已存在不同权限模式的注册；请先解除注册，再按所需权限重新注册"
            )
            .to_string());
        }
        let mode = if record.authorization_mode.is_write() { tr!("允许写入") } else { tr!("只读") };
        let result = mk(RegistrationCode::AlreadyRegistered, false)
            .with_record(record)
            .with_message(trf!(
                "已注册（{}）；配置一致，未做改动（宿主连接验证尚未执行）",
                mode
            ));
        note_manual_registration(&layout, &instance.id, &names.profile_key, &result);
        return result;
    }

    // 无归属记录：检查旧条目 / 手改 / 重复 / 归属不明；任何命中都不写。
    if bundle_dir.exists() {
        return mk(RegistrationCode::Conflict, false)
            .with_message(tr!("发现未登记的旧 Bundle 源目录；不覆盖，请先人工核实"));
    }
    // Profile 缺失：先用官方 web 模板初始化唯一 Profile（不覆盖已有目录）；
    // 初始化失败则安全阻断，不写注册记录。已有记录的实例保持原冲突/维护逻辑，不在此自动重建 Profile。
    if let Err(e) = ensure_profile_ready(&tc.entry, instance) {
        return mk(RegistrationCode::Blocked, false)
            .with_message(sanitize_text(&trf!("初始化实例 Profile 失败：{}", e)));
    }
    let manifest = match read_profile_manifest(&profile_dir) {
        Ok(manifest) => manifest,
        Err(e) => return mk(RegistrationCode::Conflict, false).with_message(e),
    };
    if manifest.dependencies.contains_key(&names.package_name)
        || manifest.bundles.iter().any(|b| b == &names.package_name)
    {
        return mk(RegistrationCode::Conflict, false)
            .with_message(tr!("Profile 中已存在同名包或旧注册，但没有归属记录；不覆盖"));
    }
    if manifest.exists {
        if let Err((code, message)) = composed_check(&tc, &layout, instance, &names, false) {
            return mk(code, false).with_message(message);
        }
    }

    // 写入前快照：并发检测与失败回滚都基于它（只含本次官方命令可能触碰的配置/锁文件）。
    let snapshot = read_profile_snapshot(&profile_dir);
    let before_manifest = snapshot.package_json.clone();
    let timeout = options.effective_timeout();

    // 生成并写入本次新建的 Bundle 源（只写启动器自己的 app-data 目录，不碰真实 Profile）。
    let registration_id = new_registration_id(&instance.id, &profile);
    let authorization = options.authorization();
    let spec = BundleSpec::from_layout(&layout, instance, &names, &registration_id, authorization);
    let pkg_text = match spec.package_json() {
        Ok(text) => text,
        Err(e) => return mk(RegistrationCode::Failed, false).with_message(e),
    };
    let patch_text = match spec.cordis_patch() {
        Ok(text) => text,
        Err(e) => return mk(RegistrationCode::Failed, false).with_message(e),
    };
    let digest = bundle_digest(&pkg_text, &patch_text);
    if let Err(e) = fs::create_dir_all(&home) {
        return mk(RegistrationCode::Failed, false)
            .with_message(trf!("创建 DSH_HOME 目录失败：{}", sanitize_io(&e)));
    }
    if let Err(e) = fs::create_dir_all(&bundle_dir) {
        return mk(RegistrationCode::Failed, false)
            .with_message(trf!("创建 Bundle 目录失败：{}", sanitize_io(&e)));
    }
    let write_bundle = (|| -> Result<(), String> {
        atomic_write(&bundle_dir.join("package.json"), pkg_text.as_bytes())?;
        atomic_write(&bundle_dir.join("cordis.patch.yml"), patch_text.as_bytes())?;
        Ok(())
    })();
    if let Err(e) = write_bundle {
        let _ = fs::remove_dir_all(&bundle_dir);
        return mk(RegistrationCode::Failed, false).with_message(e);
    }

    // 预检/演练：在临时副本（复制清单与配置 + node_modules 只读链接）里加入本 Bundle，
    // 运行目标 DSH 的 --dump-config 校验组合结果；真实 Profile 完全不动。
    if let Err(message) = rehearse_registration_profile(
        &tc,
        &layout,
        instance,
        &names,
        &bundle_dir,
        &spec.managed_fields(),
        timeout,
    ) {
        let _ = fs::remove_dir_all(&bundle_dir);
        return mk(RegistrationCode::Conflict, false).with_message(message);
    }

    // 并发检测：从首次读取到正式写入之间 Profile 配置若被其它程序改动，放弃本次写入。
    if read_profile_snapshot(&profile_dir) != snapshot {
        let _ = fs::remove_dir_all(&bundle_dir);
        return mk(RegistrationCode::Conflict, false).with_message(tr!(
            "Profile 在检查后被其它程序修改；未写入，请重试"
        ));
    }

    // 只通过目标 DSH 的官方 plugin 接口写入 Profile。
    let out = run_plugin_add(&tc, &home, &profile, &bundle_dir, timeout);
    if !out.ok() {
        let after = read_profile_manifest(&profile_dir).unwrap_or_default();
        let trace = after.dependencies.contains_key(&names.package_name)
            || after.bundles.iter().any(|b| b == &names.package_name);
        let mut result = mk(RegistrationCode::Failed, false);
        result.timed_out = out.timed_out;
        result.log_tail = make_log_tail(&out.output);
        let what = if out.timed_out {
            tr!("执行 dsh plugin add 超时").to_string()
        } else if let Some(err) = &out.spawn_error {
            trf!("无法启动 dsh plugin add（{}）", err)
        } else {
            trf!("执行 dsh plugin add 失败（退出码 {}）", exit_text(out.status))
        };
        if !trace {
            let _ = restore_profile_snapshot(&profile_dir, &snapshot);
            let _ = fs::remove_dir_all(&bundle_dir);
            return result.with_message(trf!(
                "{}；Profile 未发现已写入条目，已清理本次新建的 Bundle，未写入注册记录",
                what
            ));
        }
        let rolled = rollback_registration_write(
            &tc,
            &home,
            &profile,
            &profile_dir,
            &bundle_dir,
            &names.package_name,
            &snapshot,
            timeout,
        );
        if rolled {
            return result.with_message(trf!(
                "{}；已回滚本次受管条目并恢复 Profile 配置，未写入注册记录",
                what
            ));
        }
        return result.with_message(trf!(
            "{}；Profile 中可能残留本次条目且回滚未确认成功，请人工检查",
            what
        ));
    }

    // 官方接口成功：先确认清单只改了启动器自己的受管部分。
    let after_bytes = match fs::read(profile_dir.join("package.json")) {
        Ok(bytes) => bytes,
        Err(_) => {
            let rolled = rollback_registration_write(
                &tc,
                &home,
                &profile,
                &profile_dir,
                &bundle_dir,
                &names.package_name,
                &snapshot,
                timeout,
            );
            return mk(RegistrationCode::Failed, false).with_message(if rolled {
                tr!("dsh plugin add 后无法读取 Profile 清单；已回滚本次修改").to_string()
            } else {
                tr!("dsh plugin add 后无法读取 Profile 清单；回滚未确认成功，请人工检查").to_string()
            });
        }
    };
    if let Err(reason) =
        manifest_only_managed_changed(before_manifest.as_deref(), &after_bytes, &names.package_name)
    {
        let rolled = rollback_registration_write(
            &tc,
            &home,
            &profile,
            &profile_dir,
            &bundle_dir,
            &names.package_name,
            &snapshot,
            timeout,
        );
        return mk(RegistrationCode::Conflict, false).with_message(if rolled {
            trf!("{}（已回滚本次修改）", reason)
        } else {
            trf!("{}（回滚未确认成功，请人工检查）", reason)
        });
    }

    // 校验 Profile / Bundle / 组合配置后才写归属记录。
    let now = now_secs();
    let mut record = ProfileRegistration::new(
        &layout,
        instance,
        &names,
        registration_id,
        authorization,
        digest,
        tc.dsh_version.clone(),
        now,
        tr!("已通过官方 dsh plugin 接口注册；尚未验证宿主连接").to_string(),
    );
    record.managed_fields_digest = managed_fields_digest(&spec.managed_fields());
    if let Err(reason) = verify_record(&record, &layout, instance, &names, true) {
        let rolled = rollback_registration_write(
            &tc,
            &home,
            &profile,
            &profile_dir,
            &bundle_dir,
            &names.package_name,
            &snapshot,
            timeout,
        );
        return mk(RegistrationCode::Failed, false).with_message(if rolled {
            trf!(
                "dsh plugin add 返回成功但复核不一致（{}）；已回滚本次修改，未写入注册记录",
                reason
            )
        } else {
            trf!(
                "dsh plugin add 返回成功但复核不一致（{}）；回滚未确认成功，请人工检查",
                reason
            )
        });
    }
    if let Err((code, message)) = composed_check(&tc, &layout, instance, &names, true) {
        let rolled = rollback_registration_write(
            &tc,
            &home,
            &profile,
            &profile_dir,
            &bundle_dir,
            &names.package_name,
            &snapshot,
            timeout,
        );
        return mk(code, false).with_message(if rolled {
            trf!(
                "dsh plugin add 返回成功但组合配置复核未通过（{}）；已回滚本次修改，未写入注册记录",
                message
            )
        } else {
            trf!(
                "dsh plugin add 返回成功但组合配置复核未通过（{}）；回滚未确认成功，请人工检查",
                message
            )
        });
    }
    let mut next_index = index;
    next_index.profiles.insert(names.profile_key.clone(), record.clone());
    if let Err(e) = store_index(&layout, &instance.id, &next_index) {
        // 记录写入失败：回滚本次刚写入的 Profile 条目与配置文件，避免无归属残留。
        let rolled = rollback_registration_write(
            &tc,
            &home,
            &profile,
            &profile_dir,
            &bundle_dir,
            &names.package_name,
            &snapshot,
            timeout,
        );
        if rolled {
            return mk(RegistrationCode::Failed, false).with_message(trf!(
                "写注册记录失败（{}）；已回滚 Profile 中的注册与配置",
                e
            ));
        }
        return mk(RegistrationCode::Failed, false).with_message(trf!(
            "写注册记录失败（{}）；自动回滚未确认成功，Profile 中可能保留了该注册，请人工检查",
            e
        ));
    }
    let mode = if authorization.is_write() { tr!("允许写入") } else { tr!("只读") };
    let mut result = mk(RegistrationCode::Registered, true)
        .with_record(&record)
        .with_message(trf!(
            "已通过官方 dsh plugin 接口注册（{}）；尚未验证宿主连接",
            mode
        ));
    result.log_tail = make_log_tail(&out.output);
    note_manual_registration(&layout, &instance.id, &names.profile_key, &result);
    result
}

// ------------------------------------------------------------------ 撤销

/// 用户显式撤销（阻塞调用；界面请用 [`spawn_unregister`]）。
/// 只移除本实例/Profile 自己的受管条目；发现手改/旧条目/重复/归属不明时只提示、不写。
pub fn unregister(settings: &Settings, instance_key: &str) -> RegistrationResult {
    let _guard = OP_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    unregister_locked(settings, instance_key)
}

fn unregister_locked(settings: &Settings, instance_key: &str) -> RegistrationResult {
    let key = instance_key.trim();
    let Some(instance) = settings.find_instance(key) else {
        return RegistrationResult::base(RegistrationCode::NotFound, key, "")
            .with_message(tr!("找不到实例"));
    };
    let profile = instance.profile_or_default();
    bump_maint_generation_for(&instance.id, &profile);
    let mk = |code: RegistrationCode| RegistrationResult::base(code, &instance.id, &profile);
    let layout = match Layout::from_env() {
        Ok(layout) => layout,
        Err(e) => return mk(RegistrationCode::Blocked).with_message(e),
    };
    // 用户显式撤销：先作废自动注册意向（即使本次因环境/冲突未改动 Profile，也不得之后复用旧意向）。
    let _ = clear_intents_at(&layout, &instance.id);
    let tc = match resolve_toolchain(instance) {
        Ok(tc) => tc,
        Err((_reason, message)) => return mk(RegistrationCode::Blocked).with_message(message),
    };
    let names = names_for(&instance.id, &profile);
    let (index, _existed) = match load_index(&layout, &instance.id) {
        Ok(value) => value,
        Err(e) => return mk(RegistrationCode::Conflict).with_message(e),
    };
    let home = instance.resolved_home();
    let profile_dir = profile_dir_for(&home, &profile);
    let bundle_dir = layout.bundle_dir(&instance.id, &names.profile_key);

    let Some(record) = index.profiles.get(&names.profile_key).cloned() else {
        if bundle_dir.exists() {
            return mk(RegistrationCode::Conflict).with_message(
                tr!("发现未登记的 Bundle 源目录；没有归属记录，不擅自删除"),
            );
        }
        let manifest = match read_profile_manifest(&profile_dir) {
            Ok(manifest) => manifest,
            Err(e) => return mk(RegistrationCode::Conflict).with_message(e),
        };
        if manifest.dependencies.contains_key(&names.package_name)
            || manifest.bundles.iter().any(|b| b == &names.package_name)
        {
            return mk(RegistrationCode::Conflict)
                .with_message(tr!("Profile 中存在同名包但没有归属记录；不擅自处理"));
        }
        return mk(RegistrationCode::AlreadyUnregistered).with_message(tr!("该实例/Profile 尚未注册"));
    };

    let conflict = |message: String| {
        mk(RegistrationCode::Conflict).with_record(&record).with_message(message)
    };
    if let Err(reason) = verify_record_files(&record, &layout, instance, &names, false) {
        return conflict(reason);
    }
    let manifest = match read_profile_manifest(&profile_dir) {
        Ok(manifest) => manifest,
        Err(e) => return conflict(e),
    };
    let dep = manifest.dependencies.get(&record.package_name).cloned();
    let selected = manifest.bundles.iter().any(|b| b == &record.package_name);
    // 注意：pnpm 对本地 link 依赖执行 remove 后，可能在 node_modules 留下旧符号链接
    // （已在 rc.2 + pnpm 11 实测）；Profile 配置是否引用以 dependencies / bundles 为准。
    let any_trace = dep.is_some() || selected;

    if !any_trace {
        // Profile 中已经不存在该注册：只清理本实例自己的记录与 Bundle 源。
        if manifest.exists {
            if let Err((code, message)) = composed_check(&tc, &layout, instance, &names, false) {
                return mk(code).with_record(&record).with_message(message);
            }
        }
        return finish_unregister(
            &layout,
            instance,
            &names,
            index,
            &record,
            tr!("Profile 中已无该注册，已清理本地记录与 Bundle 源").to_string(),
        );
    }

    // Profile 中仍有痕迹：要求完整一致，再走官方 plugin remove。
    if let Err(reason) = check_installed(&record, &layout, instance, &names) {
        return conflict(reason);
    }
    if let Err((code, message)) = composed_check(&tc, &layout, instance, &names, true) {
        return mk(code).with_record(&record).with_message(message);
    }
    let timeout = DEFAULT_TIMEOUT;
    let out = run_plugin_remove(&tc, &home, &profile, &record.package_name, timeout);
    if !out.ok() {
        let mut result = mk(RegistrationCode::Failed).with_record(&record);
        result.timed_out = out.timed_out;
        result.log_tail = make_log_tail(&out.output);
        let what = if out.timed_out {
            tr!("执行 dsh plugin remove 超时").to_string()
        } else if let Some(err) = &out.spawn_error {
            trf!("无法启动 dsh plugin remove（{}）", err)
        } else {
            trf!("执行 dsh plugin remove 失败（退出码 {}）", exit_text(out.status))
        };
        return result.with_message(trf!(
            "{}；未改动本地注册记录与 Bundle 源，可稍后重试",
            what
        ));
    }
    let after = match read_profile_manifest(&profile_dir) {
        Ok(manifest) => manifest,
        Err(e) => {
            return mk(RegistrationCode::Failed)
                .with_record(&record)
                .with_message(trf!("移除后无法读取 Profile 配置：{}", e))
        }
    };
    if after.dependencies.contains_key(&record.package_name)
        || after.bundles.iter().any(|b| b == &record.package_name)
    {
        return mk(RegistrationCode::Failed)
            .with_record(&record)
            .with_message(tr!(
                "官方 plugin 移除命令返回成功，但 Profile 仍显示残留；未改动本地注册记录与 Bundle 源"
            ));
    }
    let mut result = finish_unregister(
        &layout,
        instance,
        &names,
        index,
        &record,
        tr!("已通过官方 dsh plugin 接口解除注册").to_string(),
    );
    result.log_tail = make_log_tail(&out.output);
    result
}

/// 该实例当前是否有任何受管注册记录（任意 Profile）。记录不可读时按「有」处理（安全侧）。
pub fn has_registration_records(instance_id: &str) -> bool {
    let id = instance_id.trim();
    if id.is_empty() {
        return false;
    }
    let Ok(layout) = Layout::from_env() else {
        return true;
    };
    match load_index(&layout, id) {
        Ok((index, existed)) => existed && !index.profiles.is_empty(),
        Err(_) => true,
    }
}

/// 按实例当前 `mcp` 模式执行自动注册/解除（阻塞调用；界面请用 [`spawn_apply_mcp_mode`]）。
///
/// - `Off`：若存在受管注册记录则解除（只移除启动器自己的条目），否则无操作；
/// - 全局实例：无论设置里/入参怎么传，`mcp_mode()` 固定为 `Write`，始终按允许写入
///   注册（已有只读记录走权限变更事务升级）；
/// - 子实例 `ReadOnly` / `Write`：确保按对应权限注册；已注册其它权限时先解除再按新模式注册，
///   新模式注册失败则尝试恢复原注册并如实报告；
/// - `automatic=true`（启动器启动/启动实例前等自动路径）在外部启动的宿主正在运行时
///   只检查、不改配置，返回等待重启提示；
/// - 失败/冲突不覆盖既有配置，不留下半注册状态。
pub fn apply_mcp_mode(settings: &Settings, instance_key: &str) -> RegistrationResult {
    apply_mcp_mode_inner(settings, instance_key, false)
}

/// `apply_mcp_mode` 的自动路径：外部宿主运行期间只检查，不自动修改配置。
pub fn auto_apply_mcp_mode(settings: &Settings, instance_key: &str) -> RegistrationResult {
    apply_mcp_mode_inner(settings, instance_key, true)
}

fn apply_mcp_mode_inner(
    settings: &Settings,
    instance_key: &str,
    automatic: bool,
) -> RegistrationResult {
    let _guard = OP_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let key = instance_key.trim();
    let Some(instance) = settings.find_instance(key) else {
        return RegistrationResult::base(RegistrationCode::NotFound, key, "")
            .with_message(tr!("找不到实例"));
    };
    let result = apply_mcp_mode_locked(settings, &instance, automatic);
    log_mcp_mode_event(&instance, &result, automatic);
    result
}

fn apply_mcp_mode_locked(
    settings: &Settings,
    instance: &InstanceConfig,
    automatic: bool,
) -> RegistrationResult {
    let profile = instance.profile_or_default();
    let mode = instance.mcp_mode();
    if mode == McpMode::Off {
        if !has_registration_records(&instance.id) {
            return RegistrationResult::base(RegistrationCode::AlreadyUnregistered, &instance.id, &profile)
                .with_message(tr!("该实例/Profile 尚未注册"));
        }
        return unregister_locked(settings, &instance.id);
    }
    let want_write = mode == McpMode::Write;
    let options = if want_write {
        RegisterOptions::with_write()
    } else {
        RegisterOptions::read_only()
    };
    if automatic {
        if let Ok(layout) = Layout::from_env() {
            if external_host_running(settings, &layout, instance) {
                return RegistrationResult::base(RegistrationCode::Blocked, &instance.id, &profile)
                    .with_message(tr!(
                        "检测到外部启动的 DSH 正在运行；重启宿主后生效。运行期间只检查、不自动修改配置。"
                    ));
            }
        }
    }
    let names = names_for(&instance.id, &profile);
    let existing = Layout::from_env()
        .and_then(|layout| load_index(&layout, &instance.id))
        .ok()
        .and_then(|(index, _)| index.profiles.get(&names.profile_key).cloned());
    let Some(record) = existing else {
        return register_locked(settings, &instance.id, &options);
    };
    let want_auth = if want_write {
        AuthorizationMode::Write
    } else {
        AuthorizationMode::ReadOnly
    };
    if record.authorization_mode == want_auth {
        return register_locked(settings, &instance.id, &options);
    }
    // 权限模式变化：先解除旧注册，再按新模式注册；失败时尽量恢复原权限，避免留下未注册状态。
    let old_mode = record.authorization_mode;
    let undo = unregister_locked(settings, &instance.id);
    if !undo.ok {
        return undo;
    }
    let result = register_locked(settings, &instance.id, &options);
    if result.ok {
        return result;
    }
    let restore_options = if old_mode.is_write() {
        RegisterOptions::with_write()
    } else {
        RegisterOptions::read_only()
    };
    let restore = register_locked_legacy_restore(settings, &instance.id, &restore_options);
    let mut failed = result;
    if restore.ok {
        let mode_text = if old_mode.is_write() { tr!("允许写入") } else { tr!("只读") };
        let message = trf!("{}；已恢复原注册（{}）", failed.message, mode_text);
        failed.message = sanitize_text(&message);
    } else {
        let message = trf!(
            "{}；恢复原注册也失败：{}",
            failed.message,
            restore.message
        );
        failed.message = sanitize_text(&message);
    }
    failed
}

/// 自动注册/解除/修复类操作写入实例运行日志（MCP 来源）。
fn log_mcp_mode_event(instance: &InstanceConfig, result: &RegistrationResult, automatic: bool) {
    let Ok(layout) = Layout::from_env() else { return };
    let profile = instance.profile_or_default();
    let (level, outcome) = match (result.ok, result.code) {
        (true, RegistrationCode::Registered) => (
            MaintenanceEventLevel::Success,
            if automatic { "auto_registered" } else { "registered" },
        ),
        (true, RegistrationCode::AlreadyRegistered) => {
            (MaintenanceEventLevel::Info, "already_registered")
        }
        (true, RegistrationCode::Unregistered) => (MaintenanceEventLevel::Success, "unregistered"),
        (true, RegistrationCode::AlreadyUnregistered) => {
            (MaintenanceEventLevel::Info, "not_registered")
        }
        (false, RegistrationCode::Blocked) => (MaintenanceEventLevel::Warning, "blocked"),
        (false, RegistrationCode::Conflict) => (MaintenanceEventLevel::Warning, "conflict"),
        _ => (MaintenanceEventLevel::Error, "registration_failed"),
    };
    let _ = push_event(
        &layout,
        &instance.id,
        &profile,
        result.registration_id.as_deref(),
        level,
        outcome,
        result.message.clone(),
        None,
    );
}
// ------------------------------------------------------------------ 非阻塞任务

fn spawn_job<F>(work: F, notify: impl Fn() + Send + 'static) -> RegistrationJob
where
    F: FnOnce() -> RegistrationResult + Send + 'static,
{
    let (tx, rx) = mpsc::channel();
    let spawned = std::thread::Builder::new()
        .name("mcp-registration".to_string())
        .spawn(move || {
            let result = work();
            let _ = tx.send(result);
            notify();
        });
    if spawned.is_err() {
        // 线程创建失败：发送端已随闭包释放，poll 会得到 Disconnected → Failed。
    }
    RegistrationJob { rx }
}

/// 非阻塞注册：立即返回句柄；工作线程完成且发送结果后调用 `notify`（如请求重绘）。
/// 界面主线程用 [`RegistrationJob::poll`] 取结果；`settings` 传入当前快照即可。
pub fn spawn_register(
    settings: Settings,
    instance_key: impl Into<String>,
    options: RegisterOptions,
    notify: impl Fn() + Send + 'static,
) -> RegistrationJob {
    let key = instance_key.into();
    spawn_job(move || register(&settings, &key, &options), notify)
}

/// 非阻塞撤销：语义同 [`spawn_register`]。
pub fn spawn_unregister(
    settings: Settings,
    instance_key: impl Into<String>,
    notify: impl Fn() + Send + 'static,
) -> RegistrationJob {
    let key = instance_key.into();
    spawn_job(move || unregister(&settings, &key), notify)
}

/// 非阻塞按模式自动注册/解除：`automatic=true` 时外部宿主运行期间只检查不改配置。
pub fn spawn_apply_mcp_mode(
    settings: Settings,
    instance_key: impl Into<String>,
    automatic: bool,
    notify: impl Fn() + Send + 'static,
) -> RegistrationJob {
    let key = instance_key.into();
    spawn_job(
        move || {
            if automatic {
                auto_apply_mcp_mode(&settings, &key)
            } else {
                apply_mcp_mode(&settings, &key)
            }
        },
        notify,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write as IoWrite};
    use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;

    /// 历史验证版本（仅用于兼容性回归测试；产品代码不再绑定该版本）。
    const LEGACY_DSH_VERSION: &str = "0.3.0-rc.2";

    fn test_root(tag: &str) -> PathBuf {
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let root = config::data_dir().join(format!(
            "dsh-lc-m5-test-{}-{}-{}",
            tag,
            std::process::id(),
            seq
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        root
    }

    fn test_layout(root: &Path) -> Layout {
        Layout {
            app_data: root.join("console-data"),
            program: root.join("bin").join("dsh-launch-console.exe"),
            ctl_file: root.join("tmp").join("DSH-Launch-Console-ctl.json"),
            mutex_name: "DSH_Launch_Console_M5_Test_Mutex".to_string(),
        }
    }

    fn make_instance(
        id: &str,
        profile: &str,
        own_home: bool,
        home: &str,
    ) -> InstanceConfig {
        // 单元测试不得落到真实 app data / 用户 ~/.dsh：own_home=true 且未给路径时，
        // 生成一个本次测试专属的临时 DSH_HOME，并以自定义 HOME 的形式解析。
        let (own_home, home) = if own_home && home.trim().is_empty() {
            let seq = SEQ.fetch_add(1, Ordering::Relaxed);
            (
                false,
                config::data_dir()
                    .join(format!("dsh-lc-m5-home-{}-{}-{}", std::process::id(), id, seq))
                    .to_string_lossy()
                    .to_string(),
            )
        } else {
            (own_home, home.to_string())
        };
        InstanceConfig {
            id: id.to_string(),
            name: format!("name-{}", id),
            version: String::new(),
            port: 3080,
            profile: profile.to_string(),
            own_home,
            home,
            ..Default::default()
        }
    }

    #[test]
    fn profile_and_server_name_are_safe_and_stable() {
        let key = profile_key("web");
        assert_eq!(key, profile_key("web"));
        assert!(key.starts_with("p-web-"));
        assert!(key
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_'));
        let weird = profile_key("../evil x");
        assert!(weird
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_'));
        assert_ne!(weird, profile_key("evil_x"));
        assert_eq!(server_name_for_instance("inst2"), server_name_for_instance("inst2"));
        let long_id = "x".repeat(100);
        for id in ["inst2", "global", "", "a/b\\c", long_id.as_str()] {
            let name = server_name_for_instance(id);
            assert!(!name.is_empty());
            assert!(name.len() <= 32, "serverName too long: {}", name);
            assert!(name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'));
        }
        assert_ne!(server_name_for_instance("inst2"), server_name_for_instance("inst3"));
    }

    #[test]
    fn semver_engine_range_matches_rc2_requirements() {
        let req = "^24.22.3 || >=26.13.1";
        assert!(satisfies_range(parse_semver("24.24.0").unwrap(), req));
        assert!(satisfies_range(parse_semver("24.22.3").unwrap(), req));
        assert!(!satisfies_range(parse_semver("24.22.2").unwrap(), req));
        assert!(!satisfies_range(parse_semver("24.16.0").unwrap(), req));
        assert!(!satisfies_range(parse_semver("25.0.0").unwrap(), req));
        assert!(satisfies_range(parse_semver("26.13.1").unwrap(), req));
        assert!(satisfies_range(parse_semver("v26.15.0").unwrap(), req));
        assert!(!satisfies_range(parse_semver("24.24.0").unwrap(), "not a range"));
        assert_eq!(first_semver("v24.24.0\n"), parse_semver("24.24.0"));
        assert_eq!(first_semver("11.22.0 extra"), parse_semver("11.22.0"));
    }

    #[test]
    fn dsh_version_gate_is_dynamic_and_invalid_versions_are_blocked() {
        // 不绑定固定版本：旧 rc.2、当前 rc.4、后续版本都接受；无效/缺失版本仍拒绝。
        for version in ["0.3.0-rc.2", "0.3.0-rc.4", "0.4.0", "9.9.9"] {
            assert!(valid_dsh_version(version), "{version}");
            assert!(intent_version_block(version, None).is_none(), "{version}");
        }
        for version in ["", "   ", "not-a-version", "0.3.0-rc.4 extra", "v"] {
            assert!(!valid_dsh_version(version), "{version:?}");
        }
        // 目标版本为空 = 使用全局安装：全局尚未安装时保留意向；已安装但版本无效时拒绝。
        assert!(intent_version_block("", None).is_none());
        assert!(intent_version_block("", Some("0.3.0-rc.4")).is_none());
        assert!(intent_version_block("", Some("0.3.0-rc.2")).is_none());
        let bad_target = intent_version_block("not-a-version", None)
            .expect("invalid target version must be blocked");
        assert!(bad_target.contains("not-a-version"), "{bad_target}");
        let bad_global = intent_version_block("", Some("not-a-version"))
            .expect("invalid global version must be blocked");
        assert!(bad_global.contains("not-a-version"), "{bad_global}");
    }

    #[test]
    fn local_entry_version_check_accepts_rc4_and_future_but_blocks_invalid_or_missing() {
        let root = test_root("entry-version");
        let write_pkg = |dir: &Path, version: Option<&str>| -> PathBuf {
            let pkg = dir.join("node_modules").join("@deepseek-ai").join("dsh");
            fs::create_dir_all(pkg.join("lib")).unwrap();
            let entry = pkg.join("lib").join("bin.js");
            fs::write(&entry, "// fake dsh entry\n").unwrap();
            let mut doc = serde_json::json!({
                "name": "@deepseek-ai/dsh",
                "engines": { "node": "^24.22.3 || >=26.13.1" }
            });
            if let Some(v) = version {
                doc["version"] = serde_json::Value::String(v.to_string());
            }
            fs::write(pkg.join("package.json"), doc.to_string()).unwrap();
            entry
        };
        for version in ["0.3.0-rc.2", "0.3.0-rc.4", "0.4.0", "9.9.9"] {
            let entry = write_pkg(&root.join(version), Some(version));
            assert_eq!(check_entry_version(&entry).as_deref(), Ok(version));
        }
        for (tag, value) in [
            ("invalid", Some("not-a-version")),
            ("missing", None),
            ("empty", Some("")),
        ] {
            let entry = write_pkg(&root.join(tag), value);
            let (reason, message) = check_entry_version(&entry).unwrap_err();
            assert_eq!(reason, BlockReason::UnsupportedDshVersion, "{tag}: {message}");
        }
        // 没有目标 package.json：无法确认版本 → 安全拒绝（不写）。
        let orphan = root.join("orphan").join("lib").join("bin.js");
        fs::create_dir_all(orphan.parent().unwrap()).unwrap();
        fs::write(&orphan, "//").unwrap();
        assert_eq!(
            check_entry_version(&orphan).unwrap_err().0,
            BlockReason::DshEntryUnavailable
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn registration_cli_capability_probe_checks_commands_not_versions() {
        // 0.3.0-rc.2 / 0.3.0-rc.4 的真实 `dsh --help` 都声明了这三项能力。
        let rc4_help = "Usage: dsh [--profile] <name> [options] [app-args...]\n       dsh plugin --profile <name> <pnpm-args...>\nOptions:\n  --profile <name>               the profile under $DSH_HOME/profiles to boot\n  --dump-config                  print the composed profile tree and exit\n";
        assert!(cli_help_supports_registration(rc4_help));
        assert!(!cli_help_supports_registration("Usage: dsh [--profile] <name>"));
        assert!(!cli_help_supports_registration("Usage: dsh plugin --profile web"));
        assert!(!cli_help_supports_registration("Usage: dsh --profile web --help"));
        assert!(!cli_help_supports_registration(""));
    }

    #[test]
    fn node_engines_mismatch_is_only_a_warning() {
        // 0.3.0-rc.4 engines.node（与 rc.2 相同）：只用于警告，不再阻断注册/维护。
        let rc4_range = "^24.22.3 || >=26.13.1";
        let v2416 = parse_semver("24.16.0").unwrap();
        let v2424 = parse_semver("24.24.0").unwrap();
        assert!(satisfies_range(v2424, rc4_range));
        assert!(!satisfies_range(v2416, rc4_range));
        // 不满足 engines 只产生警告文本（记录日志后继续用实际 Node 的 CLI 预检）。
        assert!(node_engines_warning(v2416, "0.3.0-rc.4", Some(rc4_range)).is_some());
        assert!(node_engines_warning(v2424, "0.3.0-rc.4", Some(rc4_range)).is_none());
        // 未声明 engines / 不认识的 engines 语法同样只警告，不当作硬阻断。
        assert!(node_engines_warning(v2416, "0.3.0-rc.4", None).is_some());
        assert!(node_engines_warning(v2424, "x", Some("workspace:*")).is_some());
        // 未来版本提高下限时仍按同一套范围解析生成警告。
        let future_range = ">=26.13.1";
        assert!(node_engines_warning(v2424, "future", Some(future_range)).is_some());
        assert!(node_engines_warning(parse_semver("26.13.1").unwrap(), "future", Some(future_range)).is_none());
    }

    #[test]
    fn profile_ensure_refuses_overwrite_and_handles_shipped_or_deferred() {
        let root = test_root("profile-ensure");
        let home = root.join("home");
        fs::create_dir_all(home.join("profiles")).unwrap();
        // 自带模板 Profile：不写入，交给 DSH 首次启动初始化。
        let entry = dsh::DshEntry {
            node: "cmd".into(),
            entry: "noop".into(),
            source: "test".into(),
        };
        assert_eq!(
            ensure_profile_with_entry(&entry, &home, "web", true).unwrap(),
            ProfileEnsure::Shipped
        );
        assert!(!home.join("profiles").join("web").exists());
        // 自定义 HOME 不存在 / 没有 profiles 目录：拒绝，不擅自创建目录。
        let missing = root.join("custom-missing");
        assert!(ensure_profile_with_entry(&entry, &missing, "lc-x", false).is_err());
        assert!(!missing.exists());
        let custom = root.join("custom-empty");
        fs::create_dir_all(&custom).unwrap();
        assert!(ensure_profile_with_entry(&entry, &custom, "lc-x", false).is_err());
        assert!(!custom.join("profiles").exists());
        // 已有清单：Ready，不改动内容。
        let ready = home.join("profiles").join("lc-ready");
        fs::create_dir_all(&ready).unwrap();
        fs::write(ready.join("package.json"), "{\"name\":\"keep\"}").unwrap();
        assert_eq!(
            ensure_profile_with_entry(&entry, &home, "lc-ready", false).unwrap(),
            ProfileEnsure::Ready
        );
        assert_eq!(
            fs::read_to_string(ready.join("package.json")).unwrap(),
            "{\"name\":\"keep\"}"
        );
        // 目录存在但缺少 package.json：拒绝覆盖，保留现场。
        let broken = home.join("profiles").join("lc-broken");
        fs::create_dir_all(&broken).unwrap();
        fs::write(broken.join("sentinel.txt"), "keep").unwrap();
        assert!(ensure_profile_with_entry(&entry, &home, "lc-broken", false).is_err());
        assert_eq!(
            fs::read_to_string(broken.join("sentinel.txt")).unwrap(),
            "keep"
        );
        assert!(!broken.join("package.json").exists());
        // 非法 Profile 名拒绝。
        assert!(ensure_profile_with_entry(&entry, &home, "../bad", true).is_err());
        // 创建阶段：自定义 HOME 未就绪 / 无可用入口时延后，不启动 CLI、不写盘。
        let inst_custom = InstanceConfig {
            id: "inst9".into(),
            name: "custom".into(),
            profile: "lc-x".into(),
            own_home: false,
            home: custom.to_string_lossy().to_string(),
            ..Default::default()
        };
        assert_eq!(
            ensure_profile_on_create(&inst_custom).unwrap(),
            ProfileEnsure::Deferred
        );
        assert!(!custom.join("profiles").exists());
        let inst_missing = InstanceConfig {
            id: "inst8".into(),
            profile: "lc-x".into(),
            home: missing.to_string_lossy().to_string(),
            ..Default::default()
        };
        assert_eq!(
            ensure_profile_on_create(&inst_missing).unwrap(),
            ProfileEnsure::Deferred
        );
        let inst_shipped = InstanceConfig {
            id: "inst7".into(),
            profile: "web".into(),
            ..Default::default()
        };
        assert_eq!(
            ensure_profile_on_create(&inst_shipped).unwrap(),
            ProfileEnsure::Shipped
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn bundle_is_read_only_by_default_and_explicit_for_write() {
        let root = test_root("bundle");
        let layout = test_layout(&root);
        let instance = make_instance("inst2", "web", true, "");
        let names = names_for("inst2", "web");
        let read_only =
            BundleSpec::from_layout(&layout, &instance, &names, "reg-test", AuthorizationMode::ReadOnly);
        let pkg = read_only.package_json().unwrap();
        let patch = read_only.cordis_patch().unwrap();
        assert!(pkg.contains("\"version\": \"1.0.0\""));
        assert!(pkg.contains("./cordis.patch.yml"));
        assert!(patch.contains("          - 'mcp'\n"));
        assert!(!patch.contains("--allow-write"));
        assert!(patch.contains(&format!("serverName: {}\n", names.server_name)));
        assert!(patch.contains("DSH_LAUNCH_CONSOLE_INSTANCE: 'inst2'"));
        assert!(patch.contains("DSH_LAUNCH_CONSOLE_MANAGED: 'reg-test'"));
        assert!(patch.contains("DSH_LAUNCH_CONSOLE_CTL: '"));
        assert!(patch.contains("DSH_LAUNCH_CONSOLE_DATA: '"));
        assert!(patch.contains("DSH_LAUNCH_CONSOLE_MUTEX: 'DSH_Launch_Console_M5_Test_Mutex'"));
        assert!(patch.contains("toolCallTimeoutMs: 90000"));
        assert!(patch.contains("startupTimeoutMs: 30000"));
        assert!(patch.contains("failOnStartupError: false"));
        assert!(!patch.contains("cwd:"));

        let write =
            BundleSpec::from_layout(&layout, &instance, &names, "reg-test", AuthorizationMode::Write);
        let write_patch = write.cordis_patch().unwrap();
        assert!(write_patch.contains("          - 'mcp'\n          - '--allow-write'\n"));
        assert_ne!(
            bundle_digest(&pkg, &patch),
            bundle_digest(&write.package_json().unwrap(), &write_patch)
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn sanitize_redacts_paths_and_credentials() {
        let raw = "failed at C:\\Users\\Alice\\secret\\file.txt token=abc123 Bearer xyz.789 password: hunter2 ok";
        let sanitized = sanitize_text(raw);
        assert!(!sanitized.contains("Alice"), "{}", sanitized);
        assert!(!sanitized.contains("abc123"), "{}", sanitized);
        assert!(!sanitized.contains("xyz.789"), "{}", sanitized);
        assert!(!sanitized.contains("hunter2"), "{}", sanitized);
        assert!(sanitized.contains("[path]"), "{}", sanitized);
        assert!(sanitized.contains("[redacted]"), "{}", sanitized);
        assert!(sanitized.contains("ok"), "{}", sanitized);
        let simple = sanitize_text("normal text https://example.com/path?x=1");
        assert!(simple.contains("https://example.com/path?x=1"), "{}", simple);
        let spaced = sanitize_text("spawn C:\\Program Files\\nodejs\\node.exe failed");
        assert!(!spaced.contains("Program"), "{}", spaced);
        assert!(!spaced.contains("node.exe"), "{}", spaced);
        assert!(spaced.contains("failed"), "{}", spaced);
        let tail = make_log_tail("line1\nline2 C:/temp/x\nline3 token=abc123\n\n");
        assert!(tail.iter().any(|l| l.contains("[path]")), "{:?}", tail);
        assert!(!tail.join(" ").contains("abc123"), "{:?}", tail);
    }

    #[test]
    fn record_roundtrip_tamper_and_corruption_are_detected() {
        let root = test_root("record");
        let layout = test_layout(&root);
        let instance = make_instance("inst2", "web", true, "");
        let names = names_for("inst2", "web");
        let spec = BundleSpec::from_layout(
            &layout,
            &instance,
            &names,
            "reg-123",
            AuthorizationMode::ReadOnly,
        );
        let pkg = spec.package_json().unwrap();
        let patch = spec.cordis_patch().unwrap();
        let digest = bundle_digest(&pkg, &patch);
        let bundle_dir = layout.bundle_dir("inst2", &names.profile_key);
        fs::create_dir_all(&bundle_dir).unwrap();
        atomic_write(&bundle_dir.join("package.json"), pkg.as_bytes()).unwrap();
        atomic_write(&bundle_dir.join("cordis.patch.yml"), patch.as_bytes()).unwrap();

        let record = ProfileRegistration::new(
            &layout,
            &instance,
            &names,
            "reg-123".to_string(),
            AuthorizationMode::ReadOnly,
            digest,
            "0.3.0-rc.2".to_string(),
            123,
            "已注册".to_string(),
        );
        let mut index = RegistrationIndex::default();
        index.profiles.insert(names.profile_key.clone(), record.clone());
        store_index(&layout, "inst2", &index).unwrap();
        let (loaded, existed) = load_index(&layout, "inst2").unwrap();
        assert!(existed);
        assert_eq!(loaded.profiles.get(&names.profile_key), Some(&record));
        assert!(verify_record_files(&record, &layout, &instance, &names, true).is_ok());

        // 手改受管 Bundle → 检测到不一致
        let patch_path = bundle_dir.join("cordis.patch.yml");
        let mut tampered = patch.clone();
        tampered.push_str("# tampered\n");
        fs::write(&patch_path, tampered).unwrap();
        assert!(verify_record_files(&record, &layout, &instance, &names, true).is_err());
        fs::write(&patch_path, &patch).unwrap();
        assert!(verify_record_files(&record, &layout, &instance, &names, true).is_ok());

        // 记录损坏 / 格式版本未知 → 不当作空记录
        let record_path = layout.record_file("inst2");
        fs::write(&record_path, "{not json").unwrap();
        assert!(load_index(&layout, "inst2").is_err());
        fs::write(&record_path, "{\"format_version\":99,\"profiles\":{}}").unwrap();
        assert!(load_index(&layout, "inst2").is_err());
        store_index(&layout, "inst2", &index).unwrap();

        // 空记录 → 删除文件
        store_index(&layout, "inst2", &RegistrationIndex::default()).unwrap();
        assert!(!record_path.exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(windows)]
    #[test]
    fn target_checks_allow_global_and_custom_home_but_block_legacy_shared_and_bad_profiles() {
    let mut settings = Settings::default();
        let global = make_global_instance();
        settings.instances.push(global.clone());
        // 0.5.1：全局实例允许注册；任何合法 Profile 名都允许（不再限定 web）。
        assert_eq!(check_target(&settings, &global), Ok(()));
        let child = make_instance("inst2", "web", true, "");
        fs::create_dir_all(child.resolved_home().join("profiles")).unwrap();
        settings.instances.push(child.clone());
        assert_eq!(check_target(&settings, &child), Ok(()));
        let mut tui = make_instance("inst2", "tui", true, "");
        fs::create_dir_all(tui.resolved_home().join("profiles")).unwrap();
        assert_eq!(check_target(&settings, &tui), Ok(()));
        tui.profile = "bad/name".into();
        assert_eq!(check_target(&settings, &tui), Err(BlockReason::UnsupportedProfile));
        // 与其它实例共用 HOME（旧配置）→ 遗留共享环境，双方都阻断自动注册/维护。
        let shared = make_instance("inst4", "other", false, &child.home);
        settings.instances.push(shared.clone());
        assert_eq!(check_target(&settings, &shared), Err(BlockReason::LegacySharedEnvironment));
        assert_eq!(check_target(&settings, &child), Err(BlockReason::LegacySharedEnvironment));
        settings.instances.retain(|i| i.id != "inst4");
        assert_eq!(check_target(&settings, &child), Ok(()));
        // 自定义 DSH_HOME 不存在/未初始化 → 安全拒绝，不写半成品。
        let custom = InstanceConfig {
            id: "inst9".into(),
            name: "custom".into(),
            profile: "custom-p".into(),
            home: "D:/dsh-051-nonexistent-home".into(),
            own_home: false,
            ..Default::default()
        };
        assert_eq!(check_home_ready(&custom), Err(BlockReason::HomeNotInitialized));
    }

    #[test]
    fn global_registration_options_force_write_but_allow_legacy_rollback() {
        let global = make_global_instance();
        let readonly = RegisterOptions::read_only();
        let forced = effective_register_options(&global, &readonly, false);
        assert!(forced.allow_write, "正常入口不得把全局实例注册为只读");
        assert_eq!(forced.timeout, readonly.timeout);
        let custom = RegisterOptions::read_only().with_timeout(Duration::from_secs(7));
        let forced = effective_register_options(&global, &custom, false);
        assert!(forced.allow_write);
        assert_eq!(forced.timeout, Duration::from_secs(7));
        let restore = effective_register_options(&global, &readonly, true);
        assert!(!restore.allow_write, "升级失败回滚时才允许恢复旧只读注册");
        // 子实例仍按调用方选项（默认只读 / 显式写入）。
        let child = InstanceConfig { id: "inst2".into(), name: "c".into(), ..Default::default() };
        assert!(!effective_register_options(&child, &RegisterOptions::read_only(), false).allow_write);
        assert!(effective_register_options(&child, &RegisterOptions::with_write(), false).allow_write);
    }

    #[test]
    fn manifest_roundtrip_and_composed_counts() {
        let root = test_root("manifest");
        let profile_dir = root.join("profile");
        assert!(!read_profile_manifest(&profile_dir).unwrap().exists);
        fs::create_dir_all(&profile_dir).unwrap();
        fs::write(
            profile_dir.join("package.json"),
            r#"{
              "name": "dsh-profile-web",
              "dependencies": {"@dsh-launch-console/mcp-x": "link:D:/bundle"},
              "dsh": {"profile": {"bundles": ["@deepseek-ai/dsh-base", "@dsh-launch-console/mcp-x"]}}
            }"#,
        )
        .unwrap();
        let info = read_profile_manifest(&profile_dir).unwrap();
        assert!(info.exists);
        assert_eq!(
            info.dependencies.get("@dsh-launch-console/mcp-x").map(|s| s.as_str()),
            Some("link:D:/bundle")
        );
        assert!(info.bundles.iter().any(|b| b == "@dsh-launch-console/mcp-x"));
        fs::write(profile_dir.join("package.json"), "{broken").unwrap();
        assert!(read_profile_manifest(&profile_dir).is_err());

        let names = names_for("inst2", "web");
        let one = format!(
            "- id: {}\n  name: '@deepseek-ai/dsh-mcp-client'\n  config:\n    serverName: {}\n",
            names.row_id, names.server_name
        );
        assert_eq!(composed_counts(&one, &names.server_name, &names.row_id), (1, 1));
        let twice = format!("{}{}", one, one);
        assert_eq!(composed_counts(&twice, &names.server_name, &names.row_id), (2, 2));
        let _ = fs::remove_dir_all(&root);
    }

    /// 端到端（需隔离环境，`cargo test -- --ignored` 单独运行）：
    /// 在显式提供的隔离 DSH_HOME（已由 harness 设置 DSH_LAUNCH_CONSOLE_DATA / TEMP /
    /// DSH_LAUNCH_CONSOLE_NODE / APPDATA 等）内走真实 rc.2 官方 `dsh plugin`。
    #[cfg(windows)]
    #[test]
    #[ignore = "requires the isolated M5 e2e environment (DSH_LAUNCH_CONSOLE_M5_IT=1)"]
    fn e2e_register_cycle_with_isolated_dsh_rc2() {
        assert_eq!(
            std::env::var("DSH_LAUNCH_CONSOLE_M5_IT").as_deref(),
            Ok("1"),
            "set DSH_LAUNCH_CONSOLE_M5_IT=1 and run in the isolated harness environment"
        );
        let layout = Layout::from_env().expect("layout");
        let mut settings = Settings::default();
        settings.url = "http://127.0.0.1:3199".to_string();
        settings.profile = "web".to_string();
        settings.instances = vec![
            InstanceConfig {
                id: "global".to_string(),
                name: "global".to_string(),
                port: 3080,
                profile: "web".to_string(),
                own_home: false,
                ..Default::default()
            },
            InstanceConfig {
                id: "inst2".to_string(),
                name: "m5e2e".to_string(),
                port: 3081,
                profile: "web".to_string(),
                own_home: true,
                version: String::new(),
                ..Default::default()
            },
        ];
        let expected_version = dsh::global_version()
            .expect("read global DSH version")
            .expect("global DSH package version");
        let env_check = check_environment(&settings, "inst2");
        assert!(env_check.eligible, "check_environment blocked: {:?}", env_check);
        assert!(
            env_check.message.contains(&expected_version),
            "env message missing actual DSH version {expected_version}: {:?}",
            env_check
        );
        let st = status(&settings, "inst2");
        assert_eq!(st.state, RegistrationState::NotRegistered, "{:?}", st);
        let names = names_for("inst2", "web");
        let profile_dir = profile_dir_for(&settings.find_instance("inst2").unwrap().resolved_home(), "web");
        let bundle_dir = layout.bundle_dir("inst2", &names.profile_key);
        let record_path = layout.record_file("inst2");

        // 1) 默认只读注册
        let res = register(&settings, "inst2", &RegisterOptions::read_only());
        assert!(
            res.ok && res.code == RegistrationCode::Registered && res.changed,
            "register: {:?}",
            res
        );
        assert_eq!(res.authorization_mode, Some(AuthorizationMode::ReadOnly));
        assert_eq!(res.server_name.as_deref(), Some(names.server_name.as_str()));
        assert!(!res.message.contains("\\"), "message leaked path: {}", res.message);
        let record_doc: Value =
            serde_json::from_str(&fs::read_to_string(&record_path).unwrap()).unwrap();
        assert_eq!(record_doc["format_version"], 1);
        let rec = record_doc["profiles"]
            .get(names.profile_key.as_str())
            .expect("record entry");
        assert_eq!(rec["instance_id"], "inst2");
        assert_eq!(rec["profile"], "web");
        assert_eq!(rec["authorization_mode"], "read_only");
        assert_eq!(rec["auto_maintenance"], false);
        assert_eq!(rec["last_verified_at"], Value::Null);
        assert_eq!(rec["dsh_version"].as_str(), Some(expected_version.as_str()));
        assert_eq!(rec["transport"], "stdio");
        let patch_path = bundle_dir.join("cordis.patch.yml");
        let patch = fs::read_to_string(&patch_path).unwrap();
        assert!(patch.contains("          - 'mcp'\n"), "{}", patch);
        assert!(!patch.contains("--allow-write"));
        assert!(patch.contains(&format!(
            "DSH_LAUNCH_CONSOLE_MANAGED: '{}'",
            rec["registration_id"].as_str().unwrap()
        )));
        let manifest: Value =
            serde_json::from_str(&fs::read_to_string(profile_dir.join("package.json")).unwrap())
                .unwrap();
        assert!(manifest["dependencies"].get(names.package_name.as_str()).is_some());
        assert!(manifest["dsh"]["profile"]["bundles"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v.as_str() == Some(names.package_name.as_str())));
        assert!(fs::symlink_metadata(profile_dir.join("node_modules").join(&names.package_name)).is_ok());

        // 2) 幂等重复注册
        let again = register(&settings, "inst2", &RegisterOptions::read_only());
        assert!(
            again.ok && again.code == RegistrationCode::AlreadyRegistered && !again.changed,
            "again: {:?}",
            again
        );
        assert_eq!(again.registration_id, res.registration_id);

        // 3) 已存在只读注册时，改请求写入为冲突（不自动扩大权限）
        let escalate = register(&settings, "inst2", &RegisterOptions::with_write());
        assert_eq!(escalate.code, RegistrationCode::Conflict, "{:?}", escalate);
        assert!(!escalate.changed);
        assert!(patch_path.exists());

        // 4) 手改受管 Bundle → 状态/注册/撤销都提示冲突且不改动
        let saved_patch = fs::read_to_string(&patch_path).unwrap();
        fs::write(&patch_path, format!("{}\n# hand edit\n", saved_patch)).unwrap();
        assert_eq!(status(&settings, "inst2").state, RegistrationState::Conflict);
        assert_eq!(
            register(&settings, "inst2", &RegisterOptions::read_only()).code,
            RegistrationCode::Conflict
        );
        assert_eq!(
            unregister(&settings, "inst2").code,
            RegistrationCode::Conflict
        );
        assert!(record_path.exists());
        fs::write(&patch_path, &saved_patch).unwrap();
        assert_eq!(status(&settings, "inst2").state, RegistrationState::Registered);

        // 5) 撤销（官方 plugin remove + 清理记录/Bundle）
        let undo = unregister(&settings, "inst2");
        assert!(
            undo.ok && undo.code == RegistrationCode::Unregistered && undo.changed,
            "unregister: {:?}",
            undo
        );
        assert!(!record_path.exists());
        assert!(!bundle_dir.exists());
        let manifest_after: Value =
            serde_json::from_str(&fs::read_to_string(profile_dir.join("package.json")).unwrap())
                .unwrap();
        assert!(manifest_after["dependencies"].get(names.package_name.as_str()).is_none());
        assert!(!manifest_after["dsh"]["profile"]["bundles"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v.as_str() == Some(names.package_name.as_str())));
        // pnpm (hoisted link) may leave the old node_modules symlink behind after remove;
        // only the Profile manifest (dependencies / bundles) is authoritative.
        let unregister_again = unregister(&settings, "inst2");
        assert_eq!(unregister_again.code, RegistrationCode::AlreadyUnregistered);
        assert!(!unregister_again.changed);

        // 6) 显式写入授权
        let write_res = register(&settings, "inst2", &RegisterOptions::with_write());
        assert!(
            write_res.ok && write_res.code == RegistrationCode::Registered && write_res.changed,
            "write register: {:?}",
            write_res
        );
        assert_eq!(write_res.authorization_mode, Some(AuthorizationMode::Write));
        let patch_write = fs::read_to_string(&patch_path).unwrap();
        assert!(patch_write.contains("          - '--allow-write'\n"), "{}", patch_write);
        let undo_write = unregister(&settings, "inst2");
        assert!(undo_write.ok && undo_write.code == RegistrationCode::Unregistered, "{:?}", undo_write);

        // 7) 超时不写记录、不留下新建 Bundle
        settings.instances.push(InstanceConfig {
            id: "inst3".to_string(),
            name: "m5timeout".to_string(),
            port: 3082,
            profile: "web".to_string(),
            own_home: true,
            version: String::new(),
            ..Default::default()
        });
        let timeout_res = register(
            &settings,
            "inst3",
            &RegisterOptions::read_only().with_timeout(Duration::from_millis(1)),
        );
        assert_eq!(timeout_res.code, RegistrationCode::Failed, "{:?}", timeout_res);
        assert!(timeout_res.timed_out, "{:?}", timeout_res);
        assert!(!layout.record_file("inst3").exists());
        assert!(!layout.bundle_dir("inst3", &profile_key("web")).exists());

        // 8) 非阻塞任务接口（spawn/poll + notify）
        let notified = Arc::new(AtomicBool::new(false));
        let flag = notified.clone();
        let job = spawn_register(
            settings.clone(),
            "inst3",
            RegisterOptions::read_only(),
            move || flag.store(true, Ordering::SeqCst),
        );
        let mut result = None;
        for _ in 0..600 {
            if let Some(r) = job.poll() {
                result = Some(r);
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let spawned_res = result.expect("spawn_register did not finish");
        assert!(
            spawned_res.ok && spawned_res.code == RegistrationCode::Registered,
            "spawned register: {:?}",
            spawned_res
        );
        for _ in 0..50 {
            if notified.load(Ordering::SeqCst) {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(notified.load(Ordering::SeqCst), "notify callback was not invoked");
        let job2 = spawn_unregister(settings.clone(), "inst3", || {});
        let mut result2 = None;
        for _ in 0..600 {
            if let Some(r) = job2.poll() {
                result2 = Some(r);
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let spawned_undo = result2.expect("spawn_unregister did not finish");
        assert!(
            spawned_undo.ok && spawned_undo.code == RegistrationCode::Unregistered,
            "spawned unregister: {:?}",
            spawned_undo
        );

        // 9) 未验证目标只提示（global / 共享 home / 其它 Profile）
        let global_check = check_environment(&settings, "global");
        assert!(!global_check.eligible);
        assert_eq!(global_check.block_reason, Some(BlockReason::GlobalInstance));
        let shared = InstanceConfig {
            id: "inst4".to_string(),
            name: "m5shared".to_string(),
            port: 3083,
            profile: "web".to_string(),
            own_home: false,
            version: String::new(),
            ..Default::default()
        };
        let mut settings2 = settings.clone();
        settings2.instances.push(shared);
        let shared_check = check_environment(&settings2, "inst4");
        assert_eq!(shared_check.block_reason, Some(BlockReason::SharedOrCustomHome));
        assert!(!shared_check.eligible);
        let shared_reg = register(&settings2, "inst4", &RegisterOptions::read_only());
        assert_eq!(shared_reg.code, RegistrationCode::Blocked, "{:?}", shared_reg);
        assert!(!layout.record_file("inst4").exists());
    }

    /// W63 端到端（隔离环境，DSH_LAUNCH_CONSOLE_M5_IT=1）：把全局实例的注册记录改造成
    /// 旧版本的“只读记录 + 只读 Bundle”，验证自动路径按现有权限变更事务升级为 Write。
    #[cfg(windows)]
    #[test]
    #[ignore = "requires the isolated M5 e2e environment (DSH_LAUNCH_CONSOLE_M5_IT=1)"]
    fn e2e_global_legacy_readonly_record_upgrades_to_write() {
        assert_eq!(
            std::env::var("DSH_LAUNCH_CONSOLE_M5_IT").as_deref(),
            Ok("1"),
            "set DSH_LAUNCH_CONSOLE_M5_IT=1 and run in the isolated harness environment"
        );
        let layout = Layout::from_env().expect("layout");
        let mut settings = Settings::default();
        settings.url = "http://127.0.0.1:3199".to_string();
        settings.profile = "web".to_string();
        settings.instances = vec![Settings::global_instance(3199, "web")];
        let pk = profile_key("web");

        let initial = register(&settings, "global", &RegisterOptions::with_write());
        assert!(
            initial.ok && initial.code == RegistrationCode::Registered,
            "initial global write register failed: {initial:?}"
        );
        assert_eq!(initial.authorization_mode, Some(AuthorizationMode::Write));

        // 构造与旧版本完全一致的只读注册：记录/Bundle 权限为 ReadOnly，摘要按新内容重算。
        let (mut idx, _) = load_index(&layout, "global").unwrap();
        let rec = idx.profiles.get_mut(&pk).unwrap();
        rec.authorization_mode = AuthorizationMode::ReadOnly;
        let legacy_spec = BundleSpec::from_record(rec, &layout, "global");
        let legacy_pkg = legacy_spec.package_json().unwrap();
        let legacy_patch = legacy_spec.cordis_patch().unwrap();
        assert!(!legacy_patch.contains("--allow-write"), "{legacy_patch}");
        let bundle_dir = layout.bundle_dir("global", &pk);
        atomic_write(&bundle_dir.join("package.json"), legacy_pkg.as_bytes()).unwrap();
        atomic_write(&bundle_dir.join("cordis.patch.yml"), legacy_patch.as_bytes()).unwrap();
        rec.managed_digest = bundle_digest(&legacy_pkg, &legacy_patch);
        rec.managed_fields_digest = managed_fields_digest(&legacy_spec.managed_fields());
        store_index(&layout, "global", &idx).unwrap();

        let legacy_doc: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(layout.record_file("global")).unwrap())
                .unwrap();
        assert_eq!(
            legacy_doc["profiles"][pk.as_str()]["authorization_mode"],
            "read_only"
        );
        let legacy_status = status(&settings, "global");
        assert!(
            legacy_status.state == RegistrationState::Registered,
            "legacy record should be valid before upgrade: {legacy_status:?}"
        );

        // 旧设置把全局写成 Off，也只是读入值；自动注册路径必须按 Write 升级旧只读记录。
        let mut legacy_settings = settings.clone();
        legacy_settings.instances[0].mcp = Some(McpMode::Off);
        let upgraded = auto_apply_mcp_mode(&legacy_settings, "global");
        assert!(
            upgraded.ok && upgraded.code == RegistrationCode::Registered,
            "legacy global read-only upgrade failed: {upgraded:?}"
        );
        assert_eq!(
            upgraded.authorization_mode,
            Some(AuthorizationMode::Write),
            "global must upgrade to Write: {upgraded:?}"
        );
        let doc: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(layout.record_file("global")).unwrap())
                .unwrap();
        assert_eq!(
            doc["profiles"][pk.as_str()]["authorization_mode"],
            "write"
        );
        let new_patch = fs::read_to_string(bundle_dir.join("cordis.patch.yml")).unwrap();
        assert!(
            new_patch.contains("'--allow-write'"),
            "upgraded global Bundle must allow write: {new_patch}"
        );
        assert_eq!(
            maintenance_status(&legacy_settings, "global").state,
            crate::integration::MaintenanceState::WaitingConnection,
            "global write record is valid and waits for host proof"
        );
        let undo = unregister(&legacy_settings, "global");
        assert!(
            undo.ok && undo.code == RegistrationCode::Unregistered,
            "cleanup global registration failed: {undo:?}"
        );
        println!("GLOBAL_LEGACY_READONLY_UPGRADE=PASS");
    }

    #[test]
    fn intent_roundtrip_binding_and_stale_reconcile() {
        let root = test_root("intent");
        let layout = test_layout(&root);
        let instance = make_instance("inst2", "web", true, "");
        let names = names_for("inst2", "web");
        let intent = RegistrationIntent {
            format_version: INTENT_FORMAT_VERSION,
            instance_id: "inst2".to_string(),
            profile: "web".to_string(),
            dsh_home: instance.resolved_home().to_string_lossy().to_string(),
            target_version: String::new(),
            authorization_mode: AuthorizationMode::ReadOnly,
            created_at: 111,
            state: IntentState::Pending,
            last_result: None,
            updated_at: 111,
        };
        let mut index = RegistrationIntentIndex::default();
        index.profiles.insert(names.profile_key.clone(), intent.clone());
        store_intent_index(&layout, "inst2", &index).unwrap();
        let (loaded, existed) = load_intent_index(&layout, "inst2").unwrap();
        assert!(existed);
        assert_eq!(loaded.profiles.get(&names.profile_key), Some(&intent));
        assert!(intent_binding_matches(&intent, &layout, &instance).is_ok());

        let other_profile = make_instance("inst2", "tui", true, "");
        assert!(intent_binding_matches(&intent, &layout, &other_profile).is_err());
        let custom_home = make_instance("inst2", "web", true, "D:/custom");
        assert!(intent_binding_matches(&intent, &layout, &custom_home).is_err());
        let mut version_changed = make_instance("inst2", "web", true, "");
        version_changed.version = "0.3.0-rc.2".to_string();
        assert!(intent_binding_matches(&intent, &layout, &version_changed).is_err());
        let shared = make_instance("inst2", "web", false, "");
        assert!(intent_binding_matches(&intent, &layout, &shared).is_err());

        // 只读意向被改成写权限 → 读取时拒绝复用
        let mut tampered = index.clone();
        tampered
            .profiles
            .get_mut(&names.profile_key)
            .unwrap()
            .authorization_mode = AuthorizationMode::Write;
        store_intent_index(&layout, "inst2", &tampered).unwrap();
        assert!(load_intent_index(&layout, "inst2").is_err());
        store_intent_index(&layout, "inst2", &index).unwrap();

        // 失效意向被重整删除（之后切回也不复用）
        let st = reconcile_intent_status_locked(&layout, &other_profile);
        assert!(!st.bound);
        assert!(!st.read_only);
        assert!(!layout.intent_file("inst2").exists());
        let _ = fs::remove_dir_all(&root);
    }

    fn make_global_instance() -> InstanceConfig {
        InstanceConfig {
            id: "global".to_string(),
            name: "global".to_string(),
            port: 3080,
            profile: "web".to_string(),
            own_home: false,
            ..Default::default()
        }
    }

    fn make_web_instance(id: &str, name: &str, port: u16) -> InstanceConfig {
        InstanceConfig {
            id: id.to_string(),
            name: name.to_string(),
            port,
            profile: "web".to_string(),
            own_home: true,
            version: String::new(),
            ..Default::default()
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
                "等待后台注册任务超时"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    #[cfg(windows)]
    fn read_mcp_response(
        reader: &mut BufReader<ChildStdout>,
        wanted_id: u64,
    ) -> serde_json::Value {
        for _ in 0..64 {
            let mut line = String::new();
            let n = reader.read_line(&mut line).expect("read MCP stdout");
            assert!(n > 0, "MCP stdout 提前结束");
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let value: serde_json::Value = serde_json::from_str(trimmed).expect("MCP 单行 JSON");
            if value.get("id").and_then(|v| v.as_u64()) == Some(wanted_id) {
                return value;
            }
        }
        panic!("未收到 MCP 响应 id={wanted_id}");
    }

    #[cfg(windows)]
    fn start_mcp_child(
        exe: &str,
        layout: &Layout,
        instance_id: &str,
        registration_id: &str,
        host_run: Option<&str>,
    ) -> (Child, ChildStdin, BufReader<ChildStdout>) {
        let mut cmd = Command::new(exe);
        cmd.arg("mcp")
            .env("DSH_LAUNCH_CONSOLE_DATA", &layout.app_data)
            .env("DSH_LAUNCH_CONSOLE_INSTANCE", instance_id)
            .env("DSH_LAUNCH_CONSOLE_MANAGED", registration_id)
            .env("DSH_LAUNCH_CONSOLE_CTL", &layout.ctl_file)
            .env("DSH_LAUNCH_CONSOLE_MUTEX", &layout.mutex_name)
            .env_remove(HOST_RUN_ENV)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        if let Some(run) = host_run {
            cmd.env(HOST_RUN_ENV, run);
        }
        let mut child = cmd.spawn().expect("spawn launcher mcp");
        let mut stdin = child.stdin.take().expect("mcp stdin");
        let stdout = child.stdout.take().expect("mcp stdout");
        let mut reader = BufReader::new(stdout);
        let init = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": { "name": "m5-e3-host", "version": "0.1.0" }
            }
        });
        writeln!(stdin, "{}", init).expect("write initialize");
        stdin.flush().expect("flush initialize");
        let response = read_mcp_response(&mut reader, 1);
        assert!(response.get("error").is_none(), "initialize failed: {}", response);
        writeln!(
            stdin,
            "{}",
            serde_json::json!({"jsonrpc": "2.0", "method": "notifications/initialized"})
        )
        .expect("write initialized");
        stdin.flush().expect("flush initialized");
        (child, stdin, reader)
    }

    #[cfg(windows)]
    fn mcp_status_call(
        stdin: &mut ChildStdin,
        reader: &mut BufReader<ChildStdout>,
    ) {
        writeln!(
            stdin,
            "{}",
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": { "name": "status", "arguments": {} }
            })
        )
        .expect("write status");
        stdin.flush().expect("flush status");
        let response = read_mcp_response(reader, 2);
        let is_error = response
            .pointer("/result/isError")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        assert!(!is_error, "status tool failed: {}", response);
    }

    fn store_pending_intent(layout: &Layout, instance: &InstanceConfig, target_version: &str) {
        let profile = instance.profile_or_default();
        let names = names_for(&instance.id, &profile);
        let now = now_secs();
        let intent = RegistrationIntent {
            format_version: INTENT_FORMAT_VERSION,
            instance_id: instance.id.clone(),
            profile,
            dsh_home: instance.resolved_home().to_string_lossy().to_string(),
            target_version: target_version.to_string(),
            authorization_mode: AuthorizationMode::ReadOnly,
            created_at: now,
            state: IntentState::Pending,
            last_result: None,
            updated_at: now,
        };
        let mut index = RegistrationIntentIndex::default();
        index.profiles.insert(names.profile_key, intent);
        store_intent_index(layout, &instance.id, &index).unwrap();
    }

    /// M5.2 端到端（隔离环境，DSH_LAUNCH_CONSOLE_M5_IT=1）：
    /// 默认关闭、显式选择只读绑定、一次非阻塞任务、幂等/不重试、撤销与配置切换失效。
    #[cfg(windows)]
    #[test]
    #[ignore = "requires the isolated M5 e2e environment (DSH_LAUNCH_CONSOLE_M5_IT=1)"]
    fn e2e_create_intent_with_isolated_dsh_rc2() {
        assert_eq!(
            std::env::var("DSH_LAUNCH_CONSOLE_M5_IT").as_deref(),
            Ok("1"),
            "set DSH_LAUNCH_CONSOLE_M5_IT=1 and run in the isolated harness environment"
        );
        let layout = Layout::from_env().expect("layout");
        let mut settings = Settings::default();
        settings.url = "http://127.0.0.1:3199".to_string();
        settings.profile = "web".to_string();
        settings.instances = vec![
            make_global_instance(),
            make_web_instance("inst5", "m5intent", 3090),
            make_web_instance("inst6", "m5manual", 3091),
            make_web_instance("inst7", "m5conflict", 3092),
            make_web_instance("inst8", "m5switch", 3093),
        ];

        // A) 默认关闭：不绑定、不注册、不创建意向文件
        let off = on_instance_created(&settings, "inst5", false, || {});
        assert!(!off.started());
        assert!(!off.status.bound, "{:?}", off.status);
        assert!(!layout.intent_file("inst5").exists());
        assert!(!layout.record_file("inst5").exists());
        let off_trigger = trigger_pending_registration(&settings, "inst5", || {});
        assert!(!off_trigger.started());
        assert!(!layout.intent_file("inst5").exists());

        // B) 显式选择：创建阶段只记录只读意向并检查条件，不启动注册任务
        let on = on_instance_created(&settings, "inst5", true, || {});
        assert!(on.status.bound, "{:?}", on.status);
        assert_eq!(on.status.state, Some(IntentState::Pending), "{:?}", on.status);
        assert!(!on.started());
        assert!(layout.intent_file("inst5").exists());
        assert!(!layout.record_file("inst5").exists());
        // 安装完成/首次可用时触发一次非阻塞任务
        let triggered = trigger_pending_registration(&settings, "inst5", || {});
        assert!(triggered.started(), "{:?}", triggered.status);
        assert_eq!(
            triggered.status.state,
            Some(IntentState::InFlight),
            "{:?}",
            triggered.status
        );
        let result = wait_job(triggered.job.unwrap(), 120_000);
        assert!(
            result.ok && result.code == RegistrationCode::Registered,
            "{:?}",
            result
        );
        assert_eq!(result.authorization_mode, Some(AuthorizationMode::ReadOnly));
        let intent = intent_status(&settings, "inst5");
        assert!(intent.bound, "{:?}", intent);
        assert_eq!(intent.state, Some(IntentState::Done), "{:?}", intent);
        assert!(intent.read_only);
        assert_eq!(
            intent.last_result.as_ref().map(|r| r.code),
            Some(RegistrationCode::Registered)
        );
        let patch = fs::read_to_string(
            layout
                .bundle_dir("inst5", &profile_key("web"))
                .join("cordis.patch.yml"),
        )
        .unwrap();
        assert!(patch.contains("          - 'mcp'\n"), "{}", patch);
        assert!(!patch.contains("--allow-write"), "创建意向不继承写权限");
        assert!(layout.record_file("inst5").exists());
        // 已 Done：再次触发不重复
        let again = trigger_pending_registration(&settings, "inst5", || {});
        assert!(!again.started());
        assert_eq!(again.status.state, Some(IntentState::Done));

        // C) 用户撤销注册：清除意向，之后不会复用旧意向
        let undo = unregister(&settings, "inst5");
        assert!(
            undo.ok && undo.code == RegistrationCode::Unregistered,
            "{:?}",
            undo
        );
        assert!(!layout.intent_file("inst5").exists());
        assert!(!intent_status(&settings, "inst5").bound);
        let after_undo = trigger_pending_registration(&settings, "inst5", || {});
        assert!(!after_undo.started());
        assert!(!layout.record_file("inst5").exists());

        // D) 手动注册会占用 Pending 意向（状态 Done，不再自动重试）
        let inst6 = make_web_instance("inst6", "m5manual", 3091);
        store_pending_intent(&layout, &inst6, "");
        assert!(intent_status(&settings, "inst6").bound);
        let manual = register(&settings, "inst6", &RegisterOptions::read_only());
        assert!(
            manual.ok && manual.code == RegistrationCode::Registered,
            "{:?}",
            manual
        );
        let st6 = intent_status(&settings, "inst6");
        assert_eq!(st6.state, Some(IntentState::Done), "{:?}", st6);
        assert_eq!(
            st6.last_result.as_ref().map(|r| r.code),
            Some(RegistrationCode::Registered)
        );
        let _ = unregister(&settings, "inst6");
        assert!(!layout.intent_file("inst6").exists());

        // E) 注册冲突失败：状态 Done、只尝试一次、不写记录
        let conflict_bundle = layout.bundle_dir("inst7", &profile_key("web"));
        fs::create_dir_all(&conflict_bundle).unwrap();
        fs::write(conflict_bundle.join("package.json"), "{}").unwrap();
        let conflict_on = on_instance_created(&settings, "inst7", true, || {});
        assert!(!conflict_on.started(), "{:?}", conflict_on.status);
        assert_eq!(
            conflict_on.status.state,
            Some(IntentState::Pending),
            "{:?}",
            conflict_on.status
        );
        let conflict_trigger = trigger_pending_registration(&settings, "inst7", || {});
        assert!(conflict_trigger.started(), "{:?}", conflict_trigger.status);
        let conflict_res = wait_job(conflict_trigger.job.unwrap(), 120_000);
        assert_eq!(conflict_res.code, RegistrationCode::Conflict, "{:?}", conflict_res);
        let st7 = intent_status(&settings, "inst7");
        assert_eq!(st7.state, Some(IntentState::Done), "{:?}", st7);
        assert_eq!(
            st7.last_result.as_ref().map(|r| r.code),
            Some(RegistrationCode::Conflict)
        );
        assert!(!trigger_pending_registration(&settings, "inst7", || {}).started());
        assert!(!layout.record_file("inst7").exists());
        let _ = fs::remove_dir_all(&conflict_bundle);

        // F) 切换 Profile / home / 版本选择：意向失效且切回也不复用
        let mut inst8 = make_web_instance("inst8", "m5switch", 3093);
        inst8.version = "9.9.9".to_string();
        let mut settings8 = settings.clone();
        if let Some(i) = settings8.instances.iter_mut().find(|i| i.id == "inst8") {
            *i = inst8.clone();
        }
        store_pending_intent(&layout, &inst8, "9.9.9");
        let mut profile_changed = settings8.clone();
        if let Some(i) = profile_changed.instances.iter_mut().find(|i| i.id == "inst8") {
            i.profile = "tui".to_string();
        }
        let st = on_instance_config_changed(&profile_changed, "inst8");
        assert!(!st.bound, "{:?}", st);
        assert!(!layout.intent_file("inst8").exists());
        assert!(!intent_status(&settings8, "inst8").bound);
        assert!(!trigger_pending_registration(&settings8, "inst8", || {}).started());

        store_pending_intent(&layout, &inst8, "9.9.9");
        let mut home_changed = settings8.clone();
        if let Some(i) = home_changed.instances.iter_mut().find(|i| i.id == "inst8") {
            i.own_home = false;
        }
        let st = on_instance_config_changed(&home_changed, "inst8");
        assert!(!st.bound, "{:?}", st);
        assert!(!layout.intent_file("inst8").exists());

        store_pending_intent(&layout, &inst8, "9.9.9");
        let mut version_changed = settings8.clone();
        if let Some(i) = version_changed.instances.iter_mut().find(|i| i.id == "inst8") {
            i.version = "0.3.0-rc.2".to_string();
        }
        let st = on_instance_config_changed(&version_changed, "inst8");
        assert!(!st.bound, "{:?}", st);
        assert!(!layout.intent_file("inst8").exists());

        // G) 版本未安装（手工 pending 意向）：保持 Pending、不触发、不写记录
        let mut inst9 = make_web_instance("inst9", "m5pending", 3094);
        inst9.version = "9.9.9".to_string();
        let mut settings9 = settings.clone();
        settings9.instances.push(inst9.clone());
        store_pending_intent(&layout, &inst9, "9.9.9");
        let pending = trigger_pending_registration(&settings9, "inst9", || {});
        assert!(!pending.started(), "{:?}", pending.status);
        assert_eq!(pending.status.state, Some(IntentState::Pending), "{:?}", pending.status);
        assert!(!layout.record_file("inst9").exists());
        let pending2 = trigger_pending_registration(&settings9, "inst9", || {});
        assert!(!pending2.started());
        assert_eq!(pending2.status.state, Some(IntentState::Pending));
        assert!(!layout.record_file("inst9").exists());
    }

    /// M5.2 端到端（隔离环境，DSH_LAUNCH_CONSOLE_M5_IT=2，无全局 DSH）：
    /// 创建时缺安装 → 绑定只读意向 Pending；模拟安装完成（工作区内 junction）→ 触发一次非阻塞注册。
    #[cfg(windows)]
    #[test]
    #[ignore = "requires the isolated M5 missing-install e2e environment (DSH_LAUNCH_CONSOLE_M5_IT=2)"]
    fn e2e_create_intent_missing_install_then_available() {
        assert_eq!(
            std::env::var("DSH_LAUNCH_CONSOLE_M5_IT").as_deref(),
            Ok("2"),
            "set DSH_LAUNCH_CONSOLE_M5_IT=2 and run in the isolated missing-install harness"
        );
        let dsh_pkg =
            std::env::var("DSH_LAUNCH_CONSOLE_M5_DSH_PKG").expect("DSH_LAUNCH_CONSOLE_M5_DSH_PKG");
        let layout = Layout::from_env().expect("layout");
        let mut settings = Settings::default();
        settings.instances = vec![
            make_global_instance(),
            {
                let mut inst = make_web_instance("inst2", "m5missing", 3091);
                inst.version = "0.3.0-rc.2".to_string();
                inst
            },
        ];

        // 创建时缺安装：绑定只读意向、保持 Pending、不触发
        let created = on_instance_created(&settings, "inst2", true, || {});
        assert!(created.status.bound, "{:?}", created.status);
        assert_eq!(created.status.state, Some(IntentState::Pending), "{:?}", created.status);
        assert!(!created.started());
        assert!(layout.intent_file("inst2").exists());
        assert!(!layout.record_file("inst2").exists());
        let again = trigger_pending_registration(&settings, "inst2", || {});
        assert!(!again.started());
        assert_eq!(again.status.state, Some(IntentState::Pending));
        assert!(!layout.record_file("inst2").exists());

        // 模拟安装完成：在实例自管版本目录建立指向真实 DSH 包的 junction（只读复用，不复制）。
        let scope_dir = layout
            .instance_dir("inst2")
            .join("versions")
            .join("0.3.0-rc.2")
            .join("node_modules")
            .join("@deepseek-ai");
        fs::create_dir_all(&scope_dir).unwrap();
        let link = scope_dir.join("dsh");
        let status = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&link)
            .arg(&dsh_pkg)
            .status()
            .expect("mklink");
        assert!(status.success(), "mklink junction failed");
        assert!(crate::dsh::installed_managed_version("inst2", "0.3.0-rc.2").is_some());

        // 安装完成事件：触发一次非阻塞任务（固定只读）
        let triggered = trigger_pending_registration(&settings, "inst2", || {});
        assert!(triggered.started(), "{:?}", triggered.status);
        assert_eq!(triggered.status.state, Some(IntentState::InFlight), "{:?}", triggered.status);
        let result = wait_job(triggered.job.unwrap(), 120_000);
        assert!(
            result.ok && result.code == RegistrationCode::Registered,
            "{:?}",
            result
        );
        assert_eq!(result.authorization_mode, Some(AuthorizationMode::ReadOnly));
        let st = intent_status(&settings, "inst2");
        assert_eq!(st.state, Some(IntentState::Done), "{:?}", st);
        assert!(layout.record_file("inst2").exists());
        let patch = fs::read_to_string(
            layout
                .bundle_dir("inst2", &profile_key("web"))
                .join("cordis.patch.yml"),
        )
        .unwrap();
        assert!(patch.contains("          - 'mcp'\n"), "{}", patch);
        assert!(!patch.contains("--allow-write"));
        // 成功后再触发不重复；撤销后不复用
        assert!(!trigger_pending_registration(&settings, "inst2", || {}).started());
        let undo = unregister(&settings, "inst2");
        assert!(
            undo.ok && undo.code == RegistrationCode::Unregistered,
            "{:?}",
            undo
        );
        assert!(!layout.intent_file("inst2").exists());
        assert!(!trigger_pending_registration(&settings, "inst2", || {}).started());
    }

    /// M5.3 端到端（隔离环境，DSH_LAUNCH_CONSOLE_M5_IT=1）：
    /// 真实 rc.2 注册 → 等待连接证据 → 自动维护开关 → 路径迁移修复/冲突 → 删除清理与保留数据停用。
    #[cfg(windows)]
    #[test]
    #[ignore = "requires the isolated M5 e2e environment (DSH_LAUNCH_CONSOLE_M5_IT=1)"]
    fn e2e_maintenance_check_repair_and_delete_with_isolated_dsh_rc2() {
        assert_eq!(
            std::env::var("DSH_LAUNCH_CONSOLE_M5_IT").as_deref(),
            Ok("1"),
            "set DSH_LAUNCH_CONSOLE_M5_IT=1 and run in the isolated harness environment"
        );
        let layout = Layout::from_env().expect("layout");
        let mut settings = Settings::default();
        settings.url = "http://127.0.0.1:3199".to_string();
        settings.profile = "web".to_string();
        settings.instances = vec![
            make_global_instance(),
            make_web_instance("inst2", "m53maint", 3095),
        ];
        let pk = profile_key("web");
        let instance = settings.find_instance("inst2").unwrap().clone();

        let initial = register(&settings, "inst2", &RegisterOptions::read_only());
        assert!(
            initial.ok && initial.code == RegistrationCode::Registered,
            "{:?}",
            initial
        );
        let (idx, _) = load_index(&layout, "inst2").unwrap();
        let rec0 = idx.profiles.get(&pk).unwrap();
        assert!(!rec0.managed_fields_digest.is_empty());
        assert!(!rec0.auto_maintenance);

        // 仅存在记录/本地配置一致时仍是“等待连接”，不能标已连接。
        let st = maintenance_status(&settings, "inst2");
        assert_eq!(st.state, crate::integration::MaintenanceState::WaitingConnection, "{:?}", st);
        assert_eq!(st.evidence, ConnectionEvidence::None, "{:?}", st);
        assert!(!st.host_running);
        assert!(!st.needs_user_action);
        let chk = check_registration(&settings, "inst2");
        assert_eq!(chk.code, MaintenanceCode::Checked, "{:?}", chk);
        assert_eq!(
            chk.status.state,
            crate::integration::MaintenanceState::WaitingConnection,
            "{:?}",
            chk
        );
        let events = maintenance_events(&settings, "inst2", 50);
        assert!(events.iter().any(|e| e.outcome == "waiting_connection"), "{:?}", events);
        assert!(events.iter().all(|e| e.profile == "web" && e.instance_id == "inst2"));
        assert!(events.iter().all(|e| !e.message.contains("console-data")));

        // 自动维护开关默认关闭，显式开启/关闭生效。
        let on = set_auto_maintenance(&settings, "inst2", true);
        assert!(on.ok && on.changed, "{:?}", on);
        assert!(maintenance_status(&settings, "inst2").auto_maintenance);
        let off = set_auto_maintenance(&settings, "inst2", false);
        assert!(off.ok && off.changed, "{:?}", off);
        assert!(!maintenance_status(&settings, "inst2").auto_maintenance);

        // 模拟启动器被移动：记录/ Bundle/ Profile 仍指向已不存在的旧程序。
        let old_prog = layout
            .app_data
            .join("old-launcher")
            .join("dsh-launch-console.exe");
        let (mut idx, _) = load_index(&layout, "inst2").unwrap();
        let rec = idx.profiles.get_mut(&pk).unwrap();
        rec.program_path = old_prog.to_string_lossy().to_string();
        let old_spec = BundleSpec::from_record(rec, &layout, "inst2");
        let old_pkg = old_spec.package_json().unwrap();
        let old_patch = old_spec.cordis_patch().unwrap();
        let bundle_dir = layout.bundle_dir("inst2", &pk);
        atomic_write(&bundle_dir.join("package.json"), old_pkg.as_bytes()).unwrap();
        atomic_write(&bundle_dir.join("cordis.patch.yml"), old_patch.as_bytes()).unwrap();
        rec.managed_digest = bundle_digest(&old_pkg, &old_patch);
        rec.managed_fields_digest = managed_fields_digest(&old_spec.managed_fields());
        store_index(&layout, "inst2", &idx).unwrap();
        let tc = resolve_toolchain(&instance).expect("toolchain");
        let add_old = run_plugin_add(
            &tc,
            &instance.resolved_home(),
            "web",
            &bundle_dir,
            Duration::from_secs(120),
        );
        assert!(add_old.ok(), "{}", make_log_tail(&add_old.output).join(" | "));

        let st = maintenance_status(&settings, "inst2");
        assert_eq!(st.state, crate::integration::MaintenanceState::NeedsRepair, "{:?}", st);
        assert!(st.can_repair, "{:?}", st);
        let chk = check_registration(&settings, "inst2");
        assert_eq!(chk.code, MaintenanceCode::NeedsRepair, "{:?}", chk);
        let rep = repair_registration(&settings, "inst2");
        assert_eq!(rep.code, MaintenanceCode::Repaired, "{:?}", rep);
        assert!(rep.changed, "{:?}", rep);
        let (idx, _) = load_index(&layout, "inst2").unwrap();
        let rec = idx.profiles.get(&pk).unwrap();
        assert!(
            path_equals(Path::new(&rec.program_path), &layout.program),
            "{} vs {}",
            rec.program_path,
            layout.program.display()
        );
        let st = maintenance_status(&settings, "inst2");
        assert_eq!(st.state, crate::integration::MaintenanceState::WaitingConnection, "{:?}", st);
        assert_eq!(check_registration(&settings, "inst2").code, MaintenanceCode::Checked);

        // 后台检查合并：同一实例/Profile 的重复请求共享同一任务，不重复执行。
        let j1 = spawn_check_registration(settings.clone(), "inst2", || {});
        let j2 = spawn_check_registration(settings.clone(), "inst2", || {});
        assert!(
            Arc::ptr_eq(&j1.flight, &j2.flight),
            "重复检查应合并到同一后台任务"
        );
        let _ = j1.wait();
        let _ = j2.wait();

        // 再次模拟路径迁移并开启自动维护：检查应自动修复（仅路径变化且旧程序缺失）。
        let (mut idx, _) = load_index(&layout, "inst2").unwrap();
        let rec = idx.profiles.get_mut(&pk).unwrap();
        rec.program_path = old_prog.to_string_lossy().to_string();
        let old_spec = BundleSpec::from_record(rec, &layout, "inst2");
        let old_pkg = old_spec.package_json().unwrap();
        let old_patch = old_spec.cordis_patch().unwrap();
        atomic_write(&bundle_dir.join("package.json"), old_pkg.as_bytes()).unwrap();
        atomic_write(&bundle_dir.join("cordis.patch.yml"), old_patch.as_bytes()).unwrap();
        rec.managed_digest = bundle_digest(&old_pkg, &old_patch);
        rec.managed_fields_digest = managed_fields_digest(&old_spec.managed_fields());
        store_index(&layout, "inst2", &idx).unwrap();
        let add_old = run_plugin_add(
            &tc,
            &instance.resolved_home(),
            "web",
            &bundle_dir,
            Duration::from_secs(120),
        );
        assert!(add_old.ok(), "{}", make_log_tail(&add_old.output).join(" | "));
        assert!(set_auto_maintenance(&settings, "inst2", true).ok);
        let auto_rep = check_registration(&settings, "inst2");
        assert_eq!(auto_rep.code, MaintenanceCode::Repaired, "{:?}", auto_rep);
        assert!(auto_rep.changed, "{:?}", auto_rep);
        let (idx, _) = load_index(&layout, "inst2").unwrap();
        let rec = idx.profiles.get(&pk).unwrap();
        assert!(path_equals(Path::new(&rec.program_path), &layout.program));
        assert!(rec.auto_maintenance);
        assert!(set_auto_maintenance(&settings, "inst2", false).ok);

        // 手改受管 Bundle：冲突、修复拒绝写入，保留用户现场。
        let patch_path = bundle_dir.join("cordis.patch.yml");
        let good_patch = fs::read_to_string(&patch_path).unwrap();
        fs::write(&patch_path, format!("{}# tampered\n", good_patch)).unwrap();
        let chk = check_registration(&settings, "inst2");
        assert_eq!(chk.code, MaintenanceCode::Conflict, "{:?}", chk);
        let rep = repair_registration(&settings, "inst2");
        assert_eq!(rep.code, MaintenanceCode::Conflict, "{:?}", rep);
        assert_eq!(fs::read_to_string(&patch_path).unwrap().matches("tampered").count(), 1);
        fs::write(&patch_path, good_patch).unwrap();
        assert_eq!(check_registration(&settings, "inst2").code, MaintenanceCode::Checked);

        // 正常删除：只解除本实例自己的注册，记录与 Bundle 清理，不留 Profile 痕迹。
        let removed = unregister_managed_for_instance("inst2").unwrap();
        assert_eq!(removed, 1);
        assert!(!layout.record_file("inst2").exists());
        assert!(!bundle_dir.exists());
        let manifest = read_profile_manifest(&profile_dir_for(&instance.resolved_home(), "web")).unwrap();
        assert!(!manifest.dependencies.contains_key(&names_for("inst2", "web").package_name));
        assert_eq!(
            maintenance_status(&settings, "inst2").state,
            crate::integration::MaintenanceState::Disabled
        );

        // 保留数据删除：档案与 Bundle/Profile 保留但停用，不能自动维护。
        let again = register(&settings, "inst2", &RegisterOptions::read_only());
        assert!(again.ok, "{:?}", again);
        let disabled = disable_managed_for_instance("inst2").unwrap();
        assert_eq!(disabled, 1);
        let (idx, _) = load_index(&layout, "inst2").unwrap();
        let rec = idx.profiles.get(&pk).unwrap();
        assert!(rec.disabled && !rec.auto_maintenance && rec.last_verified_at.is_none());
        assert!(bundle_dir.exists());
        assert_eq!(
            maintenance_status(&settings, "inst2").state,
            crate::integration::MaintenanceState::Disabled
        );
        assert_eq!(
            set_auto_maintenance(&settings, "inst2", true).code,
            MaintenanceCode::NotRegistered
        );
        assert_eq!(unregister_managed_for_instance("inst2").unwrap(), 1);
        assert!(!layout.record_file("inst2").exists());
    }

    /// M5.3 宿主证明端到端（IT=1）：真实 MCP 子进程 → 手势/直连/宿主实际 status / 过期回执。
    /// 需先把当前源码构建为启动器二进制，并通过 DSH_LAUNCH_CONSOLE_M53_EXE 传入。
    #[cfg(windows)]
    #[test]
    #[ignore = "requires the isolated M5 e2e environment (DSH_LAUNCH_CONSOLE_M5_IT=1) and DSH_LAUNCH_CONSOLE_M53_EXE"]
    fn e2e_host_status_proof_with_real_mcp_child() {
        assert_eq!(
            std::env::var("DSH_LAUNCH_CONSOLE_M5_IT").as_deref(),
            Ok("1"),
            "set DSH_LAUNCH_CONSOLE_M5_IT=1 and run in the isolated harness environment"
        );
        let exe = std::env::var("DSH_LAUNCH_CONSOLE_M53_EXE").expect("DSH_LAUNCH_CONSOLE_M53_EXE");
        let layout = Layout::from_env().expect("layout");
        let mut settings = Settings::default();
        settings.url = "http://127.0.0.1:3199".to_string();
        settings.profile = "web".to_string();
        settings.instances = vec![
            make_global_instance(),
            make_web_instance("inst2", "m53proof", 3096),
        ];
        let initial = register(&settings, "inst2", &RegisterOptions::read_only());
        assert!(initial.ok, "{:?}", initial);
        let (idx, _) = load_index(&layout, "inst2").unwrap();
        let reg_id = idx
            .profiles
            .get(&profile_key("web"))
            .unwrap()
            .registration_id
            .clone();
        let host_pid = std::process::id();
        let run1 = "m53-e2e-host-run-1";
        let test_home = settings.find_instance("inst2").unwrap().resolved_home();
        note_host_started("inst2", "web", &test_home, host_pid, run1).unwrap();

        // A) 只握手（initialize + tools/list）：等待连接，不能标已连接。
        let (mut child, mut stdin, mut reader) =
            start_mcp_child(&exe, &layout, "inst2", &reg_id, Some(run1));
        writeln!(
            stdin,
            "{}",
            serde_json::json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}})
        )
        .unwrap();
        stdin.flush().unwrap();
        let listed = read_mcp_response(&mut reader, 2);
        assert!(listed.get("error").is_none(), "tools/list failed: {}", listed);
        // 给宿主通知处理留出时间（真实宿主会长期保持进程；这里是 EOF 前的短暂等待）。
        std::thread::sleep(Duration::from_millis(300));
        drop(stdin);
        let _ = child.wait();
        let chk = check_registration(&settings, "inst2");
        assert_eq!(chk.status.evidence, ConnectionEvidence::Handshake, "{:?}", chk);
        assert_eq!(
            chk.status.state,
            crate::integration::MaintenanceState::WaitingConnection,
            "{:?}",
            chk
        );

        // B) 无宿主运行标识的直接 status：只能算直连，不算已连接。
        let (mut child, mut stdin, mut reader) =
            start_mcp_child(&exe, &layout, "inst2", &reg_id, None);
        mcp_status_call(&mut stdin, &mut reader);
        drop(stdin);
        let _ = child.wait();
        let chk = check_registration(&settings, "inst2");
        assert_eq!(chk.status.evidence, ConnectionEvidence::DirectProbe, "{:?}", chk);
        assert_eq!(
            chk.status.state,
            crate::integration::MaintenanceState::WaitingConnection,
            "{:?}",
            chk
        );

        // C) 当前宿主实际成功调用只读 status（子进程保持存活）：才算已连接。
        let (mut child, mut stdin, mut reader) =
            start_mcp_child(&exe, &layout, "inst2", &reg_id, Some(run1));
        mcp_status_call(&mut stdin, &mut reader);
        let chk = check_registration(&settings, "inst2");
        assert_eq!(chk.status.evidence, ConnectionEvidence::HostStatus, "{:?}", chk);
        assert_eq!(
            chk.status.state,
            crate::integration::MaintenanceState::Connected,
            "{:?}",
            chk
        );
        assert!(chk.status.last_verified_at.is_some());
        drop(stdin);
        let _ = child.wait();

        // D) 宿主重新启动（新运行标识）：旧回执过期，回到等待连接。
        let run2 = "m53-e2e-host-run-2";
        note_host_started("inst2", "web", &test_home, host_pid, run2).unwrap();
        let chk = check_registration(&settings, "inst2");
        assert_eq!(chk.status.evidence, ConnectionEvidence::StaleReceipt, "{:?}", chk);
        assert_eq!(
            chk.status.state,
            crate::integration::MaintenanceState::WaitingConnection,
            "{:?}",
            chk
        );
        note_host_stopped("inst2", host_pid, run2);
        assert_eq!(unregister_managed_for_instance("inst2").unwrap(), 1);
    }

    #[test]
    fn managed_fields_digest_normalizes_paths_and_ignores_launcher_comment() {
        let root = test_root("m53-digest");
        let layout = test_layout(&root);
        let instance = make_instance("inst2", "web", true, "");
        let names = names_for("inst2", "web");
        let spec = BundleSpec::from_layout(
            &layout,
            &instance,
            &names,
            "reg-digest",
            AuthorizationMode::ReadOnly,
        );
        let fields = spec.managed_fields();
        let digest = managed_fields_digest(&fields);

        let mut other_version = spec.clone();
        other_version.launcher_version = "9.9.9".to_string();
        assert_eq!(
            managed_fields_digest(&other_version.managed_fields()),
            digest,
            "启动器版本只出现在注释中，不应改变受管字段摘要"
        );
        let mut changed_args = fields.clone();
        changed_args.args.push("--allow-write".to_string());
        assert_ne!(managed_fields_digest(&changed_args), digest);
        let mut changed_env = fields.clone();
        changed_env
            .env
            .insert("EXTRA".to_string(), "1".to_string());
        assert_ne!(managed_fields_digest(&changed_env), digest);

        let mut only_command = fields.clone();
        let mut expected = fields.clone();
        only_command.command = "/old/launcher.exe".to_string();
        expected.command = "/new/launcher.exe".to_string();
        assert!(managed_fields_only_command_differs(&only_command, &expected));
        expected.args.push("extra".to_string());
        assert!(!managed_fields_only_command_differs(&only_command, &expected));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn composed_managed_parser_checks_ownership_fields_and_duplicates() {
        let row = "dsh-launcher-mcp-0000000000000001";
        let server = "dsh_launcher_inst2";
        let dump = format!(
            "# == base\n- id: other-entry\n  name: '@deepseek-ai/other'\n  config:\n    flag: true\n# == @dsh-launch-console/mcp\n- id: {row}\n  name: '@deepseek-ai/dsh-mcp-client'\n  config:\n    serverName: {server}\n    transport: stdio\n    command: 'C:\\Program Files\\Launcher\\dsh-launch-console.exe'\n    args:\n      - mcp\n    env:\n      DSH_LAUNCH_CONSOLE_INSTANCE: inst2\n      DSH_LAUNCH_CONSOLE_DATA: 'C:\\data\\console'\n    toolCallTimeoutMs: 90000\n    startupTimeoutMs: 30000\n    failOnStartupError: false\n"
        );
        let parsed = match parse_composed_managed(&dump, row, server) {
            ComposedManagedOutcome::Ok(fields) => fields,
            other => panic!("unexpected parse result: {:?}", other),
        };
        assert_eq!(parsed.command, r"C:\Program Files\Launcher\dsh-launch-console.exe");
        assert_eq!(parsed.args, vec!["mcp".to_string()]);
        assert_eq!(
            parsed.env.get("DSH_LAUNCH_CONSOLE_INSTANCE").map(String::as_str),
            Some("inst2")
        );
        assert_eq!(parsed.tool_call_timeout_ms, Some(90000));
        assert_eq!(parsed.fail_on_startup_error, Some(false));

        let duplicate = format!("{dump}{dump}");
        assert!(matches!(
            parse_composed_managed(&duplicate, row, server),
            ComposedManagedOutcome::Conflict(_)
        ));
        let foreign = dump.replace(row, "dsh-launcher-mcp-foreign");
        assert!(matches!(
            parse_composed_managed(&foreign, row, server),
            ComposedManagedOutcome::Conflict(_)
        ));
        let disabled = dump.replace(
            "    failOnStartupError: false\n",
            "    failOnStartupError: false\n  disabled: true\n",
        );
        assert_eq!(
            parse_composed_managed(&disabled, row, server),
            ComposedManagedOutcome::Disabled
        );
        let extra = dump.replace(
            "    failOnStartupError: false\n",
            "    failOnStartupError: false\n    mystery: true\n",
        );
        assert!(matches!(
            parse_composed_managed(&extra, row, server),
            ComposedManagedOutcome::Conflict(_)
        ));
        assert_eq!(
            parse_composed_managed("- id: other\n  config:\n    x: 1\n", row, server),
            ComposedManagedOutcome::Missing
        );
    }

    #[cfg(windows)]
    #[test]
    fn connection_evidence_needs_current_host_status_receipt() {
        let root = test_root("m53-proof");
        let layout = test_layout(&root);
        let instance = make_instance("inst2", "web", true, "");
        let names = names_for("inst2", "web");
        let reg_id = "reg-proof-1";
        let mut record = ProfileRegistration::new(
            &layout,
            &instance,
            &names,
            reg_id.to_string(),
            AuthorizationMode::ReadOnly,
            "raw-digest".to_string(),
            LEGACY_DSH_VERSION.to_string(),
            100,
            "registered".to_string(),
        );
        record.config_updated_at = 200;
        let host_pid = std::process::id();
        let run_hash = host_run_hash("host-run-test");
        let host_state = HostRunState {
            format_version: MAINTENANCE_FORMAT_VERSION,
            instance_id: "inst2".to_string(),
            profile: "web".to_string(),
            home: instance.resolved_home().to_string_lossy().to_string(),
            host_pid,
            run_hash: run_hash.clone(),
            started_at: 100,
            launcher_version: "0.5.0".to_string(),
        };
        fs::create_dir_all(layout.integration_dir("inst2")).unwrap();
        fs::write(
            layout.host_run_file("inst2"),
            serde_json::to_string(&host_state).unwrap(),
        )
        .unwrap();

        let handshake = McpHandshakeRecord {
            format_version: MAINTENANCE_FORMAT_VERSION,
            instance_id: "inst2".to_string(),
            registration_id: reg_id.to_string(),
            profile: "web".to_string(),
            mcp_pid: host_pid,
            mcp_started_at: 210,
            at: 211,
            client_name: Some("dsh-mcp-client".to_string()),
            client_version: Some("0.0.1".to_string()),
            host_pid: Some(host_pid),
            host_run_hash: Some(run_hash.clone()),
            host_linked: true,
        };
        atomic_write(
            &layout.handshake_file("inst2", reg_id),
            serde_json::to_string(&handshake).unwrap().as_bytes(),
        )
        .unwrap();
        let (evidence, running, verified) =
            classify_connection(&layout, "inst2", "web", &instance.resolved_home(), &record);
        assert_eq!(evidence, ConnectionEvidence::Handshake);
        assert!(running);
        assert_eq!(verified, None);

        let mut receipt = McpProofReceipt {
            format_version: MAINTENANCE_FORMAT_VERSION,
            instance_id: "inst2".to_string(),
            registration_id: reg_id.to_string(),
            profile: "web".to_string(),
            mcp_pid: host_pid,
            mcp_started_at: 210,
            status_at: 250,
            ok: true,
            host_pid: Some(host_pid),
            host_run_hash: Some(run_hash.clone()),
            host_linked: true,
        };
        atomic_write(
            &layout.receipt_file("inst2", reg_id),
            serde_json::to_string(&receipt).unwrap().as_bytes(),
        )
        .unwrap();
        let (evidence, running, verified) =
            classify_connection(&layout, "inst2", "web", &instance.resolved_home(), &record);
        assert_eq!(evidence, ConnectionEvidence::HostStatus);
        assert!(running);
        assert_eq!(verified, Some(250));

        // 直连/脱离宿主上下文的 status：不能算已连接。
        receipt.host_linked = false;
        receipt.host_run_hash = None;
        atomic_write(
            &layout.receipt_file("inst2", reg_id),
            serde_json::to_string(&receipt).unwrap().as_bytes(),
        )
        .unwrap();
        let (evidence, _, _) = classify_connection(&layout, "inst2", "web", &instance.resolved_home(), &record);
        assert_eq!(evidence, ConnectionEvidence::DirectProbe);

        // 旧宿主运行的过期回执。
        let _ = fs::remove_file(layout.handshake_file("inst2", reg_id));
        receipt.host_linked = true;
        receipt.host_run_hash = Some(host_run_hash("old-run"));
        atomic_write(
            &layout.receipt_file("inst2", reg_id),
            serde_json::to_string(&receipt).unwrap().as_bytes(),
        )
        .unwrap();
        let (evidence, _, _) = classify_connection(&layout, "inst2", "web", &instance.resolved_home(), &record);
        assert_eq!(evidence, ConnectionEvidence::StaleReceipt);

        // 修复前旧 MCP 进程的回执也不算当前连接。
        receipt.host_run_hash = Some(run_hash);
        receipt.mcp_started_at = 150;
        atomic_write(
            &layout.receipt_file("inst2", reg_id),
            serde_json::to_string(&receipt).unwrap().as_bytes(),
        )
        .unwrap();
        let (evidence, _, _) = classify_connection(&layout, "inst2", "web", &instance.resolved_home(), &record);
        assert_eq!(evidence, ConnectionEvidence::StaleReceipt);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn record_upgrade_is_compatible_but_move_and_copy_are_detected() {
        let root = test_root("m53-upgrade");
        let layout = test_layout(&root);
        let instance = make_instance("inst2", "web", true, "");
        let names = names_for("inst2", "web");
        let reg_id = "reg-upgrade-1";
        let mut record = ProfileRegistration::new(
            &layout,
            &instance,
            &names,
            reg_id.to_string(),
            AuthorizationMode::ReadOnly,
            "raw-digest".to_string(),
            LEGACY_DSH_VERSION.to_string(),
            100,
            "registered".to_string(),
        );
        record.launcher_version = "0.4.9".to_string();
        let old_spec = BundleSpec::from_record(&record, &layout, "inst2");
        let old_pkg = old_spec.package_json().unwrap();
        let old_patch = old_spec.cordis_patch().unwrap();
        let bundle_dir = layout.bundle_dir("inst2", &names.profile_key);
        fs::create_dir_all(&bundle_dir).unwrap();
        atomic_write(&bundle_dir.join("package.json"), old_pkg.as_bytes()).unwrap();
        atomic_write(&bundle_dir.join("cordis.patch.yml"), old_patch.as_bytes()).unwrap();
        record.managed_digest = bundle_digest(&old_pkg, &old_patch);
        record.managed_fields_digest = managed_fields_digest(&old_spec.managed_fields());
        verify_record_files(&record, &layout, &instance, &names, false)
            .expect("旧启动器版本生成的受管 Bundle 应仍可验证");

        let current = BundleSpec::from_layout(
            &layout,
            &instance,
            &names,
            reg_id,
            AuthorizationMode::ReadOnly,
        );
        assert_eq!(
            managed_fields_digest(&old_spec.managed_fields()),
            managed_fields_digest(&current.managed_fields()),
            "启动器版本只影响注释，受管字段摘要不变"
        );

        // 实例目录移动/复制后，绝对 home 或实例归属不匹配：不推断所有权，不自动修复。
        let mut moved = layout.clone();
        moved.app_data = root.join("moved-console-data");
        assert!(verify_record_files(&record, &moved, &instance, &names, false).is_err());
        let copied = make_instance("inst3", "web", true, "");
        let copied_names = names_for("inst3", "web");
        assert!(verify_record_files(&record, &layout, &copied, &copied_names, false).is_err());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn maintenance_events_are_sanitized_bounded_and_deduplicated() {
        let root = test_root("m53-events");
        let layout = test_layout(&root);
        for i in 0..(MAX_EVENTS + 10) {
            push_event(
                &layout,
                "inst2",
                "web",
                Some("reg-1"),
                MaintenanceEventLevel::Info,
                "check",
                format!("event {i} C:\\Users\\secret\\token=abc123"),
                None,
            )
            .unwrap();
        }
        let events = read_events(&layout, "inst2");
        assert_eq!(events.len(), MAX_EVENTS);
        assert!(events.iter().all(|e| !e.message.contains("secret")));
        assert!(events.iter().all(|e| !e.message.contains("abc123")));

        let small = test_root("m53-events-dedupe");
        let small_layout = test_layout(&small);
        push_event(
            &small_layout,
            "inst2",
            "web",
            Some("reg-1"),
            MaintenanceEventLevel::Success,
            "connected",
            "same message".to_string(),
            None,
        )
        .unwrap();
        push_event(
            &small_layout,
            "inst2",
            "web",
            Some("reg-1"),
            MaintenanceEventLevel::Success,
            "connected",
            "same message".to_string(),
            None,
        )
        .unwrap();
        assert_eq!(read_events(&small_layout, "inst2").len(), 1);
        push_event(
            &small_layout,
            "inst2",
            "tui",
            Some("reg-2"),
            MaintenanceEventLevel::Success,
            "connected",
            "same message".to_string(),
            None,
        )
        .unwrap();
        assert_eq!(read_events(&small_layout, "inst2").len(), 2);
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&small);
    }

    #[test]
    fn record_stays_valid_when_dsh_version_changes() {
        let root = test_root("record-version");
        let layout = test_layout(&root);
        let mut instance = make_instance("inst2", "web", true, "");
        let names = names_for("inst2", "web");
        let spec = BundleSpec::from_layout(
            &layout,
            &instance,
            &names,
            "reg-ver",
            AuthorizationMode::ReadOnly,
        );
        let pkg = spec.package_json().unwrap();
        let patch = spec.cordis_patch().unwrap();
        let bundle_dir = layout.bundle_dir("inst2", &names.profile_key);
        fs::create_dir_all(&bundle_dir).unwrap();
        atomic_write(&bundle_dir.join("package.json"), pkg.as_bytes()).unwrap();
        atomic_write(&bundle_dir.join("cordis.patch.yml"), patch.as_bytes()).unwrap();

        // 记录保存的是注册当时的 DSH 版本；升级目标 DSH 后不应因版本不同而被拒绝。
        for (record_version, target_version) in [
            ("0.3.0-rc.2", "0.3.0-rc.4"),
            ("0.3.0-rc.4", "0.4.0"),
            ("0.4.0", "0.4.0"),
            ("0.3.0-rc.2", "0.3.0-rc.2"),
        ] {
            instance.version = target_version.to_string();
            let record = ProfileRegistration::new(
                &layout,
                &instance,
                &names,
                "reg-ver".to_string(),
                AuthorizationMode::ReadOnly,
                bundle_digest(&pkg, &patch),
                record_version.to_string(),
                123,
                "已注册".to_string(),
            );
            verify_record_files(&record, &layout, &instance, &names, true)
                .unwrap_or_else(|e| panic!("record {record_version} vs target {target_version}: {e}"));
        }

        // 无效/缺失版本仍视为损坏记录并拒绝。
        for bad in ["", "not-a-version"] {
            let record = ProfileRegistration::new(
                &layout,
                &instance,
                &names,
                "reg-ver".to_string(),
                AuthorizationMode::ReadOnly,
                bundle_digest(&pkg, &patch),
                bad.to_string(),
                123,
                "已注册".to_string(),
            );
            assert!(
                verify_record_files(&record, &layout, &instance, &names, true).is_err(),
                "{bad:?}"
            );
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn manifest_only_managed_changed_rejects_unrelated_profile_edits() {
        let pkg = "@dsh-launch-console/mcp-p-web-abc";
        let before = br#"{"name":"dsh-profile-web","dependencies":{"other":"link:D:/other"},"dsh":{"profile":{"bundles":["@deepseek-ai/dsh-base","other"]}}}"#;
        let after = br#"{"name":"dsh-profile-web","dependencies":{"other":"link:D:/other","@dsh-launch-console/mcp-p-web-abc":"link:C:/bundle"},"dsh":{"profile":{"bundles":["@deepseek-ai/dsh-base","other","@dsh-launch-console/mcp-p-web-abc"]}}}"#;
        assert!(manifest_only_managed_changed(Some(before), after, pkg).is_ok());
        // 其它依赖被改动 → 不能当作只有受管条目变化。
        let changed_other = br#"{"name":"dsh-profile-web","dependencies":{"other":"link:D:/evil","@dsh-launch-console/mcp-p-web-abc":"link:C:/bundle"},"dsh":{"profile":{"bundles":["@deepseek-ai/dsh-base","other","@dsh-launch-console/mcp-p-web-abc"]}}}"#;
        assert!(manifest_only_managed_changed(Some(before), changed_other, pkg).is_err());
        // 其它 plugin 被移除 → 同样拒绝。
        let removed_other = br#"{"name":"dsh-profile-web","dependencies":{"@dsh-launch-console/mcp-p-web-abc":"link:C:/bundle"},"dsh":{"profile":{"bundles":["@deepseek-ai/dsh-base","@dsh-launch-console/mcp-p-web-abc"]}}}"#;
        assert!(manifest_only_managed_changed(Some(before), removed_other, pkg).is_err());
        // 首次初始化（无旧清单）允许（没有可比较的旧内容）。
        let fresh = br#"{"name":"dsh-profile-web","dependencies":{"@dsh-launch-console/mcp-p-web-abc":"link:C:/bundle"},"dsh":{"profile":{"bundles":["@deepseek-ai/dsh-base","@dsh-launch-console/mcp-p-web-abc"]}}}"#;
        assert!(manifest_only_managed_changed(None, fresh, pkg).is_ok());
    }

    #[test]
    fn profile_snapshot_restores_files_touched_by_plugin_add() {
        let root = test_root("snapshot");
        let profile_dir = root.join("profile");
        fs::create_dir_all(&profile_dir).unwrap();
        fs::write(profile_dir.join("package.json"), b"{\"name\":\"before\"}").unwrap();
        fs::write(profile_dir.join("cordis.patch.yml"), b"# user patch\n").unwrap();
        let snapshot = read_profile_snapshot(&profile_dir);
        // 模拟 plugin add 改写了 package.json / lock，并新建了 pnpm-workspace。
        fs::write(profile_dir.join("package.json"), b"{\"name\":\"after\"}").unwrap();
        fs::write(profile_dir.join("pnpm-lock.yaml"), b"lock").unwrap();
        fs::write(profile_dir.join("pnpm-workspace.yaml"), b"ws").unwrap();
        restore_profile_snapshot(&profile_dir, &snapshot).unwrap();
        assert_eq!(fs::read(profile_dir.join("package.json")).unwrap(), b"{\"name\":\"before\"}");
        assert_eq!(fs::read(profile_dir.join("cordis.patch.yml")).unwrap(), b"# user patch\n");
        assert!(!profile_dir.join("pnpm-lock.yaml").exists());
        assert!(!profile_dir.join("pnpm-workspace.yaml").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn external_host_detected_only_when_port_listens_without_launcher_host_run() {
        let root = test_root("external-host");
        let layout = test_layout(&root);
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let mut instance = make_instance("inst2", "web", true, "");
        instance.port = port;
        let settings = Settings { url: "http://127.0.0.1:1".to_string(), ..Default::default() };
        assert!(external_host_running(&settings, &layout, &instance));
        assert!(!launcher_host_running(&layout, &instance, "web"));
        // 写入匹配的 host-run 状态（当前进程 PID 存活）→ 视为启动器拉起的宿主，不算外部宿主。
        let run = "test-host-run";
        let state = HostRunState {
            format_version: MAINTENANCE_FORMAT_VERSION,
            instance_id: "inst2".to_string(),
            profile: "web".to_string(),
            home: instance.resolved_home().to_string_lossy().to_string(),
            host_pid: std::process::id(),
            run_hash: host_run_hash(run),
            started_at: 1,
            launcher_version: "test".to_string(),
        };
        fs::create_dir_all(layout.integration_dir("inst2")).unwrap();
        fs::write(layout.host_run_file("inst2"), serde_json::to_string(&state).unwrap()).unwrap();
        assert!(launcher_host_running(&layout, &instance, "web"));
        assert!(!external_host_running(&settings, &layout, &instance));
        drop(listener);
        let _ = fs::remove_dir_all(&root);
    }
}
