//! Per-instance timeline. DSH output is an append-only byte stream: keep only this run.
use super::{theme, tide, Level, FS_AUX};
use crate::{integration, instances::Phase, settings::{InstanceConfig, Settings}, tr, trf};
use std::{io::{Read, Seek, SeekFrom}, time::{Duration, Instant, SystemTime, UNIX_EPOCH}};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Source { Service, Launcher, Mcp }
impl Source {
    fn name(self) -> &'static str {
        match self { Self::Service => tr!("DSH 服务"), Self::Launcher => tr!("启动器"), Self::Mcp => tr!("MCP 集成") }
    }
}
fn level(level: Level) -> (&'static str, egui::Color32) {
    match level {
        Level::Info => (tr!("普通"), theme::dim()), Level::Progress => (tr!("进行中"), theme::accent()),
        Level::Success => (tr!("成功"), theme::ok()), Level::Warning => (tr!("警告"), theme::warn()),
        Level::Error => (tr!("失败"), theme::err()),
    }
}
fn now() -> u64 { SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() }
fn safe(text: &str) -> String {
    let lower = text.to_ascii_lowercase();
    if ["token", "password", "passwd", "secret", "authorization", "bearer", "cookie", "api_key", "apikey", "api-key", "private key", "access_key", "credential", "session=", "https://", "http://", "\\", "/", "密钥", "密码", "令牌", "凭据", "sk-"].iter().any(|part| lower.contains(part)) {
        return tr!("已隐藏敏感日志行").to_owned();
    }
    let mut out: String = text.chars().filter(|c| !c.is_control()).take(420).collect();
    if text.chars().nth(420).is_some() { out.push('…'); }
    out
}
#[derive(Clone)]
struct Row { at: u64, source: Source, level: Level, text: String }

#[derive(Default)]
pub(super) struct RunLog {
    profile: Option<String>,
    phase: Option<Phase>,
    cursor: Option<u64>,
    filter: Option<Source>,
    rows: Vec<Row>,
    events: Vec<Row>,
    refresh: Option<Instant>,
}
impl RunLog {
    fn bind(&mut self, cfg: &InstanceConfig) {
        let profile = cfg.profile_or_default();
        if self.profile.as_ref() != Some(&profile) {
            *self = Self { profile: Some(profile), ..Default::default() };
        }
    }
    fn push(&mut self, source: Source, level: Level, text: &str, at: u64) {
        let text = safe(text);
        if text.is_empty() || self.rows.iter().rev().take(32).any(|r|
            r.source == source && r.level == level && r.text == text && at.abs_diff(r.at) < 5) { return; }
        if self.rows.len() >= 400 { self.rows.remove(0); }
        self.rows.push(Row { at, source, level, text });
    }
    pub(super) fn launcher(&mut self, cfg: &InstanceConfig, level: Level, text: &str) {
        self.bind(cfg);
        for line in text.lines().rev().take(12).collect::<Vec<_>>().into_iter().rev() {
            self.push(Source::Launcher, level, line, now());
        }
    }
    pub(super) fn started(&mut self, cfg: &InstanceConfig, offset: u64) {
        self.bind(cfg);
        self.cursor = Some(offset);
        self.refresh = None;
    }
    pub(super) fn observe(&mut self, cfg: &InstanceConfig, phase: &Phase) {
        self.bind(cfg);
        if self.phase.as_ref() == Some(phase) { return; }
        match phase {
            Phase::Running => self.launcher(cfg, Level::Success, tr!("实例已就绪")),
            Phase::Starting => self.launcher(cfg, Level::Progress, tr!("正在启动实例")),
            Phase::Failed(msg) => self.launcher(cfg, Level::Error, msg),
            Phase::Stopped if self.phase.is_some() => self.launcher(cfg, Level::Info, tr!("实例已停止")),
            _ => (),
        }
        self.phase = Some(phase.clone());
    }
    fn service(&mut self, cfg: &InstanceConfig) -> std::io::Result<()> {
        let Some(cursor) = self.cursor else { return Ok(()) };
        let mut file = std::fs::File::open(cfg.log_path())?;
        let len = file.metadata()?.len();
        if len <= cursor { return Ok(()); }
        let start = cursor.max(len.saturating_sub(65536));
        file.seek(SeekFrom::Start(start))?;
        let mut bytes = Vec::new();
        file.take(len - start).read_to_end(&mut bytes)?;
        let Some(end) = bytes.iter().rposition(|b| *b == b'\n') else { return Ok(()) };
        self.cursor = Some(start + end as u64 + 1);
        for line in String::from_utf8_lossy(&bytes[..=end]).lines().skip(usize::from(start != cursor)) {
            let lower = line.to_ascii_lowercase();
            let lvl = if lower.contains("error") || lower.contains("failed") { Level::Error }
                else if lower.contains("warn") { Level::Warning } else { Level::Info };
            let at = line.strip_prefix('[').and_then(|r| r.split_once(']')).and_then(|(n, _)| n.parse::<u64>().ok())
                .filter(|n| (1_000_000_000..10_000_000_000).contains(n)).unwrap_or_else(now);
            self.push(Source::Service, lvl, line, at);
        }
        Ok(())
    }
    fn timeline(&self) -> Vec<&Row> {
        let mut rows: Vec<_> = self.rows.iter().chain(&self.events).filter(|r| self.filter.is_none_or(|s| s == r.source)).collect();
        rows.sort_by_key(|r| r.at);
        rows
    }
    pub(super) fn show(&mut self, ui: &mut egui::Ui, settings: &Settings, cfg: &InstanceConfig) {
        self.bind(cfg);
        if self.refresh.is_none_or(|at| at.elapsed() >= Duration::from_secs(2)) {
            self.refresh = Some(Instant::now());
            let _ = self.service(cfg);
            self.events = integration::maintenance_events(settings, &cfg.id, 160).into_iter()
                .filter(|e| e.instance_id == cfg.id && e.profile == cfg.profile_or_default())
                .map(|e| {
                    let mut text = format!("{} · {}", safe(&e.outcome), safe(&e.message));
                    if let Some(next) = e.next_step { text.push_str(&trf!(" · 下一步：{}", safe(&next))); }
                    Row { at: e.at, source: Source::Mcp, level: e.level, text }
                }).collect();
        }
        ui.ctx().request_repaint_after(Duration::from_secs(2));
        ui.horizontal_wrapped(|ui| {
            if tide::chip(ui, tr!("全部"), self.filter.is_none()).clicked() {
                self.filter = None;
            }
            for source in [Source::Service, Source::Launcher, Source::Mcp] {
                if tide::chip(ui, source.name(), self.filter == Some(source)).clicked() {
                    self.filter = Some(source);
                }
            }
        });
        let rows = self.timeline();
        if rows.is_empty() { ui.weak(tr!("暂无输出")); return; }
        ui.weak(tr!("UTC · 无时间戳的服务日志显示读取时间"));
        egui::ScrollArea::vertical().id_salt(("run-log", &cfg.id, &cfg.profile)).max_height(280.0)
            .auto_shrink([false, false]).stick_to_bottom(true).show(ui, |ui| {
                for row in rows {
                    let (name, color) = level(row.level);
                    let t = row.at % 86400;
                    let mut line = egui::text::LayoutJob::default();
                    let format = |color| egui::TextFormat {
                        font_id: egui::FontId::proportional(FS_AUX), color, ..Default::default()
                    };
                    line.append(&format!("{:02}:{:02}:{:02}  [{}] ", t / 3600, (t / 60) % 60, t % 60, row.source.name()), 0.0, format(theme::dim()));
                    line.append(&format!("[{name}] "), 0.0, format(color));
                    line.append(&row.text, 0.0, format(theme::text()));
                    ui.add(egui::Label::new(line).wrap().selectable(true));
                }
            });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn timeline_orders_filters_deduplicates_and_bounds_logs() {
        let mut log = RunLog::default();
        log.push(Source::Service, Level::Info, "service", 30);
        log.push(Source::Service, Level::Info, "service", 31);
        log.push(Source::Launcher, Level::Progress, "starting", 10);
        log.events.push(Row { at: 20, source: Source::Mcp, level: Level::Success, text: "ok".into() });
        assert_eq!(log.timeline().iter().map(|r| r.at).collect::<Vec<_>>(), [10,20,30]);
        for source in [Source::Service, Source::Launcher, Source::Mcp] {
            log.filter = Some(source);
            assert_eq!(log.timeline().len(), 1);
            assert_eq!(log.timeline()[0].source, source);
        }
        assert!(!safe("Authorization: Bearer EXAMPLE").contains("EXAMPLE"));
        assert!(!safe("http://localhost/?token=EXAMPLE").contains("EXAMPLE"));
        assert!(safe(&"汉".repeat(500)).chars().count() <= 421);
        log.bind(&InstanceConfig { profile: "other".into(), ..Default::default() });
        assert!(log.timeline().is_empty());
    }
}
