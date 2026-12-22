//! 持久化设置。

use serde::{Deserialize, Serialize};
use schemars::JsonSchema;

use crate::config;
use crate::i18n::Lang;
use crate::tr;

/// ✕ 按钮行为。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CloseAction {
    /// 最小化到系统托盘继续运行
    Tray,
    /// 直接退出（并关闭 DSH）
    Exit,
}

impl Default for CloseAction {
    fn default() -> Self {
        Self::Tray
    }
}

/// 界面风格。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThemeMode {
    /// 浅色（明亮）
    Light,
    /// 深色（高对比：不用灰字）
    Dark,
}

impl Default for ThemeMode {
    fn default() -> Self {
        Self::Light
    }
}

/// 全局实例的固定 id。
///
/// 侧栏里那一条**全局实例**是不可删除、版本也是固定的：它就是"用全局安装的那份
/// DSH、走默认安装目录（`~/.dsh`）"。所有其它实例都是它的对照——各自装各自的版本、
/// 各有各的 DSH_HOME，与全局、以及彼此之间完全隔离。
pub const GLOBAL_ID: &str = "global";

/// 实例的 MCP 模式：关闭（子实例默认）、只读自动注册、允许写入自动注册。
///
/// 选中 `ReadOnly` / `Write` 即表示授权自动注册，不再有额外的人工确认；
/// 权限只作用于该实例自己的 DSH_HOME + Profile，写入工具仍绑定调用者实例身份。
/// 全局实例固定为 `Write`（见 [`InstanceConfig::mcp_mode`] 与 [`Settings::normalize_global`]）。
/// 全局实例不能设为 `Off` / `ReadOnly`，子实例保持三态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema, Default)]
#[serde(rename_all = "snake_case")]
pub enum McpMode {
    /// 不注册 MCP（默认）。
    #[default]
    Off,
    /// 只读 MCP 自动注册。
    ReadOnly,
    /// 写入 MCP 自动注册。
    Write,
}

impl McpMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::ReadOnly => "read_only",
            Self::Write => "write",
        }
    }

    /// 解析 `off` / `read_only` / `write`（不区分首尾空白）。
    pub fn parse(text: &str) -> Option<Self> {
        match text.trim() {
            "off" => Some(Self::Off),
            "read_only" => Some(Self::ReadOnly),
            "write" => Some(Self::Write),
            _ => None,
        }
    }

    pub fn is_off(self) -> bool {
        matches!(self, Self::Off)
    }
}

/// 实例的 DSH 安装来源（0.5.1 的 W56 三态语义）。
///
/// - `None`：明确**不安装** DSH。该实例没有可用的 DSH，不能启动，也不会回落到全局安装。
/// - `Global`：使用全局安装的那一份（兼容旧设置里 `version == ""` 的语义；全局实例固定为此）。
/// - `Managed { version }`：使用该实例自管目录 `instances/<id>/versions/<version>` 里的那一份。
///
/// 持久化 JSON 形如 `{"source":"none"}` /
/// `{"source":"global"}` / `{"source":"managed","version":"0.3.0"}`，三态可明确区分。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "source", rename_all = "snake_case")]
pub enum DshInstallState {
    None,
    Global,
    Managed { version: String },
}

impl DshInstallState {
    pub fn managed_version(&self) -> Option<&str> {
        match self {
            Self::Managed { version } => Some(version.as_str()),
            _ => None,
        }
    }

    pub fn is_none(&self) -> bool {
        matches!(self, Self::None)
    }
}

/// 一个 DSH 实例的配置（不含运行时状态——那是 app 里的事）。
///
/// 多实例的核心就是这份结构：每个实例有自己的端口、profile 与 DSH 主目录，
/// 因此可以同时跑多个互不干扰的 DSH；`version` 为空表示用**全局安装**那一份，
/// 填了版本号就用启动器自管目录里装的那一份。
///
/// 唯一的例外是 [`GLOBAL_ID`] 那个全局实例：它被固定成
/// `version = ""` + `own_home = false` + `home = ""`，也就是
/// "全局安装 + 默认 DSH_HOME"。这不是"随便一个碰巧这么配的实例"，
/// 所以由 [`InstanceConfig::is_global`] 判定，并且每次 [`Settings::normalize_global`]
/// 都会把这几个字段掰回去——否则手工编辑设置文件就能做出一个"名字叫全局、
/// 实际跑别的版本"的实例，把"全局"这个词的含义搞乱。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(from = "InstanceConfigWire", into = "InstanceConfigWire")]
pub struct InstanceConfig {
    /// 稳定 id：用来定 DSH_HOME 与日志文件名，创建后不再变
    pub id: String,
    /// 界面上显示的名字（可改；全局实例固定为「全局实例」）
    pub name: String,
    /// 旧版兼容镜像字段：Managed 时等于版本号，None/Global 时为空串。
    /// 三态语义以 [`InstanceConfig::dsh_install`] / [`InstanceConfig::install_state`] 为准，
    /// 不再用空串区分「用全局」和「不安装」；读写设置时总会同步并写成显式三态。
    #[serde(default)]
    pub version: String,
    /// 显式安装来源（三态）。
    ///
    /// `Some(None)` 明确表示「不安装」。`None` 是旧设置兼容/旧构造方式的推断入口：
    /// `version` 为空按旧语义视作 `Global`，非空视作 `Managed { version }`。
    /// 通过 [`InstanceConfig::set_install_state`] 修改；持久化时总会写成显式的三态对象。
    pub dsh_install: Option<DshInstallState>,
    /// 监听端口
    pub port: u16,
    /// 这个实例用哪个 profile
    #[serde(default)]
    pub profile: String,
    /// 是否给这个实例单独一份 DSH_HOME
    ///
    /// 默认开：多个实例共用一份 profile 会被两边同时读写，互相打架。
    /// 关掉则回落到全局 `~/.dsh`（想共用同一套数据时才关）。
    /// 全局实例固定为 `false`——它用的就是默认安装目录。
    #[serde(default = "default_true")]
    pub own_home: bool,
    /// 自定义 DSH_HOME（留空则按 `own_home` 自动决定）
    #[serde(default)]
    pub home: String,
    /// MCP 模式。`None` 仅出现在 0.5.0 及更早的设置文件里：
    /// 加载时归一化为 `Some(...)`——全局实例固定允许写入并自动注册，子实例默认关闭。
    #[serde(default)]
    pub mcp: Option<McpMode>,
    /// 父实例 id：只记录「谁拉起的我」，不构成管理层级——
    /// 所有实例都是同一个扁平注册表里的对等节点。
    #[serde(default)]
    pub parent_id: Option<String>,
    /// 临时实例：用于验证，到 TTL 或父实例停止/删除时自动清理。
    #[serde(default)]
    pub ephemeral: bool,
    /// 创建时间（Unix 秒；0 表示未知，迁移来的老实例）。
    #[serde(default)]
    pub created_at: u64,
    /// 临时实例的存活时长（秒；0 = 用 [`DEFAULT_TTL_SECS`]）。
    #[serde(default)]
    pub ttl_secs: u64,
}

impl Default for InstanceConfig {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            version: String::new(),
            dsh_install: None,
            port: 0,
            profile: String::new(),
            own_home: false,
            home: String::new(),
            mcp: None,
            parent_id: None,
            ephemeral: false,
            created_at: 0,
            ttl_secs: 0,
        }
    }
}

/// 线格式镜像：读取旧设置（没有 `dsh_install` 字段）时按旧 `version` 语义推断；
/// 写出时 [`From<InstanceConfig> for InstanceConfigWire`] 总会带上显式三态。
#[derive(Debug, Clone, Serialize, Deserialize)]
struct InstanceConfigWire {
    id: String,
    name: String,
    #[serde(default)]
    version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    dsh_install: Option<DshInstallState>,
    port: u16,
    #[serde(default)]
    profile: String,
    #[serde(default = "default_true")]
    own_home: bool,
    #[serde(default)]
    home: String,
    #[serde(default)]
    mcp: Option<McpMode>,
    #[serde(default)]
    parent_id: Option<String>,
    #[serde(default)]
    ephemeral: bool,
    #[serde(default)]
    created_at: u64,
    #[serde(default)]
    ttl_secs: u64,
}

impl From<InstanceConfigWire> for InstanceConfig {
    fn from(w: InstanceConfigWire) -> Self {
        let mut cfg = InstanceConfig {
            id: w.id,
            name: w.name,
            version: w.version,
            dsh_install: None,
            port: w.port,
            profile: w.profile,
            own_home: w.own_home,
            home: w.home,
            mcp: w.mcp,
            parent_id: w.parent_id,
            ephemeral: w.ephemeral,
            created_at: w.created_at,
            ttl_secs: w.ttl_secs,
        };
        // 全局实例的 MCP 固定为允许写入；即使旧设置/外部 JSON 里写的是 off、
        // read_only 或缺失，反序列化后的有效配置也直接归一化。
        if cfg.is_global() {
            cfg.mcp = Some(McpMode::Write);
        }
        match w.dsh_install {
            // 唯一需要显式保留在内存里的状态：否则空 version 会被旧语义推断为 Global。
            Some(DshInstallState::None) => {
                cfg.version.clear();
                cfg.dsh_install = Some(DshInstallState::None);
            }
            // Global / Managed 可由 version 无歧义推出，内存里沿用旧的 None 表示
            // （这样既有直接给 version 赋值的旧代码/测试仍能正确工作）。
            Some(DshInstallState::Global) => cfg.set_install_state(DshInstallState::Global),
            Some(DshInstallState::Managed { version }) => {
                cfg.set_install_state(DshInstallState::Managed { version })
            }
            None => {} // 旧设置：空 version = Global，非空 = Managed
        }
        cfg
    }
}

impl From<InstanceConfig> for InstanceConfigWire {
    fn from(cfg: InstanceConfig) -> Self {
        // 持久化时永远写出显式三态（包括由旧字面量推断出的 Global / Managed）。
        let is_global = cfg.id == GLOBAL_ID;
        let state = cfg.install_state();
        let version = state.managed_version().unwrap_or("").to_string();
        InstanceConfigWire {
            id: cfg.id,
            name: cfg.name,
            version,
            dsh_install: Some(state),
            port: cfg.port,
            profile: cfg.profile,
            own_home: cfg.own_home,
            home: cfg.home,
            // 持久化/镜像同样强制全局实例为允许写入，不能把旧的 off/read_only 写回文件。
            mcp: if is_global { Some(McpMode::Write) } else { cfg.mcp },
            parent_id: cfg.parent_id,
            ephemeral: cfg.ephemeral,
            created_at: cfg.created_at,
            ttl_secs: cfg.ttl_secs,
        }
    }
}

fn default_true() -> bool {
    true
}

impl InstanceConfig {
    /// 是不是那个固定的全局实例。
    pub fn is_global(&self) -> bool {
        self.id == GLOBAL_ID
    }

    /// 当前有效的安装三态。`dsh_install == None` 时按旧语义从 `version` 推断：
    /// 空 = Global，非空 = Managed(version)。
    pub fn install_state(&self) -> DshInstallState {
        match &self.dsh_install {
            Some(s) => s.clone(),
            None => {
                let v = self.version.trim();
                if v.is_empty() {
                    DshInstallState::Global
                } else {
                    DshInstallState::Managed { version: v.to_string() }
                }
            }
        }
    }

    /// 是否明确处于「不安装 DSH」状态。
    pub fn is_uninstalled(&self) -> bool {
        self.install_state().is_none()
    }

    /// 设置显式安装状态，并保持旧 `version` 镜像字段一致。
    pub fn set_install_state(&mut self, state: DshInstallState) {
        match state {
            DshInstallState::None => {
                self.version.clear();
                self.dsh_install = Some(DshInstallState::None);
            }
            DshInstallState::Global => {
                self.version.clear();
                self.dsh_install = None;
            }
            DshInstallState::Managed { version } => {
                self.version = version.trim().to_string();
                self.dsh_install = None;
            }
        }
    }

    pub fn set_install_none(&mut self) {
        self.set_install_state(DshInstallState::None);
    }

    pub fn set_install_global(&mut self) {
        self.set_install_state(DshInstallState::Global);
    }

    pub fn set_managed_version(&mut self, version: impl Into<String>) {
        self.set_install_state(DshInstallState::Managed { version: version.into() });
    }

    /// 这个实例实际用的 DSH_HOME。
    ///
    /// 优先级：显式填的 `home` > 独立 home（按 id 派生） > 全局 `~/.dsh`。
    pub fn resolved_home(&self) -> std::path::PathBuf {
        let custom = self.home.trim();
        if !custom.is_empty() {
            return config::normalized_home_path(std::path::Path::new(custom));
        }
        if self.own_home {
            config::normalized_home_path(&config::instance_home_dir(&self.id))
        } else {
            config::normalized_home_path(&config::dsh_home())
        }
    }

    /// 是否显式自定义了 DSH_HOME。
    pub fn has_custom_home(&self) -> bool {
        !self.home.trim().is_empty()
    }

    /// 当前 MCP 模式：全局实例固定允许写入；子实例默认关闭（读取旧设置时缺失按关闭）。
    pub fn mcp_mode(&self) -> McpMode {
        if self.is_global() {
            McpMode::Write
        } else {
            self.mcp.unwrap_or(McpMode::Off)
        }
    }

    /// 这个实例的服务日志（token 也从这里解析）。
    pub fn log_path(&self) -> std::path::PathBuf {
        config::instance_server_log(&self.id)
    }

    /// 监听地址（跟着设置里的 host 走，只换端口）。
    pub fn url(&self, host: &str) -> String {
        format!("http://{}:{}", host, self.port)
    }

    pub fn profile_or_default(&self) -> String {
        let p = self.profile.trim();
        if p.is_empty() {
            config::DEFAULT_PROFILE.to_string()
        } else {
            p.to_string()
        }
    }
}

/// 启动器设置。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Settings {
    /// DSH Web UI 地址
    pub url: String,
    /// 使用的 profile
    pub profile: String,
    /// ✕ 按钮行为
    pub close_action: CloseAction,
    /// 启动 DSH 后自动打开浏览器
    pub auto_open_browser: bool,
    /// 界面风格。加 default 是为了老设置文件（没有这个键）也能正常读出来
    #[serde(default)]
    pub theme: ThemeMode,
    /// 界面语言（中文 / English）。
    ///
    /// 老设置文件没有这个键时按中文读（`Lang::default()`）；**全新安装**则跟系统
    /// 区域走，见 `load()`。
    #[serde(default)]
    pub language: Lang,
    /// 实例列表（0.3.1 起）。空数组表示还没建过实例，`load()` 会按老设置补一个。
    #[serde(default)]
    pub instances: Vec<InstanceConfig>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            url: config::DEFAULT_URL.to_string(),
            profile: config::DEFAULT_PROFILE.to_string(),
            close_action: CloseAction::Tray,
            auto_open_browser: true,
            theme: ThemeMode::Light,
            language: Lang::default(),
            instances: Vec::new(),
        }
    }
}

/// 控制面的配额：实例总数（不含全局实例）、同时运行数、嵌套深度。
///
/// 验证用的实例各有自己的 DSH_HOME 与版本（每个几百 MB），配额同时防
/// 端口耗尽、磁盘吃满和 agent 递归创建把机器拖死。
pub const MAX_INSTANCES: usize = 8;
pub const MAX_RUNNING: usize = 4;
pub const MAX_DEPTH: usize = 3;
/// 临时实例的默认存活时长：30 分钟。
pub const DEFAULT_TTL_SECS: u64 = 30 * 60;

/// 递归拷贝一棵目录树（跨盘符搬不了时用它兜底）。
fn copy_tree(src: &std::path::Path, dst: &std::path::Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dst)?;
    for e in std::fs::read_dir(src)?.flatten() {
        let from = e.path();
        let to = dst.join(e.file_name());
        if e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            copy_tree(&from, &to)?;
        } else {
            std::fs::copy(&from, &to)?;
        }
    }
    Ok(())
}

impl Settings {
    /// 轻量读取当前界面语言（供 CLI/MCP 等非 GUI 进程在输出本地化消息前设置 i18n）。
    /// 只读设置文件，不触发迁移/归一化；缺失或损坏时与 `load()` 一样回退系统语言。
    pub fn load_language() -> Lang {
        match std::fs::read_to_string(config::settings_file()) {
            Ok(txt) => serde_json::from_str::<Settings>(&txt)
                .map(|s| s.language)
                .unwrap_or_else(|_| Lang::from_system()),
            Err(_) => Lang::from_system(),
        }
    }

    /// 读取设置。优先级：环境变量 > settings.json > 默认值。
    ///
    /// `DSH_LAUNCH_CONSOLE_URL` 连界面一起覆盖（不只是自检）：这样可以用
    /// 独立互斥体 + 独立端口并存一个测试实例，绝不碰正在用的会话。
    pub fn load() -> Self {
        let path = config::settings_file();
        let mut s = match std::fs::read_to_string(&path)
            .ok()
            .and_then(|t| serde_json::from_str::<Settings>(&t).ok())
        {
            Some(s) => s,
            // 全新安装（还没有设置文件）：界面语言先跟系统区域走，
            // 之后一律以下拉框里选的那份为准
            None => Self { language: Lang::from_system(), ..Default::default() },
        };
        if let Some(url) = config::env_nonempty("DSH_LAUNCH_CONSOLE_URL") {
            s.url = url;
        }
        s.migrate_instances();
        s.normalize_global();
        s.normalize_mcp_modes();
        s.dedupe_instance_names();
        // 存储布局迁移放在最后：它要按最终确定下来的实例列表去搬文件
        s.migrate_storage_layout();
        s
    }

    /// 把旧版（0.3.1 开发期）的"共用版本库 + 独立 homes 根"搬进各实例自己的目录。
    ///
    /// 旧布局：`<data>/versions/<版本>`（所有实例共用一份）、`<data>/homes/<id>`（各自的 home）。
    /// 新布局：`<data>/instances/<id>/{home, versions/<版本>}`（一个实例一个目录，
    /// 删实例时能一次删干净）。
    ///
    /// 做法：哪个实例的配置指着某个共用版本，就把那份**搬**给它；有两个实例指着同一个版本时，
    /// 第一个搬、后面的拷贝一份（因为新布局下不共用，必须各有一份）。
    /// 幂等：目标已存在就跳过；全部搬完且共用库里没剩东西时，把老的共用目录删掉。
    ///
    /// 这里刻意只做"能安全做对"的部分：搬不动（占用、权限）就保留原样并记日志，
    /// 宁可让那个实例暂时回到"没装这个版本"（界面上会提示重新装），也不要半搬半留把数据搞坏。
    pub fn migrate_storage_layout(&mut self) {
        let legacy_versions = config::legacy_versions_dir();
        if legacy_versions.is_dir() {
            // 收集"谁要用哪个版本"：按版本号分组，保持实例顺序（第一个搬、其余拷贝）
            let mut wanted: Vec<(String, String)> = Vec::new(); // (实例 id, 版本)
            for inst in &self.instances {
                if inst.is_global() {
                    continue; // 全局实例用的是全局安装那一份，与共用库无关
                }
                let v = inst.version.trim();
                if !v.is_empty() && config::is_safe_version(v) {
                    wanted.push((inst.id.clone(), v.to_string()));
                }
            }
            let mut moved_any: Vec<String> = Vec::new();
            for (id, v) in &wanted {
                let src = legacy_versions.join(v);
                let dst = config::instance_version_dir(id, v);
                if !src.is_dir() || dst.exists() {
                    continue;
                }
                if std::fs::rename(&src, &dst).is_ok() {
                    moved_any.push(v.clone());
                } else if copy_tree(&src, &dst).is_ok() {
                    moved_any.push(v.clone());
                } else {
                    config::log(&format!(
                        "storage migration: 无法把共用版本 {} 搬给实例 {}，保留原样",
                        v, id
                    ));
                }
            }
            // 共用库里已经空了（所有被引用的版本都搬走/拷走了）→ 删掉老目录
            let still_referenced: Vec<&String> = wanted
                .iter()
                .map(|(_, v)| v)
                .filter(|v| legacy_versions.join(v).is_dir())
                .collect();
            if still_referenced.is_empty() {
                let _ = std::fs::remove_dir_all(&legacy_versions);
            }
            if !moved_any.is_empty() {
                config::log(&format!(
                    "storage migration: 把共用版本搬进实例目录 {:?}",
                    moved_any
                ));
            }
        }

        // 老的 `homes/<id>` → `instances/<id>/home`
        for inst in &self.instances {
            let old = config::legacy_home_dir(&inst.id);
            let new = config::instance_home_dir(&inst.id);
            if old.is_dir() && !new.exists() {
                if let Some(parent) = new.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                if std::fs::rename(&old, &new).is_err() && copy_tree(&old, &new).is_err() {
                    config::log(&format!(
                        "storage migration: 无法把 {} 搬到 {}，保留原样",
                        old.display(),
                        new.display()
                    ));
                }
            }
        }
        let legacy_homes = config::app_data_dir().join("homes");
        if legacy_homes.is_dir() {
            // 空了才删（里面还有东西说明有实例没搬成功）
            let empty = std::fs::read_dir(&legacy_homes)
                .map(|rd| rd.flatten().next().is_none())
                .unwrap_or(false);
            if empty {
                let _ = std::fs::remove_dir_all(&legacy_homes);
            }
        }
    }

    /// 全局实例的出厂配置。
    pub fn global_instance(port: u16, profile: &str) -> InstanceConfig {
        InstanceConfig {
            id: GLOBAL_ID.to_string(),
            name: tr!("全局实例").to_string(),
            // 空版本 = 用全局安装那一份；这正是"全局实例"的定义
            version: String::new(),
            dsh_install: None,
            port,
            profile: profile.to_string(),
            // 用默认安装目录 ~/.dsh，不另开一份
            own_home: false,
            home: String::new(),
            mcp: Some(McpMode::Write),
            ..Default::default()
        }
    }

    /// 老设置文件（0.2.5 及以前）没有 `instances`，而那时 `url` / `profile`
    /// 就是"当前那个实例"的全部描述。这里把它补成**全局实例**，
    /// 让升级后行为与升级前**完全一致**：同一个端口、同一个 profile、同一份全局安装。
    pub fn migrate_instances(&mut self) {
        // 0.3.1 之前这条叫 "default"；统一改名为 "global"，
        // 免得同一个东西在设置文件里有两个名字（旧设置文件升级上来会遇到）。
        for i in &mut self.instances {
            if i.id == "default" {
                i.id = GLOBAL_ID.to_string();
            }
        }
        // 万一新旧两个 id 同时存在（手工编辑过），只留一个
        let mut seen_global = false;
        self.instances.retain(|i| {
            if i.is_global() {
                if seen_global {
                    return false;
                }
                seen_global = true;
            }
            true
        });

        if self.instances.iter().any(|i| i.is_global()) {
            return;
        }
        // 有别的实例但没全局实例 → 把全局实例插到最前面（它永远排第一）
        let (_, port) = self.host_port();
        let g = Self::global_instance(port, &self.profile);
        self.instances.insert(0, g);
    }

    /// 把全局实例的那几个"定义性字段"掰回固定值。
    ///
    /// 每次加载都跑一遍：设置文件是可以手工编辑的，而这个实例的语义
    /// （全局安装 + 默认 DSH_HOME）必须唯一，否则"全局"就名不副实了。
    /// 名字也一并固定——它不是一个可随意改名的普通实例。
    pub fn normalize_global(&mut self) {
        let fixed_name = tr!("全局实例").to_string();
        for i in &mut self.instances {
            if !i.is_global() {
                continue;
            }
            i.set_install_global();
            i.own_home = false;
            i.home.clear();
            // 全局实例固定允许写入 MCP；旧设置里的 off/read_only/缺失都在加载时修复。
            i.mcp = Some(McpMode::Write);
            if i.name != fixed_name {
                i.name = fixed_name.clone();
            }
        }
    }

    /// 归一化 MCP 模式：全局实例无论旧值是什么都强制为允许写入（启动时自动注册）；
    /// 子实例只补齐 0.5.0 设置里缺失的值为关闭，显式保存过的 off/只读/写入保持不变。
    pub fn normalize_mcp_modes(&mut self) {
        for i in &mut self.instances {
            if i.is_global() {
                i.mcp = Some(McpMode::Write);
            } else if i.mcp.is_none() {
                i.mcp = Some(McpMode::Off);
            }
        }
    }

    /// 校验 Profile 名：只能包含字母、数字、连字符和下划线（另允许 `.`，
    /// 但不能以 `.` 开头/结尾，避免路径语义）。返回 trim 后的名字。
    pub fn validate_profile_name(profile: &str) -> Result<String, String> {
        let p = profile.trim();
        if p.is_empty() {
            return Err(tr!("Profile 不能为空").to_string());
        }
        if p.chars().count() > 48 {
            return Err(tr!("Profile 最长 48 个字符").to_string());
        }
        if p.starts_with('.') || p.ends_with('.') || p == "." || p == ".." {
            return Err(tr!("Profile 只能包含字母、数字、连字符、下划线和 ASCII 点号 .（点号不能在开头或结尾）").to_string());
        }
        if !p
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        {
            return Err(tr!("Profile 只能包含字母、数字、连字符、下划线和 ASCII 点号 .（点号不能在开头或结尾）").to_string());
        }
        let upper = p.to_ascii_uppercase();
        let reserved = matches!(
            upper.as_str(),
            "CON" | "PRN" | "AUX" | "NUL"
        ) || (upper.len() == 4
            && (upper.starts_with("COM") || upper.starts_with("LPT"))
            && upper.as_bytes()[3].is_ascii_digit());
        if reserved {
            return Err(tr!("Profile 名与系统保留名冲突").to_string());
        }
        Ok(p.to_string())
    }

    /// 在同一规范化 DSH_HOME 下找使用 `profile` 的其它实例（大小写不敏感）。
    pub fn profile_conflict(
        &self,
        home: &std::path::Path,
        profile: &str,
        except_id: Option<&str>,
    ) -> Option<&InstanceConfig> {
        let key = config::normalized_home_key(home);
        let p = profile.trim().to_lowercase();
        self.instances.iter().find(|i| {
            Some(i.id.as_str()) != except_id
                && i.profile_or_default().trim().to_lowercase() == p
                && config::normalized_home_key(&i.resolved_home()) == key
        })
    }

    /// 找使用该规范化 DSH_HOME 的其它实例（不同实例不得共享 HOME）。
    pub fn home_conflict(
        &self,
        home: &std::path::Path,
        except_id: Option<&str>,
    ) -> Option<&InstanceConfig> {
        let key = config::normalized_home_key(home);
        self.instances.iter().find(|i| {
            Some(i.id.as_str()) != except_id && config::normalized_home_key(&i.resolved_home()) == key
        })
    }

    /// 校验「同一 DSH_HOME 下 Profile 唯一」并返回 trim 后的 Profile。
    pub fn validate_profile_for_home(
        &self,
        home: &std::path::Path,
        profile: &str,
        except_id: Option<&str>,
    ) -> Result<String, String> {
        let p = Self::validate_profile_name(profile)?;
        if let Some(other) = self.profile_conflict(home, &p, except_id) {
            if other.is_global() {
                return Err(format!(
                    "{}「{}」",
                    tr!("不能使用全局实例的 Profile"),
                    p
                ));
            }
            return Err(format!(
                "{}：{}",
                tr!("同一 DSH_HOME 下已有实例使用这个 Profile"),
                other.name
            ));
        }
        Ok(p)
    }

    /// 校验 DSH_HOME 是否与其它实例冲突（规范化后比较，含全局实例）。
    pub fn validate_home_for_instance(
        &self,
        home: &std::path::Path,
        except_id: Option<&str>,
    ) -> Result<(), String> {
        if let Some(other) = self.home_conflict(home, except_id) {
            return Err(format!(
                "{}（实例「{}」）",
                tr!("该 DSH_HOME 已被其它实例使用"),
                other.name
            ));
        }
        Ok(())
    }

    /// 自动生成同一 DSH_HOME 下唯一、且不占用已有 Profile 目录的 Profile 名。
    /// 默认从 `lc-<id>` 起，冲突时追加 `-2`、`-3`…。
    pub fn suggest_unique_profile(
        &self,
        home: &std::path::Path,
        base: &str,
        except_id: Option<&str>,
    ) -> String {
        let mut base = Self::validate_profile_name(base).unwrap_or_else(|_| "lc-profile".to_string());
        if base.len() > 40 {
            base.truncate(40);
        }
        let home_key = config::normalized_home_key(home);
        let disk_taken = |name: &str| -> bool {
            let dir = home.join("profiles");
            // Windows 大小写不敏感：直接 read_dir 比对，避免依赖文件系统是否区分大小写。
            match std::fs::read_dir(&dir) {
                Ok(rd) => rd.flatten().any(|e| {
                    e.file_name().to_string_lossy().to_lowercase() == name.to_lowercase()
                }),
                Err(_) => false,
            }
        };
        let instance_taken = |name: &str| -> bool {
            let lower = name.to_lowercase();
            self.instances.iter().any(|i| {
                Some(i.id.as_str()) != except_id
                    && i.profile_or_default().trim().to_lowercase() == lower
                    && config::normalized_home_key(&i.resolved_home()) == home_key
            })
        };
        let mut n = 1usize;
        loop {
            let candidate = if n == 1 { base.clone() } else { format!("{}-{}", base, n) };
            if !instance_taken(&candidate) && !disk_taken(&candidate) {
                return candidate;
            }
            n += 1;
            if n > 9999 {
                return format!("{}-{}", base, std::process::id());
            }
        }
    }

    /// 旧配置是否与其它实例共用 HOME（或共用同一 HOME 下的 Profile）：
    /// 命中时返回对方实例名。这是「遗留共享环境」的判定依据。
    pub fn shared_environment_with(&self, instance: &InstanceConfig) -> Option<String> {
        let key = config::normalized_home_key(&instance.resolved_home());
        self.instances
            .iter()
            .find(|i| {
                i.id != instance.id && config::normalized_home_key(&i.resolved_home()) == key
            })
            .map(|i| i.name.clone())
    }

    /// 实例名规范：trim 后 1~40 个字符、不能含控制字符与换行。
    pub fn normalize_instance_name(name: &str) -> Result<String, String> {
        let name = name.trim();
        if name.is_empty() {
            return Err(tr!("实例名不能为空").to_string());
        }
        if name.chars().count() > 40 {
            return Err(tr!("实例名最长 40 个字符").to_string());
        }
        if name.chars().any(|c| c.is_control()) {
            return Err(tr!("实例名不能包含控制字符或换行").to_string());
        }
        Ok(name.to_string())
    }

    /// 大小写不敏感地找重名；`except_id` 用于改名时排除自己。
    pub fn name_conflict(&self, name: &str, except_id: Option<&str>) -> Option<&InstanceConfig> {
        let name = name.trim().to_lowercase();
        self.instances.iter().find(|i| {
            Some(i.id.as_str()) != except_id && i.name.trim().to_lowercase() == name
        })
    }

    /// 校验一个实例名能不能用；返回 trim 后的名字。
    pub fn validate_instance_name(
        &self,
        name: &str,
        except_id: Option<&str>,
    ) -> Result<String, String> {
        let name = Self::normalize_instance_name(name)?;
        if Self::is_reserved_instance_name(&name) {
            return Err(tr!(
                "实例名不能使用 global 或 instN 形式（会与实例 id 混淆）"
            )
            .to_string());
        }
        if let Some(other) = self.name_conflict(&name, except_id) {
            return Err(format!(
                "{}（与实例「{}」重名）",
                tr!("实例名已被占用"),
                other.name
            ));
        }
        Ok(name)
    }

    /// 这个名字是否与「实例 id 形态」冲突（`global` / `instN`）。
    pub fn is_reserved_instance_name(name: &str) -> bool {
        let lower = name.trim().to_lowercase();
        if lower == GLOBAL_ID {
            return true;
        }
        lower
            .strip_prefix("inst")
            .map(|rest| !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()))
            .unwrap_or(false)
    }

    /// 按 id 或**唯一名字**（大小写不敏感）定位实例。
    pub fn find_instance(&self, key: &str) -> Option<&InstanceConfig> {
        let key = key.trim();
        if let Some(i) = self.instances.iter().find(|i| i.id == key) {
            return Some(i);
        }
        let lower = key.to_lowercase();
        self.instances
            .iter()
            .find(|i| i.name.trim().to_lowercase() == lower)
    }

    /// 实例的嵌套深度：全局/无 parent = 0。
    pub fn depth_of(&self, id: &str) -> usize {
        let mut depth = 0usize;
        let mut cur = id.to_string();
        let mut guard = 0;
        while let Some(inst) = self.instances.iter().find(|i| i.id == cur) {
            let Some(parent) = inst.parent_id.as_deref() else { break };
            depth += 1;
            guard += 1;
            if guard > 16 {
                break; // 配置被手工改坏（环）时不死循环
            }
            cur = parent.to_string();
        }
        depth
    }

    /// 直接子实例 id（按注册表顺序）。
    pub fn children_of(&self, id: &str) -> Vec<String> {
        self.instances
            .iter()
            .filter(|i| i.parent_id.as_deref() == Some(id))
            .map(|i| i.id.clone())
            .collect()
    }

    /// `child` 是不是 `ancestor` 的后代（用于管理权限判定）。
    ///
    /// 全局实例是所有**存在且非全局**实例的母实例（不论 `parent_id`）；它不是任何
    /// 非全局实例的后代。非全局调用者仍只能沿自己的 `parent_id` 链管理后代。
    pub fn is_descendant_of(&self, child: &str, ancestor: &str) -> bool {
        let Some(child_cfg) = self.instances.iter().find(|i| i.id == child) else {
            return false;
        };
        if child_cfg.is_global() {
            return false;
        }
        if ancestor == GLOBAL_ID {
            return true;
        }
        let mut cur = child.to_string();
        let mut guard = 0;
        loop {
            let Some(inst) = self.instances.iter().find(|i| i.id == cur) else {
                return false;
            };
            let Some(parent) = inst.parent_id.as_deref() else {
                return false;
            };
            if parent == ancestor {
                return true;
            }
            guard += 1;
            if guard > 16 {
                return false;
            }
            cur = parent.to_string();
        }
    }

    /// 端口校验：范围 1024~65535，且不能被别的实例占用。
    pub fn validate_port(&self, port: u16, except_id: Option<&str>) -> Result<u16, String> {
        if port < 1024 {
            return Err(tr!("端口必须 >= 1024").to_string());
        }
        if let Some(other) = self
            .instances
            .iter()
            .find(|i| i.port == port && Some(i.id.as_str()) != except_id)
        {
            return Err(format!(
                "{}（实例「{}」已用 {}）",
                tr!("端口已被占用"),
                other.name,
                port
            ));
        }
        Ok(port)
    }

    /// 加载时保证实例名唯一：重复的按顺序加「 (2)」「 (3)」后缀并记日志。
    ///
    /// 旧配置里可能已经有重名（0.4.0 之前没有唯一性约束）。这里只改名字、
    /// 不动 id 与其它字段，保证数据目录不被重建。
    pub fn dedupe_instance_names(&mut self) {
        let mut used: std::collections::HashSet<String> = std::collections::HashSet::new();
        // 全局实例先占住名字，别的实例不能占用
        for inst in self.instances.iter_mut().filter(|i| i.is_global()) {
            let name = if inst.name.trim().is_empty() {
                tr!("全局实例").to_string()
            } else {
                inst.name.trim().to_string()
            };
            inst.name = name.clone();
            used.insert(name.to_lowercase());
        }
        for inst in self.instances.iter_mut().filter(|i| !i.is_global()) {
            let base = if inst.name.trim().is_empty() {
                inst.id.clone()
            } else {
                inst.name.trim().to_string()
            };
            let mut candidate = base.clone();
            let mut n = 2;
            while used.contains(&candidate.to_lowercase()) {
                candidate = format!("{} ({})", base, n);
                n += 1;
            }
            if candidate != inst.name {
                config::log(&format!(
                    "instance name dedupe: {} -> {}",
                    inst.name, candidate
                ));
                inst.name = candidate;
            }
            used.insert(inst.name.to_lowercase());
        }
    }

    /// 找一个当前没被占用的端口：从 `from` 起往上试。
    ///
    /// 只看自己的实例列表——别的程序占了哪个端口这里查不到，
    /// 真正的冲突由启动失败时的报错兜住。
    pub fn next_free_port(&self, from: u16) -> u16 {
        let used: Vec<u16> = self.instances.iter().map(|i| i.port).collect();
        let mut p = from.max(1024);
        while used.contains(&p) && p < 65535 {
            p += 1;
        }
        p
    }

    /// 新的实例用哪个端口：从「已有端口的最大值 + 1」开始往上找。
    ///
    /// 不能从默认 3080 往上试——默认实例就占着 3080，那样新建的实例会
    /// 一路撞到它的端口上去（曾经写成 `host_port().1 + 1`，而 host_port 读的是
    /// `url` 字段，跟实例列表无关，于是新实例会和默认实例抢同一个端口）。
    pub fn suggest_port(&self) -> u16 {
        let base = self
            .instances
            .iter()
            .map(|i| i.port)
            .max()
            .unwrap_or_else(|| self.host_port().1);
        self.next_free_port(base.saturating_add(1))
    }

    /// 新建实例建议用哪个版本。
    ///
    /// **自建实例只用自己目录里的版本**（全局那一份是全局实例的），而新实例还什么都没有，
    /// 所以这里只能给一个"建议装哪个"：版本列表缓存里的 `latest`。
    /// 拿到之后如果不等于全局安装的版本，启动时会先去装（见 `App::start_instance`）。
    /// 缓存还没有（刚装好、还没查过版本列表）时返回空串，界面上会提示先去装一个。
    pub fn recommended_version(&self) -> String {
        crate::versions::load_cache()
            .map(|c| c.latest)
            .filter(|l| !l.trim().is_empty())
            .unwrap_or_default()
    }

    /// 新建一个实例配置（端口自动挑一个没被自己占用的）。
    ///
    /// `version` 由调用方给（通常传 [`Settings::recommended_version`]）：
    /// **自建实例只用自管版本**，所以新建时就该带一个版本号。做成参数而不是在这里
    /// 自己探测，是为了让这个函数保持**纯**——它会读目录、读版本缓存，
    /// 放在函数里会让单元测试的结果随机器状态变化。
    ///
    /// `id_free` 用来判断某个候选 id 还能不能用。除了"没有实例正占着这个 id"，
    /// 调用方还必须把**磁盘上已存在的实例数据目录**算进去（
    /// [`crate::config::existing_instance_ids`] 扫的 `instances/<id>` 与旧的
    /// `homes/<id>`）：只要那份目录还在，`inst2` 这个 id 就仍然对应着一个装满数据的
    /// 目录。新实例若复用了同一个 id，就会悄无声息地接管上一个实例的 profile 与登录凭据。
    pub fn new_instance(
        &self,
        name: String,
        version: String,
        id_free: impl Fn(&str) -> bool,
    ) -> InstanceConfig {
        // id 要与已有实例、以及磁盘上遗留的数据目录都区分开
        let mut n = self.instances.len() + 1;
        while !id_free(&format!("inst{}", n)) {
            n += 1;
        }
        let id = format!("inst{}", n);
        // 子实例默认使用启动器为该实例分配的独立 DSH_HOME（instances/<id>/home），
        // 不再继承全局 Profile，也不与全局实例或其它实例共享 HOME；
        // Profile 自动生成一个该 HOME 下唯一的名字。
        let home = config::instance_home_dir(&id);
        let profile = self.suggest_unique_profile(&home, &format!("lc-{}", id), None);
        InstanceConfig {
            id,
            name,
            version,
            port: self.suggest_port(),
            profile,
            own_home: true,
            home: String::new(),
            mcp: Some(McpMode::Off),
            ..Default::default()
        }
    }

    /// 保存设置。不新建目录（数据目录恒存在），写失败就算了——
    /// 设置丢了只影响下次启动的默认值，不该拖垮界面。
    pub fn save(&self) -> std::io::Result<()> {
        let txt = serde_json::to_string_pretty(self)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        std::fs::write(config::settings_file(), txt)
    }

    pub fn host_port(&self) -> (String, u16) {
        config::url_host_port(&self.url)
    }

    /// 把顶层 `url` / `profile` 镜像回**全局实例**的端口与 profile。
    ///
    /// 顶层这两个字段是历史入口（自检、托盘、旧逻辑还读它们），GUI 的
    /// `persist_instances` 又会用第一个实例回写它们；两边必须保持一致，
    /// 否则 CLI 改完 url/profile 会在下一次 GUI 持久化时被覆盖回去。
    pub fn sync_global_instance_mirror(&mut self) {
        let (_, port) = self.host_port();
        let profile = self.profile.trim().to_string();
        if let Some(g) = self.instances.iter_mut().find(|i| i.is_global()) {
            g.port = port;
            g.profile = profile;
            g.mcp = Some(McpMode::Write);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_settings_migrate_to_a_single_equivalent_instance() {
        // 模拟 0.2.5 的设置文件：没有 instances 字段
        let old = r#"{
          "url": "http://127.0.0.1:3199",
          "profile": "tui",
          "close_action": "tray",
          "auto_open_browser": false
        }"#;
        let mut s: Settings = serde_json::from_str(old).unwrap();
        assert!(s.instances.is_empty());
        s.migrate_instances();
        assert_eq!(s.instances.len(), 1);
        let i = &s.instances[0];
        assert_eq!(i.port, 3199, "端口要跟着老 url 走");
        assert_eq!(i.profile, "tui", "profile 要跟着老设置走");
        assert_eq!(i.version, "", "默认用全局安装那一份");
        assert!(!i.own_home, "老配置只有一份 ~/.dsh，迁移后不该突然换 home");
        assert_eq!(i.resolved_home(), config::dsh_home());
        // 迁移出来的那条就是全局实例（0.3.1 之前叫 default）
        assert!(i.is_global());
        assert_eq!(i.id, GLOBAL_ID);
    }

    /// 全局实例是"用全局安装那份 DSH"的唯一代表，必须永远存在，且排在第一位。
    #[test]
    fn global_instance_always_exists_first() {
        // 全新设置
        let mut s = Settings::default();
        s.migrate_instances();
        assert_eq!(s.instances.len(), 1);
        assert!(s.instances[0].is_global(), "第一条必须是全局实例");
        assert_eq!(s.instances[0].version, "");
        assert!(!s.instances[0].own_home);
        assert_eq!(s.instances[0].resolved_home(), config::dsh_home());

        // 已有别的实例、但缺全局实例 → 补到最前面
        let mut s2 = Settings::default();
        s2.instances = vec![InstanceConfig {
            id: "inst2".into(),
            name: "x".into(),
            version: "0.1.7-rc.1".into(),
            port: 3081,
            profile: "web".into(),
            own_home: true,
            home: String::new(),
            ..Default::default()
        }];
        s2.migrate_instances();
        assert_eq!(s2.instances.len(), 2);
        assert!(s2.instances[0].is_global(), "全局实例要补在最前面");
        assert_eq!(s2.instances[1].id, "inst2", "原有实例不能被挪走或改掉");
    }

    /// 设置文件是可以手工编辑的：全局实例的那几个定义性字段每次加载都要被掰回来，
    /// 否则"名字叫全局、实际跑别的版本"会让"全局"这个词失去意义。
    #[test]
    fn normalize_global_reinstates_its_fixed_fields() {
        let mut s = Settings::default();
        s.instances = vec![InstanceConfig {
            id: GLOBAL_ID.into(),
            name: "我改的名字".into(),
            version: "0.1.6-alpha.2".into(),
            port: 3080,
            profile: "web".into(),
            own_home: true,
            home: r"D:\somewhere-else".into(),
            mcp: Some(McpMode::ReadOnly),
            ..Default::default()
        }];
        s.normalize_global();
        let g = &s.instances[0];
        assert_eq!(g.version, "", "全局实例必须用全局安装那一份");
        assert!(!g.own_home, "全局实例必须用默认 DSH_HOME");
        assert_eq!(g.resolved_home(), config::dsh_home());
        assert_ne!(g.name, "我改的名字", "名字是固定的");
        assert_eq!(g.port, 3080, "端口是实例自己的事，不动它");
        assert_eq!(g.mcp, Some(McpMode::Write), "全局实例 MCP 固定为允许写入");
    }

    /// 归一化不能误伤普通实例
    #[test]
    fn normalize_global_leaves_other_instances_alone() {
        let mut s = Settings::default();
        s.instances = vec![
            Settings::global_instance(3080, "web"),
            InstanceConfig {
                id: "inst2".into(),
                name: "备用".into(),
                version: "0.1.7-rc.1".into(),
                port: 3081,
                profile: "tui".into(),
                own_home: true,
                home: String::new(),
                ..Default::default()
            },
        ];
        s.normalize_global();
        let o = &s.instances[1];
        assert_eq!(o.version, "0.1.7-rc.1", "普通实例的版本不能被清掉");
        assert!(o.own_home);
        assert_eq!(o.name, "备用");
        assert_eq!(o.profile, "tui");
    }

    /// 0.3.1 之前全局那条的 id 是 "default"：升级上来要改名，且不能变成两条。
    #[test]
    fn legacy_default_id_is_renamed_to_global() {
        let mut s = Settings::default();
        s.instances = vec![InstanceConfig {
            id: "default".into(),
            name: "默认实例".into(),
            version: String::new(),
            port: 3080,
            profile: "web".into(),
            own_home: false,
            home: String::new(),
            ..Default::default()
        }];
        s.migrate_instances();
        assert_eq!(s.instances.len(), 1, "不能变成两条");
        assert_eq!(s.instances[0].id, GLOBAL_ID);
        assert_eq!(s.instances[0].port, 3080, "端口要保住");
    }

    #[test]
    fn migrate_is_idempotent() {
        let mut s = Settings::default();
        s.migrate_instances();
        let first = s.instances.clone();
        s.migrate_instances();
        assert_eq!(s.instances.len(), 1);
        assert_eq!(s.instances[0].id, first[0].id);
    }

    #[test]
    fn new_instances_get_distinct_ports() {
        let mut s = Settings::default();
        s.url = "http://127.0.0.1:3080".into();
        s.migrate_instances();
        // 全局实例占用 3080（跟着老 url 走），这是对的
        assert_eq!(s.instances[0].port, 3080);
        assert!(s.instances[0].is_global());
        for n in ["a", "b", "c"] {
            let i = s.new_instance(n.to_string(), "0.1.7-rc.2".into(), |_| true);
            s.instances.push(i);
        }
        let ports: Vec<u16> = s.instances.iter().map(|i| i.port).collect();
        let mut uniq = ports.clone();
        uniq.sort();
        uniq.dedup();
        assert_eq!(ports.len(), uniq.len(), "端口不能重复: {:?}", ports);
        // 新建的实例必须避开已有端口，尤其不能撞上全局实例那个
        let new_ports: Vec<u16> = ports[1..].to_vec();
        assert!(
            !new_ports.contains(&3080),
            "新实例不该抢全局实例的 3080: {:?}",
            new_ports
        );
        assert_eq!(ports, vec![3080, 3081, 3082, 3083]);
    }

    /// 新建实例必须避开**磁盘上已存在数据**的 id，否则会直接接管那份
    /// profile、数据与登录凭据。
    ///
    /// 正常删除不会留残骸——删实例删的是 `instances/<id>` 整个目录
    /// （[`crate::config::remove_instance_dir`]）。这里模拟的是「删了一半」：
    /// 目录删除失败、手工删过设置、从备份还原等，那份数据仍在磁盘上。
    #[test]
    fn new_instance_skips_ids_with_leftover_homes() {
        let mut s = Settings::default();
        s.url = "http://127.0.0.1:3080".into();
        s.migrate_instances(); // 得到 default
        s.instances.push(s.clone().new_instance("b".into(), "0.1.7-rc.2".into(), |_| true)); // 得到 inst2

        // 现在模拟：inst2 的配置没了，但磁盘上还留着它的数据目录。
        // id 生成必须跳过 inst2，落到 inst3。
        let leftover = ["inst2".to_string()];
        let cfg = s.new_instance("c".into(), "0.1.7-rc.2".into(), |id| {
            !leftover.contains(&id.to_string())
        });
        assert_eq!(cfg.id, "inst3", "不能复用数据目录还留着的 inst2");
    }

    /// 反向确认：没有遗留目录时仍然从 inst2 开始（不要因为修 bug 把编号整体挪走）
    #[test]
    fn new_instance_uses_the_lowest_free_id() {
        let mut s = Settings::default();
        s.url = "http://127.0.0.1:3080".into();
        s.migrate_instances();
        let cfg = s.new_instance("b".into(), "0.1.7-rc.2".into(), |_| true);
        assert_eq!(cfg.id, "inst2");
    }

    #[test]
    fn instance_home_precedence() {
        let mut i = InstanceConfig {
            id: "abc".into(),
            name: "x".into(),
            version: String::new(),
            port: 3081,
            profile: "web".into(),
            own_home: true,
            home: String::new(),
            ..Default::default()
        };
        // 独立 home：按 id 派生，且**必须落在该实例自己的目录下**——
        // 这样删实例时一次目录删除就能连 home 一起清掉
        assert_eq!(i.resolved_home(), config::instance_home_dir("abc"));
        assert!(i.resolved_home().starts_with(config::instance_dir("abc")));
        // 显式指定优先
        i.home = "D:\\myhome".into();
        assert_eq!(i.resolved_home(), std::path::PathBuf::from("D:\\myhome"));
        // 关掉独立 home → 回落全局
        i.home = String::new();
        i.own_home = false;
        assert_eq!(i.resolved_home(), config::dsh_home());
    }

    #[test]
    fn url_built_from_port() {
        let i = InstanceConfig {
            id: "x".into(),
            name: "x".into(),
            version: String::new(),
            port: 3199,
            profile: String::new(),
            own_home: false,
            home: String::new(),
            ..Default::default()
        };
        assert_eq!(i.url("127.0.0.1"), "http://127.0.0.1:3199");
        assert_eq!(i.profile_or_default(), config::DEFAULT_PROFILE);
    }

    fn inst(id: &str, name: &str, port: u16) -> InstanceConfig {
        InstanceConfig {
            id: id.into(),
            name: name.into(),
            port,
            ..Default::default()
        }
    }

    #[test]
    fn dedupe_names_case_insensitive_and_global_reserved() {
        let _lang = crate::i18n::test_language(crate::i18n::Lang::Zh);
        let mut s = Settings::default();
        s.instances = vec![
            Settings::global_instance(3080, "web"),
            inst("inst2", "Verify", 3081),
            inst("inst3", "verify", 3082),
            inst("inst4", "全局实例", 3083),
        ];
        s.dedupe_instance_names();
        assert_eq!(s.instances[1].name, "Verify");
        assert_eq!(s.instances[2].name, "verify (2)", "大小写不敏感去重");
        assert!(
            !s.instances[3].name.eq_ignore_ascii_case("全局实例"),
            "全局实例的名字保留给全局实例"
        );
    }

    #[test]
    fn instance_name_is_unique_and_validated() {
        let mut s = Settings::default();
        s.instances = vec![Settings::global_instance(3080, "web"), inst("inst2", "Verify", 3081)];
        assert!(s.validate_instance_name("VERIFY", None).is_err());
        assert!(s.validate_instance_name("verify", Some("inst2")).is_ok());
        assert!(s.validate_instance_name("   ", None).is_err());
        assert!(s
            .validate_instance_name(&"x".repeat(41), None)
            .is_err());
        assert!(s.validate_instance_name("bad\nname", None).is_err());
    }

    #[test]
    fn depth_and_descendants_follow_parent_links() {
        let mut s = Settings::default();
        let mut a = inst("inst2", "a", 3081);
        let mut b = inst("inst3", "b", 3082);
        let c = inst("inst4", "c", 3083);
        a.parent_id = None;
        b.parent_id = Some("inst2".into());
        let mut c = c;
        c.parent_id = Some("inst3".into());
        s.instances = vec![Settings::global_instance(3080, "web"), a, b, c];
        assert_eq!(s.depth_of("inst2"), 0);
        assert_eq!(s.depth_of("inst4"), 2);
        assert!(s.is_descendant_of("inst4", "inst2"));
        assert!(!s.is_descendant_of("inst2", "inst4"));
        // 全局实例是所有存在且非全局实例的母实例（不管 parent_id 是否有记录）。
        assert!(s.is_descendant_of("inst2", GLOBAL_ID));
        assert!(s.is_descendant_of("inst3", GLOBAL_ID));
        assert!(s.is_descendant_of("inst4", GLOBAL_ID));
        assert!(!s.is_descendant_of(GLOBAL_ID, "inst2"));
        assert!(!s.is_descendant_of(GLOBAL_ID, GLOBAL_ID));
        assert!(!s.is_descendant_of("no-such-instance", GLOBAL_ID));
        assert!(!s.is_descendant_of("inst2", "inst2"));
        assert_eq!(s.children_of("inst2"), vec!["inst3"]);
    }

    #[test]
    fn url_profile_mirror_into_global_instance() {
        let mut s = Settings::default();
        s.instances = vec![Settings::global_instance(3080, "web")];
        s.url = "http://127.0.0.1:3999".into();
        s.profile = "tui".into();
        s.sync_global_instance_mirror();
        assert_eq!(s.instances[0].port, 3999);
        assert_eq!(s.instances[0].profile, "tui");
    }

    #[test]
    fn global_mcp_is_fixed_write_and_legacy_modes_normalize() {
        let child = InstanceConfig { id: "inst2".into(), name: "c".into(), ..Default::default() };
        assert_eq!(child.mcp, None);
        assert_eq!(child.mcp_mode(), McpMode::Off, "旧子实例默认关闭");
        let global = Settings::global_instance(3080, "web");
        assert_eq!(global.mcp, Some(McpMode::Write));
        assert_eq!(global.mcp_mode(), McpMode::Write, "全局实例固定允许写入");

        // 无论内存/旧设置里存的是什么，全局 mcp_mode 与归一化都只能是 Write；
        // 子实例显式三态保持不变、缺失仍补 Off。
        for raw in [None, Some(McpMode::Off), Some(McpMode::ReadOnly), Some(McpMode::Write)] {
            let mut g = Settings::global_instance(3080, "web");
            g.mcp = raw;
            assert_eq!(g.mcp_mode(), McpMode::Write, "raw={raw:?}");
            for mode in [McpMode::Off, McpMode::ReadOnly, McpMode::Write] {
                let mut c = child.clone();
                c.mcp = Some(mode);
                let mut s = Settings::default();
                s.instances = vec![g.clone(), c.clone()];
                s.normalize_mcp_modes();
                assert_eq!(s.instances[0].mcp, Some(McpMode::Write), "raw={raw:?}");
                assert_eq!(s.instances[1].mcp, Some(mode), "子实例三态必须保持");
                let mut s2 = Settings::default();
                s2.instances = vec![g.clone(), c];
                s2.normalize_global();
                assert_eq!(s2.instances[0].mcp, Some(McpMode::Write), "raw={raw:?}");
            }
        }
        let mut s2 = Settings::default();
        s2.instances = vec![
            Settings::global_instance(3080, "web"),
            InstanceConfig { id: "inst2".into(), ..Default::default() },
        ];
        s2.instances[0].mcp = None;
        s2.normalize_mcp_modes();
        assert_eq!(s2.instances[0].mcp, Some(McpMode::Write));
        assert_eq!(s2.instances[1].mcp, Some(McpMode::Off));

        // 旧 JSON 的全局 mcp（缺失 / off / read_only / write）加载后都归一化为 Write，
        // 并且重新序列化也始终写出 write（含直接序列化单个全局实例）。
        for raw in [None, Some("off"), Some("read_only"), Some("write")] {
            let mut g = serde_json::json!({
                "id": "global", "name": "全局实例", "version": "", "port": 3080,
                "profile": "web", "own_home": false, "home": ""
            });
            if let Some(m) = raw {
                g["mcp"] = serde_json::json!(m);
            }
            let old = serde_json::json!({
                "url": "http://127.0.0.1:3080", "profile": "web",
                "close_action": "tray", "auto_open_browser": true,
                "instances": [g]
            });
            let mut s: Settings = serde_json::from_str(&old.to_string()).unwrap();
            assert_eq!(s.instances[0].mcp_mode(), McpMode::Write, "旧设置 raw={raw:?}");
            assert_eq!(s.instances[0].mcp, Some(McpMode::Write));
            s.normalize_mcp_modes();
            assert_eq!(s.instances[0].mcp, Some(McpMode::Write));
            let v = serde_json::to_value(&s).unwrap();
            assert_eq!(v["instances"][0]["mcp"], "write", "持久化必须写回 write");
        }
        let mut raw_global = Settings::global_instance(3080, "web");
        raw_global.mcp = Some(McpMode::ReadOnly);
        let direct = serde_json::to_value(&raw_global).unwrap();
        assert_eq!(direct["mcp"], "write", "直接序列化全局实例也必须写 write");

        assert_eq!(McpMode::parse("read_only"), Some(McpMode::ReadOnly));
        assert_eq!(McpMode::parse("write"), Some(McpMode::Write));
        assert_eq!(McpMode::parse("off"), Some(McpMode::Off));
        assert_eq!(McpMode::parse("bogus"), None);
    }

    #[test]
    fn new_child_defaults_to_independent_home_unique_profile_and_mcp_off() {
        let mut s = Settings::default();
        s.profile = "web".into();
        s.instances = vec![Settings::global_instance(3080, "web")];
        let c1 = s.new_instance("first".into(), String::new(), |_| true);
        assert_eq!(c1.id, "inst2");
        assert!(c1.own_home, "子实例默认使用独立自管 HOME");
        assert!(c1.home.is_empty());
        assert_eq!(
            config::normalized_home_key(&c1.resolved_home()),
            config::normalized_home_key(&config::instance_home_dir("inst2"))
        );
        assert_ne!(
            config::normalized_home_key(&c1.resolved_home()),
            config::normalized_home_key(&config::dsh_home()),
            "子实例默认 HOME 不能是全局 ~/.dsh"
        );
        assert!(c1.profile.starts_with("lc-inst2"), "{}", c1.profile);
        assert_ne!(c1.profile, "web", "不再继承全局 Profile");
        assert_eq!(c1.mcp_mode(), McpMode::Off);
        assert!(Settings::validate_profile_name(&c1.profile).is_ok());
        s.instances.push(c1.clone());
        let c2 = s.new_instance("second".into(), String::new(), |_| true);
        assert_eq!(c2.id, "inst3");
        assert_ne!(c2.profile, c1.profile);
        assert_ne!(
            config::normalized_home_key(&c2.resolved_home()),
            config::normalized_home_key(&c1.resolved_home())
        );
    }

    #[test]
    fn profile_and_home_uniqueness_and_legacy_shared_detection() {
        let root = config::data_dir().join(format!(
            "dsh-lc-settings-051-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let home_a = root.join("home-a");
        let home_b = root.join("home-b");
        std::fs::create_dir_all(home_a.join("profiles")).unwrap();
        std::fs::create_dir_all(home_b.join("profiles")).unwrap();
        let mut a = InstanceConfig {
            id: "inst2".into(),
            name: "a".into(),
            profile: "alpha".into(),
            own_home: false,
            home: home_a.to_string_lossy().to_string(),
            ..Default::default()
        };
        let mut b = InstanceConfig {
            id: "inst3".into(),
            name: "b".into(),
            profile: "beta".into(),
            own_home: false,
            home: home_b.to_string_lossy().to_string(),
            ..Default::default()
        };
        let mut s = Settings::default();
        let mut global = Settings::global_instance(3080, "web");
        // 用自定义 home 模拟测试用的全局实例，避免依赖真实 ~/.dsh 的磁盘状态。
        global.home = home_a.join("global").to_string_lossy().to_string();
        s.instances = vec![global.clone(), a.clone(), b.clone()];
        // 同一 HOME 下 Profile 不能重复；不同 HOME 可以有同名 Profile。
        a.profile = "shared-name".into();
        b.profile = "shared-name".into();
        s.instances[1] = a.clone();
        s.instances[2] = b.clone();
        assert!(s.validate_profile_for_home(&home_a, "shared-name", Some("inst3")).is_err());
        assert!(s.validate_profile_for_home(&home_b, "shared-name", Some("inst2")).is_err());
        assert!(s.validate_profile_for_home(&home_b, "shared-name", Some("inst3")).is_ok());
        // 不同实例不得共享 HOME（含全局实例）；大小写/分隔符变体经规范化后也算冲突。
        assert!(s.validate_home_for_instance(&home_a, Some("inst3")).is_err());
        #[cfg(windows)]
        {
            let upper = std::path::PathBuf::from(home_a.to_string_lossy().to_uppercase());
            assert!(s.validate_home_for_instance(&upper, Some("inst3")).is_err());
        }
        assert!(s.validate_home_for_instance(&root.join("home-c"), Some("inst3")).is_ok());
        // 旧的共用 HOME 配置 → 遗留共享环境（双方都命中）。
        let mut legacy = a.clone();
        legacy.id = "inst4".into();
        legacy.profile = "other".into();
        legacy.home = home_a.to_string_lossy().to_string();
        let mut s2 = s.clone();
        s2.instances.push(legacy.clone());
        assert!(s2.shared_environment_with(&legacy).is_some());
        assert!(s2.shared_environment_with(&a).is_some());
        assert!(s2.shared_environment_with(&b).is_none(), "不同 HOME 不算共享");
        // 自动生成的 Profile 要避开同 HOME 已占用的名字。
        let suggested = s.suggest_unique_profile(&home_a, "shared-name", None);
        assert_ne!(suggested, "shared-name");
        // 清理。
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn install_state_legacy_settings_infer_and_serialize_explicit_three_states() {
        // 旧文件没有 dsh_install：空 version = 全局，非空 = managed；全局实例固定。
        let old = r#"{
          "url": "http://127.0.0.1:3080",
          "profile": "web",
          "close_action": "tray",
          "auto_open_browser": true,
          "instances": [
            {"id":"global","name":"全局实例","version":"","port":3080,"profile":"web","own_home":false,"home":""},
            {"id":"inst2","name":"old-managed","version":"0.3.0-rc.4","port":3081,"profile":"lc-inst2","own_home":true,"home":""},
            {"id":"inst3","name":"old-global","version":"","port":3082,"profile":"lc-inst3","own_home":true,"home":""}
          ]
        }"#;
        let s: Settings = serde_json::from_str(old).unwrap();
        assert_eq!(s.instances[0].install_state(), DshInstallState::Global);
        assert_eq!(
            s.instances[1].install_state(),
            DshInstallState::Managed { version: "0.3.0-rc.4".into() }
        );
        assert_eq!(s.instances[2].install_state(), DshInstallState::Global);
        let v = serde_json::to_value(&s).unwrap();
        assert_eq!(v["instances"][0]["dsh_install"]["source"], "global");
        assert_eq!(v["instances"][1]["dsh_install"]["source"], "managed");
        assert_eq!(v["instances"][1]["dsh_install"]["version"], "0.3.0-rc.4");
        assert_eq!(v["instances"][2]["dsh_install"]["source"], "global");
        assert_eq!(v["instances"][2]["dsh_install"].get("version"), None);

        // 显式 none 读取后保持 None（不会按空 version 误判为全局），写出仍是 none。
        let none_json = r#"{
          "url": "http://127.0.0.1:3080",
          "profile": "web",
          "close_action": "tray",
          "auto_open_browser": true,
          "instances": [
            {"id":"global","name":"全局实例","version":"","port":3080,"profile":"web","own_home":false,"home":"","dsh_install":{"source":"global"}},
            {"id":"inst2","name":"none","version":"","port":3081,"profile":"lc-inst2","own_home":true,"home":"","dsh_install":{"source":"none"}}
          ]
        }"#;
        let s2: Settings = serde_json::from_str(none_json).unwrap();
        assert_eq!(s2.instances[0].install_state(), DshInstallState::Global);
        assert_eq!(s2.instances[1].install_state(), DshInstallState::None);
        assert!(s2.instances[1].version.is_empty());
        let v2 = serde_json::to_value(&s2).unwrap();
        assert_eq!(v2["instances"][1]["dsh_install"]["source"], "none");
        assert_eq!(v2["instances"][1]["version"], "");
        // 直接序列化单个实例（不经过 Settings::save）也是显式三态。
        let direct = serde_json::to_value(&s2.instances[1]).unwrap();
        assert_eq!(direct["dsh_install"], serde_json::json!({"source": "none"}));
        let round: InstanceConfig = serde_json::from_value(direct).unwrap();
        assert_eq!(round.install_state(), DshInstallState::None);
    }

    #[test]
    fn install_state_setters_sync_version_mirror_and_global_is_fixed() {
        let mut c = InstanceConfig { id: "inst2".into(), name: "c".into(), ..Default::default() };
        assert_eq!(c.install_state(), DshInstallState::Global);
        c.set_install_none();
        assert_eq!(c.install_state(), DshInstallState::None);
        assert!(c.version.is_empty());
        c.set_managed_version("0.3.0-rc.4");
        assert_eq!(c.version, "0.3.0-rc.4");
        assert_eq!(
            c.install_state(),
            DshInstallState::Managed { version: "0.3.0-rc.4".into() }
        );
        c.set_install_global();
        assert_eq!(c.install_state(), DshInstallState::Global);
        assert!(c.version.is_empty());

        // 全局实例即使被写成 none/managed，normalize_global 也固定回 Global。
        let mut g = Settings::global_instance(3080, "web");
        g.set_install_none();
        assert_eq!(g.install_state(), DshInstallState::None);
        let mut s = Settings::default();
        s.instances = vec![g];
        s.normalize_global();
        assert_eq!(s.instances[0].install_state(), DshInstallState::Global);
        assert!(s.instances[0].version.is_empty());
        let v = serde_json::to_value(&s.instances[0]).unwrap();
        assert_eq!(v["dsh_install"]["source"], "global");
    }
}
