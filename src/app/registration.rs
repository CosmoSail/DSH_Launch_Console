//! Manual MCP registration, embedded in the instance configuration.
use super::{btn_danger, btn_secondary, theme, FS_AUX, FS_BODY};
use crate::integration::{self, RegisterOptions, RegistrationJob, RegistrationResult, RegistrationState, RegistrationStatus};
use crate::settings::{InstanceConfig, Settings};
use crate::{i18n, tr, trf};
use crate::integration::{IntentState, RegistrationIntentStatus};
use std::sync::mpsc::{self, Receiver};
use std::time::Duration;

pub(super) struct CreateDialog {
    pub(super) version: String,
    profile: String,
    opt_in: bool,
}

impl CreateDialog {
    pub(super) fn new(settings: &Settings) -> Self {
        Self { version: settings.recommended_version(), profile: settings.profile.clone(), opt_in: false }
    }

    fn supported(&self) -> bool {
        cfg!(windows) && (self.version.is_empty() || self.version == integration::VERIFIED_DSH_VERSION)
            && (self.profile.trim().is_empty() || self.profile.trim() == integration::VERIFIED_PROFILE)
    }

    pub(super) fn opt_in_for(&self, cfg: &InstanceConfig) -> bool {
        self.opt_in && self.supported() && self.profile == cfg.profile && self.version == cfg.version
            && cfg.own_home && cfg.home.is_empty() && !cfg.is_global()
    }

    pub(super) fn show(&mut self, ctx: &egui::Context, settings: &Settings) -> Option<bool> {
        if self.profile != settings.profile {
            self.profile = settings.profile.clone();
            self.opt_in = false;
        }
        let mut choice = None;
        let modal = egui::Modal::new(egui::Id::new("create-independent-instance")).show(ctx, |ui| {
            ui.set_width(396.0);
            ui.heading(tr!("新建独立实例"));
            let profile = if self.profile.trim().is_empty() { crate::config::DEFAULT_PROFILE } else { self.profile.trim() };
            let version = if self.version.is_empty() { tr!("使用全局安装") } else { &self.version };
            ui.label(format!("Profile: {profile}  ·  DSH: {version}"));
            ui.separator();
            let supported = self.supported();
            ui.add_enabled(supported, egui::Checkbox::new(&mut self.opt_in, tr!("为此实例自动注册只读 MCP")));
            ui.weak(if supported {
                tr!("仅在安装完成或启动前尝试一次。不会授予写权限，注册失败不影响创建或启动。")
            } else {
                tr!("仅支持 Windows、web Profile 和 DSH 0.3.0-rc.2。仍可正常创建实例。")
            });
            ui.add_space(8.0);
            ui.horizontal_wrapped(|ui| {
                if super::btn_primary(ui, tr!("创建实例")).clicked() { choice = Some(true); }
                if btn_secondary(ui, tr!("取消")).clicked() { choice = Some(false); }
            });
        });
        if modal.should_close() { Some(false) } else { choice }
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
    own_home: bool,
    version: String,
}
impl From<&InstanceConfig> for Target {
    fn from(cfg: &InstanceConfig) -> Self {
        Self { id: cfg.id.clone(), profile: cfg.profile_or_default(), home: cfg.home.clone(), own_home: cfg.own_home, version: cfg.version.clone() }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Action { ReadOnly, Write, Remove }

// Some plugin failure paths wrap a translated reason with format! rather than trf!.
// Translate only those known wrappers, preserving the backend's sanitized detail.
fn result_text(message: &str) -> String {
    if i18n::is_en() {
        for &(zh, en) in i18n::ENTRIES {
            if let Some((prefix, suffix)) = zh.split_once("{}") {
                if suffix.contains("{}") || !(zh.contains("注册") || zh.contains("Bundle")) { continue; }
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
    confirm: Option<Action>,
    job: Option<(Target, Action, RegistrationJob)>,
    result: Option<RegistrationResult>,
    intent: Option<RegistrationIntentStatus>,
    notice: Option<String>,
}

impl RegistrationUi {
    pub(super) fn created(&mut self, settings: &Settings, cfg: &InstanceConfig, opt_in: bool, ctx: &egui::Context) {
        let ctx = ctx.clone();
        let outcome = integration::on_instance_created(settings, &cfg.id, opt_in, move || ctx.request_repaint());
        self.target = Some(Target::from(cfg));
        self.english = i18n::is_en();
        if opt_in && !outcome.status.bound { self.notice = Some(outcome.status.message.clone()); }
        self.intent = Some(outcome.status);
    }

    pub(super) fn changed(&mut self, settings: &Settings, cfg: &InstanceConfig) {
        let status = integration::on_instance_config_changed(settings, &cfg.id);
        self.invalidate();
        self.result = None;
        self.target = Some(Target::from(cfg));
        self.notice = (!status.bound && status.message != tr!("未绑定自动注册意向（默认关闭）"))
            .then(|| status.message.clone());
        self.intent = Some(status);
    }

    pub(super) fn trigger(&mut self, settings: &Settings, cfg: &InstanceConfig, ctx: &egui::Context) {
        if cfg.is_global() || self.busy() { return; }
        let ctx = ctx.clone();
        let outcome = integration::trigger_pending_registration(settings, &cfg.id, move || ctx.request_repaint());
        self.intent = Some(outcome.status);
        if let Some(job) = outcome.job {
            self.invalidate();
            self.result = None;
            self.notice = None;
            self.job = Some((Target::from(cfg), Action::ReadOnly, job));
        }
    }

    pub(super) fn busy(&self) -> bool { self.job.is_some() }

    fn invalidate(&mut self) {
        self.status = None;
        self.loading = None;
        self.lookup_failed = false;
        self.confirm = None;
    }

    pub(super) fn poll(&mut self, ctx: &egui::Context, cfg: &InstanceConfig, active: bool) {
        let target = Target::from(cfg);
        if self.target.as_ref() != Some(&target) || self.english != i18n::is_en() {
            self.invalidate();
            self.target = Some(target.clone());
            self.english = i18n::is_en();
            self.result = None;
            self.intent = None;
            self.notice = None;
        }
        if !active { self.invalidate(); }
        if let Some((bound, _, job)) = &self.job {
            if let Some(mut result) = job.poll() {
                if *bound == target && (result.instance_id.is_empty() ||
                    (result.instance_id == target.id && result.profile == target.profile)) {
                    result.message = result_text(&result.message);
                    self.result = Some(result);
                }
                self.job = None;
                self.intent = None;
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
                _ => { self.loading = None; self.lookup_failed = true; }
            }
        }
    }

    pub(super) fn show(&mut self, ui: &mut egui::Ui, settings: &Settings, cfg: &InstanceConfig, editing: bool, maintenance: &mut super::maintenance::Maintenance) {
        let target = Target::from(cfg);
        ui.horizontal_wrapped(|ui| {
            ui.label(egui::RichText::new(tr!("MCP 注册")).size(FS_BODY).strong());
            ui.label(egui::RichText::new(format!("{} · Profile: {}", target.id, target.profile)).size(FS_AUX).color(theme::dim()));
        });
        if let Some((bound, action, _)) = &self.job {
            ui.horizontal_wrapped(|ui| {
                ui.spinner();
                ui.label(if bound != &target { tr!("正在完成原配置的操作…") } else if *action == Action::Remove { tr!("正在解除注册…") } else { tr!("正在注册…") });
            });
            return;
        }
        if editing || self.target.as_ref() != Some(&target) || settings.find_instance(&target.id).map(Target::from).as_ref() != Some(&target) {
            self.invalidate();
            ui.weak(tr!("请等待实例配置更新完成。"));
            return;
        }
        if self.intent.is_none() && !cfg.is_global() {
            self.intent = Some(integration::intent_status(settings, &cfg.id));
        }
        if let Some(message) = &self.notice { ui.label(message); }
        if let Some(intent) = &self.intent {
            match intent.state {
                Some(IntentState::Pending) => {
                    ui.label(tr!("等待安装/环境可用后自动注册只读 MCP（仅尝试一次）"));
                    if btn_secondary(ui, tr!("取消自动注册")).clicked() {
                        let revoked = integration::revoke_create_intent(settings, &cfg.id);
                        self.notice = Some(revoked.message);
                        self.intent = None;
                        self.confirm = None;
                        ui.ctx().request_repaint();
                        return;
                    }
                }
                Some(IntentState::InFlight) => { ui.label(tr!("只读 MCP 自动注册任务进行中")); return; }
                Some(IntentState::Done) if self.result.is_none() => {
                    if let Some(last) = &intent.last_result {
                        if !last.ok { ui.colored_label(theme::warn(), trf!("自动注册未完成，不会自动重试：{}", result_text(&last.message))); }
                    }
                }
                _ => (),
            }
        }
        if maintenance.show(ui, settings, cfg, editing) { self.confirm = None; return; }
        if let Some(result) = self.result.as_ref().filter(|result| !result.ok) {
            ui.colored_label(if result.ok { theme::ok() } else { theme::warn() }, &result.message);
            if result.timed_out { ui.colored_label(theme::warn(), tr!("操作超时。请先核实当前配置，不要重复提交。")); }
        }
        let Some(status) = &self.status else {
            if self.lookup_failed {
                ui.colored_label(theme::warn(), tr!("无法读取注册状态，请重新选择实例。"));
            } else {
                ui.weak(tr!("正在读取注册状态…"));
                if self.loading.is_none() {
                    let (tx, rx) = mpsc::channel();
                    self.loading = Some(rx);
                    let snapshot = settings.clone();
                    let ctx = ui.ctx().clone();
                    let _ = std::thread::Builder::new().name("mcp-ui-status".into()).spawn(move || {
                        let _ = tx.send(integration::status(&snapshot, &target.id));
                        ctx.request_repaint();
                    });
                    ui.ctx().request_repaint_after(Duration::from_millis(500));
                }
            }
            return;
        };
        use RegistrationState::*;
        if matches!(status.state, Blocked | Conflict) {
            if status.state == Blocked { ui.colored_label(theme::dim(), &status.message); }
            if status.state == Blocked || status.registration_id.is_none() { return; }
        }
        let mut run = None;
        if let Some(action) = self.confirm {
            let (prompt, button) = if action == Action::Write {
                (tr!("允许此 Profile 的 Agent 创建、启停和删除实例、打开浏览器及修改启动器设置。仅授权可信的 Agent。"), tr!("授权写入并注册"))
            } else {
                (tr!("仅解除此实例当前 Profile 的受管注册，不删除实例。"), tr!("确认解除注册"))
            };
            ui.colored_label(theme::warn(), prompt);
            ui.horizontal_wrapped(|ui| {
                if btn_secondary(ui, tr!("取消")).clicked() { self.confirm = None; }
                if btn_danger(ui, button).clicked() { run = Some(action); }
            });
        } else if status.state == NotRegistered {
            ui.horizontal_wrapped(|ui| {
                if btn_secondary(ui, tr!("注册（只读）")).clicked() { run = Some(Action::ReadOnly); }
                if btn_secondary(ui, tr!("允许写入…")).clicked() { self.confirm = Some(Action::Write); }
            });
        } else if btn_secondary(ui, tr!("解除注册…")).clicked() {
            self.confirm = Some(Action::Remove);
        }
        if let Some(action) = run {
            let ctx = ui.ctx().clone();
            let notify = move || ctx.request_repaint();
            let job = match action {
                Action::Remove => integration::spawn_unregister(settings.clone(), target.id.clone(), notify),
                Action::ReadOnly => integration::spawn_register(settings.clone(), target.id.clone(), RegisterOptions::read_only(), notify),
                Action::Write => integration::spawn_register(settings.clone(), target.id.clone(), RegisterOptions::with_write(), notify),
            };
            self.invalidate();
            self.result = None;
            self.job = Some((target, action, job));
            ui.ctx().request_repaint();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn creation_opt_in_resets_and_is_limited_to_a_matching_independent_instance() {
        let settings = Settings { profile: "web".into(), ..Default::default() };
        let mut draft = CreateDialog::new(&settings);
        assert!(!draft.opt_in);
        draft.version = integration::VERIFIED_DSH_VERSION.into();
        let mut cfg = InstanceConfig { id: "inst2".into(), own_home: true,
            profile: "web".into(), version: draft.version.clone(), ..Default::default() };
        assert!(!draft.opt_in_for(&cfg));
        draft.opt_in = true;
        assert_eq!(draft.opt_in_for(&cfg), cfg!(windows));
        assert!(!CreateDialog::new(&settings).opt_in);
        cfg.profile = "other".into();
        assert!(!draft.opt_in_for(&cfg));
        cfg.profile = "web".into();
        cfg.home = "custom".into();
        assert!(!draft.opt_in_for(&cfg));
        cfg.home.clear();
        cfg.own_home = false;
        assert!(!draft.opt_in_for(&cfg));
        cfg.own_home = true;
        cfg.version = "unsupported".into();
        assert!(!draft.opt_in_for(&cfg));
        draft.version = cfg.version.clone();
        assert!(!draft.opt_in_for(&cfg));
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
            InstanceConfig { id: "inst3".into(), ..edited.clone() },
        ] { assert!(binding_changed(&original, &cfg)); }
    }

    #[test]
    fn write_confirmation_is_scoped_to_the_visible_target() {
        let ctx = egui::Context::default();
        let mut state = RegistrationUi::default();
        let mut cfg = InstanceConfig { id: "inst2".into(), profile: "web".into(), own_home: true, ..Default::default() };
        state.poll(&ctx, &cfg, true);
        assert_eq!(state.confirm, None);
        assert!(!state.busy());
        for change in ["profile", "home", "id", "version", "inactive"] {
            state.confirm = Some(Action::Write);
            match change {
                "profile" => cfg.profile = "other".into(),
                "home" => cfg.own_home = false,
                "id" => cfg.id = "inst3".into(),
                "version" => cfg.version = "other".into(),
                _ => (),
            }
            state.poll(&ctx, &cfg, change != "inactive");
            assert_eq!(state.confirm, None, "{change}");
            assert!(!state.busy());
        }
    }

    #[test]
    fn registration_translations_cover_ui_and_backend() {
        for source in [include_str!("../integration.rs"), include_str!("registration.rs"), include_str!("maintenance.rs"), include_str!("run_log.rs")] {
            let source = source.split("#[cfg(test)]").next().unwrap();
            for call in source.split("tr!(").chain(source.split("trf!(")) {
                let Some(text) = call.trim_start().strip_prefix('"') else { continue };
                let key = text.split('"').next().unwrap();
                if key.is_empty() { continue; }
                let en = i18n::ENTRIES.iter().find(|(zh, _)| *zh == key).unwrap_or_else(|| panic!("missing: {key}" )).1;
                assert_eq!(key.matches("{}").count(), en.matches("{}").count(), "{key}");
            }
        }
    }
}
