//! One controller per InstItem. The profile, home and selected version fence every reply.
use super::{btn_secondary, btn_danger, marked_chip, theme, tide::Mark};
use crate::{i18n, tr, trf, settings::{InstanceConfig, Settings}, integration::{self, ConnectionEvidence, MaintenanceState as State, MaintenanceStatus, MaintenanceOptions, MaintenanceCode, MaintenanceJob, MaintenanceResult}};
use std::{sync::mpsc::{self, Receiver}, time::{Instant, Duration}};

enum Task {
    Backend(MaintenanceJob),
    Toggle(Receiver<MaintenanceResult>),
}

#[derive(Default)]
pub(super) struct Maintenance {
    scope: Option<InstanceConfig>,
    english: bool,
    snapshot: Option<Receiver<MaintenanceStatus>>,
    task: Option<Task>,
    status: Option<MaintenanceStatus>,
    pending: bool,
    repeat: bool,
    last_read: Option<Instant>,
    confirm: Option<String>,
    dismissed: Option<String>,
    pub(super) focus: bool,
}

fn valid(cfg: &InstanceConfig, s: &MaintenanceStatus) -> bool {
    cfg.id == s.instance_id && cfg.profile_or_default() == s.profile
}

fn visible_state(state: State, evidence: ConnectionEvidence, running: bool) -> State {
    if state == State::Connected && (!running || evidence != ConnectionEvidence::HostStatus) {
        State::WaitingConnection
    } else { state }
}

fn label(state: State) -> &'static str {
    match state {
        State::Disabled => tr!("未启用"), State::Checking => tr!("正在检测"),
        State::WaitingConnection => tr!("等待连接"), State::Connected => tr!("已连接"),
        State::NeedsRepair => tr!("需要修复"), State::Conflict => tr!("配置冲突"),
        State::WaitingRestart => tr!("等待重启"),
        State::LegacyShared => tr!("遗留共享环境"),
    }
}

impl Maintenance {
    pub(super) fn busy(&self) -> bool { self.task.is_some() }

    pub(super) fn request(&mut self) {
        self.pending = true;
        self.confirm = None;
    }

    pub(super) fn before_start(&mut self, settings: &Settings, cfg: &InstanceConfig, ctx: &egui::Context, registering: bool) {
        if !registering && !self.busy() && self.scope.as_ref().is_some_and(|old| !super::registration::binding_changed(old, cfg))
            && self.status.as_ref().is_some_and(|s| valid(cfg, s) && s.registration_id.is_some() && !s.disabled) {
            self.check(settings, cfg, ctx);
        } else { self.request(); }
    }

    pub(super) fn reset(&mut self) { *self = Self::default(); }

    fn read(&mut self, settings: &Settings, cfg: &InstanceConfig, ctx: &egui::Context) {
        let (tx, rx) = mpsc::channel();
        let snapshot = settings.clone();
        let id = cfg.id.clone();
        let repaint = ctx.clone();
        self.snapshot = Some(rx);
        self.last_read = Some(Instant::now());
        let _ = std::thread::Builder::new().name("mcp-ui-overview".into()).spawn(move || {
            let _ = tx.send(integration::maintenance_status(&snapshot, &id));
            repaint.request_repaint();
        });
    }

    fn check(&mut self, settings: &Settings, cfg: &InstanceConfig, ctx: &egui::Context) {
        let repaint = ctx.clone();
        self.confirm = None;
        self.snapshot = None;
        self.task = Some(Task::Backend(integration::spawn_check_registration(
            settings.clone(), cfg.id.clone(), move || repaint.request_repaint())));
        ctx.request_repaint();
    }

    pub(super) fn tick(&mut self, settings: &Settings, cfg: &InstanceConfig, ctx: &egui::Context,
                       active: bool, running: bool, registering: bool) {
        let changed = self.scope.as_ref().is_some_and(|last| super::registration::binding_changed(last, cfg));
        if changed || self.scope.is_none() || (!self.busy() && self.english != i18n::is_en()) {
            let pending = self.pending || changed;
            self.reset();
            self.scope = Some(cfg.clone());
            self.english = i18n::is_en();
            self.pending = pending;
        }
        if !active { self.confirm = None; }
        if registering { self.snapshot = None; self.status = None; self.confirm = None; return; }
        if let Some(task) = &self.task {
            let result = match task {
                Task::Backend(job) => job.poll(),
                Task::Toggle(rx) => match rx.try_recv() {
                    Ok(result) => Some(result),
                    Err(mpsc::TryRecvError::Empty) => None,
                    Err(_) => { self.task = None; self.status = None; self.last_read = None; return; }
                },
            };
            if let Some(result) = result {
                self.task = None;
                if result.code != MaintenanceCode::Superseded && valid(cfg, &result.status) {
                    self.status = Some(result.status);
                    self.last_read = Some(Instant::now());
                } else { self.status = None; self.last_read = None; }
                self.pending |= self.repeat;
                self.repeat = false;
            } else {
                self.repeat |= self.pending;
                self.pending = false;
                ctx.request_repaint_after(Duration::from_millis(350));
                return;
            }
        }
        if let Some(rx) = &self.snapshot {
            match rx.try_recv() {
                Ok(s) if valid(cfg, &s) => {
                    let initial = self.status.is_none();
                    if initial && (s.state == State::NeedsRepair || s.launcher_version.as_deref().is_some_and(|v| v != env!("CARGO_PKG_VERSION"))) {
                        self.pending = true;
                    }
                    self.status = Some(s);
                    self.snapshot = None;
                }
                Err(mpsc::TryRecvError::Empty) => { ctx.request_repaint_after(Duration::from_millis(350)); return; }
                _ => { self.snapshot = None; }
            }
        }
        if let Some(s) = &self.status {
            if !s.needs_user_action { self.dismissed = None; }
            if std::mem::take(&mut self.pending) && s.registration_id.is_some() && !s.disabled {
                self.check(settings, cfg, ctx);
                return;
            }
        }
        // Refresh only receipt evidence, never replace a full conflict with a local-only verdict.
        let refresh = self.status.as_ref().is_some_and(|s| matches!(s.state,
            State::WaitingConnection | State::Connected | State::Checking) && (running || s.host_running || s.state == State::Checking) && active);
        if refresh || self.status.is_none() {
            if self.last_read.is_none_or(|at| at.elapsed() >= Duration::from_secs(3)) {
                self.read(settings, cfg, ctx);
            }
            ctx.request_repaint_after(Duration::from_secs(3));
        }
    }

    pub(super) fn alert(&self, cfg: &InstanceConfig) -> bool {
        self.status.as_ref().is_some_and(|s| valid(cfg, s) && s.needs_user_action && !self.busy()
            && self.dismissed.as_ref() != Some(&s.message))
    }
    pub(super) fn dismiss(&mut self) { self.dismissed = self.status.as_ref().map(|s| s.message.clone()); }

    /// Return true when manual registration controls must remain inactive.
    pub(super) fn show(&mut self, ui: &mut egui::Ui, settings: &Settings, cfg: &InstanceConfig, editing: bool) -> bool {
        if std::mem::take(&mut self.focus) { ui.scroll_to_cursor(Some(egui::Align::Center)); }
        let Some(s) = self.status.as_ref().filter(|s| valid(cfg, s)) else {
            ui.weak(tr!("正在检测")); return true;
        };
        let state = if self.busy() { State::Checking } else { visible_state(s.state, s.evidence, s.host_running) };
        let (fg, bg) = match state {
            State::Connected => (theme::ok(), theme::ok_soft()),
            State::Checking => (theme::accent(), theme::accent_soft()),
            State::NeedsRepair | State::Conflict | State::WaitingRestart | State::LegacyShared => {
                (theme::warn(), theme::warn_soft())
            }
            _ => (theme::dim(), theme::surface()),
        };
        ui.horizontal_wrapped(|ui| {
            let mark = match state {
                State::Disabled => Mark::Ring, State::Checking => Mark::Arc,
                State::WaitingConnection => Mark::Clock, State::Connected => Mark::Dot,
                State::NeedsRepair => Mark::Diamond, State::Conflict => Mark::Alert,
                State::WaitingRestart => Mark::Clock, State::LegacyShared => Mark::Alert,
            };
            marked_chip(ui, label(state), fg, bg, mark);
            if let Some(mode) = s.authorization_mode {
                if mode.is_write() { ui.colored_label(theme::warn(), tr!("允许写入")); }
                else { ui.colored_label(theme::dim(), tr!("只读")); }
            }
        });
        if state == State::Checking { return true; }
        if state == State::LegacyShared {
            // 完整说明只显示一次：优先使用状态里的文案，缺失时回退到标准文案。
            if s.message.trim().is_empty() {
                ui.colored_label(
                    fg,
                    tr!("与其它实例共用 HOME 或 Profile，请改为独立环境后再注册。"),
                );
            } else {
                ui.colored_label(fg, &s.message);
            }
            return true;
        }
        if state == State::WaitingRestart {
            ui.colored_label(fg, &s.message);
            return true;
        }
        if state == State::Conflict || state == State::NeedsRepair || s.disabled {
            ui.colored_label(fg, &s.message);
            if let Some(next) = &s.next_step { ui.weak(next); }
        } else if state == State::WaitingConnection {
            ui.weak(tr!("在目标宿主调用只读 status 完成验证。"));
        }
        let Some(id) = s.registration_id.clone() else { return state == State::Conflict; };
        if s.disabled || editing { return editing; }
        let mut enabled = s.auto_maintenance;
        let mut check = false;
        let mut repair = false;
        let mut toggle = false;
        ui.horizontal_wrapped(|ui| {
            toggle = ui.add_enabled(enabled || state != State::Conflict, egui::Checkbox::new(&mut enabled, tr!("自动维护")))
                .on_hover_text(tr!("仅在旧程序不存在且归属明确时自动修复路径。")) .changed();
            check = btn_secondary(ui, tr!("检查连接")).clicked();
            if s.can_repair && state == State::NeedsRepair && btn_secondary(ui, tr!("修复注册…")).clicked() {
                self.confirm = Some(id.clone());
            }
        });
        if self.confirm.as_ref() == Some(&id) && s.can_repair && state == State::NeedsRepair {
            ui.colored_label(theme::warn(), trf!("将登记的启动器路径切换为当前程序（{} → {}），保留现有权限。确认切换？",
                s.launcher_version.as_deref().unwrap_or(tr!("未知")), env!("CARGO_PKG_VERSION")));
            if let Ok(path) = std::env::current_exe() { ui.label(egui::RichText::new(path.display().to_string()).monospace()); }
            ui.horizontal_wrapped(|ui| {
                if btn_secondary(ui, tr!("取消")).clicked() { self.confirm = None; }
                repair = btn_danger(ui, tr!("确认使用当前程序")).clicked();
            });
        }
        let ctx = ui.ctx().clone();
        if toggle || repair {
            self.confirm = None;
            self.snapshot = None;
            let snapshot = settings.clone();
            let key = cfg.id.clone();
            let repaint = ctx.clone();
            if toggle {
                let (tx, rx) = mpsc::channel();
                self.task = Some(Task::Toggle(rx));
                let _ = std::thread::Builder::new().name("mcp-ui-toggle".into()).spawn(move || {
                    let _ = tx.send(integration::set_auto_maintenance(&snapshot, &key, enabled));
                    repaint.request_repaint();
                });
            } else {
                self.task = Some(Task::Backend(integration::spawn_repair_registration(snapshot, key,
                    MaintenanceOptions::default().user_confirmed_program_switch(), move || repaint.request_repaint())));
            }
            ctx.request_repaint();
        } else if check { self.check(settings, cfg, &ctx); }
        self.busy() || self.confirm.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_current_host_receipt_is_connected() {
        for proof in [ConnectionEvidence::None, ConnectionEvidence::DirectProbe, ConnectionEvidence::Handshake, ConnectionEvidence::StaleReceipt] {
            assert_eq!(visible_state(State::Connected, proof, true), State::WaitingConnection);
        }
        assert_eq!(visible_state(State::Connected, ConnectionEvidence::HostStatus, false), State::WaitingConnection);
        assert_eq!(visible_state(State::Connected, ConnectionEvidence::HostStatus, true), State::Connected);
    }
}
