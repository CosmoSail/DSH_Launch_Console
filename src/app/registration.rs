//! 0.5.1 MCP 自动注册 / 唯一 Profile / 默认或自定义 DSH_HOME 的界面层。
//!
//! - 新建实例对话框：Profile（自动生成、可改）、默认独立 HOME 或自定义 HOME、
//!   MCP 模式（关闭/只读/允许写入）。选只读/写入即授权自动注册，没有二次确认。
//! - 实例配置 MCP 面板：模式气泡 + 状态/连接（由 maintenance 渲染）+ 解除注册（行内确认）。
//!   全局实例的 MCP 固定为允许写入，只显示写入一个模式，不提供关闭/只读或解除入口。
use super::{btn_danger, btn_secondary, theme, tide, FS_AUX, FS_BODY, FS_SMALL};
use crate::config;
use crate::integration::{
    self, RegistrationJob, RegistrationResult, RegistrationState, RegistrationStatus,
};
use crate::settings::{InstanceConfig, McpMode, Settings};
use crate::{i18n, tr, trf};
use std::sync::mpsc::{self, Receiver};
use std::time::Duration;

const CHILD_MCP_MODES: [McpMode; 3] =
    [McpMode::Off, McpMode::ReadOnly, McpMode::Write];
const GLOBAL_MCP_MODES: [McpMode; 1] = [McpMode::Write];

/// 面板实际提供的 MCP 模式：全局实例固定只显示允许写入；子实例保留三态。
fn visible_mcp_modes(cfg: &InstanceConfig) -> &'static [McpMode] {
    if cfg.is_global() {
        &GLOBAL_MCP_MODES
    } else {
        &CHILD_MCP_MODES
    }
}

fn next_instance_id(settings: &Settings) -> String {
    let taken = config::existing_instance_ids();
    let mut n = settings.instances.len() + 1;
    loop {
        let id = format!("inst{}", n);
        if !settings.instances.iter().any(|i| i.id == id) && !taken.contains(&config::safe_slug(&id)) {
            return id;
        }
        n += 1;
    }
}

pub(super) struct CreateDialog {
    pub(super) version: String,
    pub(super) profile: String,
    profile_edited: bool,
    custom_home: bool,
    home: String,
    pub(super) mcp: McpMode,
}

impl CreateDialog {
    pub(super) fn new(settings: &Settings) -> Self {
        let preview_id = next_instance_id(settings);
        let home = config::instance_home_dir(&preview_id);
        let profile = settings.suggest_unique_profile(&home, &format!("lc-{}", preview_id), None);
        Self {
            version: settings.recommended_version(),
            profile,
            profile_edited: false,
            custom_home: false,
            home: String::new(),
            mcp: McpMode::Off,
        }
    }

    /// 用户手动填写的 Profile；`None` 表示用启动器自动生成的唯一名。
    pub(super) fn chosen_profile(&self) -> Option<String> {
        let p = self.profile.trim();
        (self.profile_edited && !p.is_empty()).then(|| p.to_string())
    }

    pub(super) fn custom_home(&self) -> Option<String> {
        let h = self.home.trim();
        self.custom_home.then(|| h.to_string())
    }

    pub(super) fn show(&mut self, ctx: &egui::Context, settings: &Settings) -> Option<bool> {
        let preview_id = next_instance_id(settings);
        let default_home = config::instance_home_dir(&preview_id);
        let home_path = if self.custom_home && !self.home.trim().is_empty() {
            config::normalized_home_path(std::path::Path::new(self.home.trim()))
        } else {
            default_home.clone()
        };
        if !self.profile_edited {
            self.profile = settings.suggest_unique_profile(&home_path, &format!("lc-{}", preview_id), None);
        }
        // 校验（显示在 Profile 字段下方；错误未消除前禁用「创建实例」）。
        let mut error: Option<String> = None;
        if self.custom_home && self.home.trim().is_empty() {
            error = Some(tr!("请填写 DSH_HOME 路径").to_string());
        }
        if error.is_none() && !self.profile.trim().is_empty() {
            match Settings::validate_profile_name(self.profile.trim()) {
                Err(e) => error = Some(e),
                Ok(p) => {
                    if let Some(other) = settings.profile_conflict(&home_path, &p, None) {
                        error = Some(if other.is_global() {
                            trf!("不能使用全局实例的 Profile「{}」", p)
                        } else {
                            trf!("同一 DSH_HOME 下已有实例使用这个 Profile：{}", other.name)
                        });
                    }
                }
            }
        }
        if error.is_none() && self.custom_home {
            if let Err(e) = settings.validate_home_for_instance(&home_path, None) {
                error = Some(e);
            }
        }
        let valid = error.is_none();

        let mut choice = None;
        let mut mcp_changed = false;
        let modal = egui::Modal::new(egui::Id::new("create-independent-instance")).show(ctx, |ui| {
            ui.set_width(396.0);
            ui.heading(tr!("新建独立实例"));
            ui.separator();
            egui::Grid::new("create-instance-grid")
                .num_columns(2)
                .spacing([12.0, 8.0])
                .show(ui, |ui| {
                    ui.label(egui::RichText::new("Profile").size(FS_AUX).color(theme::text()));
                    let resp = ui.add(
                        egui::TextEdit::singleline(&mut self.profile)
                            .desired_width(250.0)
                            .hint_text(tr!("自动生成，可修改")),
                    );
                    if resp.changed() {
                        self.profile_edited = true;
                    }
                    ui.end_row();

                    ui.label(egui::RichText::new("DSH_HOME").size(FS_AUX).color(theme::text()));
                    ui.vertical(|ui| {
                        ui.horizontal(|ui| {
                            if tide::segment(ui, tr!("默认"), !self.custom_home).clicked() {
                                self.custom_home = false;
                            }
                            if tide::segment(ui, tr!("自定义"), self.custom_home).clicked() {
                                self.custom_home = true;
                            }
                        });
                        if self.custom_home {
                            ui.add(
                                egui::TextEdit::singleline(&mut self.home)
                                    .desired_width(280.0)
                                    .hint_text(tr!("自定义 DSH_HOME 路径")),
                            );
                        } else {
                            ui.label(
                                egui::RichText::new(format!("instances/{preview_id}/home"))
                                    .size(FS_SMALL)
                                    .color(theme::dim())
                                    .monospace(),
                            );
                        }
                    });
                    ui.end_row();

                    ui.label(egui::RichText::new(tr!("DSH 版本")).size(FS_AUX).color(theme::text()));
                    let version = if self.version.is_empty() { tr!("使用全局安装") } else { self.version.as_str() };
                    ui.label(egui::RichText::new(version).size(FS_AUX).color(theme::text()));
                    ui.end_row();

                    ui.label(egui::RichText::new(tr!("MCP 模式")).size(FS_AUX).color(theme::text()));
                    ui.horizontal(|ui| {
                        for (mode, label) in [
                            (McpMode::Off, tr!("关闭")),
                            (McpMode::ReadOnly, tr!("只读")),
                            (McpMode::Write, tr!("允许写入")),
                        ] {
                            if tide::segment(ui, label, self.mcp == mode).clicked() && self.mcp != mode {
                                self.mcp = mode;
                                mcp_changed = true;
                            }
                        }
                    });
                    ui.end_row();
                });
            let _ = mcp_changed;
            // 只有「允许写入」保留一句必要的权限警告；关闭/只读不显示说明行。
            if self.mcp == McpMode::Write {
                ui.label(
                    egui::RichText::new(tr!(
                        "允许写入：Agent 可管理实例、打开浏览器并修改启动器设置。"
                    ))
                    .size(FS_AUX)
                    .color(theme::warn()),
                );
            }
            if let Some(err) = &error {
                ui.label(egui::RichText::new(err).size(FS_AUX).color(theme::err()));
            }
            ui.add_space(8.0);
            ui.horizontal_wrapped(|ui| {
                ui.add_enabled_ui(valid, |ui| {
                    if super::btn_primary(ui, tr!("创建实例")).clicked() {
                        choice = Some(true);
                    }
                });
                if btn_secondary(ui, tr!("取消")).clicked() {
                    choice = Some(false);
                }
            });
        });
        if modal.should_close() {
            Some(false)
        } else {
            choice
        }
    }
}

pub(super) fn binding_changed(old: &InstanceConfig, new: &InstanceConfig) -> bool {
    Target::from(old) != Target::from(new)
}

#[derive(Clone, PartialEq, Eq, Debug)]
struct Target {
    id: String,
    profile: String,
    home: String,
    version: String,
    mcp: McpMode,
}
impl From<&InstanceConfig> for Target {
    fn from(cfg: &InstanceConfig) -> Self {
        Self {
            id: cfg.id.clone(),
            profile: cfg.profile_or_default(),
            home: config::normalized_home_key(&cfg.resolved_home()),
            version: cfg.version.clone(),
            mcp: cfg.mcp_mode(),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum JobKind {
    Apply(McpMode),
}

/// 面板交互结果：由 `console_overview` 落盘并触发生效。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum UiAction {
    SetMode(McpMode),
    OpenLog,
}

// Some plugin failure paths wrap a translated reason with format! rather than trf!.
// Translate only those known wrappers, preserving the backend's sanitized detail.
fn result_text(message: &str) -> String {
    if i18n::is_en() {
        for &(zh, en) in i18n::ENTRIES {
            if let Some((prefix, suffix)) = zh.split_once("{}") {
                if suffix.contains("{}") || !(zh.contains("注册") || zh.contains("Bundle")) {
                    continue;
                }
                if let Some(reason) = message.strip_prefix(prefix).and_then(|s| s.strip_suffix(suffix)) {
                    return en.replacen("{}", reason, 1);
                }
            }
        }
    }
    message.to_owned()
}

#[derive(Default)]
pub(super) struct RegistrationUi {
    target: Option<Target>,
    english: bool,
    status: Option<RegistrationStatus>,
    loading: Option<Receiver<RegistrationStatus>>,
    lookup_failed: bool,
    confirm_remove: bool,
    job: Option<(Target, JobKind, RegistrationJob)>,
    result: Option<RegistrationResult>,
    notice: Option<String>,
}

impl RegistrationUi {
    pub(super) fn created(&mut self, settings: &Settings, cfg: &InstanceConfig, _ctx: &egui::Context) {
        let _ = settings;
        self.target = Some(Target::from(cfg));
        self.english = i18n::is_en();
        self.invalidate();
        self.result = None;
        self.notice = None;
    }

    pub(super) fn changed(&mut self, settings: &Settings, cfg: &InstanceConfig) {
        let _ = integration::on_instance_config_changed(settings, &cfg.id);
        self.invalidate();
        self.result = None;
        self.target = Some(Target::from(cfg));
        self.notice = None;
    }

    /// 按实例当前 `mcp` 模式启动后台注册/解除任务。
    /// `automatic=true` 用于启动器启动/启动实例前等自动路径（外部宿主运行期间只检查不改配置）。
    pub(super) fn auto_apply(
        &mut self,
        settings: &Settings,
        cfg: &InstanceConfig,
        automatic: bool,
        ctx: &egui::Context,
    ) {
        if self.busy() {
            return;
        }
        let target = Target::from(cfg);
        let mode = cfg.mcp_mode();
        let repaint = ctx.clone();
        let job = integration::spawn_apply_mcp_mode(
            settings.clone(),
            cfg.id.clone(),
            automatic,
            move || repaint.request_repaint(),
        );
        self.invalidate();
        self.result = None;
        self.notice = None;
        self.target = Some(target.clone());
        self.english = i18n::is_en();
        self.job = Some((target, JobKind::Apply(mode), job));
        ctx.request_repaint();
    }

    pub(super) fn busy(&self) -> bool {
        self.job.is_some()
    }

    fn invalidate(&mut self) {
        self.status = None;
        self.loading = None;
        self.lookup_failed = false;
        self.confirm_remove = false;
    }

    pub(super) fn poll(&mut self, ctx: &egui::Context, cfg: &InstanceConfig, active: bool) {
        let target = Target::from(cfg);
        if self.target.as_ref() != Some(&target) || self.english != i18n::is_en() {
            self.invalidate();
            self.target = Some(target.clone());
            self.english = i18n::is_en();
            self.result = None;
            self.notice = None;
        }
        if !active {
            self.confirm_remove = false;
        }
        if let Some((bound, _, job)) = &self.job {
            if let Some(mut result) = job.poll() {
                if *bound == target
                    && (result.instance_id.is_empty()
                        || (result.instance_id == target.id && result.profile == target.profile))
                {
                    result.message = result_text(&result.message);
                    self.result = Some(result);
                }
                self.job = None;
                self.invalidate();
            } else {
                ctx.request_repaint_after(Duration::from_millis(500));
            }
        }
        if let Some(rx) = &self.loading {
            match rx.try_recv() {
                Ok(status) if status.instance_id == target.id && status.profile == target.profile => {
                    self.status = Some(status);
                    self.loading = None;
                }
                Err(mpsc::TryRecvError::Empty) => ctx.request_repaint_after(Duration::from_millis(500)),
                _ => {
                    self.loading = None;
                    self.lookup_failed = true;
                }
            }
        }
    }

    pub(super) fn show(
        &mut self,
        ui: &mut egui::Ui,
        settings: &Settings,
        cfg: &InstanceConfig,
        editing: bool,
        maintenance: &mut super::maintenance::Maintenance,
    ) -> Option<UiAction> {
        let target = Target::from(cfg);
        let mut action: Option<UiAction> = None;
        ui.horizontal_wrapped(|ui| {
            ui.label(egui::RichText::new(tr!("MCP 注册")).size(FS_BODY).strong());
            ui.label(
                egui::RichText::new(format!("{} · Profile: {}", target.id, target.profile))
                    .size(FS_AUX)
                    .color(theme::dim()),
            );
            let log_link = ui.add(
                egui::Button::new(
                    egui::RichText::new(tr!("查看运行日志 →"))
                        .size(FS_AUX)
                        .color(theme::accent()),
                )
                .frame(false),
            );
            if log_link.clicked() {
                action = Some(UiAction::OpenLog);
            }
        });
        if let Some((bound, kind, _)) = &self.job {
            ui.horizontal_wrapped(|ui| {
                ui.spinner();
                let label = if bound != &target {
                    tr!("正在完成原配置的操作…")
                } else if matches!(kind, JobKind::Apply(McpMode::Off)) {
                    tr!("正在解除注册…")
                } else {
                    tr!("正在注册…")
                };
                ui.label(label);
            });
            return action;
        }
        if editing
            || self.target.as_ref() != Some(&target)
            || settings.find_instance(&target.id).map(Target::from).as_ref() != Some(&target)
        {
            self.invalidate();
            ui.weak(tr!("请等待实例配置更新完成。"));
            return action;
        }
        let legacy_shared = settings.shared_environment_with(cfg).is_some();
        let is_global = cfg.is_global();
        let current = cfg.mcp_mode();
        let mut clicked_mode: Option<McpMode> = None;
        ui.horizontal_wrapped(|ui| {
            ui.label(egui::RichText::new(tr!("MCP 模式")).size(FS_AUX).color(theme::dim()));
            // 全局实例固定允许写入：只渲染一个已选中的「允许写入」气泡，不响应切换，
            // 也不提供关闭/只读或解除入口；子实例仍渲染完整三态。
            ui.add_enabled_ui(!legacy_shared || is_global, |ui| {
                for &mode in visible_mcp_modes(cfg) {
                    let label = match mode {
                        McpMode::Off => tr!("关闭"),
                        McpMode::ReadOnly => tr!("只读"),
                        McpMode::Write => tr!("允许写入"),
                    };
                    let resp = tide::segment(ui, label, current == mode);
                    if !is_global && resp.clicked() && current != mode {
                        clicked_mode = Some(mode);
                    }
                }
            });
        });
        if legacy_shared {
            ui.weak(tr!("请先改为独立环境"));
        }
        if let Some(mode) = clicked_mode {
            if mode == McpMode::Off {
                let has_record = self.status.as_ref().is_some_and(|s| s.registration_id.is_some())
                    || integration::has_registration_records(&cfg.id);
                if has_record {
                    self.confirm_remove = true;
                } else {
                    action = Some(UiAction::SetMode(McpMode::Off));
                }
            } else if current == McpMode::Off
                && (self.status.as_ref().is_some_and(|s| s.registration_id.is_some())
                    || integration::has_registration_records(&cfg.id))
            {
                // 关闭 → 只读/写入：重新授权并自动注册（无需确认）。
                action = Some(UiAction::SetMode(mode));
            } else {
                action = Some(UiAction::SetMode(mode));
            }
        }
        if !is_global && self.confirm_remove {
            ui.colored_label(
                theme::warn(),
                tr!("仅解除本实例的 MCP 注册，不删除实例。"),
            );
            ui.horizontal_wrapped(|ui| {
                if btn_secondary(ui, tr!("取消")).clicked() {
                    self.confirm_remove = false;
                }
                if btn_danger(ui, tr!("确认解除注册")).clicked() {
                    self.confirm_remove = false;
                    action = Some(UiAction::SetMode(McpMode::Off));
                }
            });
        }
        if let Some(message) = &self.notice {
            ui.label(message);
        }
        if let Some(result) = self.result.as_ref().filter(|result| !result.ok) {
            ui.colored_label(theme::warn(), &result.message);
            if result.timed_out {
                ui.colored_label(theme::warn(), tr!("操作超时。请先核实当前配置，不要重复提交。"));
            }
        }
        // 本地注册状态（阻塞时给出原因；其余状态/连接/自动维护由 maintenance 面板显示）。
        if self.status.is_none() && self.loading.is_none() && !self.lookup_failed {
            let (tx, rx) = mpsc::channel();
            self.loading = Some(rx);
            let snapshot = settings.clone();
            let ctx = ui.ctx().clone();
            let id = target.id.clone();
            let _ = std::thread::Builder::new()
                .name("mcp-ui-status".into())
                .spawn(move || {
                    let _ = tx.send(integration::status(&snapshot, &id));
                    ctx.request_repaint();
                });
            ui.ctx().request_repaint_after(Duration::from_millis(500));
        }
        if let Some(status) = &self.status {
            // 遗留共享环境的完整说明由 maintenance 面板统一显示一次，这里不再重复。
            if status.state == RegistrationState::Blocked && !legacy_shared {
                ui.colored_label(theme::dim(), &status.message);
            }
        }
        if self.lookup_failed {
            ui.colored_label(theme::warn(), tr!("无法读取注册状态，请重新选择实例。"));
        }
        if maintenance.show(ui, settings, cfg, editing) {
            self.confirm_remove = false;
        }
        action
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestLang {
        _lock: std::sync::MutexGuard<'static, ()>,
        previous: i18n::Lang,
    }

    impl TestLang {
        fn new(lang: i18n::Lang) -> Self {
            let lock = i18n::TEST_GUARD
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let previous = if i18n::is_en() {
                i18n::Lang::En
            } else {
                i18n::Lang::Zh
            };
            i18n::set(lang);
            Self { _lock: lock, previous }
        }
    }

    impl Drop for TestLang {
        fn drop(&mut self) {
            i18n::set(self.previous);
        }
    }

    fn settings_with_global() -> Settings {
        let mut s = Settings::default();
        s.profile = "web".into();
        s.instances = vec![Settings::global_instance(3080, "web")];
        s
    }

    #[test]
    fn create_dialog_defaults_to_unique_profile_independent_home_and_mcp_off() {
        let settings = settings_with_global();
        let draft = CreateDialog::new(&settings);
        assert_eq!(draft.mcp, McpMode::Off);
        assert_ne!(draft.profile, "web");
        assert!(draft.profile.starts_with("lc-inst"), "{}", draft.profile);
        assert!(!draft.custom_home);
        assert_eq!(draft.chosen_profile(), None, "未编辑时由后端自动生成");
        assert_eq!(draft.custom_home(), None);
        assert!(Settings::validate_profile_name(&draft.profile).is_ok());
        assert!(settings.profile_conflict(&config::instance_home_dir("inst2"), &draft.profile, None).is_none());
    }

    #[test]
    fn global_mcp_panel_only_exposes_write_while_children_keep_three_modes() {
        let mut settings = settings_with_global();
        let mut global = settings.instances[0].clone();
        for raw in [None, Some(McpMode::Off), Some(McpMode::ReadOnly), Some(McpMode::Write)] {
            global.mcp = raw;
            assert_eq!(visible_mcp_modes(&global), &[McpMode::Write], "raw={raw:?}");
            assert_eq!(global.mcp_mode(), McpMode::Write, "raw={raw:?}");
        }
        let mut child = settings.new_instance("child".into(), String::new(), |_| true);
        assert_eq!(
            visible_mcp_modes(&child),
            &[McpMode::Off, McpMode::ReadOnly, McpMode::Write],
            "子实例面板仍提供三态"
        );
        for mode in [McpMode::Off, McpMode::ReadOnly, McpMode::Write] {
            child.mcp = Some(mode);
            assert_eq!(child.mcp_mode(), mode);
            settings.instances.push(child.clone());
            settings.normalize_mcp_modes();
            assert_eq!(settings.instances[1].mcp, Some(mode), "子实例三态不被全局规则改写");
            settings.instances.pop();
        }
    }

    fn collect_text_shapes(
        shape: &egui::epaint::Shape,
        out: &mut Vec<(String, egui::Color32)>,
    ) {
        match shape {
            egui::epaint::Shape::Text(ts) => {
                let section_color = ts
                    .galley
                    .job
                    .sections
                    .first()
                    .map(|s| s.format.color)
                    .unwrap_or(egui::Color32::PLACEHOLDER);
                let color = ts.override_text_color.unwrap_or_else(|| {
                    if section_color == egui::Color32::PLACEHOLDER {
                        ts.fallback_color
                    } else {
                        section_color
                    }
                });
                out.push((ts.galley.job.text.clone(), color));
            }
            egui::epaint::Shape::Vec(shapes) => {
                for shape in shapes {
                    collect_text_shapes(shape, out);
                }
            }
            _ => {}
        }
    }

    fn output_texts(output: &egui::FullOutput) -> Vec<(String, egui::Color32)> {
        let mut out = Vec::new();
        for clipped in &output.shapes {
            collect_text_shapes(&clipped.shape, &mut out);
        }
        out
    }

    /// 在内存 egui 中渲染真实实例 MCP 面板，不创建原生窗口/渲染器/桌面输入。
    fn render_panel(
        settings: &Settings,
        cfg: &InstanceConfig,
        customize: impl FnOnce(&mut RegistrationUi),
    ) -> Vec<(String, egui::Color32)> {
        let ctx = egui::Context::default();
        super::super::apply_theme(&ctx);
        let mut panel = RegistrationUi::default();
        panel.target = Some(Target::from(cfg));
        // 置一个未轮询的 loading，避免面板测试在后台读取磁盘；只观察本帧实际渲染。
        let (_tx, rx) = mpsc::channel::<RegistrationStatus>();
        panel.loading = Some(rx);
        customize(&mut panel);
        let mut maintenance = super::super::maintenance::Maintenance::default();
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            let _ = panel.show(ui, settings, cfg, false, &mut maintenance);
        });
        output.textures_delta.clear();
        output_texts(&output)
    }

    /// 同样在内存 egui 中渲染新建实例对话框（保留其中的允许写入说明）。
    fn render_create_dialog(
        settings: &Settings,
        mcp: McpMode,
    ) -> Vec<(String, egui::Color32)> {
        let ctx = egui::Context::default();
        super::super::apply_theme(&ctx);
        let mut dialog = CreateDialog::new(settings);
        dialog.mcp = mcp;
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                egui::vec2(960.0, 720.0),
            )),
            ..Default::default()
        };
        // Modal 是独立 Area；布局一帧后第二帧才会拿到稳定的可用尺寸，因此跑两帧再取输出。
        let mut output = ctx.run_ui(input.clone(), |ui| {
            let _ = dialog.show(ui.ctx(), settings);
        });
        output.textures_delta.clear();
        output = ctx.run_ui(input, |ui| {
            let _ = dialog.show(ui.ctx(), settings);
        });
        output.textures_delta.clear();
        output_texts(&output)
    }

    #[test]
    fn mcp_panel_has_no_description_warnings_across_states_and_languages() {
        let _lang = TestLang::new(i18n::Lang::Zh);
        let warn = theme::warn();
        let global_settings = settings_with_global();
        let global = global_settings.instances[0].clone();
        let texts = render_panel(&global_settings, &global, |_| {});
        let all: String = texts.iter().map(|(t, _)| t.as_str()).collect::<Vec<_>>().join("|");
        assert!(texts.iter().any(|(t, _)| t == "允许写入"), "{all}");
        assert!(
            !texts.iter().any(|(t, _)| t == "关闭" || t == "只读"),
            "全局面板不得提供关闭/只读入口: {all}"
        );
        assert!(!all.contains("仅解除") && !all.contains("确认解除注册"), "{all}");
        assert!(!all.contains("固定为允许写入并自动注册"), "旧黄色说明不应再渲染: {all}");
        let warns: Vec<_> = texts.iter().filter(|(_, c)| *c == warn).collect();
        assert!(warns.is_empty(), "全局面板正常态不应有黄色文字: {warns:?}");

        let mut settings = settings_with_global();
        let mut child = settings.new_instance("panel-child".into(), String::new(), |_| true);
        settings.instances.push(child.clone());
        for mode in [McpMode::Off, McpMode::ReadOnly, McpMode::Write] {
            child.mcp = Some(mode);
            settings.instances[1].mcp = Some(mode);
            let texts = render_panel(&settings, &child, |_| {});
            let all: String = texts.iter().map(|(t, _)| t.as_str()).collect::<Vec<_>>().join("|");
            assert!(
                ["关闭", "只读", "允许写入"].iter().all(|label| texts.iter().any(|(t, _)| t == label)),
                "子实例 {mode:?} 应保留三态选项: {all}"
            );
            assert!(
                !all.contains("允许写入：Agent 可管理实例、打开浏览器并修改启动器设置。"),
                "子实例 {mode:?} 面板不应再渲染黄色说明: {all}"
            );
            assert!(
                !all.contains("固定为允许写入并自动注册"),
                "子实例 {mode:?} 不应出现全局面板说明: {all}"
            );
            let warns: Vec<_> = texts.iter().filter(|(_, c)| *c == warn).collect();
            assert!(warns.is_empty(), "子实例 {mode:?} 正常态不应有黄色文字: {warns:?}");
        }

        // 英文界面下同样无描述行；全局面板仍只有写入一个模式。
        crate::i18n::set(crate::i18n::Lang::En);
        let texts = render_panel(&global_settings, &global, |_| {});
        let all: String = texts.iter().map(|(t, _)| t.as_str()).collect::<Vec<_>>().join("|");
        assert!(texts.iter().any(|(t, _)| t == "Write access"), "{all}");
        assert!(!all.contains("Fixed to write access") && !all.contains("Write: agents"), "{all}");
        assert!(!texts.iter().any(|(t, _)| t == "Off" || t == "Read-only"), "{all}");
        assert!(!texts.iter().any(|(_, c)| *c == warn), "{texts:?}");
        let texts = render_panel(&settings, &child, |_| {});
        assert!(!texts.iter().any(|(t, _)| t.contains("Write: agents")), "{texts:?}");
        assert!(!texts.iter().any(|(_, c)| *c == warn), "{texts:?}");
    }

    #[test]
    fn mcp_panel_keeps_confirm_errors_timeout_lookup_and_create_dialog_copy() {
        let _lang = TestLang::new(i18n::Lang::Zh);
        let warn = theme::warn();
        let mut settings = settings_with_global();
        let mut child = settings.new_instance("keep-warnings".into(), String::new(), |_| true);
        child.mcp = Some(McpMode::Write);
        settings.instances.push(child.clone());

        let confirm = "仅解除本实例的 MCP 注册，不删除实例。";
        let texts = render_panel(&settings, &child, |p| p.confirm_remove = true);
        assert!(texts.iter().any(|(t, c)| t == confirm && *c == warn), "{texts:?}");
        assert!(texts.iter().any(|(t, _)| t == "取消"), "{texts:?}");
        assert!(texts.iter().any(|(t, _)| t == "确认解除注册"), "{texts:?}");

        let failed = |timed_out: bool| RegistrationResult {
            code: crate::integration::RegistrationCode::Failed,
            ok: false,
            changed: false,
            timed_out,
            instance_id: child.id.clone(),
            profile: child.profile_or_default(),
            registration_id: None,
            server_name: None,
            authorization_mode: None,
            message: "插件执行失败".into(),
            log_tail: Vec::new(),
        };
        let texts = render_panel(&settings, &child, |p| p.result = Some(failed(false)));
        assert!(
            texts.iter().any(|(t, c)| t == "插件执行失败" && *c == warn),
            "{texts:?}"
        );
        let timeout_zh = "操作超时。请先核实当前配置，不要重复提交。";
        assert!(!texts.iter().any(|(t, _)| t == timeout_zh), "{texts:?}");

        let texts = render_panel(&settings, &child, |p| p.result = Some(failed(true)));
        assert!(
            texts.iter().any(|(t, c)| t == "插件执行失败" && *c == warn),
            "{texts:?}"
        );
        assert!(
            texts.iter().any(|(t, c)| t == timeout_zh && *c == warn),
            "{texts:?}"
        );

        let lookup = "无法读取注册状态，请重新选择实例。";
        let texts = render_panel(&settings, &child, |p| p.lookup_failed = true);
        assert!(
            texts.iter().any(|(t, c)| t == lookup && *c == warn),
            "{texts:?}"
        );

        // 创建实例对话框保留原允许写入说明（仅 Write 状态）；实例面板不再显示它。
        let create_warn = "允许写入：Agent 可管理实例、打开浏览器并修改启动器设置。";
        let texts = render_create_dialog(&settings, McpMode::Write);
        assert!(
            texts.iter().any(|(t, c)| t == create_warn && *c == warn),
            "创建对话框应保留允许写入说明: {texts:?}"
        );
        let texts = render_create_dialog(&settings, McpMode::Off);
        assert!(
            !texts.iter().any(|(t, _)| t == create_warn),
            "创建对话框关闭时不应显示允许写入说明: {texts:?}"
        );

        // 切到英文：确认、超时、创建对话框说明均正常切换，面板仍无描述行。
        crate::i18n::set(crate::i18n::Lang::En);
        let texts = render_panel(&settings, &child, |p| p.confirm_remove = true);
        let confirm_en = i18n::lookup(
            "仅解除本实例的 MCP 注册，不删除实例。",
        );
        assert!(texts.iter().any(|(t, _)| t == confirm_en), "{texts:?}");
        let texts = render_panel(&settings, &child, |p| p.result = Some(failed(true)));
        let timeout_en = i18n::lookup(
            "操作超时。请先核实当前配置，不要重复提交。",
        );
        assert!(
            texts.iter().any(|(t, c)| t == timeout_en && *c == warn),
            "{texts:?}"
        );
        let texts = render_create_dialog(&settings, McpMode::Write);
        let create_warn_en = i18n::lookup(
            "允许写入：Agent 可管理实例、打开浏览器并修改启动器设置。",
        );
        assert!(
            texts.iter().any(|(t, c)| t == create_warn_en && *c == warn),
            "{texts:?}"
        );
    }

    #[test]
    fn profile_and_home_validation_rules() {
        let mut settings = settings_with_global();
        let child = settings.new_instance("child".into(), String::new(), |_| true);
        assert!(child.profile.starts_with("lc-inst"), "{}", child.profile);
        assert!(child.own_home, "子实例默认使用独立自管 HOME");
        assert_ne!(
            config::normalized_home_key(&child.resolved_home()),
            config::normalized_home_key(&settings.instances[0].resolved_home())
        );
        assert_eq!(child.mcp_mode(), McpMode::Off);
        settings.instances.push(child.clone());
        // 同 HOME 下 Profile 唯一：显式用全局 Profile 或在别的实例已用的名字会被拒绝。
        let global_home = settings.instances[0].resolved_home();
        assert!(settings.validate_profile_for_home(&global_home, "web", Some("other")).is_err());
        settings.instances.push(InstanceConfig {
            id: "inst9".into(),
            name: "custom".into(),
            profile: "custom-p".into(),
            home: "D:/custom-home".into(),
            own_home: false,
            ..Default::default()
        });
        let custom_home = config::normalized_home_path(std::path::Path::new("D:/custom-home"));
        assert!(settings.validate_profile_for_home(&custom_home, "custom-p", Some("x")).is_err());
        // 不同 HOME 可出现同名 Profile（Profile 只在同一 HOME 内唯一）。
        assert!(settings.validate_profile_for_home(&config::instance_home_dir("inst5"), "custom-p", Some("x")).is_ok());
        // 不同实例不得共享 HOME（含全局实例）：规范化后比较，大小写/分隔符变体也算冲突。
        assert!(settings.validate_home_for_instance(&config::dsh_home(), Some("inst5")).is_err());
        assert!(settings.validate_home_for_instance(&custom_home, Some("inst5")).is_err());
        // 非法 Profile 名。
        for bad in ["", "bad/name", "bad name", "..", ".hidden", "a".repeat(60).as_str()] {
            assert!(Settings::validate_profile_name(bad).is_err(), "{bad:?}");
        }
        for good in ["web", "qa-alpha", "inst_2", "profile.1"] {
            assert!(Settings::validate_profile_name(good).is_ok(), "{good}");
        }
    }

    #[test]
    fn editing_name_or_port_preserves_the_binding_but_not_profile_home_or_version() {
        let original = InstanceConfig { id: "inst2".into(), profile: "web".into(), own_home: true, ..Default::default() };
        let mut edited = original.clone();
        edited.name = "renamed".into();
        edited.port = 3102;
        assert!(!binding_changed(&original, &edited));
        for cfg in [
            InstanceConfig { profile: "other".into(), ..edited.clone() },
            InstanceConfig { home: "custom".into(), ..edited.clone() },
            InstanceConfig { own_home: false, ..edited.clone() },
            InstanceConfig { version: "other".into(), ..edited.clone() },
            InstanceConfig { mcp: Some(McpMode::ReadOnly), ..edited.clone() },
            InstanceConfig { id: "inst3".into(), ..edited.clone() },
        ] {
            assert!(binding_changed(&original, &cfg));
        }
    }

    #[test]
    fn registration_translations_cover_ui_and_backend() {
        for source in [
            include_str!("../integration.rs"),
            include_str!("registration.rs"),
            include_str!("maintenance.rs"),
            include_str!("run_log.rs"),
        ] {
            let source = source.split("#[cfg(test)]").next().unwrap();
            for call in source.split("tr!(").chain(source.split("trf!(")) {
                let Some(text) = call.trim_start().strip_prefix('"') else { continue };
                let key = text.split('"').next().unwrap();
                if key.is_empty() {
                    continue;
                }
                let en = i18n::ENTRIES
                    .iter()
                    .find(|(zh, _)| *zh == key)
                    .unwrap_or_else(|| panic!("missing: {key}"))
                    .1;
                assert_eq!(key.matches("{}").count(), en.matches("{}").count(), "{key}");
            }
        }
    }
}
