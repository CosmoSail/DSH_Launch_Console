//! 启动器主界面。
//!
//! 布局：顶栏（图标 + 名称 + 全局状态）+ 左侧导航（控制台 / 版本 / 设置）
//! + 中央内容区。所有耗时操作（npm 检索、启动等待）都放后台线程，
//! 结果经 channel 回主线程，UI 永不阻塞。

use std::sync::mpsc::{channel, Receiver, Sender};

use crate::{tr, trf};

use crate::config;
use crate::control;
use crate::dsh;
use crate::i18n::{self, Lang};
use crate::icon;
use crate::instances;
use crate::integration;
use crate::settings::{self, CloseAction, Settings, ThemeMode};
use crate::versions::{self, Installed, VersionList};
use crate::webui;
use crate::tray::{self, TrayAction};

mod registration;
mod maintenance;
mod run_log;
mod tide;
use crate::integration::MaintenanceEventLevel as Level;

/// 实例启动超时：DSH 要挂载整棵 cordis 树，机器忙时明显变慢
/// （`tests/test-startup-timing.ps1` 实测波动 2.3s ~ 28.4s，给了很大余量）。
const INSTANCE_START_TIMEOUT_SECS: u64 = 180;

// ------------------------------------------------------------------ 阶段

/// 一个实例的运行状态：配置 + 本进程观察到的情况。
///
/// 真正的实例逻辑在 [`crate::instances`]，这里只是把它连同一份界面状态一起放在
/// `App` 里。注册任务和反馈跟随实例，而不是侧栏下标。
struct InstItem {
    inst: instances::Instance,
    registration: registration::RegistrationUi,
    maintenance: maintenance::Maintenance,
    log: run_log::RunLog,
    log_open: bool,
    log_scroll: bool,
}

impl InstItem {
    fn new(cfg: settings::InstanceConfig) -> Self {
        Self { inst: instances::Instance::new(cfg), registration: Default::default(),
            maintenance: Default::default(), log: Default::default(), log_open: false, log_scroll: false }
    }
}

/// 控制台里当前看哪一段。
///
/// 实例的控制台把「启停 / 实例配置 / 版本管理」收在一处，
/// 用分段切换而不是拆成三个页面：这些都是**同一个实例**的属性，
/// 拆开就得反复在侧栏里跳。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Section {
    /// 状态 + 启停 + 实例配置（一个实例一眼看完）
    Overview,
    /// 版本管理：装哪个 DSH 版本、全局安装与自管版本
    Versions,
}

/// 右侧主区显示哪个页面。
///
/// 侧栏结构：**启动器设置**（整个程序的行为）+ **实例列表**（每个实例一台控制台）。
/// 所以只有两类页面。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Page {
    /// 启动器自己的设置：语言、风格、关闭行为
    Launcher,
    /// 某个实例的控制台（看的是 `selected` 那个实例）
    Console,
}

// ------------------------------------------------------------------ 视觉规范

/// 全 UI 只用这五档字号：说明 / 辅助 / 正文 / 标题 / 页标题。
const FS_SMALL: f32 = 12.0;
const FS_AUX: f32 = 13.0;
const FS_BODY: f32 = 14.0;
const FS_TITLE: f32 = 17.0;
const FS_PAGE: f32 = 21.0;

/// 4 的倍数栅格。
const GAP_XS: f32 = 4.0;
const GAP_S: f32 = 8.0;
const GAP_M: f32 = 12.0;
const GAP_L: f32 = 16.0;

/// 按钮统一高度：主按钮 36，其余 34。
const BTN_H: f32 = 34.0;
const BTN_H_PRIMARY: f32 = 36.0;

/// 侧栏实例项高度。
const SIDEBAR_ITEM_H: f32 = 56.0;

// ------------------------------------------------------------------ 后台任务

/// 后台任务结果。
enum TaskResult {
    /// 版本列表刷新结果：`seq` 用来丢弃乱序/过期的旧结果
    Versions { seq: u64, result: Result<VersionList, String> },
    /// 把某个版本装到自管目录的结果：(版本, 结果)
    VersionReady(String, Result<String, String>),
    /// 通用操作结果：(标题, 结果)
    Op(String, Result<String, String>),
}

/// 一次版本列表刷新请求。`seq` 单调递增，用来丢弃乱序/过期的结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct VersionsRequest {
    seq: u64,
    manual: bool,
}

/// 最近一次完成的版本列表刷新结果（页面状态行与提示用）。
#[derive(Debug, Clone, PartialEq, Eq)]
enum VersionsOutcome {
    Ok { count: usize, changed: bool, manual: bool },
    Err { message: String, manual: bool },
}

/// 版本列表刷新状态机：
/// * 启动/自动刷新不重复发；
/// * 手动刷新在途时忽略重复点击，但可以取代还在途的启动刷新；
/// * 结果按请求序号校验，旧结果晚到也不会覆盖新结果。
#[derive(Debug, Default)]
struct VersionsRefresh {
    next_seq: u64,
    loading: Option<VersionsRequest>,
    last: Option<VersionsOutcome>,
}

impl VersionsRefresh {
    /// 发起请求并返回序号；`None` 表示不该重复发（同类请求在途）。
    fn begin(&mut self, manual: bool) -> Option<u64> {
        if let Some(req) = self.loading {
            if !manual || req.manual {
                return None;
            }
        }
        self.next_seq = self.next_seq.wrapping_add(1);
        let seq = self.next_seq;
        self.loading = Some(VersionsRequest { seq, manual });
        Some(seq)
    }

    /// 这个序号是否仍是当前在途请求；过期/乱序结果返回 `None`。
    fn current_request(&self, seq: u64) -> Option<VersionsRequest> {
        self.loading.filter(|req| req.seq == seq)
    }

    fn is_loading(&self) -> bool {
        self.loading.is_some()
    }

    fn is_manual_loading(&self) -> bool {
        self.loading.is_some_and(|req| req.manual)
    }

    /// 收下当前请求的结果：清掉 loading、记录 last；过期结果返回 `None` 且不改状态。
    fn settle(&mut self, seq: u64, outcome: VersionsOutcome) -> Option<VersionsOutcome> {
        self.current_request(seq)?;
        self.loading = None;
        self.last = Some(outcome.clone());
        Some(outcome)
    }
}

/// 刷新成功的提示文案：有变化与无变化都要给用户明确反馈。
fn versions_refresh_ok_text(count: usize, changed: bool) -> String {
    if changed {
        trf!("版本列表已更新（共 {} 个版本）", count)
    } else {
        trf!("刷新完成，版本列表无变化（共 {} 个版本）", count)
    }
}

/// 把一次版本列表刷新结果落到状态里，返回需要显示的 toast `(文案, 是否错误)`。
///
/// * 成功且非空：替换列表；手动刷新给出「已更新 / 无变化」提示；
/// * 失败或空列表：**保留旧列表**，手动刷新（或当前还没有任何列表）时给错误提示；
///   有缓存时的启动刷新失败只在页面状态行显示，不弹 toast；
/// * 过期/乱序结果（序号不是当前请求）：直接忽略。
fn apply_versions_result(
    versions: &mut VersionList,
    refresh: &mut VersionsRefresh,
    seq: u64,
    result: Result<VersionList, String>,
) -> Option<(String, bool)> {
    let request = refresh.current_request(seq)?;
    let manual = request.manual;
    let outcome = match result {
        Ok(list) if !list.versions.is_empty() => {
            let count = list.versions.len();
            let changed = !versions::same_list(versions, &list);
            *versions = list;
            VersionsOutcome::Ok { count, changed, manual }
        }
        // 防御：底层已把空列表当错误，这里再兜一层，绝不让空结果覆盖旧列表或停在加载态
        Ok(_) => VersionsOutcome::Err {
            message: tr!("npm registry 没有返回任何版本").to_string(),
            manual,
        },
        Err(message) => VersionsOutcome::Err { message, manual },
    };
    let outcome = refresh.settle(seq, outcome)?;
    match outcome {
        VersionsOutcome::Ok { count, changed, manual } => {
            if manual {
                Some((versions_refresh_ok_text(count, changed), false))
            } else {
                None
            }
        }
        VersionsOutcome::Err { message, manual } => {
            if manual || versions.versions.is_empty() {
                Some((trf!("版本列表获取失败：{}", message), true))
            } else {
                None
            }
        }
    }
}

/// 后台任务句柄。
struct Tasks {
    tx: Sender<TaskResult>,
    rx: Receiver<TaskResult>,
    /// 进行中的任务数（>0 时界面持续重绘）
    inflight: usize,
}

impl Tasks {
    fn new() -> Self {
        let (tx, rx) = channel();
        Self { tx, rx, inflight: 0 }
    }

    /// 起一个后台线程。
    fn spawn<F>(&mut self, ctx: &egui::Context, f: F)
    where
        F: FnOnce() -> TaskResult + Send + 'static,
    {
        self.inflight += 1;
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let r = f();
            let _ = tx.send(r);
            ctx.request_repaint();
        });
    }
}

// ------------------------------------------------------------------ App

pub struct App {
    /// 右侧主区显示哪一类页面
    page: Page,
    /// 实例控制台里当前看哪一段
    section: Section,
    settings: Settings,

    /// 后台任务
    tasks: Tasks,

    /// 所有 DSH 实例。**这就是多实例的本体**：每个实例有自己的端口、profile、
    /// DSH_HOME 与版本，各自一个进程句柄，可以同时跑。
    insts: Vec<InstItem>,
    /// 当前选中的实例（版本页按它来扫描与安装）
    selected: usize,
    /// 自管版本目录里已经装了哪些版本（启动时读一次，安装后刷新）
    managed_versions: Vec<String>,
    /// 有多少个实例还在启动中（决定要不要持续重绘）
    starting_count: usize,
    /// 正在装到自管目录的版本（与 per-instance 的 installing 联动：
    /// 概览和版本页是两个入口，两边都得显示成"正在装"）
    installing_managed: Option<String>,
    /// 实例行上待执行的动作：(实例下标, 动作)。
    ///
    /// 行是画在 `show` 的闭包里的，那里已经可变借用了 `self`，
    /// 所以动作先存下来，等绘制结束（借用释放）再执行。
    pending_inst_act: Option<(usize, InstanceAct)>,

    /// 待删除的实例 id（确认条点了「删除」之后记下来）。
    ///
    /// 删除会**改变列表长度**，所以绝不能在本帧绘制中途做——同帧后面记下的下标会悬空。
    /// 记成 id（不是下标）还有一个好处：等真正执行时列表可能已经变了，按 id 找不会删错人。
    pending_remove: Option<String>,

    /// 待卸载的版本：`None` = 卸载全局安装；`Some((实例 id, 版本))` = 卸载那个实例的那个版本。
    /// 和 `pending_remove` 同理，等绘制结束再动磁盘。
    pending_uninstall: Option<Option<(String, String)>>,

    /// 正在卸载全局安装（后台跑 npm，期间别重复触发）
    uninstalling_global: bool,

    /// 版本页
    versions: VersionList,
    /// 版本列表刷新的请求状态（加载中 / 最近一次结果）
    versions_refresh: VersionsRefresh,
    installed: Installed,
    /// 正在安装的版本（显示进度）
    installing: Option<String>,

    /// 等用户确认的动作
    pending_confirm: Option<ConfirmAction>,
    create_dialog: Option<registration::CreateDialog>,

    /// 提示消息 (文本, 是否错误)
    toast: Option<(String, bool)>,

    /// 托盘是否可用
    tray_ok: bool,
    cjk_available: bool,
    /// 窗口当前是否隐藏到托盘
    hidden_to_tray: bool,
    /// 请求退出
    quit: bool,
    /// egui 上下文：控制通道执行的命令需要它（起后台任务 / 重绘）
    egui_ctx: egui::Context,
    /// 本地控制通道（启动时监听 loopback 临时端口）
    control: Option<control::Server>,
    /// 上次检查 ephemeral TTL 的时刻
    last_ephemeral_check: std::time::Instant,
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        // 设置要最先读：风格决定后面整套配色的取值，语言决定后面所有文案
        let settings = Settings::load();
        theme::set_dark(settings.theme == ThemeMode::Dark);
        let font = icon::install_cjk_font(&cc.egui_ctx);
        // 没有中文字形时只临时回退，不覆盖用户保存在磁盘上的语言选择。
        i18n::set(if font.is_some() { settings.language } else { Lang::En });
        apply_theme(&cc.egui_ctx);
        let font_note = match &font {
            Some(p) => trf!("中文字体: {}", p),
            None => tr!("未找到系统中文字体，中文可能显示为方块").to_string(),
        };
        config::log(&format!(
            "launcher started ({}); {}; {}",
            env!("CARGO_PKG_VERSION"),
            font_note,
            if theme::is_dark() { "dark" } else { "light" }
        ));

        let tray_ok = tray::install(&cc.egui_ctx);
        // 托盘菜单要给「当前生效的那一项」打勾，先把设置同步过去
        tray::set_close_to_tray(settings.close_action == CloseAction::Tray);

        // 把主窗口 HWND 交给托盘（托盘菜单要显示/隐藏窗口）
        #[cfg(windows)]
        {
            use raw_window_handle::{HasWindowHandle, RawWindowHandle};
            if let Ok(h) = cc.window_handle() {
                if let RawWindowHandle::Win32(w) = h.as_raw() {
                    tray::set_main_hwnd(w.hwnd.get() as isize);
                }
            }
        }

        let mut app = Self {
            page: Page::Console,
            section: Section::Overview,
            settings,
            tasks: Tasks::new(),
            insts: Vec::new(),
            selected: 0,
            managed_versions: Vec::new(),
            starting_count: 0,
            installing_managed: None,
            pending_inst_act: None,
            pending_remove: None,
            pending_uninstall: None,
            uninstalling_global: false,
            versions: VersionList::default(),
            versions_refresh: VersionsRefresh::default(),
            installed: Installed::default(),
            installing: None,
            pending_confirm: None,
            create_dialog: None,
            toast: None,
            tray_ok,
            cjk_available: font.is_some(),
            hidden_to_tray: false,
            quit: false,
            egui_ctx: cc.egui_ctx.clone(),
            control: None,
            last_ephemeral_check: std::time::Instant::now(),
        };

        // 启动即用缓存秒开，再后台刷新（失败只影响状态行，旧列表保留）
        if let Some(c) = versions::load_cache() {
            app.versions = c;
        }
        app.installed = versions::installed();
        // 版本是按实例分开的，这里不预扫；进「版本」页时按选中实例现扫（见 console_versions）
        // 上次异常退出可能留下 ephemeral 实例：启动时先清掉（验证实例不该跨启动残留）
        app.cleanup_stale_ephemeral();
        // 实例列表来自设置（0.2.5 及以前的配置在 load() 里已迁移）
        app.insts = app
            .settings
            .instances
            .iter()
            .cloned()
            .map(InstItem::new)
            .collect();
        if app.insts.is_empty() {
            // 正常走不到这儿（load() 一定会补出全局实例）。
            // 真到这里了（比如实例列表被手工清空），补的就是**全局实例**——
            // 它不可删除，所以任何时候都该有一条。
            let (host, port) = app.settings.host_port();
            let _ = host;
            let cfg = settings::Settings::global_instance(port, &app.settings.profile);
            app.insts.push(InstItem::new(cfg));
        }
        app.refresh_versions(&cc.egui_ctx);
        // 附加模式：端口已经在监听（用户之前自己开的）就算运行中。
        // 逐个实例查——多实例下"DSH 是否在运行"是每个实例各自的问题。
        let host = app.settings.host_port().0;
        let attached = app.attach_existing(&host);
        if attached > 0 {
            config::log(&format!("{} DSH instance(s) already listening; attaching", attached));
        }
        // 把规范化后的实例列表落盘。老设置文件（0.2.5 形态）里没有 instances，
        // 迁移只发生在内存里——不写回的话文件一直是旧形态，用户看不到自己的实例
        // 配置长什么样，手工改也无从下手。这里写一次，之后只在真的有改动时再写。
        app.persist_instances();
        // 启动时按实例的 MCP 模式自动尝试注册：全局实例固定允许写入并自动注册
        // （旧的只读记录会走权限变更事务升级；即使被解除，下次启动也会自动恢复 Write）。
        // 子实例保持三态；Off 不自动重拉。
        for idx in 0..app.insts.len() {
            if app.insts[idx].inst.cfg.mcp_mode() == settings::McpMode::Off {
                continue;
            }
            let snapshot = app.settings.clone();
            let cfg = app.insts[idx].inst.cfg.clone();
            let ctx = cc.egui_ctx.clone();
            app.insts[idx].registration.auto_apply(&snapshot, &cfg, true, &ctx);
        }

        // 本地控制通道：只绑 127.0.0.1 的临时端口，描述文件写 %TEMP%
        // 库不认识 egui：把「叫醒 UI 线程」作为回调注入（收到请求时 request_repaint）
        let repaint_ctx = cc.egui_ctx.clone();
        match control::Server::start(std::sync::Arc::new(move || repaint_ctx.request_repaint())) {
            Ok(server) => {
                config::log(&format!(
                    "control channel listening on 127.0.0.1:{} (pid {})",
                    server.port,
                    std::process::id()
                ));
                app.control = Some(server);
            }
            Err(e) => {
                config::log(&format!("control channel disabled: {}", e));
            }
        }
        app
    }

    // ---------------------------------------------------------- 实例

    /// 选中下标（越界时收敛）。
    fn sel(&self) -> usize {
        self.selected.min(self.insts.len().saturating_sub(1))
    }

    fn sel_item(&self) -> Option<&InstItem> {
        self.insts.get(self.sel())
    }

    /// 选中实例用的 DSH 版本（空 = 全局安装那一份）。
    fn selected_version(&self) -> Option<String> {
        self.sel_item()
            .map(|i| i.inst.cfg.version.trim().to_string())
            .filter(|v| !v.is_empty())
    }

    fn host(&self) -> String {
        self.settings.host_port().0
    }

    /// 启动时把"端口已在听"的实例标成运行中。
    fn attach_existing(&mut self, host: &str) -> usize {
        let mut n = 0;
        for item in self.insts.iter_mut() {
            if webui::listening(&host, item.inst.cfg.port) {
                item.inst.phase = instances::Phase::Running;
                item.inst.running_since = Some(std::time::Instant::now());
                item.inst.token = dsh::latest_token_at(&item.inst.log_path(), 0);
                n += 1;
            }
        }
        n
    }

    /// 把实例配置的改动写回设置并落盘。
    fn persist_instances(&mut self) -> bool {
        // 全局实例的 MCP 固定 Write：内存旧值/手工改值在持久化前统一修复。
        for item in &mut self.insts {
            if item.inst.cfg.is_global() {
                item.inst.cfg.mcp = Some(settings::McpMode::Write);
            }
        }
        let changed: Vec<_> = self.insts.iter().enumerate().filter_map(|(idx, item)| {
            let cfg = &item.inst.cfg;
            let old = self.settings.instances.iter().find(|old| old.id == cfg.id)?;
            registration::binding_changed(old, cfg).then_some(idx)
        }).collect();
        self.settings.instances =
            self.insts.iter().map(|i| i.inst.cfg.clone()).collect();
        // 第一个实例同时回写到老的 url / profile 字段：0.2.5 及以前的代码路径
        // （自检、托盘菜单、按 url 的旧逻辑）还读它们，保持它们与实例列表一致
        // 才不会出现"界面显示 A、旧逻辑按 B 干活"。
        if let Some(first) = self.settings.instances.first() {
            let host = self.host();
            self.settings.url = first.url(&host);
            self.settings.profile = first.profile.clone();
        }
        if let Err(e) = self.settings.save() {
            config::log(&format!("save settings failed: {}", e));
            return false;
        }
        for idx in changed {
            let item = &mut self.insts[idx];
            item.registration.changed(&self.settings, &item.inst.cfg);
        }
        true
    }

    /// 启动时清掉上次残留的临时实例（验证实例不跨启动残留）。
    fn cleanup_stale_ephemeral(&mut self) {
        let stale: Vec<String> = self
            .settings
            .instances
            .iter()
            .filter(|i| i.ephemeral)
            .map(|i| i.id.clone())
            .collect();
        if stale.is_empty() {
            return;
        }
        for id in &stale {
            crate::integration::revoke_create_intent(&self.settings, id);
            let _ = config::remove_instance_dir(id);
            config::log(&format!("removed leftover ephemeral instance {}", id));
        }
        let removed: std::collections::HashSet<String> = stale.iter().cloned().collect();
        self.settings.instances.retain(|i| !i.ephemeral);
        for i in &mut self.settings.instances {
            if i.parent_id
                .as_deref()
                .map(|p| removed.contains(p))
                .unwrap_or(false)
            {
                i.parent_id = None;
            }
        }
        if let Err(e) = self.settings.save() {
            config::log(&format!("save settings failed: {}", e));
        }
    }

    /// 新建一个实例（不动任何正在运行的进程）。
    fn add_instance(&mut self, draft: registration::CreateDialog) {
        if self.insts.iter().filter(|i| !i.inst.cfg.is_global()).count()
            >= settings::MAX_INSTANCES
        {
            self.toast = Some((
                trf!("实例总数已达上限 {}：先删掉不再用的实例", settings::MAX_INSTANCES),
                true,
            ));
            return;
        }
        // 实例名全局唯一（大小写不敏感）：从「实例 N」起，重名就往后跳
        let mut n = self.insts.len() + 1;
        let mut name = trf!("实例 {}", n);
        while self
            .insts
            .iter()
            .any(|i| i.inst.cfg.name.trim().to_lowercase() == name.trim().to_lowercase())
        {
            n += 1;
            name = trf!("实例 {}", n);
        }
        let settings = self.settings.clone();
        // id 要同时避开：① 当前实例列表 ② 磁盘上遗留的数据目录
        // （instances/<id> 与旧的 homes/<id>，见 config::existing_instance_ids）
        let taken = config::existing_instance_ids();
        let used_ids: Vec<String> =
            self.insts.iter().map(|i| i.inst.cfg.id.clone()).collect();
        let version = draft.version.clone();
        let custom_home = draft.custom_home();
        let chosen_profile = draft.chosen_profile();
        let mcp_mode = draft.mcp;
        // 新建后就把「启动器控制」技能放进它的 DSH_HOME（幂等，失败只记日志）
        let idx = {
            // 先算出配置再推入：new_instance 需要看当前列表来挑端口
            let mut cfg = settings.new_instance(name, version, |id| {
                !used_ids.iter().any(|u| u == id) && !taken.contains(&config::safe_slug(id))
            });
            // 0.5.1：子实例默认使用自己的独立 DSH_HOME（instances/<id>/home）；
            // 可自定义路径；不同实例（含全局）不得共享 HOME；Profile 同 HOME 内唯一。
            if let Some(home) = custom_home {
                if home.is_empty() {
                    self.toast = Some((tr!("请填写 DSH_HOME 路径").into(), true));
                    return;
                }
                cfg.home = home;
                cfg.own_home = false;
            }
            if let Err(e) = self.settings.validate_home_for_instance(&cfg.resolved_home(), Some(&cfg.id)) {
                self.toast = Some((e, true));
                return;
            }
            if let Some(profile) = chosen_profile {
                cfg.profile = profile;
            }
            if let Err(e) = self.settings.validate_profile_for_home(&cfg.resolved_home(), &cfg.profile, Some(&cfg.id)) {
                self.toast = Some((e, true));
                return;
            }
            cfg.mcp = Some(mcp_mode);
            // 新建时尽力用官方机制初始化唯一 Profile：自定义 HOME 未初始化 / 尚无可用 DSH 时延后，
            // 启动或安装完成后会重试；真实初始化失败则中止创建并给出原因。
            if let Err(e) = integration::ensure_profile_on_create(&cfg) {
                self.toast = Some((e, true));
                return;
            }
            let port = cfg.port;
            config::log(&format!(
                "new instance {} on port {} version={}",
                cfg.id,
                port,
                if cfg.version.is_empty() { "(未定)" } else { &cfg.version }
            ));
            self.insts.push(InstItem::new(cfg));
            self.insts.len() - 1
        };
        self.selected = idx;
        // 新建之后停在「概览」：配置就在那一页，用户接着改端口/版本最顺手
        self.section = Section::Overview;
        let saved = self.persist_instances();
        let item = &mut self.insts[idx];
        if saved {
            item.registration.created(&self.settings, &item.inst.cfg, &self.egui_ctx);
        }
        let _ = dsh::install_launcher_skill(&self.insts[idx].inst.cfg.resolved_home());
        if saved && mcp_mode != settings::McpMode::Off {
            let snapshot = self.settings.clone();
            let ctx = self.egui_ctx.clone();
            let item = &mut self.insts[idx];
            item.registration.auto_apply(&snapshot, &item.inst.cfg, false, &ctx);
        }
        let port = self.insts[idx].inst.cfg.port;
        self.toast = Some(if saved { (trf!("已新建实例（端口 {}）", port), false) }
            else { (tr!("实例未能保存，未启用自动注册。请检查数据目录。").into(), true) });
    }

    /// 执行一次卸载：`None` = 全局安装，`Some((实例, 版本))` = 那个实例的那个版本。
    ///
    /// 全局安装的卸载要跑 npm（慢，放后台线程）；实例版本的卸载就是删目录（快，就地做）。
    fn run_uninstall(&mut self, target: Option<(String, String)>, ctx: &egui::Context) {
        match target {
            None => {
                if self.uninstalling_global {
                    return;
                }
                self.uninstalling_global = true;
                let ctx = ctx.clone();
                self.tasks.spawn(&ctx, || {
                    let mut lines: Vec<String> = Vec::new();
                    let mut sink = |s: String| lines.push(s);
                    let r = versions::uninstall_global(&mut sink);
                    let text = lines.join("\n");
                    match r {
                        Ok(msg) => TaskResult::Op(msg, Ok(text)),
                        Err(e) => TaskResult::Op(
                            tr!("卸载全局安装失败").to_string(),
                            Err(format!("{}\n{}", text, e)),
                        ),
                    }
                });
            }
            Some((id, version)) => {
                let name = self
                    .insts
                    .iter()
                    .find(|i| i.inst.cfg.id == id)
                    .map(|i| i.inst.cfg.name.clone())
                    .unwrap_or_else(|| id.clone());
                match versions::uninstall_managed(&id, &version) {
                    Ok(()) => {
                        // 如果这个实例正用着它，清掉版本号，让它回到"没版本"状态
                        // （界面会引导去装一个，而不是留着一个指向空目录的版本号）
                        if let Some(i) = self.insts.iter_mut().find(|i| i.inst.cfg.id == id) {
                            if matches!(
                                i.inst.cfg.install_state(),
                                settings::DshInstallState::Managed { version: ref v }
                                    if v.trim() == version
                            ) {
                                // 卸载当前 managed 版本后明确回到「未安装」，不再把空串当全局回退。
                                i.inst.cfg.set_install_none();
                            }
                        }
                        self.persist_instances();
                        self.managed_versions = dsh::managed_versions(&id);
                        self.toast =
                            Some((trf!("已把 {} 从「{}」卸载", version, name), false));
                    }
                    Err(e) => {
                        self.toast = Some((trf!("卸载 {} 失败：{}", version, e), true));
                    }
                }
            }
        }
    }

    /// 删除一个实例：先停掉它，再把它的整个目录（DSH_HOME + 它自己装的 DSH 版本）删掉。
    ///
    /// **按 id 删，不按下标**：确认框弹出后列表可能已经变了（用户又点了别处），
    /// 用下标会删错人。
    ///
    /// **全局实例不可删除**：它是"用全局安装那份 DSH"的唯一代表，
    /// 删了就没有对照物了。所以这里直接拒绝（UI 上也不会给删除按钮）。
    ///
    /// 删磁盘数据是不可逆的，所以界面上点「删除」时先走一次确认
    /// （见 `InstanceAct::Remove` 的处理），这里只负责真正执行。
    fn remove_instance_by_id(&mut self, id: &str) {
        let Some(cfg) = self.cfg_of(id) else {
            return;
        };
        if cfg.is_global() {
            self.toast = Some((tr!("全局实例不能删除").to_string(), true));
            return;
        }
        let name = cfg.name.clone();
        // 子实例一起删（深→浅），避免留下 parent_id 悬空的实例
        let mut ids: Vec<String> = self.descendant_ids(id);
        ids.sort_by_key(|c| std::cmp::Reverse(self.depth_of_cfg(c)));
        ids.push(id.to_string());
        for cid in ids {
            if let Err(e) = self.remove_one_instance(&cid, false) {
                self.toast = Some((trf!("没能删掉 {} 的目录，实例保留：{}", cid, e), true));
                self.persist_instances();
                return;
            }
        }
        self.persist_instances();
        self.toast = Some((trf!("已删除实例 {}（含它的 DSH 主目录与已装版本）", name), false));
    }

    /// 按 id 找配置。
    fn cfg_of(&self, id: &str) -> Option<&settings::InstanceConfig> {
        self.insts.iter().find(|i| i.inst.cfg.id == id).map(|i| &i.inst.cfg)
    }

    /// 全部后代 id（顺序不保证）。
    fn descendant_ids(&self, id: &str) -> Vec<String> {
        let mut out = Vec::new();
        let mut stack: Vec<String> = self
            .insts
            .iter()
            .filter(|i| i.inst.cfg.parent_id.as_deref() == Some(id))
            .map(|i| i.inst.cfg.id.clone())
            .collect();
        while let Some(c) = stack.pop() {
            stack.extend(
                self.insts
                    .iter()
                    .filter(|i| i.inst.cfg.parent_id.as_deref() == Some(c.as_str()))
                    .map(|i| i.inst.cfg.id.clone()),
            );
            out.push(c);
        }
        out
    }

    /// 嵌套深度（全局/无 parent = 0）。
    fn depth_of_cfg(&self, id: &str) -> usize {
        let mut depth = 0;
        let mut cur = id.to_string();
        let mut guard = 0;
        while let Some(c) = self.cfg_of(&cur) {
            let Some(p) = c.parent_id.as_deref() else { break };
            depth += 1;
            guard += 1;
            if guard > 16 {
                break;
            }
            cur = p.to_string();
        }
        depth
    }

    /// 只删一个实例（不递归）：停进程、删数据目录、从内存列表移除。
    fn remove_one_instance(&mut self, id: &str, keep_data: bool) -> Result<(), String> {
        let Some(idx) = self.insts.iter().position(|i| i.inst.cfg.id == id) else {
            return Ok(());
        };
        crate::integration::revoke_create_intent(&self.settings, id);
        // 先停并**等进程真正退出**（最多 5s）：Windows 上进程占着文件时，
        // 立刻 remove_dir_all 会失败并留下半删残骸。
        if let Some(mut p) = self.insts[idx].inst.proc.take() {
            config::log(&format!("stopping DSH tree pid={} before delete", p.pid));
            p.shutdown();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while std::time::Instant::now() < deadline {
                if p.exited().is_some() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
        }
        {
            let inst = &mut self.insts[idx].inst;
            inst.phase = instances::Phase::Stopped;
            inst.token = None;
            inst.running_since = None;
            inst.boot_deadline = None;
        }
        // Windows 释放文件句柄可能比进程退出晚一点：删目录再重试几次
        if !keep_data {
            let mut last_err = None;
            for _ in 0..8 {
                match config::remove_instance_dir(id) {
                    Ok(()) => {
                        last_err = None;
                        break;
                    }
                    Err(e) => {
                        last_err = Some(e);
                        std::thread::sleep(std::time::Duration::from_millis(300));
                    }
                }
            }
            if let Some(e) = last_err {
                return Err(e);
            }
        }
        self.insts.remove(idx);
        // 指向已删实例的子实例改挂成无父，避免 parent_id 悬空
        for i in &mut self.insts {
            if i.inst.cfg.parent_id.as_deref() == Some(id) {
                i.inst.cfg.parent_id = None;
            }
        }
        self.selected = self.sel();
        Ok(())
    }

    /// 父实例的 ephemeral 后代 id（父停止/删除时一并清理）。
    fn ephemeral_descendants(&self, id: &str) -> Vec<String> {
        self.descendant_ids(id)
            .into_iter()
            .filter(|c| self.cfg_of(c).map(|i| i.ephemeral).unwrap_or(false))
            .collect()
    }

    /// 启动一个实例。
    ///
    /// 已经在监听 → 只新开一个浏览器标签（不重复起服务）；这也是外部启动的实例
    /// 唯一能被"启动"按钮做的事。
    fn start_instance(&mut self, idx: usize, ctx: &egui::Context) {
        let host = self.host();
        let Some(item) = self.insts.get(idx) else { return };
        let name = item.inst.cfg.name.clone();
        // 正在安装：保持现状（不重复启动；装完由版本页的安装流程接着启动）。
        if item.inst.installing.is_some() {
            return;
        }

        // 安装状态是三态：None 明确未安装（不回落全局、不启动）；Global 用全局安装；
        // Managed(version) 必须已装到该实例自管目录。未安装时只提示，不自动下载，
        // 安装入口在「版本」页或 `instance_install`（用户明确安装后由启动流程接入）。

        let item = &mut self.insts[idx];
        let port = item.inst.cfg.port;
        let profile = item.inst.cfg.profile_or_default();
        let home = item.inst.home();
        let log = item.inst.log_path();

        // 已经在监听 → 只新开一个浏览器标签（这是「再点一次启动」的语义）
        if item.inst.phase != instances::Phase::Starting
            && webui::listening(&host, port)
        {
            if item.inst.phase != instances::Phase::Running {
                item.inst.phase = instances::Phase::Running;
                item.inst.running_since = Some(std::time::Instant::now());
            }
            if item.inst.token.is_none() {
                let off = item.inst.proc.as_ref().map(|p| p.log_offset).unwrap_or(0);
                item.inst.token = dsh::latest_token_at(&log, off);
            }
            let token = item.inst.token.clone();
            let url = item.inst.url(&host);
            match webui::open_web_ui(&url, token.as_deref()) {
                Ok(()) => {
                    self.toast =
                        Some((trf!("{} 已在运行，已在浏览器新开一个 Web UI", name), false))
                }
                Err(e) => self.toast = Some((e, true)),
            }
            return;
        }
        if item.inst.phase == instances::Phase::Starting {
            return; // 启动中，忽略重复点击
        }
        if !dsh::instance_dsh_installed(&item.inst.cfg) {
            self.toast = Some((dsh_missing_message().to_string(), true));
            return;
        }

        let owner = self.insts[idx].inst.cfg.id.clone();
        let entry = match dsh::resolve_entry_for_instance(&self.insts[idx].inst.cfg) {
            Ok(e) => e,
            Err(msg) => {
                self.insts[idx].inst.phase = instances::Phase::Failed(msg.clone());
                self.toast = Some((msg, true));
                return;
            }
        };
        // 先确保 Profile 真实存在（旧坏实例自愈 / 新实例补建），再触发 MCP 自动注册与启动；
        // 初始化失败给出明确原因，不启动半成品。
        if let Err(e) = integration::ensure_profile_ready(&entry, &self.insts[idx].inst.cfg) {
            let msg = trf!("初始化实例 Profile 失败：{}", e);
            self.insts[idx].inst.phase = instances::Phase::Failed(msg.clone());
            self.toast = Some((msg, true));
            return;
        }
        {
            let item = &mut self.insts[idx];
            if item.inst.cfg.mcp_mode() != settings::McpMode::Off {
                item.registration
                    .auto_apply(&self.settings, &item.inst.cfg, true, ctx);
            }
            item.maintenance.before_start(
                &self.settings,
                &item.inst.cfg,
                ctx,
                item.registration.busy(),
            );
        }
        config::log(&format!(
            "starting instance {} on port {} via {} [{}]",
            name, port, entry.entry.display(), entry.source
        ));
        // 技能注入：让这个实例里的 agent 知道「可以用启动器拉起同级实例」
        if let Err(e) = dsh::install_launcher_skill(&home) {
            config::log(&format!("install launcher skill failed: {}", e));
        }
        match dsh::spawn_in(&entry, &host, port, &profile, &home, &log, Some(&owner)) {
            Ok(spawned) => {
                let now = std::time::Instant::now();
                let item = &mut self.insts[idx];
                item.inst.token = None;
                item.log.started(&item.inst.cfg, spawned.log_offset);
                item.inst.proc = Some(spawned);
                item.inst.phase = instances::Phase::Starting;
                // 与 instances 模块里的超时保持一致：DSH 要挂载整棵运行时树，机器忙时明显变慢
                item.inst.boot_deadline =
                    Some(now + std::time::Duration::from_secs(INSTANCE_START_TIMEOUT_SECS));
                self.toast = Some((trf!("{} 正在启动…", name), false));
            }
            Err(msg) => {
                self.insts[idx].inst.phase = instances::Phase::Failed(msg.clone());
                self.toast = Some((msg, true));
            }
        }
    }

    /// 关闭一个实例。父实例停止时，它的 ephemeral 后代一并清理。
    fn stop_instance(&mut self, idx: usize) {
        let Some(id) = self.insts.get(idx).map(|i| i.inst.cfg.id.clone()) else {
            return;
        };
        let children = self.ephemeral_descendants(&id);
        for child in &children {
            if let Err(e) = self.remove_one_instance(child, false) {
                config::log(&format!(
                    "cleanup ephemeral child {} failed: {}",
                    child, e
                ));
            }
        }
        if let Some(idx) = self.insts.iter().position(|i| i.inst.cfg.id == id) {
            self.stop_instance_raw(idx);
        }
        if !children.is_empty() {
            // 级联删掉了配置：落盘
            self.persist_instances();
        }
    }

    /// 只停这个实例自己的进程树（不动子实例）。
    fn stop_instance_raw(&mut self, idx: usize) {
        let host = self.host();
        let Some(item) = self.insts.get_mut(idx) else { return };
        let name = item.inst.cfg.name.clone();
        let _ = host;
        if let Some(mut p) = item.inst.proc.take() {
            config::log(&format!("stopping DSH tree pid={}", p.pid));
            p.shutdown();
        }
        item.inst.phase = instances::Phase::Stopped;
        item.inst.token = None;
        item.inst.running_since = None;
        item.inst.boot_deadline = None;
        item.log.launcher(&item.inst.cfg, Level::Info, tr!("实例已停止"));
        item.maintenance.request();
        self.toast = Some((trf!("已关闭 {}", name), false));
    }

    /// 打开某个实例的 Web UI。
    fn open_instance_ui(&mut self, idx: usize) {
        let host = self.host();
        let (url, token) = {
            let i = &self.insts[idx].inst;
            (i.url(&host), i.token.clone())
        };
        if !webui::listening(&host, self.insts[idx].inst.cfg.port) {
            self.toast = Some((
                trf!(
                    "{} 还没运行（{} 无法连接）。请先点「启动」。",
                    self.insts[idx].inst.cfg.name,
                    self.insts[idx].inst.cfg.port
                ),
                true,
            ));
            return;
        }
        match webui::open_web_ui(&url, token.as_deref()) {
            Ok(()) => {
                self.toast = Some((tr!("已在系统浏览器中打开 Web UI").into(), false))
            }
            Err(e) => self.toast = Some((e, true)),
        }
    }

    /// 把某个版本装到自管目录（后台跑 npm）。
    ///
    /// 从概览和版本页都可能触发，所以两处"正在装"的标记都要立起来——
    /// 否则另一处会显示成可再点一次（而 npm 正在写同一个目录）。
    ///
    /// `then_use`：装完之后**顺便让这个实例就用它**。
    /// 在某个实例的控制台里点「装到自管目录」，意思就是"我要这个实例跑这个版本"——
    /// 装完还得再点一次「用这个」的话，用户会以为没用（实际是没选）。
    fn install_version_for(
        &mut self,
        idx: usize,
        ctx: &egui::Context,
        version: String,
        then_use: bool,
    ) {
        if self.insts[idx].inst.installing.is_some() || self.installing_managed.is_some() {
            return;
        }
        self.insts[idx].inst.installing = Some(version.clone());
        self.insts[idx].inst.use_after_install = then_use;
        self.installing_managed = Some(version.clone());
        let name = self.insts[idx].inst.cfg.name.clone();
        // 装到**这个实例自己**的版本目录里（`instances/<id>/versions/<版本>`）：
        // 自建实例之间不共用版本文件，删实例时才能把它一起干净地删掉
        let owner = self.insts[idx].inst.cfg.id.clone();
        self.toast = Some((trf!("正在为 {} 安装 DSH {}…", name, version), false));
        let v = version.clone();
        self.tasks.spawn(ctx, move || {
            // 收集 npm 输出。注意 lines 会被闭包借用，所以这里用一个可变的 Vec
            // 贯穿整个流程，最后统一 join——不要在中途把 lines 移走。
            let mut lines: Vec<String> = Vec::new();
            let result = match dsh::resolve_node() {
                None => Err(tr!(
                    "未找到 Node.js。装指定版本的 DSH 需要 Node.js（自带 npm）。"
                )
                .to_string()),
                Some(node) => {
                    let mut sink = |s: String| lines.push(s);
                    dsh::install_managed_version(&owner, &node, &v, &mut sink)
                        .map(|e| e.display().to_string())
                }
            };
            let text = lines.join("\n");
            match result {
                Ok(entry) => TaskResult::VersionReady(
                    v,
                    Ok(trf!("{}\n\n入口：{}", text, entry)),
                ),
                Err(e) => TaskResult::VersionReady(v, Err(format!("{}\n{}", text, e))),
            }
        });
    }

    /// 启动时拉取版本列表：已有请求在途就不重复发（避免启动刷新叠加）。
    fn refresh_versions(&mut self, ctx: &egui::Context) {
        self.installed = versions::installed();
        let Some(seq) = self.versions_refresh.begin(false) else {
            return;
        };
        self.tasks.spawn(ctx, move || TaskResult::Versions {
            seq,
            result: versions::fetch_remote(),
        });
    }

    /// 手动点「刷新」：重新读本地安装（全局安装 + 当前实例自管版本）并拉远端列表。
    ///
    /// 手动刷新进行中时忽略重复点击（按钮同时置灰）；启动刷新还在途时允许取代它，
    /// 旧请求的结果到达后按序号丢弃，避免乱序覆盖新结果。
    fn manual_refresh_versions(&mut self, ctx: &egui::Context) {
        self.installed = versions::installed();
        let idx = self.sel();
        if let Some(i) = self.insts.get(idx) {
            self.managed_versions = dsh::managed_versions(&i.inst.cfg.id);
        }
        let Some(seq) = self.versions_refresh.begin(true) else {
            return;
        };
        self.tasks.spawn(ctx, move || TaskResult::Versions {
            seq,
            result: versions::fetch_remote(),
        });
    }








    /// 待确认条：写在配置/装包之前问一句（确认 / 取消）。
    fn confirm_bar(&mut self, ui: &mut egui::Ui) {
        let Some(c) = self.pending_confirm.clone() else {
            return;
        };
        egui::Frame::NONE
            .fill(theme::warn_soft())
            .corner_radius(10.0)
            .inner_margin(egui::Margin::symmetric(14, 10))
            .stroke(egui::Stroke::new(1.0, theme::warn().gamma_multiply(0.4)))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.set_max_height(0.0); // 高度按内容走，别把整块地方都占了
                // 竖排：问题一段、按钮一段。横排时问题一长（比如删实例要把路径写清楚）
                // 就会把右侧按钮顶出窗口，用户根本点不到"确认"。
                ui.vertical(|ui| {
                    ui.set_max_width(ui.available_width());
                    ui.label(
                        egui::RichText::new(c.question())
                            .size(FS_BODY)
                            .color(theme::text()),
                    );
                    ui.add_space(GAP_S);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::TOP), |ui| {
                        // 危险动作（删数据）用警示色，普通确认用主色
                        let (fill, text_col) = if c.is_destructive() {
                            (theme::err_solid(), egui::Color32::WHITE)
                        } else {
                            (theme::accent_solid(), egui::Color32::WHITE)
                        };
                        let ok = egui::Button::new(
                            egui::RichText::new(c.ok_label()).size(FS_BODY).color(text_col),
                        )
                        .fill(fill)
                        .stroke(egui::Stroke::NONE)
                        .corner_radius(8.0)
                        .min_size(egui::vec2(0.0, BTN_H));
                        let ok = ui.add(ok);
                        if theme::is_dark() {
                            tide::outline(ui, &ok, if c.is_destructive() { theme::err() } else { theme::accent() });
                        }
                        tide::feedback(ui, &ok);
                        if ok.clicked() {
                            self.pending_confirm = None;
                            match c.clone() {
                                // **不能在这里直接删**：确认条是在 console_overview 里画的，
                                // 此刻 self 还被那一帧借用着，而列表一变短，同帧后面记下的
                                // 下标就悬空了（曾经直接 panic：「len is 1 but the index is 1」）。
                                // 记成待办动作，等本帧绘制结束、在 ui() 里统一执行。
                                ConfirmAction::RemoveInstance { id, .. } => {
                                    self.pending_remove = Some(id)
                                }
                                // 卸载也要等绘制结束再做：删版本会改列表长度，
                                // 删全局安装会改 self.installed，都是同帧后面还要读的东西
                                ConfirmAction::UninstallGlobal => self.pending_uninstall = Some(None),
                                ConfirmAction::UninstallInstanceVersion { id, version, .. } => {
                                    self.pending_uninstall = Some(Some((id, version)))
                                }
                            }
                        }
                        if btn_secondary(ui, tr!("取消")).clicked() {
                            self.pending_confirm = None;
                        }
                    });
                });
            });
        ui.add_space(GAP_S);
    }

    /// 起停入口：作用于**当前选中的**实例。
    fn start_dsh(&mut self, ctx: &egui::Context) {
        let idx = self.sel();
        self.start_instance(idx, ctx);
    }

    /// 关闭当前选中的实例（整树）。
    fn stop_dsh(&mut self) {
        let idx = self.sel();
        self.stop_instance(idx);
    }

    /// 打开当前选中实例的 Web UI。
    fn open_web_ui(&mut self) {
        let idx = self.sel();
        self.open_instance_ui(idx);
    }

    /// 把所有自己拉起的实例都关掉（退出启动器时用）。
    fn stop_all_instances(&mut self) {
        for i in 0..self.insts.len() {
            if let Some(mut p) = self.insts[i].inst.proc.take() {
                config::log(&format!("stopping DSH tree pid={} on exit", p.pid));
                p.shutdown();
            }
            self.insts[i].inst.phase = instances::Phase::Stopped;
            self.insts[i].inst.token = None;
            self.insts[i].inst.running_since = None;
        }
    }

    /// 把**全局安装**切换/安装到某个版本。
    fn install_version(&mut self, ctx: &egui::Context, version: String) {
        if self.installing.is_some() {
            return;
        }
        self.installing = Some(version.clone());
        let first_install = global_version(self.installed.global.as_deref()).is_none();
        let v = version.clone();
        self.tasks.spawn(ctx, move || {
            let mut lines: Vec<String> = Vec::new();
            let mut sink = |s: String| lines.push(s);
            let r = versions::install_global(&v, &mut sink);
            let text = lines.join("\n");
            match r {
                Ok(spec) => TaskResult::Op(
                    trf!("全局安装已是 {}", v),
                    Ok(trf!("{}\n\n已执行: npm i -g {}", text, spec)),
                ),
                Err(e) => TaskResult::Op(
                    if first_install { trf!("安装 {} 失败", v) } else { trf!("切换 {} 失败", v) },
                    Err(format!("{}\n{}", text, e)),
                ),
            }
        });
    }




    /// 处理托盘动作。
    fn handle_tray(&mut self, ctx: &egui::Context) {
        while let Some(a) = tray::take_action() {
            match a {
                TrayAction::ToggleWindow => self.toggle_window(),
                // 托盘菜单作用于**当前选中的实例**：多实例下"启动/关闭"必须有个明确目标
                TrayAction::StartDsh => self.start_dsh(ctx),
                TrayAction::StopDsh => self.stop_dsh(),
                TrayAction::OpenWebUi => self.open_web_ui(),
                TrayAction::SetCloseToTray(to_tray) => {
                    self.settings.close_action =
                        if to_tray { CloseAction::Tray } else { CloseAction::Exit };
                    tray::set_close_to_tray(to_tray);
                    if let Err(e) = self.settings.save() {
                        config::log(&format!("save settings failed: {}", e));
                    }
                }
                TrayAction::Quit => self.quit = true,
            }
            let _ = ctx;
        }
    }

    /// 显示/隐藏主窗口（在托盘里切换）。
    fn toggle_window(&mut self) {
        if !self.tray_ok {
            return;
        }
        self.hidden_to_tray = !self.hidden_to_tray;
        tray::set_window_visible(!self.hidden_to_tray);
    }

    /// 消费后台任务结果。
    fn poll_tasks(&mut self, ctx: &egui::Context) {
        while let Ok(r) = self.tasks.rx.try_recv() {
            self.tasks.inflight = self.tasks.inflight.saturating_sub(1);
            match r {
                TaskResult::Versions { seq, result } => {
                    // 只有仍在等待的非空响应可以落盘，避免过期启动请求污染下次启动。
                    if self.versions_refresh.current_request(seq).is_some() {
                        if let Ok(list) = &result {
                            if !list.versions.is_empty() {
                                versions::save_cache(list);
                            }
                        }
                    }
                    if let Some((msg, err)) = apply_versions_result(
                        &mut self.versions,
                        &mut self.versions_refresh,
                        seq,
                        result,
                    ) {
                        self.toast = Some((msg, err));
                    }
                }
                TaskResult::VersionReady(ver, res) => {
                    // 哪个实例在等这个版本
                    let waiting: Vec<usize> = self
                        .insts
                        .iter()
                        .enumerate()
                        .filter(|(_, i)| i.inst.installing.as_deref() == Some(ver.as_str()))
                        .map(|(idx, _)| idx)
                        .collect();
                    let use_it: Vec<usize> = waiting
                        .iter()
                        .copied()
                        .filter(|idx| self.insts[*idx].inst.use_after_install)
                        .collect();
                    for idx in &waiting {
                        self.insts[*idx].inst.installing = None;
                        self.insts[*idx].inst.use_after_install = false;
                    }
                    self.installing_managed = None;
                    self.managed_versions =
                        dsh::managed_versions(&self.insts[self.sel()].inst.cfg.id);
                    match res {
                        Ok(text) => {
                            for idx in &waiting {
                                let item = &mut self.insts[*idx];
                                item.log.launcher(&item.inst.cfg, Level::Success, &text);
                            }
                            // 「装到自管目录」是"我要这个实例跑这个版本"：装完就切过去，
                            // 别让用户再点一次（否则界面还显示"全局安装"，像是没生效）。
                            for idx in &use_it {
                                self.insts[*idx].inst.cfg.set_managed_version(ver.clone());
                            }
                            if !use_it.is_empty() {
                                self.persist_instances();
                            }
                            // 装完**接着启动**：用户明确在「版本」页点了安装，
                            // 不该让他再点一次。安装要几分钟（实测 0.1.7-rc.1 约 220 秒），
                            // 中途让「启动」可点会在 npm 还没写完时就把进程拉起来
                            // ——所以安装期间那个按钮是禁用的，这里补上后半程。
                            for idx in waiting {
                                self.toast = Some((
                                    trf!("DSH {} 已装好，正在启动…", ver),
                                    false,
                                ));
                                self.start_instance(idx, ctx);
                            }
                        }
                        Err(e) => {
                            for idx in waiting {
                                let item = &mut self.insts[idx];
                                item.log.launcher(&item.inst.cfg, Level::Error, &e);
                                if matches!(
                                    item.inst.cfg.install_state(),
                                    settings::DshInstallState::Managed { version: ref v }
                                        if v == &ver
                                )
                                    && item.inst.cfg.mcp_mode() != settings::McpMode::Off
                                {
                                    item.registration.auto_apply(&self.settings, &item.inst.cfg, true, ctx);
                                }
                            }
                            self.toast = Some((trf!("安装 DSH {} 失败", ver), true));
                        }
                    }
                }
                TaskResult::Op(title, res) => {
                    self.installing = None;
                    self.uninstalling_global = false;
                    match res {
                        Ok(text) => {
                            self.toast = Some((title, false));
                            if let Some(item) = self.insts.first_mut() {
                                item.log.launcher(&item.inst.cfg, Level::Success, &text);
                            }
                        }
                        Err(e) => {
                            self.toast = Some((title, true));
                            if let Some(item) = self.insts.first_mut() {
                                item.log.launcher(&item.inst.cfg, Level::Error, &e);
                            }
                        }
                    }
                    self.installed = versions::installed();
                }
            }
        }
        if self.tasks.inflight > 0 {
            ctx.request_repaint_after(std::time::Duration::from_millis(200));
        }
    }

    /// 有没有"起来了但 token 还没抓到"的实例（token 迟到时要持续重绘去补抓）。
    fn any_waiting_token(&self) -> bool {
        self.insts.iter().any(|i| {
            i.inst.phase == instances::Phase::Running
                && i.inst.token.is_none()
                && i.inst.proc.is_some()
        })
    }

    /// 轮询所有实例：就绪 / 超时 / 提前退出 / 被外部关掉。
    ///
    /// 逻辑本身在 [`instances::poll`]，这里只负责把结果反映到界面上
    /// （toast、失败详情、自动开浏览器）。
    fn poll_dsh(&mut self) {
        let host = self.host();
        let mut events = Vec::new();
        let mut starting = 0usize;
        let mut newly_up: Vec<usize> = Vec::new();

        for (idx, item) in self.insts.iter_mut().enumerate() {
            let before = item.inst.phase.clone();
            // 单实例轮询：把这一项单独跑一遍 poll，拿到的就是它的迁移
            let (ev, st) = instances::poll(std::slice::from_mut(&mut item.inst), &host);
            events.extend(ev);
            if st > 0 {
                starting += 1;
            }
            if before == instances::Phase::Starting
                && item.inst.phase == instances::Phase::Running
            {
                newly_up.push(idx);
            }
        }

        if let Some(first) = events.first() {
            self.toast = Some((events.join("\n"), false));
            let _ = first;
        }

        // 起来了就按设置自动开浏览器（只对刚就绪的那些）
        for idx in newly_up {
            self.insts[idx].maintenance.request();
            let (name, url, token, no_browser) = {
                let i = &self.insts[idx].inst;
                (
                    i.cfg.name.clone(),
                    i.url(&host),
                    i.token.clone(),
                    i.suppress_auto_browser,
                )
            };
            config::log(&format!("instance {} web UI is up", name));
            self.toast = Some((trf!("{} 已启动", name), false));
            if self.settings.auto_open_browser && !no_browser {
                let _ = webui::open_web_ui(&url, token.as_deref());
            }
            // 只影响这一次启动
            self.insts[idx].inst.suppress_auto_browser = false;
        }

        self.starting_count = starting;
    }

    /// 处理 CLI 控制请求：UI 线程串行执行，结果原路回给通道线程。
    fn poll_control(&mut self) {
        let Some(server) = self.control.take() else { return };
        while let Ok(incoming) = server.rx.try_recv() {
            let result = control::execute(
                incoming.request.command.clone(),
                self,
                incoming.request.caller.as_deref(),
            );
            let line = control::reply_line(result);
            let _ = incoming.reply.send(line);
        }
        self.control = Some(server);
    }

    /// ephemeral 实例 TTL：每 5 秒查一次，到点自动停+删。
    fn tick_ephemeral(&mut self) {
        if self.last_ephemeral_check.elapsed() < std::time::Duration::from_secs(5) {
            return;
        }
        self.last_ephemeral_check = std::time::Instant::now();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let expired: Vec<String> = self
            .insts
            .iter()
            .filter(|i| i.inst.cfg.ephemeral && !i.inst.cfg.is_global())
            .filter(|i| {
                let ttl = if i.inst.cfg.ttl_secs == 0 {
                    settings::DEFAULT_TTL_SECS
                } else {
                    i.inst.cfg.ttl_secs
                };
                i.inst.cfg.created_at > 0 && now >= i.inst.cfg.created_at.saturating_add(ttl)
            })
            .map(|i| i.inst.cfg.id.clone())
            .collect();
        if expired.is_empty() {
            return;
        }
        for id in expired {
            config::log(&format!("ephemeral instance {} expired; removing", id));
            if let Err(e) = self.remove_one_instance(&id, false) {
                config::log(&format!("ephemeral cleanup {} failed: {}", id, e));
            }
        }
        self.persist_instances();
    }
}

// ------------------------------------------------------------------ 控制面后端

impl control::Backend for App {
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
        let host = self.host();
        self.insts
            .iter()
            .filter(|i| {
                matches!(
                    i.inst.phase,
                    instances::Phase::Running | instances::Phase::Starting
                ) || webui::listening(&host, i.inst.cfg.port)
            })
            .map(|i| i.inst.cfg.id.clone())
            .collect()
    }

    fn is_running(&self, id: &str) -> bool {
        let host = self.host();
        self.insts
            .iter()
            .find(|i| i.inst.cfg.id == id)
            .map(|i| {
                matches!(
                    i.inst.phase,
                    instances::Phase::Running | instances::Phase::Starting
                ) || webui::listening(&host, i.inst.cfg.port)
            })
            .unwrap_or(false)
    }

    fn state(&self, id: &str) -> String {
        self.insts
            .iter()
            .find(|i| i.inst.cfg.id == id)
            .map(|i| match &i.inst.phase {
                instances::Phase::Running => "running",
                instances::Phase::Starting => "starting",
                instances::Phase::Failed(_) => "failed",
                instances::Phase::Stopped => {
                    if self.is_running(id) {
                        "running"
                    } else {
                        "stopped"
                    }
                }
            })
            .unwrap_or("stopped")
            .to_string()
    }

    fn token(&self, id: &str) -> Option<String> {
        self.insts
            .iter()
            .find(|i| i.inst.cfg.id == id)
            .and_then(|i| i.inst.token.clone())
    }

    fn url(&self, id: &str) -> String {
        let host = self.host();
        self.insts
            .iter()
            .find(|i| i.inst.cfg.id == id)
            .map(|i| i.inst.url(&host))
            .unwrap_or_default()
    }

    fn start(&mut self, id: &str, no_browser: bool) -> Result<(), control::CtlError> {
        let Some(idx) = self.insts.iter().position(|i| i.inst.cfg.id == id) else {
            return Err(control::CtlError::new(
                control::EXIT_NOT_FOUND,
                format!("找不到实例：{}", id),
            ));
        };
        {
            let cfg = &self.insts[idx].inst.cfg;
            // 统一启动前置校验（三态语义/未安装不回落全局/业务码 4）。
            if let Some(e) = control::start_precondition_error(cfg) {
                return Err(e);
            }
        }
        if no_browser {
            self.insts[idx].inst.suppress_auto_browser = true;
        }
        let ctx = self.egui_ctx.clone();
        self.start_instance(idx, &ctx);
        Ok(())
    }

    fn stop(&mut self, id: &str) -> Result<(), control::CtlError> {
        let Some(idx) = self.insts.iter().position(|i| i.inst.cfg.id == id) else {
            return Err(control::CtlError::new(
                control::EXIT_NOT_FOUND,
                format!("找不到实例：{}", id),
            ));
        };
        self.stop_instance(idx);
        Ok(())
    }

    fn open(&mut self, id: &str) -> Result<(), control::CtlError> {
        let Some(idx) = self.insts.iter().position(|i| i.inst.cfg.id == id) else {
            return Err(control::CtlError::new(
                control::EXIT_NOT_FOUND,
                format!("找不到实例：{}", id),
            ));
        };
        if !self.is_running(id) {
            return Err(control::CtlError::new(
                control::EXIT_CONFLICT,
                "实例没在运行：先 start",
            ));
        }
        self.open_instance_ui(idx);
        Ok(())
    }

    fn remove_instance(&mut self, id: &str, keep_data: bool) -> Result<(), control::CtlError> {
        self.remove_one_instance(id, keep_data)
            .map_err(|e| control::CtlError::new(control::EXIT_CONFLICT, e))?;
        self.settings.instances.retain(|i| i.id != id);
        self.persist_instances();
        Ok(())
    }

    fn save_settings(&mut self) -> Result<(), control::CtlError> {
        // 只用设置里的实例列表：控制面的 create/update/delete 已经同步过 insts。
        // **不能**在这里重建 url/profile——否则 `settings set url` 会被实例覆盖。
        self.settings
            .save()
            .map_err(|e| {
                control::CtlError::new(control::EXIT_CONFLICT, format!("保存设置失败：{}", e))
            })
    }

    fn verify_deleted(&mut self, ids: &[String]) -> Result<(), control::CtlError> {
        for id in ids {
            if self.settings.instances.iter().any(|i| &i.id == id)
                || self.insts.iter().any(|i| &i.inst.cfg.id == id)
            {
                return Err(control::CtlError::new(
                    control::EXIT_CONFLICT,
                    format!("删除后实例 {} 仍在内存/配置里", id),
                ));
            }
        }
        Ok(())
    }

    fn on_create(&mut self, cfg: &settings::InstanceConfig) {
        self.insts.push(InstItem::new(cfg.clone()));
        self.selected = self.insts.len() - 1;
        self.page = Page::Console;
        self.section = Section::Overview;
        let _ = dsh::install_launcher_skill(&cfg.resolved_home());
        self.egui_ctx.request_repaint();
    }

    fn on_update(&mut self, cfg: &settings::InstanceConfig) {
        if let Some(item) = self.insts.iter_mut().find(|i| i.inst.cfg.id == cfg.id) {
            if registration::binding_changed(&item.inst.cfg, cfg) {
                item.registration.changed(&self.settings, cfg);
            }
            item.inst.cfg = cfg.clone();
        }
        self.egui_ctx.request_repaint();
    }

    fn on_delete(&mut self, _id: &str) {
        self.selected = self.sel();
        self.egui_ctx.request_repaint();
    }

    fn mcp_apply(
        &mut self,
        cfg: &settings::InstanceConfig,
    ) -> Result<Option<crate::integration::RegistrationResult>, control::CtlError> {
        // GUI 线程不能阻塞在注册命令上：改为后台任务，状态/结果由 MCP 面板轮询显示。
        if let Some(idx) = self.insts.iter().position(|i| i.inst.cfg.id == cfg.id) {
            self.insts[idx].inst.cfg = cfg.clone();
            let snapshot = self.settings.clone();
            let egui_ctx = self.egui_ctx.clone();
            let item = &mut self.insts[idx];
            item.registration
                .auto_apply(&snapshot, &item.inst.cfg, false, &egui_ctx);
        }
        Ok(None)
    }

    fn settings_changed(&mut self) {
        // url/profile 是全局实例的镜像：同步 settings 与 GUI 内存两边，
        // 否则下一次 persist_instances() 会用旧实例配置把它们覆盖回去。
        self.settings.sync_global_instance_mirror();
        let global = self
            .settings
            .instances
            .iter()
            .find(|i| i.is_global())
            .cloned();
        if let Some(g) = global {
            if let Some(item) = self.insts.iter_mut().find(|i| i.inst.cfg.is_global()) {
                item.inst.cfg.port = g.port;
                item.inst.cfg.profile = g.profile.clone();
                item.inst.cfg.mcp = Some(settings::McpMode::Write);
            }
        }
        i18n::set(if self.cjk_available { self.settings.language } else { Lang::En });
        theme::set_dark(self.settings.theme == ThemeMode::Dark);
        apply_theme(&self.egui_ctx);
        tray::set_close_to_tray(self.settings.close_action == CloseAction::Tray);
        self.egui_ctx.request_repaint();
    }
}

// ------------------------------------------------------------------ eframe::App

impl eframe::App for App {
    /// 每帧 UI 之前：处理后台结果、DSH 轮询、托盘动作。
    /// （egui 0.36 的 eframe 把「非绘制逻辑」与「绘制」拆成 logic / ui 两步。）
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll_tasks(ctx);
        self.poll_dsh();
        self.handle_tray(ctx);
        // CLI 控制请求：在 UI 线程执行，建/改实例与设置实时进界面
        self.poll_control();
        self.tick_ephemeral();
        let selected = self.sel();
        for (idx, item) in self.insts.iter_mut().enumerate() {
            let active = self.page == Page::Console && self.section == Section::Overview && idx == selected;
            let was_busy = item.registration.busy();
            item.registration.poll(ctx, &item.inst.cfg, active);
            if was_busy && !item.registration.busy() {
                item.maintenance.reset();
                item.maintenance.request();
            }
            item.log.observe(&item.inst.cfg, &item.inst.phase);
            item.maintenance.tick(&self.settings, &item.inst.cfg, ctx, active,
                item.inst.phase == instances::Phase::Running, item.registration.busy());
        }

        if self.quit {
            self.shutdown();
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        }
        if self.starting_count > 0 || self.any_waiting_token() {
            ctx.request_repaint_after(std::time::Duration::from_millis(250));
        }
        // 关窗兜底：✕ 的处理见 close_requested()
        if ctx.input(|i| i.viewport().close_requested()) && !self.hidden_to_tray {
            if self.tray_ok && self.settings.close_action == CloseAction::Tray {
                self.hidden_to_tray = true;
                tray::set_window_visible(false);
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                config::log("window hidden to tray");
            } else {
                self.shutdown();
            }
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        if self.quit {
            return;
        }
        let ctx = ui.ctx().clone();

        self.top_bar(ui);

        let nav = egui::Panel::left("nav")
            .exact_size((ui.available_width() * 0.215).clamp(190.0, 248.0))
            .resizable(false)
            .frame(
                egui::Frame::NONE
                    .fill(theme::sidebar())
                    .inner_margin(egui::Margin::symmetric(12, 16)),
            )
            .show(ui, |ui| self.sidebar(ui));
        // 侧栏右侧分隔线
        let nr = nav.response.rect;
        ui.painter().vline(
            nr.right() - 0.5,
            nr.y_range(),
            egui::Stroke::new(1.0, theme::border()),
        );

        if let Some(index) = self.insts.iter().position(|i| i.maintenance.alert(&i.inst.cfg)) {
            egui::Panel::bottom("mcp_action").show(ui, |ui| {
                let item = &mut self.insts[index];
                ui.horizontal_wrapped(|ui| {
                    ui.colored_label(theme::warn(), trf!("{} · {} 的 MCP 注册需要处理", display_name(&item.inst.cfg), item.inst.cfg.profile_or_default()));
                    if btn_secondary(ui, tr!("查看配置")).clicked() {
                        self.selected = index;
                        self.page = Page::Console;
                        self.section = Section::Overview;
                        item.maintenance.focus = true;
                        item.maintenance.dismiss();
                    }
                    if btn_ghost(ui, "×").clicked() { item.maintenance.dismiss(); }
                });
            });
        }
        // 提示条：底部内嵌圆角卡片（左右留白，不铺满整条）
        if self.toast.is_some() {
            egui::Panel::bottom("toast")
                .frame(
                    egui::Frame::NONE
                        .fill(theme::bg())
                        .inner_margin(egui::Margin {
                            left: 12,
                            right: 12,
                            top: 8,
                            bottom: 12,
                        }),
                )
                .show(ui, |ui| self.toast_bar(ui));
        }

        // 实例行上的动作要在绘制结束后再执行（绘制期间不能同时可变借用 self）
        let pending = self.pending_inst_act.take();
        let pending_rm = self.pending_remove.take();
        let pending_un = self.pending_uninstall.take();
        egui::CentralPanel::default()
            .frame(egui::Frame::NONE.fill(theme::bg()).inner_margin(egui::Margin::same(16)))
            .show(ui, |ui| match self.page {
                Page::Launcher => self.tab_launcher_settings(ui),
                Page::Console => self.tab_console(ui),
            });

        // 删除实例：确认条只负责"记下来"，真正的删除在这里做——
        // 绘制已经结束，列表怎么变都不会再有悬空下标
        if let Some(id) = pending_rm {
            self.remove_instance_by_id(&id);
        }
        if let Some(target) = pending_un {
            self.run_uninstall(target, &ctx);
        }

        if let Some((idx, act)) = pending {
            self.run_instance_act(idx, act, &ctx);
        }

        if let Some(draft) = &mut self.create_dialog {
            if let Some(create) = draft.show(&ctx, &self.settings) {
                let draft = self.create_dialog.take().unwrap();
                if create {
                    self.add_instance(draft);
                    self.page = Page::Console;
                }
            }
        }
    }
}

// ------------------------------------------------------------------ 主题

mod theme {
    use egui::Color32;
    use std::sync::atomic::{AtomicBool, Ordering};

    /// 当前风格：false = 浅色，true = 深色。
    /// 用原子量而不是把调色板传遍全场——配色是全局观感，本来就该是全局状态；
    /// 切换后下一帧重绘就会取到新值（切风格时会 request_repaint）。
    static DARK: AtomicBool = AtomicBool::new(false);

    pub fn is_dark() -> bool {
        DARK.load(Ordering::Relaxed)
    }

    pub fn set_dark(dark: bool) {
        DARK.store(dark, Ordering::Relaxed);
    }

    fn pick(light: u32, dark: u32) -> Color32 {
        let v = if is_dark() { dark } else { light };
        Color32::from_rgb((v >> 16) as u8, (v >> 8) as u8, (v & 0xff) as u8)
    }

    // —— 画布与表面 ——
    /// 窗口画布（最底层）
    pub fn bg() -> Color32 {
        pick(0xf4f7fb, 0x0f172a)
    }
    /// 顶栏 / 侧栏
    pub fn sidebar() -> Color32 {
        pick(0xffffff, 0x162033)
    }
    /// 卡片表面
    pub fn card() -> Color32 {
        pick(0xffffff, 0x1e293b)
    }
    /// 控件底（次要按钮 / 输入框 / 提示条）
    pub fn surface() -> Color32 {
        pick(0xf8fafc, 0x172235)
    }
    /// 控件悬停底
    pub fn surface_hover() -> Color32 {
        pick(0xeff6ff, 0x26364c)
    }

    // —— 主色与语义色 ——
    pub fn accent() -> Color32 {
        pick(0x1e40af, 0x93c5fd)
    }
    pub fn accent_soft() -> Color32 {
        pick(0xdbeafe, 0x172554)
    }
    pub fn ok() -> Color32 {
        pick(0x065f46, 0x6ee7b7)
    }
    pub fn ok_soft() -> Color32 {
        pick(0xd1fae5, 0x063c35)
    }
    pub fn warn() -> Color32 {
        pick(0x92400e, 0xfcd34d)
    }
    pub fn warn_soft() -> Color32 {
        pick(0xfef3c7, 0x422d13)
    }
    pub fn err() -> Color32 {
        pick(0x991b1b, 0xfca5a5)
    }
    pub fn err_soft() -> Color32 {
        pick(0xfee2e2, 0x481e2b)
    }

    // —— 实色：**按钮填充**专用 ——
    // 上面那几个是"当前景用"的（深色模式下要够亮才看得清文字），
    // 但拿它们当按钮底再配白字就糊了（亮蓝上的白字对比度只有 ~2:1）。
    // 所以按钮底色单独给一组饱和度够、白字压得住的实色。
    pub fn accent_solid() -> Color32 {
        pick(0x1d4ed8, 0x2563eb)
    }
    pub fn ok_solid() -> Color32 {
        pick(0x047857, 0x047857)
    }
    pub fn err_solid() -> Color32 {
        pick(0xb91c1c, 0xb91c1c)
    }

    // —— 文字与描边 ——
    /// 主文字：浅色下近黑，深色下近白——**两边都不用灰字**
    pub fn text() -> Color32 {
        pick(0x0f172a, 0xf1f5f9)
    }
    /// 次要文字：浅色下中灰（白底上足够清），深色下用**很亮的浅色**，
    /// 不做"深灰压黑底"那种看不清的处理
    pub fn dim() -> Color32 {
        pick(0x475569, 0xcbd5e1)
    }
    /// 描边 / 分隔线
    pub fn border() -> Color32 {
        pick(0xdfe6ef, 0x34445b)
    }
    pub fn control_border() -> Color32 {
        pick(0x7a899f, 0x8396b1)
    }
}

/// 潮线卡片投影：浅色只留极淡阴影（0 2 6 0 / 黑 4%），深色取消投影、靠面色和细边分层。
fn card_shadow() -> egui::epaint::Shadow {
    egui::epaint::Shadow {
        offset: [0, 2],
        blur: 6,
        spread: 0,
        color: egui::Color32::from_black_alpha(if theme::is_dark() { 0 } else { 10 }),
    }
}

/// 菜单与模态投影：浅色 8% / 深色 24% 黑（不靠毛玻璃分层）。
fn popup_shadow() -> egui::epaint::Shadow {
    egui::epaint::Shadow {
        offset: [0, 4],
        blur: 16,
        spread: 0,
        color: egui::Color32::from_black_alpha(if theme::is_dark() { 61 } else { 20 }),
    }
}

/// 应用整套外观：当前风格（浅/深）、字号、控件配色。
/// 切换风格后调用一次即可，下一帧全部生效。
fn apply_theme(ctx: &egui::Context) {
    use egui::{CornerRadius, Stroke, Theme};

    // 风格由设置决定，不跟随系统：避免窗口标题栏与内容一亮一暗的割裂
    if theme::is_dark() {
        ctx.set_theme(egui::ThemePreference::Dark);
    } else {
        ctx.set_theme(egui::ThemePreference::Light);
    }

    let mut v = if theme::is_dark() { egui::Visuals::dark() } else { egui::Visuals::light() };
    v.panel_fill = theme::bg();
    v.window_fill = theme::card();
    v.window_stroke = Stroke::new(1.0, theme::border());
    v.extreme_bg_color = theme::surface(); // 输入框底色
    v.faint_bg_color = theme::surface();
    v.hyperlink_color = theme::accent();
    v.window_corner_radius = CornerRadius::same(12);
    v.menu_corner_radius = CornerRadius::same(10);
    v.popup_shadow = popup_shadow();
    v.window_shadow = popup_shadow();
    v.selection.bg_fill = theme::accent().gamma_multiply(0.28);
    v.selection.stroke = Stroke::new(1.0, theme::accent());

    let radius = CornerRadius::same(8);
    // 非交互（标签、卡片内的框）
    v.widgets.noninteractive.bg_fill = theme::card();
    v.widgets.noninteractive.weak_bg_fill = theme::card();
    v.widgets.noninteractive.bg_stroke = Stroke::new(1.0, theme::border());
    v.widgets.noninteractive.fg_stroke = Stroke::new(1.0, theme::text());
    v.widgets.noninteractive.corner_radius = radius;
    // 普通（次要按钮、勾选框）
    v.widgets.inactive.bg_fill = theme::surface();
    v.widgets.inactive.weak_bg_fill = theme::surface();
    v.widgets.inactive.bg_stroke = Stroke::new(1.0, theme::control_border());
    v.widgets.inactive.fg_stroke = Stroke::new(1.0, theme::text());
    v.widgets.inactive.corner_radius = radius;
    // 悬停
    v.widgets.hovered.bg_fill = theme::surface_hover();
    v.widgets.hovered.weak_bg_fill = theme::surface_hover();
    v.widgets.hovered.bg_stroke = Stroke::new(1.5, theme::accent());
    v.widgets.hovered.fg_stroke = Stroke::new(1.0, theme::text());
    v.widgets.hovered.corner_radius = radius;
    // 按下 / 打开
    v.widgets.active.bg_fill = theme::accent_soft();
    v.widgets.active.weak_bg_fill = theme::accent_soft();
    v.widgets.active.bg_stroke = Stroke::new(1.0, theme::accent());
    v.widgets.active.fg_stroke = Stroke::new(1.0, theme::text());
    v.widgets.active.corner_radius = radius;
    v.widgets.open.bg_fill = theme::surface();
    v.widgets.open.weak_bg_fill = theme::surface();
    v.widgets.open.bg_stroke = Stroke::new(1.0, theme::border());
    v.widgets.open.fg_stroke = Stroke::new(1.0, theme::text());
    v.widgets.open.corner_radius = radius;

    // 潮线控件样式：统一输入框/下拉/按钮的边线、底色、悬停与圆角。
    tide::style(&mut v);

    // 明暗两套都设成同一份，万一系统主题在运行中切换也不会跳成别的样子
    ctx.set_visuals_of(Theme::Light, v.clone());
    ctx.set_visuals_of(Theme::Dark, v);

    // 字号整体调大一档，按钮/输入框这些标准控件才跟得上
    ctx.all_styles_mut(|style| {
        style.text_styles = [
            (egui::TextStyle::Heading, egui::FontId::proportional(FS_PAGE)),
            (egui::TextStyle::Body, egui::FontId::proportional(FS_BODY)),
            (egui::TextStyle::Button, egui::FontId::proportional(FS_BODY)),
            (egui::TextStyle::Small, egui::FontId::proportional(FS_AUX)),
            (egui::TextStyle::Monospace, egui::FontId::monospace(FS_AUX)),
        ]
        .into();
        style.spacing.item_spacing = egui::vec2(GAP_S, GAP_S);
        style.spacing.button_padding = egui::vec2(12.0, 8.0);
        // 标准控件统一从 34 高起步：按钮、输入框、下拉框高度一致
        style.spacing.interact_size = egui::vec2(40.0, BTN_H);
        // 气泡/菜单：统一内边距、圆角与最大宽度（tooltip 复用 menu_margin）
        style.spacing.menu_margin = egui::Margin::same(12);
        style.spacing.tooltip_width = 380.0;
        style.interaction.tooltip_delay = 0.35;
        style.interaction.tooltip_grace_time = 0.2;
    });
}

// ------------------------------------------------------------------ 绘制

impl App {
    fn top_bar(&mut self, ui: &mut egui::Ui) {
        let panel = egui::Panel::top("top")
            .exact_size(64.0)
            .frame(
                egui::Frame::NONE
                    .fill(theme::sidebar())
                    .inner_margin(egui::Margin::symmetric(16, 8)),
            )
            .show(ui, |ui| {
                ui.horizontal_centered(|ui| {
                    let tex = icon::logo_texture(ui.ctx(), theme::is_dark());
                    ui.add(egui::Image::new(&tex).fit_to_exact_size(egui::vec2(30.0, 30.0)));
                    ui.add_space(GAP_M);
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 1.0;
                        ui.label(
                            egui::RichText::new("DSH Launch Console")
                                .size(FS_TITLE)
                                .strong()
                                .color(theme::text()),
                        );
                        ui.label(
                            egui::RichText::new(tr!("DeepSeek Harness 启动器"))
                                .size(FS_AUX)
                                .color(theme::dim()),
                        );
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        // 多实例下的总体状态：能跑几个、在跑几个
                        let running = self
                            .insts
                            .iter()
                            .filter(|i| i.inst.phase == instances::Phase::Running)
                            .count();
                        let starting = self
                            .insts
                            .iter()
                            .any(|i| i.inst.phase == instances::Phase::Starting);
                        let failed = self
                            .insts
                            .iter()
                            .any(|i| matches!(i.inst.phase, instances::Phase::Failed(_)));
                        // 实例多起来时把数量也说清楚，不然"运行中"看不出是几个
                        let show_count = self.insts.len() > 1;
                        let (fg, bg, label) = if starting {
                            (theme::warn(), theme::warn_soft(), tr!("启动中…").to_string())
                        } else if running > 0 {
                            (
                                theme::ok(),
                                theme::ok_soft(),
                                if show_count {
                                    trf!("运行中 {}/{}", running, self.insts.len())
                                } else {
                                    tr!("运行中").to_string()
                                },
                            )
                        } else if failed {
                            (theme::err(), theme::err_soft(), tr!("启动失败").to_string())
                        } else {
                            (theme::dim(), theme::surface(), tr!("未启动").to_string())
                        };
                        status_chip(ui, &label, fg, bg);
                    });
                });
            });

        // 顶栏底部分隔线（比整圈描边干净）
        let r = panel.response.rect;
        ui.painter()
            .hline(r.x_range(), r.bottom() - 0.5, egui::Stroke::new(1.0, theme::border()));
    }

    /// 侧栏：**全局实例** + **其余实例列表**，最下方固定「＋ 新建实例 / 设置 / 版本号」。
    ///
    /// 全局实例单独拎出来放在最上面：它不是"又一个实例"，而是全局那一份的代表，
    /// 永远存在、不可删。新建实例是**动作**、不是实例，放到最底部、设置上方：
    /// 偶尔才点一次，不该混在实例列表里占视线；设置贴着底边上一格。
    fn sidebar(&mut self, ui: &mut egui::Ui) {
        ui.add_space(GAP_XS);

        let global_ver = self.installed.global.clone();
        let mut picked: Option<usize> = None;

        // —— 全局实例（固定，永远排最上面）——
        if let Some(gidx) = self.insts.iter().position(|i| i.inst.cfg.is_global()) {
            let item = &self.insts[gidx];
            let selected = self.page == Page::Console && self.sel() == gidx;
            let dot = phase_dot(&item.inst.phase);
            let hint = trf!(
                "{}:{} · {} · {}",
                self.host(),
                item.inst.cfg.port,
                version_text_for(&item.inst.cfg, global_ver.as_deref()),
                item.inst.status_text()
            );
            let summary = format!(":{} · {}", item.inst.cfg.port, version_text_for(&item.inst.cfg, global_ver.as_deref()));
            if sidebar_item(ui, selected, tr!("全局实例"), &summary, &hint, dot) {
                picked = Some(gidx);
            }
        }

        // —— 其余实例（自己建的；多了就滚动）——
        let others: Vec<usize> = (0..self.insts.len())
            .filter(|i| !self.insts[*i].inst.cfg.is_global())
            .collect();
        ui.add_space(GAP_M);
        ui.label(
            egui::RichText::new(trf!("其它实例（{}）", others.len()))
                .size(FS_SMALL)
                .color(theme::dim()),
        );
        ui.add_space(GAP_XS);

        // 底部固定区（新建实例 + 设置 + 版本号）先留出来，列表不会被它挤没
        const BOTTOM_RESERVE: f32 = 148.0;
        let list_h = (ui.available_height() - BOTTOM_RESERVE).max(80.0);
        if others.is_empty() {
            ui.label(
                egui::RichText::new(tr!("还没有其它实例"))
                    .size(FS_SMALL)
                    .color(theme::dim()),
            );
        } else {
            egui::ScrollArea::vertical()
                .id_salt("sidebar_instances")
                .max_height(list_h)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    for idx in others {
                        let item = &self.insts[idx];
                        let selected = self.page == Page::Console && self.sel() == idx;
                        let dot = phase_dot(&item.inst.phase);
                        let hint = trf!(
                            "{}:{} · {} · {}",
                            self.host(),
                            item.inst.cfg.port,
                            version_text_for(&item.inst.cfg, global_ver.as_deref()),
                            item.inst.status_text()
                        );
                        let hint = if item.inst.cfg.ephemeral {
                            format!("{} · {}", hint, tr!("临时"))
                        } else {
                            hint
                        };
                        let summary = format!(":{} · {}", item.inst.cfg.port, version_text_for(&item.inst.cfg, global_ver.as_deref()));
                        if sidebar_item(ui, selected, &item.inst.cfg.name, &summary, &hint, dot) {
                            picked = Some(idx);
                        }
                        ui.add_space(GAP_XS);
                    }
                });
        }
        if let Some(idx) = picked {
            if self.sel() != idx {
                self.selected = idx;
            }
            self.page = Page::Console;
        }

        // —— 最下方（自下而上摆）：版本号 → 设置 → ＋ 新建实例 ——
        // bottom_up 里**先摆的在最下面**：版本号贴底，设置压在它上面，
        // 新建实例再往上一格——正好落在设置上方。
        ui.with_layout(egui::Layout::bottom_up(egui::Align::LEFT), |ui| {
            ui.add_space(GAP_XS);
            ui.label(
                egui::RichText::new(format!("v{}", env!("CARGO_PKG_VERSION")))
                    .size(FS_SMALL)
                    .color(theme::dim()),
            );
            ui.add_space(GAP_S);
            if sidebar_item(ui, self.page == Page::Launcher, tr!("设置"), "", "", None) {
                self.page = Page::Launcher;
            }
            ui.add_space(GAP_S);
            if sidebar_action(ui, tr!("＋  新建实例")) {
                self.create_dialog = Some(registration::CreateDialog::new(&self.settings));
            }
        });
    }

    // ------------------------------------------------------ 控制台

    // ------------------------------------------------------ 实例控制台

    /// 实例控制台 = **选中实例的设置页**。
    ///
    /// 一个实例的全部事情都在这一页：状态与启停、实例配置（名字/端口/profile/
    /// 版本/DSH 主目录）、版本管理。用顶部分段切换，因为它们都是
    /// 同一个实例的属性——拆成三个侧栏页面会让人反复跳。
    fn tab_console(&mut self, ui: &mut egui::Ui) {
        let idx = self.sel();
        let Some(item) = self.insts.get(idx) else {
            empty_state(ui, "+", tr!("还没有实例。用左侧栏的「＋ 新建实例」加一个。"));
            return;
        };
        let name = display_name(&item.inst.cfg).to_owned();
        // 先为分段控件留出宽度，长名称仅在剩余区域内省略。
        ui.horizontal(|ui| {
            let width = (ui.available_width() - 196.0).max(1.0);
            ui.allocate_ui_with_layout(egui::vec2(width, 42.0), egui::Layout::left_to_right(egui::Align::Center), |ui| {
                ui.set_width(width);
                ui.heading(egui::RichText::new(tr!("控制台")).size(FS_PAGE).strong().color(theme::text()));
                ui.label(egui::RichText::new("/").color(theme::dim()));
                ui.add(egui::Label::new(egui::RichText::new(&name).size(FS_TITLE).color(theme::text())).truncate())
                    .on_hover_text(&name);
            });
            self.section_switch(ui);
        });
        ui.add_space(GAP_S);
        self.confirm_bar(ui);
        egui::ScrollArea::vertical()
            .id_salt(("console_body", idx, self.section as u8))
            .auto_shrink([false, false])
            .show(ui, |ui| match self.section {
                Section::Overview => self.console_overview(ui, idx),
                Section::Versions => self.console_versions(ui),
            });
    }

    fn section_switch(&mut self, ui: &mut egui::Ui) {
        // —— 分段切换：潮线胶囊 tab，选中项浅蓝底 + 蓝字 + 内描边 ——
        egui::Frame::NONE
            .fill(theme::card())
            .stroke(egui::Stroke::new(1.0, theme::border()))
            .corner_radius(10.0)
            .inner_margin(egui::Margin::same(3))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = GAP_XS;
                    for (sec, label) in [
                        (Section::Overview, tr!("概览")),
                        (Section::Versions, tr!("版本")),
                    ] {
                        let selected = self.section == sec;
                        let response = tide::segment(ui, label, selected);
                        if response.clicked() {
                            self.section = sec;
                        }
                    }
                });
        });
    }

    /// 概览：该实例的状态、启停、以及它的全部配置。
    ///
    /// 实例行上的动作要在绘制结束后执行（绘制期间已经可变借用了 self），
    /// 所以这里把动作存进 `pending_inst_act`，由 `ui()` 在绘制后统一执行。
    fn console_overview(&mut self, ui: &mut egui::Ui, idx: usize) {
        // 兜底：idx 来自本帧早些时候算出的选中项，而这中间可能已经有人把实例删了
        // （确认条就是干这个的）。宁可这一帧不画，也不能越界 panic——
        // GUI 一 panic 就是整个窗口消失，用户只看到"闪退"。
        if idx >= self.insts.len() {
            return;
        }
        let host = self.host();
        // 全局安装那一份的版本号：没钉版本的实例显示的就是它，
        // 所以要在借用 self.insts 之前先取出来
        let global_ver = self.installed.global.clone();
        let item = &mut self.insts[idx];
        let inst = &item.inst;
        let running = matches!(inst.phase, instances::Phase::Running);
        let starting = matches!(inst.phase, instances::Phase::Starting);
        let live = running || starting;
        let installing = inst.installing.is_some();
        let stoppable = inst.stoppable();
        let installed = dsh::instance_dsh_installed(&inst.cfg);
        let missing_dsh = dsh_missing_for_overview(running, starting, installing, installed);

        // —— 状态卡 ——
        card(ui, |ui| {
            ui.horizontal(|ui| {
                let (fg, bg) = match inst.phase {
                    instances::Phase::Running => (theme::ok(), theme::ok_soft()),
                    instances::Phase::Starting => (theme::warn(), theme::warn_soft()),
                    instances::Phase::Failed(_) => (theme::err(), theme::err_soft()),
                    instances::Phase::Stopped => (theme::dim(), theme::surface()),
                };
                status_chip(ui, &inst.status_text(), fg, bg);
                if let Some(since) = inst.running_since {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(
                            egui::RichText::new(trf!("已运行 {}", fmt_dur(since.elapsed().as_secs())))
                                .size(FS_AUX)
                                .color(theme::dim()),
                        );
                    });
                }
            });
            // 版本只在这里**显示**，改它去「版本」分段——那才是管版本的地方。
            // 全局实例额外给一个「（固定）」小标签，tooltip 说明它为什么固定。
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = GAP_L;
                ui.add(egui::Label::new(egui::RichText::new(inst.url(&host)).monospace().color(theme::text())).wrap());
                ui.label(egui::RichText::new(format!("Profile: {}", inst.cfg.profile_or_default())).size(FS_AUX).color(theme::dim()));
                ui.label(egui::RichText::new(format!("DSH {}", version_text_for(&inst.cfg, global_ver.as_deref()))).size(FS_AUX).color(theme::dim()));
                if inst.cfg.is_global() {
                    ui.label(
                        egui::RichText::new(tr!("（固定）"))
                            .size(FS_SMALL)
                            .color(theme::dim()),
                    )
                    .on_hover_text(tr!(
                        "全局实例固定用全局安装的 DSH。要跑别的版本，新建一个实例。"
                    ));
                }
            });

            if let instances::Phase::Failed(msg) = &inst.phase {
                ui.add_space(GAP_S);
                ui.label(egui::RichText::new(msg).size(FS_AUX).color(theme::err()));
            }

            ui.add_space(GAP_XS);
            ui.horizontal_wrapped(|ui| {
                let can_start = !starting && !installing && !missing_dsh;
                let start_label = if starting {
                    tr!("启动中…")
                } else if running {
                    tr!("打开 Web UI")
                } else {
                    tr!("启动实例")
                };
                let start_btn = egui::Button::new(
                    egui::RichText::new(start_label)
                        .size(FS_BODY)
                        .strong()
                        .color(if can_start { egui::Color32::WHITE } else { theme::dim() }),
                )
                .fill(if !can_start {
                    theme::surface()
                } else if live {
                    theme::accent_solid()
                } else {
                    theme::ok_solid()
                })
                .stroke(egui::Stroke::NONE)
                .min_size(egui::vec2(168.0, BTN_H_PRIMARY))
                .corner_radius(8.0);
                let start = ui.add_enabled(can_start, start_btn);
                if can_start {
                    if theme::is_dark() { tide::outline(ui, &start, if live { theme::accent() } else { theme::ok() }); }
                    tide::action(ui, &start, start_label, if running { tide::Glyph::Open } else { tide::Glyph::Play }, egui::Color32::WHITE);
                }
                let start = if missing_dsh {
                    start.on_disabled_hover_text(dsh_missing_message())
                } else {
                    start.on_hover_text(if installing {
                            tr!("正在安装这个版本，装好会自动启动")
                        } else if live {
                            tr!("已在运行：再点只会在浏览器新开一个 Web UI，不会重复起服务")
                        } else {
                            tr!("隐藏终端启动这个实例")
                        })
                };
                if start.clicked() {
                    self.pending_inst_act = Some((idx, if running { InstanceAct::OpenUi } else { InstanceAct::Start }));
                }

                ui.add_space(GAP_S);
                let stop_btn = egui::Button::new(
                    egui::RichText::new(tr!("停止实例"))
                        .size(FS_BODY)
                        .strong()
                        .color(if stoppable { theme::err() } else { theme::dim() }),
                )
                .fill(if stoppable { theme::err_soft() } else { theme::surface() })
                .stroke(egui::Stroke::NONE)
                .min_size(egui::vec2(120.0, BTN_H_PRIMARY))
                .corner_radius(8.0);
                let stop = ui.add_enabled(stoppable, stop_btn);
                if stoppable {
                    tide::outline(ui, &stop, theme::err());
                    tide::action(ui, &stop, tr!("停止实例"), tide::Glyph::Stop, theme::err());
                }
                if stop.on_disabled_hover_text(if running {
                        tr!("这个 DSH 不是本启动器启动的，为避免误杀，启动器不会结束它").to_owned()
                    } else { inst.status_text() })
                    .clicked()
                {
                    self.pending_inst_act = Some((idx, InstanceAct::Stop));
                }

                ui.add_space(GAP_S);
                let copy = ui.add(
                        egui::Button::new(egui::RichText::new(tr!("复制地址")).size(FS_BODY))
                            .min_size(egui::vec2(112.0, BTN_H_PRIMARY))
                            .corner_radius(8.0),
                    );
                tide::action(ui, &copy, tr!("复制地址"), tide::Glyph::Copy, theme::text());
                if copy.clicked() {
                    ui.ctx().copy_text(inst.url(&host));
                    self.toast = Some((tr!("已复制服务地址").to_owned(), false));
                }

                if installing {
                    ui.add_space(GAP_S);
                    ui.spinner();
                    ui.label(
                        egui::RichText::new(trf!(
                            "正在安装 {}…",
                            inst.installing.clone().unwrap_or_default()
                        ))
                        .size(FS_AUX)
                        .color(theme::warn()),
                    );
                }
            });
            if missing_dsh {
                ui.add_space(GAP_XS);
                ui.label(
                    egui::RichText::new(dsh_missing_message())
                        .size(FS_AUX)
                        .color(theme::warn()),
                );
            }
        });

        ui.add_space(GAP_M);

        // —— 实例配置 ——
        card(ui, |ui| {
            ui.label(
                egui::RichText::new(tr!("实例配置"))
                    .size(FS_BODY)
                    .strong()
                    .color(theme::text()),
            );
            ui.add_space(GAP_S);

            let mut name = inst.cfg.name.clone();
            let mut port = inst.cfg.port.to_string();
            // profile 不再直接改：交给 profile_combo 里的输入框，避免两处同时可变借用
            let profile = inst.cfg.profile.clone();
            // 版本在概览里只读（改它去「版本」分段），所以不需要可变副本
            let home = inst.cfg.home.clone();
            let mut changed: Option<(&'static str, String)> = None;
            // 全局实例：名字 / 版本 / 主目录都固定，不给改
            let is_global = inst.cfg.is_global();

            let field_width = (ui.available_width() - 118.0).clamp(180.0, 760.0);
            ui.add_enabled_ui(!item.registration.busy() && !item.maintenance.busy(), |ui| {
            egui::Grid::new(("inst_cfg", inst.cfg.id.as_str()))
                .num_columns(2)
                .spacing([12.0, 8.0])
                .show(ui, |ui| {
                    ui.label(egui::RichText::new(tr!("名字")).size(FS_AUX));
                    if is_global {
                        // 全局实例的名字是固定的：它不是普通实例，
                        // 改成一个别的名字只会让"全局"这个说法失去指代
                        ui.label(
                            egui::RichText::new(display_name(&inst.cfg))
                                .size(FS_AUX)
                                .strong()
                                .color(theme::text()),
                        );
                    } else if ui
                        .add(egui::TextEdit::singleline(&mut name).desired_width(260.0))
                        .changed()
                    {
                        changed = Some(("name", name.clone()));
                    }
                    ui.end_row();

                    // 子实例的来源：只读展示父实例名字（parent_id 不构成层级）
                    if let Some(pid) = inst.cfg.parent_id.clone() {
                        let parent_name = self
                            .settings.instances
                            .iter()
                            .find(|i| i.id == pid)
                            .map(|i| i.name.clone())
                            .unwrap_or(pid);
                        ui.label(egui::RichText::new(tr!("父实例")).size(FS_AUX));
                        ui.label(
                            egui::RichText::new(parent_name)
                                .size(FS_AUX)
                                .color(theme::text()),
                        );
                        ui.end_row();
                    }

                    ui.label(egui::RichText::new(tr!("端口")).size(FS_AUX));
                    ui.horizontal(|ui| {
                        if ui
                            .add(egui::TextEdit::singleline(&mut port).desired_width(90.0))
                            .changed()
                        {
                            changed = Some(("port", port.clone()));
                        }
                        ui.label(
                            egui::RichText::new(trf!("服务地址 {}", inst.url(&host)))
                                .size(FS_SMALL)
                                .color(theme::dim()),
                        );
                    });
                    ui.end_row();

                    ui.label(egui::RichText::new("Profile").size(FS_AUX));
                    ui.horizontal(|ui| {
                        let (c, v) = profile_combo(ui, "inst-profile", &profile, 150.0);
                        if c {
                            changed = Some(("profile", v.trim().to_string()));
                        }
                    });
                    ui.end_row();

                    // 版本在这里**只显示已选好的那一份**：选版本是「版本」分段的事，
                    // 两处都能改会让人不知道哪个说了算（这里也放不下版本列表）。
                    ui.label(egui::RichText::new(tr!("DSH 版本")).size(FS_AUX));
                    ui.horizontal(|ui| {
                        ui.label(
                            egui::RichText::new(version_text_for(
                                &inst.cfg,
                                global_ver.as_deref(),
                            ))
                            .size(FS_AUX)
                            .strong()
                            .color(if inst.cfg.version.trim().is_empty() {
                                theme::dim()
                            } else {
                                theme::ok()
                            }),
                        );
                    });
                    ui.end_row();

                    ui.label(egui::RichText::new(tr!("DSH 主目录")).size(FS_AUX));
                    ui.vertical(|ui| {
                        ui.set_max_width(field_width);
                        if is_global {
                            // 全局实例的定义就是"用默认安装目录"：不给开关也不给改
                            let path = inst.home().display().to_string();
                            ui.add(egui::Label::new(egui::RichText::new(&path).size(FS_AUX)).truncate())
                                .on_hover_text(path);
                        } else {
                            let mut custom = !inst.cfg.home.trim().is_empty();
                            if ui
                                .checkbox(&mut custom, tr!("单独指定 DSH_HOME"))
                                .on_hover_text(tr!(
                                    "开：使用自定义 DSH_HOME；关：使用启动器为该实例分配的默认路径（instances/<id>/home）。同一 DSH_HOME 下每个实例的 Profile 必须唯一。"
                                ))
                                .changed()
                            {
                                if custom {
                                    let current = inst.cfg.resolved_home().display().to_string();
                                    changed = Some(("home", current));
                                } else {
                                    changed = Some(("home", String::new()));
                                }
                            }
                            if !inst.cfg.home.trim().is_empty() {
                                let mut edit = home.clone();
                                if ui
                                    .add(
                                        egui::TextEdit::singleline(&mut edit)
                                            .desired_width(field_width)
                                            .hint_text(tr!("自定义 DSH_HOME 路径")),
                                    )
                                    .changed()
                                {
                                    changed = Some(("home", edit));
                                }
                            } else {
                                let path = inst.cfg.resolved_home().display().to_string();
                                ui.label(
                                    egui::RichText::new(format!("{}: {}", tr!("当前默认路径"), path))
                                        .size(FS_SMALL)
                                        .color(theme::dim()),
                                );
                            }
                        }
                    });
                    ui.end_row();
                });

            });
            let editing = changed.is_some() || self.pending_inst_act.is_some();
            if let Some((f, v)) = changed {
                self.pending_inst_act = Some((idx, InstanceAct::EditField(f, v)));
            }

            ui.add_space(GAP_S);
            ui.separator();
            let reg_action = item.registration.show(
                ui,
                &self.settings,
                &inst.cfg,
                editing || installing,
                &mut item.maintenance,
            );
            match reg_action {
                Some(registration::UiAction::SetMode(mode)) => {
                    self.pending_inst_act = Some((idx, InstanceAct::SetMcpMode(mode)));
                }
                Some(registration::UiAction::OpenLog) => {
                    item.log_open = true;
                    item.log_scroll = true;
                }
                None => {}
            }

            if !is_global {
                ui.add_space(GAP_M);
                ui.add_enabled_ui(!item.registration.busy() && !item.maintenance.busy(), |ui| {
                    if tide::delete_entry(ui, tr!("删除这个实例"))
                        .on_hover_text(tr!(
                            "将删除此实例及所有下级实例的托管目录和已装版本，无法撤销。"
                        ))
                        .clicked()
                    {
                        self.pending_inst_act = Some((idx, InstanceAct::Remove));
                    }
                });
            }
        });

        ui.add_space(GAP_M);

        // —— 日志 ——
        let inst_name = display_name(&inst.cfg).to_owned();
        card(ui, |ui| {
            let log_resp = egui::CollapsingHeader::new(
                egui::RichText::new(trf!("{} 的运行日志", inst_name))
                    .size(FS_BODY)
                    .color(theme::text()),
            )
            .id_salt(("run-log", inst.cfg.id.as_str()))
            .default_open(false)
            .open(Some(item.log_open))
            .show(ui, |ui| {
                item.log.show(ui, &self.settings, &inst.cfg);
            });
            if log_resp.header_response.clicked() {
                item.log_open = !item.log_open;
            }
            if item.log_scroll {
                item.log_scroll = false;
                item.log_open = true;
                log_resp.header_response.scroll_to_me(Some(egui::Align::Center));
            }
        });
    }

    /// 执行实例控制台里记下的动作。
    fn run_instance_act(&mut self, idx: usize, act: InstanceAct, ctx: &egui::Context) {
        // 这个 idx 是本帧早些时候记下的，执行时列表可能已经变了（比如刚删了一个）。
        // 越界就丢掉这个动作——GUI 里 panic 等于整个窗口消失，代价太大。
        if idx >= self.insts.len() {
            config::log(&format!(
                "dropping instance action: index {} out of range (len {})",
                idx,
                self.insts.len()
            ));
            return;
        }
        match act {
            InstanceAct::Start => self.start_instance(idx, ctx),
            InstanceAct::Stop => self.stop_instance(idx),
            InstanceAct::OpenUi => self.open_instance_ui(idx),
            // 删除会连磁盘上的 DSH_HOME 与已装版本一起清掉，不可逆——
            // 所以先弹确认，不直接删（见 confirm_bar 里 ConfirmAction::RemoveInstance）
            InstanceAct::Remove => {
                let c = self.insts.get(idx).map(|i| i.inst.cfg.clone());
                if let Some(cfg) = c {
                    let children = self.descendant_ids(&cfg.id).len();
                    self.pending_confirm = Some(ConfirmAction::RemoveInstance {
                        id: cfg.id,
                        name: cfg.name,
                        children,
                    });
                }
            }
            // 版本页的「装到自管目录」都是"我要它跑这个版本"，
            // 所以装完自动切过去（then_use = true）
            InstanceAct::InstallVersion(v) => self.install_version_for(idx, ctx, v, true),
            InstanceAct::SetVersion(v) => {
                self.insts[idx].inst.cfg.set_managed_version(v.clone());
                self.persist_instances();
                self.toast = Some((trf!("已改用自管版本 {}", v), false));
            }
            InstanceAct::SetMcpMode(mode) => {
                // 全局实例面板不提供切换；即便收到陈旧/外部动作，也拒绝切离允许写入。
                if self.insts[idx].inst.cfg.is_global() && mode != settings::McpMode::Write {
                    return;
                }
                self.insts[idx].inst.cfg.mcp = Some(mode);
                self.persist_instances();
                let snapshot = self.settings.clone();
                let egui_ctx = self.egui_ctx.clone();
                let item = &mut self.insts[idx];
                item.registration
                    .auto_apply(&snapshot, &item.inst.cfg, false, &egui_ctx);
            }
            InstanceAct::EditField(field, value) => {
                // 全局实例的定义性字段不许改（UI 上也没给入口，这里是兜底）：
                // 版本必须是空（= 全局安装）、主目录必须是默认那份、名字固定
                if self.insts[idx].inst.cfg.is_global()
                    && matches!(field, "version" | "home" | "own_home" | "name")
                {
                    return;
                }
                // 名字/端口先对**其它实例**校验；冲突时保持原值并提示
                if field == "name" {
                    let v = value.trim();
                    if v.is_empty()
                        || v.chars().count() > 40
                        || v.chars().any(|c| c.is_control())
                    {
                        self.toast = Some((
                            tr!("实例名不能为空、最长 40 个字符、不能含控制字符").into(),
                            true,
                        ));
                        return;
                    }
                    if settings::Settings::is_reserved_instance_name(v) {
                        self.toast = Some((
                            tr!("实例名不能使用 global 或 instN 形式（会与实例 id 混淆）")
                                .into(),
                            true,
                        ));
                        return;
                    }
                    if self.insts.iter().enumerate().any(|(i, inst)| {
                        i != idx
                            && inst.inst.cfg.name.trim().to_lowercase() == v.to_lowercase()
                    }) {
                        self.toast = Some((trf!("实例名「{}」已被占用", v), true));
                        return;
                    }
                }
                if field == "port" {
                    match value.trim().parse::<u16>() {
                        Ok(p) if p >= 1024 => {
                            if self.insts.iter().enumerate().any(|(i, inst)| {
                                i != idx && inst.inst.cfg.port == p
                            }) {
                                self.toast =
                                    Some((trf!("端口 {} 已被其它实例占用", p), true));
                                return;
                            }
                        }
                        _ => {
                            self.toast =
                                Some((tr!("端口必须是 1024~65535 的整数").into(), true));
                            return;
                        }
                    }
                }
                // 0.5.1：Profile / DSH_HOME 变更校验（合法、同 HOME 唯一、不同实例不共享 HOME）；
                // 已注册 MCP 的实例必须先解除注册再改身份字段，避免留下无归属条目。
                if matches!(field, "profile" | "home") {
                    let current = self.insts[idx].inst.cfg.clone();
                    let mut candidate = current.clone();
                    if field == "profile" {
                        if value.trim().is_empty() {
                            self.toast = Some((tr!("Profile 不能为空").into(), true));
                            return;
                        }
                        candidate.profile = value.trim().to_string();
                    } else {
                        candidate.home = value.trim().to_string();
                        if candidate.home.is_empty() && !candidate.is_global() {
                            candidate.own_home = true;
                        }
                    }
                    if field == "home" {
                        if let Err(e) = self
                            .settings
                            .validate_home_for_instance(&candidate.resolved_home(), Some(&candidate.id))
                        {
                            self.toast = Some((e, true));
                            return;
                        }
                    }
                    if let Err(e) = self.settings.validate_profile_for_home(
                        &candidate.resolved_home(),
                        &candidate.profile_or_default(),
                        Some(&candidate.id),
                    ) {
                        self.toast = Some((e, true));
                        return;
                    }
                    let identity_changed = registration::binding_changed(&current, &candidate);
                    if identity_changed && crate::integration::has_registration_records(&current.id) {
                        self.toast = Some((
                            tr!("该实例已注册 MCP：请先解除注册，再修改 Profile 或 DSH_HOME").into(),
                            true,
                        ));
                        return;
                    }
                }
                let cfg = &mut self.insts[idx].inst.cfg;
                match field {
                    "name" => cfg.name = value.trim().to_string(),
                    "port" => cfg.port = value.trim().parse::<u16>().unwrap_or(cfg.port),
                    "profile" => cfg.profile = value.trim().to_string(),
                    "version" => {
                        let v = value.trim();
                        if v.is_empty() || v.eq_ignore_ascii_case("global") {
                            cfg.set_install_global();
                        } else if v.eq_ignore_ascii_case("none") {
                            cfg.set_install_none();
                        } else {
                            cfg.set_managed_version(v);
                        }
                    }
                    "home" => {
                        cfg.home = value.trim().to_string();
                        if cfg.home.is_empty() && !cfg.is_global() {
                            cfg.own_home = true;
                        }
                    }
                    "own_home" => cfg.own_home = value == "1",
                    _ => {}
                }
                self.persist_instances();
            }
        }
    }

    // ------------------------------------------------------ 版本（实例控制台分段）

    /// 版本管理（实例控制台的一个分段）。
    ///
    /// 两件事：全局安装那一份（切它 = 所有"用全局安装"的实例都跟着变），
    /// 以及自管版本（只给指定了版本的实例用）。
    /// 版本管理（实例控制台的一个分段）。
    ///
    /// **全局实例与自建实例管的是两件不同的事**，所以这一页分成两套：
    ///
    /// * 全局实例 → 只管**全局安装**那一份（切到哪个全局版本）
    /// * 自建实例 → 只管**这个实例**用自管目录里的哪一份
    ///
    /// 混在一起（以前那样）会让人以为"切换"和"装给这个实例"是同一件事的两个选项，
    /// 实际一个动全局、一个只动当前实例。
    fn console_versions(&mut self, ui: &mut egui::Ui) {
        // 每次进这一页都重扫一次**选中实例自己**的版本目录：只读列目录（毫秒级），
        // 换来的是"上次装完但没触发刷新"也能立刻出现在选择器里——否则会一直缺项，看着像坏了。
        let idx = self.sel();
        if let Some(i) = self.insts.get(idx) {
            self.managed_versions = dsh::managed_versions(&i.inst.cfg.id);
        }
        let picked_global = self.insts.get(idx).map(|i| i.inst.cfg.is_global()).unwrap_or(false);

        // 页头：标题 + 刷新 / 源码仓库
        let manual_loading = self.versions_refresh.is_manual_loading();
        ui.horizontal(|ui| {
            ui.label(
                egui::RichText::new(if picked_global {
                    tr!("全局版本")
                } else {
                    tr!("版本管理")
                })
                .size(FS_TITLE)
                .strong()
                .color(theme::text()),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let label = if manual_loading { tr!("刷新中…") } else { tr!("刷新") };
                if btn_secondary_enabled(ui, label, !manual_loading).clicked() {
                    self.manual_refresh_versions(ui.ctx());
                }
                ui.add_space(GAP_S);
                if btn_secondary(ui, tr!("源码仓库")).clicked() {
                    if let Err(e) = webui::open_url(config::DSH_REPO) {
                        self.toast = Some((e, true));
                    }
                }
            });
        });
        // 刷新状态行：加载中 / 最近一次成功（含无变化）/ 失败（保留旧列表，可重试）
        if !self.versions.versions.is_empty() && self.versions_refresh_status(ui) {
            ui.add_space(GAP_S);
        }
        ui.add_space(GAP_M);

        if self.versions.versions.is_empty() {
            if self.versions_refresh.is_loading() {
                loading_state(ui, tr!("正在获取版本列表…"));
            } else if let Some(VersionsOutcome::Err { message, .. }) =
                self.versions_refresh.last.as_ref()
            {
                // 失败态：不再一直转圈；明确报错并提示可重试（旧列表为空时也保留当前版本卡片）
                card(ui, |ui| {
                    ui.label(
                        egui::RichText::new(trf!("版本列表获取失败：{}", message))
                            .size(FS_AUX)
                            .color(theme::err()),
                    );
                    ui.add_space(GAP_XS);
                    ui.label(
                        egui::RichText::new(tr!("点上方「刷新」重试"))
                            .size(FS_AUX)
                            .color(theme::dim()),
                    );
                });
            } else {
                empty_state(ui, "○", tr!("还没有可用版本"));
            }
            // 列表还没回来/失败时，"当前用的是哪一份"已经能显示
            self.versions_current_card(ui, idx, picked_global);
            return;
        }

        if picked_global {
            self.versions_page_global(ui);
        } else {
            self.versions_page_instance(ui, idx);
        }
    }

    /// 版本页的刷新状态行（加载中 / 最近一次成功或失败）。返回是否画了内容。
    fn versions_refresh_status(&self, ui: &mut egui::Ui) -> bool {
        if self.versions_refresh.is_loading() {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(
                    egui::RichText::new(tr!("正在刷新版本列表…"))
                        .size(FS_AUX)
                        .color(theme::dim()),
                );
            });
            return true;
        }
        match self.versions_refresh.last.as_ref() {
            Some(VersionsOutcome::Ok { count, changed, .. }) => {
                ui.label(
                    egui::RichText::new(versions_refresh_ok_text(*count, *changed))
                        .size(FS_AUX)
                        .color(theme::ok()),
                );
                true
            }
            Some(VersionsOutcome::Err { message, .. }) => {
                ui.label(
                    egui::RichText::new(tr!("版本列表刷新失败，点「刷新」重试"))
                        .size(FS_AUX)
                        .color(theme::err()),
                )
                .on_hover_text(message.clone());
                true
            }
            None => false,
        }
    }

    /// 一行"当前用的是哪一份"。两个页面共用。
    fn versions_current_card(&mut self, ui: &mut egui::Ui, idx: usize, picked_global: bool) {
        let global_ver = self.installed.global.clone();
        if picked_global && global_version(global_ver.as_deref()).is_none() {
            card(ui, |ui| {
                ui.label(egui::RichText::new(tr!("还没检测到全局安装。可以在下面选一个版本点「安装」，或手动执行 npm i -g @deepseek-ai/dsh。"))
                    .size(FS_AUX).color(theme::warn()));
            });
            return;
        }
        let name = self
            .insts
            .get(idx)
            .map(|i| i.inst.cfg.name.clone())
            .unwrap_or_default();
        let cur = self
            .insts
            .get(idx)
            .map(|i| version_text_for(&i.inst.cfg, global_ver.as_deref()))
            .unwrap_or_default();
        let is_ok = if picked_global {
            global_ver.is_some()
        } else {
            !self.selected_version().unwrap_or_default().trim().is_empty()
        };
        card(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new(if picked_global {
                        tr!("全局安装现在用的是").to_string()
                    } else {
                        trf!("「{}」用哪一份", name)
                    })
                    .size(FS_BODY)
                    .strong()
                    .color(theme::text()),
                );
                ui.add_space(GAP_S);
                ui.label(
                    egui::RichText::new(cur)
                        .size(FS_BODY)
                        .strong()
                        .color(if is_ok { theme::ok() } else { theme::warn() }),
                );
            });
        });
    }

    /// 全局实例的版本页：**只管全局安装那一份**。
    fn versions_page_global(&mut self, ui: &mut egui::Ui) {
        let current = self.installed.global.clone();
        let current = global_version(current.as_deref());
        let first_install = current.is_none();
        self.versions_current_card(ui, self.sel(), true);
        if !first_install && self.insts.iter().any(|i| i.inst.proc.is_some()) {
                ui.add_space(GAP_XS);
                ui.label(
                    egui::RichText::new(
                        tr!("注意：有 DSH 正在运行（由本启动器启动）。切换版本会覆盖全局安装里的文件，Windows 上可能因文件占用失败——建议先关掉它。"),
                    )
                    .size(FS_AUX)
                    .color(theme::warn()),
                );
        }

        ui.add_space(GAP_M);
        ui.horizontal_wrapped(|ui| {
            ui.label(
                egui::RichText::new(if first_install { tr!("选择要安装的全局版本") } else { tr!("切换到哪个全局版本") })
                    .size(FS_BODY)
                    .strong()
                    .color(theme::text()),
            );
            if let Some(t) = &self.installing {
                ui.add_space(GAP_S);
                ui.spinner();
                ui.label(
                    egui::RichText::new(if first_install { trf!("正在安装 {}…", t) } else { trf!("正在把全局安装切换为 {} …", t) })
                        .size(FS_AUX)
                        .color(theme::warn()),
                );
            }
            if self.uninstalling_global {
                ui.add_space(GAP_S);
                ui.spinner();
                ui.label(
                    egui::RichText::new(tr!("正在卸载全局安装…"))
                        .size(FS_AUX)
                        .color(theme::warn()),
                );
            }
        });
        ui.add_space(GAP_S);

        let latest = self.versions.latest.clone();
        let list = self.versions.versions.clone();
        // 全局安装正在被哪些实例使用（切换前让他知道会影响谁）
        let users: Vec<String> = self
            .insts
            .iter()
            .filter(|i| i.inst.cfg.is_global())
            .map(|i| i.inst.cfg.name.clone())
            .collect();
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            for v in list.iter() {
                let primary = global_version_action(current, &v.version, &users);
                let active = primary.is_none();
                let secondary = if active {
                        Some((
                            tr!("卸载").to_string(),
                            tr!("卸载全局安装：卸载后全局实例、命令行 dsh 与自检都没得跑，直到重新装一个")
                                .to_string(),
                        ))
                } else {
                    None
                };
                match version_row(
                    ui,
                    v,
                    &latest,
                    if active { Some(tr!("全局安装在用")) } else { None },
                    primary,
                    secondary,
                ) {
                    VersionRowAct::Primary => self.install_version(ui.ctx(), v.version.clone()),
                    VersionRowAct::Secondary => {
                        self.pending_confirm = Some(ConfirmAction::UninstallGlobal)
                    }
                    VersionRowAct::None => {}
                }
                ui.add_space(GAP_XS);
            }
        });
    }

    /// 自建实例的版本页：**只管这个实例用自管目录里的哪一份**。
    fn versions_page_instance(&mut self, ui: &mut egui::Ui, idx: usize) {
        let wanted = self.selected_version().unwrap_or_default().trim().to_string();
        let inst_name = self
            .insts
            .get(idx)
            .map(|i| i.inst.cfg.name.clone())
            .unwrap_or_default();
        // 卸载要按 id 走（版本列表可能在确认框弹出后被改）
        let inst_id = self
            .insts
            .get(idx)
            .map(|i| i.inst.cfg.id.clone())
            .unwrap_or_default();

        self.versions_current_card(ui, idx, false);
        ui.add_space(GAP_M);

        let latest = self.versions.latest.clone();
        let list = self.versions.versions.clone();
        let managed_here = self.managed_versions.clone();
        let ready: Vec<_> = list
            .iter()
            .filter(|v| managed_here.iter().any(|m| m == &v.version))
            .collect();
        let installable: Vec<_> = list
            .iter()
            .filter(|v| !managed_here.iter().any(|m| m == &v.version))
            .collect();

        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            // —— 已装到自管目录：点一下就用它 ——
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new(tr!("已装到自管目录"))
                        .size(FS_BODY)
                        .strong()
                        .color(theme::ok()),
                );
                if let Some(t) = &self.installing_managed {
                    ui.add_space(GAP_S);
                    ui.spinner();
                    ui.label(
                        egui::RichText::new(trf!("正在装 {} …", t)).size(FS_AUX).color(theme::warn()),
                    );
                }
            });
            ui.add_space(GAP_S);
            if ready.is_empty() {
                ui.label(
                    egui::RichText::new(tr!("还没有可用版本"))
                        .size(FS_AUX)
                        .color(theme::warn()),
                );
            } else {
                for v in &ready {
                    let selected = wanted == v.version;
                    // 正在用的那个：主按钮不给（它就是当前选择），但**允许卸载**——
                    // 卸载后这个实例会回到"没版本"状态，界面会引导去装一个。
                    let primary = if selected {
                        None
                    } else {
                        Some((
                            tr!("使用").to_string(),
                            trf!("让「{}」改用 {}", inst_name, v.version),
                        ))
                    };
                    let secondary = Some((
                        tr!("卸载").to_string(),
                        trf!(
                            "把这个版本从「{}」删掉（约几百 MB），不碰它的 DSH 主目录、也不碰别的实例",
                            inst_name
                        ),
                    ));
                    match version_row(
                        ui,
                        v,
                        &latest,
                        if selected { Some(tr!("该实例在用")) } else { None },
                        primary,
                        secondary,
                    ) {
                        VersionRowAct::Primary => {
                            self.pending_inst_act =
                                Some((idx, InstanceAct::SetVersion(v.version.clone())))
                        }
                        VersionRowAct::Secondary => {
                            self.pending_confirm = Some(ConfirmAction::UninstallInstanceVersion {
                                id: inst_id.clone(),
                                name: inst_name.clone(),
                                version: v.version.clone(),
                            })
                        }
                        VersionRowAct::None => {}
                    }
                    ui.add_space(GAP_XS);
                }
            }

            // —— 还没装的：装给这个实例 ——
            ui.add_space(GAP_S);
            ui.label(
                egui::RichText::new(tr!("安装新版本"))
                    .size(FS_BODY)
                    .strong()
                    .color(theme::text()),
            );
            ui.add_space(GAP_S);
            for v in &installable {
                // 按钮就叫「安装」：这一页已经写明了是给哪个实例装的
                // （标题「甲」用哪一份、分组标题也说了装给这个实例），
                // 再把实例名塞进按钮里只是啰嗦。
                let primary = Some((
                    tr!("安装").to_string(),
                    trf!("把 {} 装到自管目录并让「{}」用它（不碰全局安装）", v.version, inst_name),
                ));
                if version_row(ui, v, &latest, None, primary, None) == VersionRowAct::Primary {
                    self.pending_inst_act =
                        Some((idx, InstanceAct::InstallVersion(v.version.clone())));
                }
                ui.add_space(GAP_XS);
            }
        });
    }

    // ------------------------------------------------------ 启动器设置

    /// 启动器自己的设置：**与具体实例无关**的那些。
    ///
    /// 语言、风格、关闭行为、自动开浏览器——这些是"程序怎么表现"，
    /// 全程序一份。实例相关的（端口 / profile / 版本）都在实例控制台里。
    fn tab_launcher_settings(&mut self, ui: &mut egui::Ui) {
        ui.heading(
            egui::RichText::new(tr!("设置"))
                .size(FS_PAGE)
                .strong()
                .color(theme::text()),
        );
        ui.add_space(GAP_M);

        // 设置项比窗口高（尤其小窗口），套一层滚动区：滚轮 / 拖气泡都能翻到底部卡片
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            let mut changed = false;

            // 语言：中文 / English（切换立即生效并写进设置）
            // 标题写成"语言/Language"这种双语形式：它本身就是语言设置，
            // 翻译成单一语言反而让人找不着。
            card(ui, |ui| {
                ui.label(
                    egui::RichText::new(if self.cjk_available { "语言 / Language" } else { "Language" })
                        .size(FS_BODY)
                        .strong()
                        .color(theme::text()),
                );
                ui.add_space(GAP_S);
                if !self.cjk_available {
                    ui.label("English · Install a Chinese font (e.g. Noto Sans CJK) and restart to enable Chinese.");
                    return;
                }
                let mut language = self.settings.language;
                let before = language;
                egui::ComboBox::from_id_salt("language")
                    .selected_text(language.label())
                    .width(160.0)
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut language, Lang::Zh, Lang::Zh.label());
                        ui.selectable_value(&mut language, Lang::En, Lang::En.label());
                    });
                if language != before {
                    self.settings.language = language;
                    i18n::set(language);
                    changed = true;
                    ui.ctx().request_repaint();
                }
            });

            ui.add_space(GAP_M);

            // 风格：浅色 / 深色（切换立即生效，并写进设置）
            card(ui, |ui| {
                ui.label(egui::RichText::new(tr!("风格")).size(FS_BODY).strong().color(theme::text()));
                ui.add_space(GAP_S);
                let mut dark = self.settings.theme == ThemeMode::Dark;
                let before = dark;
                ui.horizontal(|ui| {
                    ui.radio_value(&mut dark, false, tr!("浅色"));
                    ui.radio_value(&mut dark, true, tr!("深色"));
                });
                if dark != before {
                    self.settings.theme = if dark { ThemeMode::Dark } else { ThemeMode::Light };
                    theme::set_dark(dark);
                    apply_theme(ui.ctx());
                    ui.ctx().request_repaint();
                    changed = true;
                }
            });

            ui.add_space(GAP_M);

            // 关闭按钮行为（✕ 是收进托盘还是直接退出）
            card(ui, |ui| {
                ui.label(egui::RichText::new(tr!("关闭按钮行为")).size(FS_BODY).strong().color(theme::text()));
                ui.add_space(GAP_S);
                let mut to_tray = self.tray_ok && self.settings.close_action == CloseAction::Tray;
                let before = to_tray;
                ui.add_enabled_ui(self.tray_ok, |ui| {
                    ui.radio_value(&mut to_tray, true, tr!("最小化到系统托盘（后台继续运行）"));
                });
                ui.radio_value(&mut to_tray, false, tr!("直接关闭（点 × 即刻退出）"));
                if to_tray != before {
                    self.settings.close_action =
                        if to_tray { CloseAction::Tray } else { CloseAction::Exit };
                    // 托盘右键菜单里那一项的勾要跟着变
                    tray::set_close_to_tray(to_tray);
                    changed = true;
                }
                if !self.tray_ok {
                    ui.add_space(GAP_XS);
                    ui.label(
                        egui::RichText::new(tr!("当前平台不支持系统托盘，关闭按钮将直接退出。"))
                            .size(FS_AUX)
                            .color(theme::warn()),
                    );
                }
            });

            ui.add_space(GAP_M);

            card(ui, |ui| {
                let mut auto = self.settings.auto_open_browser;
                if ui
                    .checkbox(&mut auto, tr!("启动 DSH 后自动在浏览器打开 Web UI"))
                    .changed()
                {
                    self.settings.auto_open_browser = auto;
                    changed = true;
                }
            });

            ui.add_space(GAP_M);

            if changed {
                match self.settings.save() {
                    Ok(()) => self.toast = Some((tr!("设置已保存").into(), false)),
                    Err(e) => {
                        self.toast = Some((trf!("设置保存失败：{}", e), true));
                    }
                }
            }
        });
    }

    // ------------------------------------------------------ 提示条

    fn toast_bar(&mut self, ui: &mut egui::Ui) {
        let Some((msg, err)) = self.toast.clone() else { return };
        let (fg, bg) = if err {
            (theme::err(), theme::err_soft())
        } else {
            (theme::ok(), theme::ok_soft())
        };
        let mut close = false;
        egui::Frame::NONE
            .fill(bg)
            .corner_radius(10.0)
            .stroke(egui::Stroke::new(1.0, fg.gamma_multiply(0.35)))
            .inner_margin(egui::Margin::symmetric(14, 10))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                let width = (ui.available_width() - 20.0 - 32.0 - 2.0 * GAP_S).max(1.0);
                let text = ui.painter().layout(msg, egui::FontId::proportional(FS_BODY), theme::text(), width);
                let height = text.size().y.clamp(32.0, 90.0);
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = GAP_S;
                    let (icon, _) = ui.allocate_exact_size(egui::vec2(20.0, 20.0), egui::Sense::hover());
                    let c = icon.center();
                    let p = ui.painter();
                    // 系统字体未必覆盖对勾符号。用矢量线条绘制，缩放后也不依赖字形。
                    let stroke = egui::Stroke::new(2.0, fg);
                    p.circle_stroke(c, 8.5, egui::Stroke::new(1.5, fg));
                    if err {
                        p.line_segment([c - egui::vec2(0.0, 4.5), c + egui::vec2(0.0, 1.0)], stroke);
                        p.circle_filled(c + egui::vec2(0.0, 4.0), 1.1, fg);
                    } else {
                        p.add(egui::Shape::line(vec![
                            c + egui::vec2(-4.5, 0.0),
                            c + egui::vec2(-1.3, 3.2),
                            c + egui::vec2(4.7, -3.2),
                        ], stroke));
                    }
                    let size = egui::vec2(width, height);
                    if text.size().y <= height {
                        ui.allocate_ui_with_layout(size, egui::Layout::left_to_right(egui::Align::Center), |ui| {
                            ui.set_width(width);
                            ui.label(text);
                        });
                    } else {
                        ui.allocate_ui_with_layout(size, egui::Layout::top_down(egui::Align::Min), |ui| {
                            egui::ScrollArea::vertical().id_salt("toast_message").max_height(height).show(ui, |ui| {
                                ui.label(text);
                            });
                        });
                    }
                    close = btn_ghost(ui, "×").clicked();
                });
            });
        if close {
            self.toast = None;
        }
    }

    /// 真正退出：关掉所有自己拉起的实例、摘托盘。
    fn shutdown(&mut self) {
        config::log("shutting down all DSH instances");
        self.stop_all_instances();
        // 控制通道描述文件跟着进程一起消失（Drop 里删一次，这里再兜底一次）
        self.control.take();
        let _ = std::fs::remove_file(config::ctl_file());
        tray::remove();
        config::log("launcher finished");
    }
}

// ------------------------------------------------------------------ 小部件

fn display_name(cfg: &settings::InstanceConfig) -> &str {
    if cfg.is_global() { tr!("全局实例") } else { &cfg.name }
}

fn card(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui)) {
    egui::Frame::NONE
        .fill(theme::card())
        .corner_radius(12.0)
        .inner_margin(egui::Margin::same(16))
        .stroke(egui::Stroke::new(1.0, theme::border()))
        .shadow(card_shadow())
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add(ui);
        });
}

/// 主按钮：实色底 + 白字（启动 / 确认 / 更新等主要动作）。
fn btn_primary(ui: &mut egui::Ui, text: impl Into<String>) -> egui::Response {
    let response = ui.add(
        egui::Button::new(
            egui::RichText::new(text.into())
                .size(FS_BODY)
                .color(egui::Color32::WHITE),
        )
        .fill(theme::accent_solid())
        .stroke(egui::Stroke::NONE)
        .corner_radius(8.0)
        .min_size(egui::vec2(0.0, BTN_H_PRIMARY)),
    );
    if theme::is_dark() { tide::outline(ui, &response, theme::accent()); }
    tide::feedback(ui, &response);
    response
}

/// 次要按钮：浅色底 + 1px 描边。
fn btn_secondary(ui: &mut egui::Ui, text: impl Into<String>) -> egui::Response {
    btn_secondary_enabled(ui, text, true)
}

/// 次要按钮（可禁用）：刷新进行中时置灰，避免重复点击。
fn btn_secondary_enabled(
    ui: &mut egui::Ui,
    text: impl Into<String>,
    enabled: bool,
) -> egui::Response {
    let color = if enabled { theme::text() } else { theme::dim() };
    let response = ui.add_enabled(
        enabled,
        egui::Button::new(egui::RichText::new(text.into()).size(FS_BODY).color(color))
            .fill(theme::surface())
            .stroke(egui::Stroke::new(1.0, theme::control_border()))
            .corner_radius(8.0)
            .min_size(egui::vec2(0.0, BTN_H)),
    );
    tide::feedback(ui, &response);
    response
}

/// 危险按钮：红色实底 + 白字（删除 / 清理等不可撤销动作）。
fn btn_danger(ui: &mut egui::Ui, text: impl Into<String>) -> egui::Response {
    let response = ui.add(
        egui::Button::new(
            egui::RichText::new(text.into())
                .size(FS_BODY)
                .color(egui::Color32::WHITE),
        )
        .fill(theme::err_solid())
        .stroke(egui::Stroke::NONE)
        .corner_radius(8.0)
        .min_size(egui::vec2(0.0, BTN_H)),
    );
    if theme::is_dark() { tide::outline(ui, &response, theme::err()); }
    tide::feedback(ui, &response);
    response
}

/// 无边框文字按钮（关闭提示条等次要动作）。
fn btn_ghost(ui: &mut egui::Ui, text: impl Into<String>) -> egui::Response {
    let response = ui.add(
        egui::Button::new(egui::RichText::new(text.into()).size(FS_AUX).color(theme::dim()))
            .frame(false)
            .min_size(egui::vec2(24.0, 24.0)),
    );
    tide::feedback(ui, &response);
    response
}

/// 侧栏底部的整宽动作按钮（＋ 新建实例）：40 高、圆角 8、浅底 accent 字。
fn sidebar_action(ui: &mut egui::Ui, label: &str) -> bool {
    let size = egui::vec2(ui.available_width(), 40.0);
    let (rect, resp) = ui.allocate_exact_size(size, egui::Sense::click());
    let bg = if resp.hovered() { theme::accent_soft() } else { theme::surface() };
    let border =
        if resp.hovered() { theme::accent() } else { theme::control_border() };
    let p = ui.painter();
    p.rect_filled(rect, 8.0, bg);
    p.rect_stroke(rect, 8.0, egui::Stroke::new(1.0, border), egui::StrokeKind::Inside);
    p.text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        label,
        egui::FontId::proportional(FS_BODY),
        theme::accent(),
    );
    tide::feedback(ui, &resp);
    resp.on_hover_text(tr!("另起一个独立的 DSH")).clicked()
}

/// 空状态：居中弱化的图标 + 一句说明。
fn empty_state(ui: &mut egui::Ui, icon: &str, text: &str) {
    ui.add_space(GAP_L);
    ui.vertical_centered(|ui| {
        ui.label(
            egui::RichText::new(icon)
                .size(FS_PAGE)
                .color(theme::dim().gamma_multiply(0.7)),
        );
        ui.add_space(GAP_XS);
        ui.label(egui::RichText::new(text).size(FS_AUX).color(theme::dim()));
    });
    ui.add_space(GAP_L);
}

/// 加载态：居中 spinner + 弱化说明。
fn loading_state(ui: &mut egui::Ui, text: &str) {
    ui.add_space(GAP_L);
    ui.vertical_centered(|ui| {
        ui.spinner();
        ui.add_space(GAP_S);
        ui.label(egui::RichText::new(text).size(FS_AUX).color(theme::dim()));
    });
    ui.add_space(GAP_L);
}

/// 侧栏里的一项：可点、有主副标题，可选一个状态小圆点。
fn sidebar_item(
    ui: &mut egui::Ui,
    selected: bool,
    title: &str,
    summary: &str,
    hint: &str,
    dot: Option<egui::Color32>,
) -> bool {
    let (rect, resp) = ui.allocate_exact_size(
        egui::vec2(ui.available_width(), SIDEBAR_ITEM_H),
        egui::Sense::click(),
    );
    let hovered = resp.hovered();
    let selection = ui.ctx().animate_bool_with_time(resp.id.with("tide-selection"), selected, 0.12);
    let hover = ui.ctx().animate_bool_with_time(resp.id.with("tide-hover"), hovered, 0.09);
    let bg = theme::sidebar().lerp_to_gamma(theme::surface_hover(), hover)
        .lerp_to_gamma(theme::accent_soft(), selection);
    ui.painter().rect_filled(rect, 10.0, bg);
    if selected {
        let bar = egui::Rect::from_min_size(
            rect.min + egui::vec2(0.0, (SIDEBAR_ITEM_H - 28.0) / 2.0),
            egui::vec2(3.0, 28.0),
        );
        ui.painter().rect_filled(bar, 2.0, theme::accent());
    }

    // 状态圆点占最左边一格；没有圆点时文字往前挪，保持左边距统一
    let text_x = if let Some(col) = dot {
        let dot_y = if hint.is_empty() { SIDEBAR_ITEM_H / 2.0 } else { 20.0 };
        let c = rect.min + egui::vec2(20.0, dot_y);
        tide::mark(ui.painter(), c, 4.0, col, tide::phase_mark(col));
        30.0
    } else {
        16.0
    };

    let text_col = if selected { theme::accent() } else { theme::text() };
    // 按实际字宽省略，避免宽字符、长实例名或版本号越过侧栏。
    let paint = |text: &str, size, color, cy: f32| {
        let mut job = egui::text::LayoutJob::simple_singleline(
            text.replace(['\n', '\r'], " "), egui::FontId::proportional(size), color,
        );
        job.wrap = egui::text::TextWrapping::truncate_at_width((rect.width() - text_x - 9.0).max(1.0));
        let galley = ui.painter().layout_job(job);
        let pos = rect.min + egui::vec2(text_x, cy - galley.size().y / 2.0);
        ui.painter().with_clip_rect(rect).galley(pos, galley, color);
    };
    paint(title, FS_BODY, text_col, if summary.is_empty() { rect.height() / 2.0 } else { 18.0 });
    let resp = if summary.is_empty() { resp } else {
        paint(summary, FS_SMALL, theme::dim(), 38.0);
        resp.on_hover_text(format!("{title}\n{hint}"))
    };
    tide::focus(ui, &resp);
    resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked()
}

/// 状态药丸：淡色底 + 圆点 + 文字（顶栏用）。
fn status_chip(ui: &mut egui::Ui, label: &str, fg: egui::Color32, bg: egui::Color32) {
    marked_chip(ui, label, fg, bg, tide::phase_mark(fg));
}

/// 状态药丸（可指定标记形状）：MCP 六态等区域用它区分同色状态。
fn marked_chip(ui: &mut egui::Ui, label: &str, fg: egui::Color32, bg: egui::Color32, mark: tide::Mark) {
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_owned(), egui::FontId::proportional(FS_AUX), fg);
    let pad = egui::vec2(10.0, 4.0);
    let dot = 7.0;
    let size = egui::vec2(
        pad.x * 2.0 + dot + 7.0 + galley.size().x,
        (pad.y * 2.0 + galley.size().y).max(28.0),
    );
    let (rect, _) = ui.allocate_exact_size(size, egui::Sense::hover());
    let p = ui.painter();
    p.rect_filled(rect, egui::CornerRadius::same(14), bg);
    let cy = rect.center().y;
    tide::mark(p, egui::pos2(rect.left() + pad.x + dot / 2.0, cy), 3.5, fg, mark);
    p.galley(
        egui::pos2(rect.left() + pad.x + dot + 7.0, cy - galley.size().y / 2.0),
        galley,
        fg,
    );
}

/// 需要用户点一下"确认"才会执行的动作（写在配置里的改动，先问一句）。
#[derive(Debug, Clone, PartialEq, Eq)]
enum ConfirmAction {
    /// 删掉一个实例（含它磁盘上的 DSH_HOME 与已装版本）。按 id 记，避免下标错位。
    RemoveInstance { id: String, name: String, children: usize },
    /// 卸载全局安装（所有自建实例都不受影响）。
    UninstallGlobal,
    /// 卸载某个实例自己装的某个版本（只删那一份，不动它的 DSH_HOME、不动别的实例）。
    UninstallInstanceVersion { id: String, name: String, version: String },
}

impl ConfirmAction {
    /// 确认条上的一句话。
    fn question(&self) -> String {
        match self {
            // 说清楚"要删掉什么"、以及删在哪儿：不可逆的操作不能只写"确定删除？"
            Self::RemoveInstance { id, name, children } => {
                let extra = if *children > 0 {
                    trf!(" 它还有 {} 个子实例，会一并删除。", children)
                } else {
                    String::new()
                };
                trf!(
                    "删除实例「{}」？会一并删掉 {}（它的 DSH 主目录与它自己装的 DSH 版本），不可撤销。{}",
                    name,
                    config::instance_dir(id).display(),
                    extra
                )
            }
            // 全局版本在界面渲染时已经查过一次（`installed`），这里直接用缓存，
            // 不在画确认框的时候再去读磁盘
            Self::UninstallGlobal => trf!(
                "卸载全局安装（当前 {}）？卸载后全局实例、命令行 dsh 与自检都没得跑，\
                 直到重新装一个；自建实例各自的版本不受影响。",
                versions::installed()
                    .global
                    .unwrap_or_else(|| tr!("（未检测到）").to_string())
            ),
            Self::UninstallInstanceVersion { name, version, .. } => trf!(
                "把 {} 从「{}」卸载？只删这一份（约几百 MB），不碰它的 DSH 主目录、也不影响别的实例。",
                version,
                name
            ),
        }
    }

    /// 确认按钮上的字。
    fn ok_label(&self) -> &'static str {
        match self {
            Self::RemoveInstance { .. } => tr!("删除"),
            Self::UninstallGlobal | Self::UninstallInstanceVersion { .. } => tr!("卸载"),
        }
    }

    /// 是不是"会丢数据"的动作（按钮用警示色，让人先看一眼再点）。
    fn is_destructive(&self) -> bool {
        true
    }
}

/// 实例控制台里能发生的动作。
///
/// 由各个分段（概览 / 版本）在绘制时**记下来**，绘制结束后统一执行——
/// 绘制期间已经可变借用了 `self`，当场改会打架。
enum InstanceAct {
    Start,
    Stop,
    OpenUi,
    Remove,
    /// 把这个版本装到自管目录
    InstallVersion(String),
    /// 让这个实例改用某个自管版本
    SetVersion(String),
    /// 改配置里的某一项：(字段名, 新值)
    EditField(&'static str, String),
    /// 切换实例的 MCP 模式并自动注册/解除
    SetMcpMode(settings::McpMode),
}

/// 可输入的 profile 下拉框：**预设选项 + 自定义**。
///
/// 输入框可以直接手输任意 profile 名；下拉框里列的是常用预设。
/// 下拉框显示"当前落在哪个预设上"，不是预设就显示「自定义」——
/// 选中「自定义」会把输入框清空，直接开始敲（和 0.2.x 设置页的行为一致）。
///
/// 返回 `(是否有改动, 新值)`。
fn profile_combo(
    ui: &mut egui::Ui,
    id: &str,
    current: &str,
    width: f32,
) -> (bool, String) {
    const PRESETS: [&str; 2] = ["web", "desktop"];
    let mut text = current.to_string();
    let mut changed = false;

    if ui
        .add(
            egui::TextEdit::singleline(&mut text)
                .desired_width(width)
                .hint_text(tr!("profile 名")),
        )
        .changed()
    {
        changed = true;
    }

    let trimmed = text.trim().to_string();
    let is_preset = PRESETS.contains(&trimmed.as_str());
    egui::ComboBox::from_id_salt(id)
        .selected_text(if is_preset { trimmed.as_str() } else { tr!("自定义") })
        .width(96.0)
        .show_ui(ui, |ui| {
            for p in PRESETS {
                if ui.selectable_label(trimmed == p, p).clicked() && trimmed != p {
                    text = p.to_string();
                    changed = true;
                }
            }
            if ui.selectable_label(!is_preset, tr!("自定义")).clicked() && is_preset {
                // 从预设切到自定义：清空输入框，直接开始敲
                text.clear();
                changed = true;
            }
        });

    (changed, text)
}

/// 概览状态卡是否应显示「未安装 DSH」并禁用启动按钮：
/// 未运行、未在启动/安装中，且该实例的 DSH 尚未安装。
fn dsh_missing_for_overview(running: bool, starting: bool, installing: bool, installed: bool) -> bool {
    !running && !starting && !installing && !installed
}

/// 未安装 DSH 的统一提示（概览状态卡、禁用按钮悬停、启动入口 toast 共用）。
fn dsh_missing_message() -> &'static str {
    tr!("当前实例未安装 DSH，请先到「版本」安装。")
}

/// 实例状态对应的小圆点颜色（侧栏用）。
fn phase_dot(phase: &instances::Phase) -> Option<egui::Color32> {
    Some(match phase {
        instances::Phase::Running => theme::ok(),
        instances::Phase::Starting => theme::warn(),
        instances::Phase::Failed(_) => theme::err(),
        instances::Phase::Stopped => theme::dim(),
    })
}

/// 给用户看的版本文案：**总是具体版本号**，不写"全局安装"。
///
/// "全局安装"是"从哪儿来的"，不是"哪个版本"——用户真正想知道的是 0.1.7-rc.2 这种
/// 具体版本（尤其要对照 bug 时）。所以：
///
/// * 实例钉了版本 → 就是那个版本号；
/// * 没钉版本（用全局安装那一份）→ 显示**全局安装的版本号**，后面标个"全局"说明来源；
/// * 全局那份还没探测出来 → 退回到"全局安装"四个字，总比空着强。
fn version_text(cfg_version: &str, global: Option<&str>) -> String {
    let pinned = cfg_version.trim();
    if !pinned.is_empty() {
        return pinned.to_string();
    }
    match global.map(str::trim).filter(|g| !g.is_empty()) {
        Some(g) => trf!("{}（全局）", g),
        None => tr!("全局安装").to_string(),
    }
}

/// 三态感知的版本文案：未安装明确显示「未安装」；全局/managed 沿用具体版本展示。
fn version_text_for(cfg: &settings::InstanceConfig, global: Option<&str>) -> String {
    match cfg.install_state() {
        settings::DshInstallState::None => tr!("未安装").to_string(),
        settings::DshInstallState::Managed { version } => version_text(version.as_str(), global),
        settings::DshInstallState::Global => version_text("", global),
    }
}

/// 版本列表里的一行：版本号 + 标签 + 日期 + 右侧一个动作按钮。
///
/// 版本列表里的一行：版本号 + 标签 + 日期 + 右侧动作按钮。
///
/// 返回**点了哪个**按钮：`VersionRowAct::None` / `Primary` / `Secondary`。
/// 抽出来是因为这一页分好几组行（已装的、可装的、卸载），排版应当一致——
/// 手画几遍必然长歪。
///
/// * `note`：右侧的动作**之前**显示的状态说明（"该实例在用" / "全局安装在用"）
/// * `primary`：主按钮 `(文字, 悬停说明)`；`None` 表示不给主按钮
/// * `secondary`：次按钮（如「卸载」）。没有主按钮时它就是唯一按钮，也用普通样式，
///   免得"次要"样式让唯一的操作看着像不可点
fn version_row(
    ui: &mut egui::Ui,
    v: &versions::VersionInfo,
    latest: &str,
    note: Option<&str>,
    primary: Option<(String, String)>,
    secondary: Option<(String, String)>,
) -> VersionRowAct {
    let mut act = VersionRowAct::None;
    let has_primary = primary.is_some();
    let row_bg = if note.is_some() { theme::accent_soft() } else { theme::card() };
    egui::Frame::NONE
        .fill(row_bg)
        .corner_radius(8.0)
        .inner_margin(egui::Margin::symmetric(12, 8))
        .stroke(egui::Stroke::new(1.0, theme::border()))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                let mut title = v.version.clone();
                if v.version == latest {
                    title.push_str(tr!("   [最新]"));
                }
                if !v.tag.is_empty() && v.tag != "latest" {
                    title.push_str(&format!("   [{}]", v.tag));
                }
                ui.label(
                    egui::RichText::new(title).size(FS_BODY).color(if note.is_some() {
                        theme::ok()
                    } else {
                        theme::text()
                    }),
                );
                if !v.published.is_empty() {
                    let d = v.published.split('T').next().unwrap_or("");
                    ui.label(egui::RichText::new(d).size(FS_AUX).color(theme::dim()));
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if let Some((label, hint)) = primary {
                        if btn_primary(ui, label).on_hover_text(hint).clicked() {
                            act = VersionRowAct::Primary;
                        }
                    }
                    if let Some((label, hint)) = secondary {
                        let b = if has_primary {
                            btn_secondary(ui, label)
                        } else {
                            // 唯一的操作就是它（当前版本上的「卸载」）：潮线危险入口
                            // （浅红底 + 红字 + 红边）；实红只留给确认条里的最终危险确认
                            tide::delete_entry(ui, &label)
                        };
                        if b.on_hover_text(hint).clicked() {
                            act = VersionRowAct::Secondary;
                        }
                    }
                    if let Some(n) = note {
                        ui.add_space(GAP_S);
                        ui.label(egui::RichText::new(n).size(FS_AUX).color(theme::ok()));
                    }
                });
            });
        });
    act
}

/// 版本行上点了哪个按钮。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VersionRowAct {
    None,
    Primary,
    Secondary,
}

fn global_version(current: Option<&str>) -> Option<&str> {
    current.map(str::trim).filter(|v| !v.is_empty())
}

// 当前行无主操作，仅保留原有的卸载确认流程。
fn global_version_action(current: Option<&str>, target: &str, users: &[String]) -> Option<(String, String)> {
    match global_version(current) {
        None => Some((tr!("安装").into(), trf!("全局安装 DSH {}", target))),
        Some(v) if v == target => None,
        Some(_) => Some((tr!("切换").into(), trf!("把全局安装换成 {}（{} 会跟着变）", target, users.join("、")))),
    }
}

fn fmt_dur(secs: u64) -> String {
    let h = secs / 3600;
    let m = (secs % 3600) / 60;
    let s = secs % 60;
    if h > 0 {
        trf!("{} 小时 {} 分", h, m)
    } else if m > 0 {
        trf!("{} 分 {} 秒", m, s)
    } else {
        trf!("{} 秒", s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overview_missing_dsh_hint_only_when_stopped_and_not_installing() {
        assert!(dsh_missing_for_overview(false, false, false, false));
        assert!(
            !dsh_missing_for_overview(true, false, false, false),
            "运行中保留打开 Web UI"
        );
        assert!(
            !dsh_missing_for_overview(false, true, false, false),
            "启动中维持现状"
        );
        assert!(
            !dsh_missing_for_overview(false, false, true, false),
            "安装中维持现状"
        );
        assert!(
            !dsh_missing_for_overview(false, false, false, true),
            "已安装可启动"
        );
        let _guard = i18n::TEST_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        let previous = if i18n::is_en() { Lang::En } else { Lang::Zh };
        i18n::set(Lang::Zh);
        assert_eq!(dsh_missing_message(), "当前实例未安装 DSH，请先到「版本」安装。");
        i18n::set(previous);
    }

    #[test]
    fn global_version_actions_follow_install_state() {
        let _guard = i18n::TEST_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        let previous = if i18n::is_en() { Lang::En } else { Lang::Zh };
        for (lang, install, switch) in [(Lang::Zh, "安装", "切换"), (Lang::En, "Install", "Switch")] {
            i18n::set(lang);
            for current in [None, Some(""), Some("  ")] {
                let (label, hint) = global_version_action(current, "1.2.3", &[]).unwrap();
                assert_eq!(label, install);
                assert!(hint.contains("1.2.3"));
            }
            assert_eq!(global_version_action(Some("1.0.0"), "1.2.3", &[]).unwrap().0, switch);
            assert!(global_version_action(Some("1.2.3"), "1.2.3", &[]).is_none());
        }
        i18n::set(previous);
    }

    /// 界面上显示的必须是**具体版本号**，不是"全局安装"四个字——
    /// 用户要的是"我跑的是哪一版"，而不是"这份从哪儿来"。
    #[test]
    fn version_text_always_shows_a_concrete_version() {
        let _guard = i18n::TEST_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        let previous = if i18n::is_en() { Lang::En } else { Lang::Zh };
        i18n::set(Lang::Zh);
        // 钉了版本：原样显示，与全局那份无关
        assert_eq!(version_text("0.1.7-rc.1", Some("0.1.7-rc.2")), "0.1.7-rc.1");
        assert_eq!(version_text("0.1.7-rc.1", None), "0.1.7-rc.1");

        // 没钉版本（用全局安装那一份）：显示全局那份的版本号，并标出来源
        let g = version_text("", Some("0.1.7-rc.2"));
        assert!(g.contains("0.1.7-rc.2"), "要显示具体版本号，实际: {g}");
        assert_ne!(g, "全局安装", "不能只写『全局安装』");

        // 全局那份还没探测出来：退回标签，总比空着强
        let unknown = version_text("", None);
        assert!(!unknown.is_empty());
        // 空白也算"没探测到"。这条**不能**和另一次 tr! 调用比较相等——
        // 语言是进程级状态，并发的 i18n 测试中途切换就会让两次结果对不上。
        // 改成断言"它和『给了个真实版本号』的结果不同"，就与语言无关了。
        assert_ne!(
            version_text("", Some("   ")),
            version_text("", Some("0.1.7-rc.2")),
            "纯空白的版本号应当被当成『没探测到』"
        );

        // 前后空白不该漏进显示
        assert_eq!(version_text("  0.1.6  ", Some("0.1.7")), "0.1.6");

        // 显式「不安装」不能被空字符串的旧语义显示成全局安装。
        let mut none = settings::InstanceConfig { id: "inst2".into(), ..Default::default() };
        none.set_install_none();
        let none_label = version_text_for(&none, Some("0.1.7-rc.2"));
        assert!(!none_label.is_empty());
        assert!(!none_label.contains("0.1.7-rc.2"), "未安装不能显示全局版本: {none_label}");
        assert_ne!(none_label, version_text("", Some("0.1.7-rc.2")));
        assert_ne!(none_label, version_text("", None));
        // 旧空版本/显式全局仍显示全局版本；managed 显示自己的版本。
        let mut global = settings::InstanceConfig { id: "inst3".into(), ..Default::default() };
        global.set_install_global();
        assert_eq!(version_text_for(&global, Some("0.1.7-rc.2")), version_text("", Some("0.1.7-rc.2")));
        let mut managed = settings::InstanceConfig { id: "inst4".into(), ..Default::default() };
        managed.set_managed_version("0.3.0-rc.4");
        assert_eq!(version_text_for(&managed, Some("0.1.7-rc.2")), "0.3.0-rc.4");
        i18n::set(previous);
    }

    fn test_list(items: &[&str]) -> VersionList {
        VersionList {
            versions: items
                .iter()
                .map(|v| versions::VersionInfo {
                    version: (*v).to_string(),
                    tag: String::new(),
                    published: String::new(),
                })
                .collect(),
            latest: items.first().copied().unwrap_or("").to_string(),
            tags: Vec::new(),
            fetched_at: 0,
        }
    }

    #[test]
    fn versions_refresh_dedupes_and_drops_out_of_order_results() {
        let mut refresh = VersionsRefresh::default();
        let startup = refresh.begin(false).expect("首次启动刷新应发出");
        assert!(refresh.begin(false).is_none(), "启动刷新在途时不应重复发");
        assert!(refresh.is_loading());

        // 手动刷新可以取代还在途的启动刷新
        let manual = refresh.begin(true).expect("手动刷新应能取代启动刷新");
        assert_ne!(manual, startup);
        assert!(refresh.begin(true).is_none(), "手动刷新在途时重复点击不重发");
        assert!(refresh.is_manual_loading());

        // 旧的启动结果晚到：不能清加载态、不能改状态
        assert!(refresh.current_request(startup).is_none());
        assert!(refresh
            .settle(
                startup,
                VersionsOutcome::Ok { count: 1, changed: true, manual: false }
            )
            .is_none());
        assert!(refresh.is_manual_loading());
        assert!(refresh.last.is_none());

        // 当前手动结果生效
        let done = refresh
            .settle(
                manual,
                VersionsOutcome::Ok { count: 2, changed: false, manual: true },
            )
            .expect("当前请求应生效");
        assert!(matches!(done, VersionsOutcome::Ok { manual: true, .. }));
        assert!(!refresh.is_loading());

        // 完成之后才到的旧结果同样丢弃
        assert!(refresh
            .settle(
                startup,
                VersionsOutcome::Err { message: "late".into(), manual: false }
            )
            .is_none());
        assert!(matches!(refresh.last, Some(VersionsOutcome::Ok { .. })));

        // 空闲后再次手动刷新可以发新请求
        let next = refresh.begin(true).expect("空闲后应能再次刷新");
        assert!(next > manual);
    }

    #[test]
    fn manual_refresh_reports_success_and_keeps_list_on_failure() {
        let _guard = i18n::TEST_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        let previous = if i18n::is_en() { Lang::En } else { Lang::Zh };
        i18n::set(Lang::Zh);

        let mut list = test_list(&["0.2.0", "0.1.0"]);
        let mut refresh = VersionsRefresh::default();

        // 手动刷新、列表无变化：要给出成功反馈（无变化）
        let seq = refresh.begin(true).unwrap();
        let (msg, err) = apply_versions_result(
            &mut list,
            &mut refresh,
            seq,
            Ok(test_list(&["0.2.0", "0.1.0"])),
        )
        .expect("手动刷新成功应有提示");
        assert!(!err);
        assert!(msg.contains("无变化"), "{msg}");
        assert!(matches!(
            refresh.last,
            Some(VersionsOutcome::Ok { changed: false, manual: true, .. })
        ));

        // 手动刷新、列表变化：替换列表并提示已更新
        let seq = refresh.begin(true).unwrap();
        let (msg2, err2) = apply_versions_result(
            &mut list,
            &mut refresh,
            seq,
            Ok(test_list(&["0.3.0", "0.2.0"])),
        )
        .expect("手动刷新成功应有提示");
        assert!(!err2);
        assert!(msg2.contains("已更新"), "{msg2}");
        assert_eq!(list.latest, "0.3.0");

        // 手动刷新失败：保留旧列表，给错误提示，并且可以再次重试
        let seq = refresh.begin(true).unwrap();
        let (msg3, err3) =
            apply_versions_result(&mut list, &mut refresh, seq, Err("network down".into()))
                .expect("手动刷新失败应有提示");
        assert!(err3);
        assert!(msg3.contains("network down"), "{msg3}");
        assert_eq!(list.latest, "0.3.0", "失败不能清掉旧列表");
        assert!(!refresh.is_loading());

        let retry = refresh.begin(true).expect("失败后应允许重试");
        let (_, retry_err) = apply_versions_result(
            &mut list,
            &mut refresh,
            retry,
            Ok(test_list(&["0.3.0", "0.2.0"])),
        )
        .expect("重试成功应有提示");
        assert!(!retry_err);

        // 空列表响应按失败处理：旧列表保留
        let seq = refresh.begin(true).unwrap();
        let (_, err4) =
            apply_versions_result(&mut list, &mut refresh, seq, Ok(VersionList::default()))
                .expect("空列表应报错");
        assert!(err4);
        assert_eq!(list.latest, "0.3.0");

        // 启动刷新失败但已有列表：只记录状态，不弹 toast
        let seq = refresh.begin(false).unwrap();
        let none = apply_versions_result(&mut list, &mut refresh, seq, Err("offline".into()));
        assert!(none.is_none(), "有缓存时的启动刷新失败不弹 toast");
        assert_eq!(list.latest, "0.3.0");
        assert!(matches!(
            refresh.last,
            Some(VersionsOutcome::Err { manual: false, .. })
        ));

        // 没有旧列表时，启动刷新失败要提示
        let mut empty = VersionList::default();
        let mut fresh = VersionsRefresh::default();
        let seq = fresh.begin(false).unwrap();
        let (msg5, err5) =
            apply_versions_result(&mut empty, &mut fresh, seq, Err("offline".into()))
                .expect("无缓存启动失败应有提示");
        assert!(err5);
        assert!(msg5.contains("offline"), "{msg5}");

        // 过期序号的结果直接忽略：不改列表、不弹提示、不动当前加载态
        let mut stale_refresh = VersionsRefresh::default();
        let old = stale_refresh.begin(false).unwrap();
        let cur = stale_refresh.begin(true).unwrap();
        let mut current = test_list(&["0.1.0"]);
        assert!(apply_versions_result(
            &mut current,
            &mut stale_refresh,
            old,
            Ok(test_list(&["9.9.9"])),
        )
        .is_none());
        assert_eq!(current.latest, "0.1.0");
        assert!(stale_refresh.is_manual_loading());
        let _ = apply_versions_result(
            &mut current,
            &mut stale_refresh,
            cur,
            Ok(test_list(&["0.1.0"])),
        );

        i18n::set(previous);
    }

    #[test]
    fn version_refresh_messages_cover_both_languages() {
        let _guard = i18n::TEST_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        let previous = if i18n::is_en() { Lang::En } else { Lang::Zh };
        i18n::set(Lang::Zh);
        assert_eq!(
            versions_refresh_ok_text(3, true),
            "版本列表已更新（共 3 个版本）"
        );
        assert_eq!(
            versions_refresh_ok_text(3, false),
            "刷新完成，版本列表无变化（共 3 个版本）"
        );
        i18n::set(Lang::En);
        assert_eq!(
            versions_refresh_ok_text(3, true),
            "Version list updated (3 versions)"
        );
        assert_eq!(
            versions_refresh_ok_text(3, false),
            "Refresh complete; version list unchanged (3 versions)"
        );
        i18n::set(previous);
    }
}
