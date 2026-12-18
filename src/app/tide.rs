//! 潮线（Tide）公共绘制件：只画在既有控件的原位与原框内，
//! 不新增 widget、行分配或 pointer target。
use super::{theme, BTN_H, FS_BODY};
use egui::{Color32, Painter, Pos2, Response, Stroke, StrokeKind, Ui, vec2};

pub(super) fn style(v: &mut egui::Visuals) {
    v.extreme_bg_color = theme::surface();
    v.faint_bg_color = theme::surface();
    v.hyperlink_color = theme::accent();
    v.selection.bg_fill = theme::accent_soft();
    v.selection.stroke = Stroke::new(1.0, theme::accent());
    let w = &mut v.widgets;
    w.noninteractive.fg_stroke.color = theme::text();
    w.noninteractive.bg_stroke.color = theme::border();
    w.noninteractive.bg_fill = theme::card();
    w.noninteractive.weak_bg_fill = theme::card();
    for (widget, fill, edge) in [
        (&mut w.inactive, theme::surface(), theme::control_border()),
        (&mut w.hovered, theme::surface_hover(), theme::accent()),
        (&mut w.active, theme::accent_soft(), theme::accent()),
        (&mut w.open, theme::surface(), theme::accent()),
    ] {
        widget.corner_radius = egui::CornerRadius::same(6);
        widget.bg_fill = fill;
        widget.weak_bg_fill = fill;
        widget.bg_stroke.color = edge;
        widget.fg_stroke.color = theme::text();
    }
}

pub(super) fn outline(ui: &Ui, response: &Response, color: Color32) {
    ui.painter().rect_stroke(response.rect, 8.0, Stroke::new(1.0, color), StrokeKind::Inside);
}

pub(super) fn focus(ui: &Ui, response: &Response) {
    if response.has_focus() {
        ui.painter().rect_stroke(response.rect.expand(3.0), 10.0,
            Stroke::new(2.0, theme::accent()), StrokeKind::Inside);
    }
}

pub(super) fn feedback(ui: &Ui, response: &Response) {
    if !response.enabled() { return; }
    let down = response.is_pointer_button_down_on();
    let hover = ui.ctx().animate_bool_with_time(response.id.with("tide-hover"), response.hovered(), 0.09);
    let press = ui.ctx().animate_bool_with_time(response.id.with("tide-press"), down, if down { 0.05 } else { 0.10 });
    let alpha = (9.0 * hover + 15.0 * press).round() as u8;
    if alpha > 0 {
        ui.painter().rect_filled(response.rect.shrink(1.0), 7.0, Color32::from_black_alpha(alpha));
    }
    focus(ui, response);
}

// 一个原生按钮，背景只画在标签后面，不增加任何布局节点。
fn bubble(ui: &mut Ui, label: &str, selected: bool, min_size: egui::Vec2) -> Response {
    let background = ui.painter().add(egui::Shape::Noop);
    let response = ui.add(egui::Button::new(
        egui::RichText::new(label).size(FS_BODY).color(if selected { theme::accent() } else { theme::dim() }),
    ).fill(Color32::TRANSPARENT).stroke(Stroke::NONE).corner_radius(8.0)
        .min_size(min_size));
    let down = response.is_pointer_button_down_on();
    let hover = ui.ctx().animate_bool_with_time(response.id.with("segment-hover"), response.hovered(), 0.09);
    let press = ui.ctx().animate_bool_with_time(response.id.with("segment-press"), down, if down { 0.05 } else { 0.10 });
    let base = if selected {
        theme::accent_soft().lerp_to_gamma(theme::accent(), 0.04 * hover + 0.06 * press)
    } else {
        theme::card().lerp_to_gamma(theme::surface_hover(), hover)
            .lerp_to_gamma(theme::control_border(), 0.16 * press)
    };
    let border = if selected { Stroke::new(1.0, theme::accent()) } else { Stroke::NONE };
    ui.painter().set(background, egui::Shape::Rect(egui::epaint::RectShape::new(
        response.rect, 8.0, base, border, StrokeKind::Inside,
    )));
    // 内缩的独立焦点环：不影响间距、按钮或命中区。
    if response.has_focus() {
        ui.painter().rect_stroke(response.rect.expand(2.5), 10.0,
            Stroke::new(1.5, theme::accent()), StrokeKind::Inside);
    }
    response
}

pub(super) fn segment(ui: &mut Ui, label: &str, selected: bool) -> Response {
    bubble(ui, label, selected, vec2(84.0, BTN_H))
}

/// 紧凑气泡（运行日志筛选等）：与分段切换同源的颜色/悬停/按下/焦点，
/// 高度 28、水平内边距 10；不新增布局节点。
pub(super) fn chip(ui: &mut Ui, label: &str, selected: bool) -> Response {
    ui.scope(|ui| {
        ui.spacing_mut().button_padding = vec2(10.0, 4.0);
        ui.spacing_mut().interact_size.y = 28.0;
        bubble(ui, label, selected, vec2(0.0, 28.0))
    })
    .inner
}

pub(super) enum Glyph { Play, Open, Stop, Copy }

pub(super) fn action(ui: &Ui, response: &Response, label: &str, glyph: Glyph, color: Color32) {
    feedback(ui, response);
    let p = ui.painter();
    let width = p.layout_no_wrap(label.to_owned(), egui::FontId::proportional(FS_BODY), color).size().x;
    let free = (response.rect.width() - width) / 2.0;
    // 文字保持居中；原有边距太窄时不画装饰图标。
    if free < 26.0 { return; }
    let c = response.rect.center() - vec2(width / 2.0 + 14.0, 0.0);
    let at = |x, y| c + vec2(x, y);
    let line = Stroke::new(1.5, color);
    match glyph {
        Glyph::Play => { p.add(egui::Shape::convex_polygon(vec![at(-4.,-6.),at(5.,0.),at(-4.,6.)],color,Stroke::NONE)); }
        Glyph::Open => {
            p.add(egui::Shape::line(vec![at(-1.,-5.),at(-6.,-5.),at(-6.,6.),at(5.,6.),at(5.,1.)],line));
            p.line_segment([at(-1.,1.), at(6.,-6.)], line);
            p.add(egui::Shape::line(vec![at(0.,-6.),at(6.,-6.),at(6.,0.)],line));
        }
        Glyph::Stop => { p.rect_filled(egui::Rect::from_center_size(c,vec2(10.,10.)),2.,color); }
        Glyph::Copy => {
            p.rect_stroke(egui::Rect::from_min_max(at(-3.,-3.),at(6.,6.)),1.5,line,StrokeKind::Inside);
            p.add(egui::Shape::line(vec![at(-6.,3.),at(-6.,-6.),at(3.,-6.)],line));
        }
    }
}

pub(super) fn delete_entry(ui: &mut Ui, text: &str) -> Response {
    let button = egui::Button::new(egui::RichText::new(text).size(FS_BODY).color(theme::err()))
        .fill(theme::err_soft()).stroke(Stroke::NONE).corner_radius(8.0).min_size(vec2(0.0, BTN_H));
    let response = ui.add(button);
    outline(ui, &response, theme::err());
    feedback(ui, &response);
    response
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Mark { Ring, Arc, Clock, Dot, Diamond, Alert }

pub(super) fn phase_mark(color: Color32) -> Mark {
    if color == theme::dim() { Mark::Ring }
    else if color == theme::err() { Mark::Alert }
    else if color == theme::warn() { Mark::Arc }
    else { Mark::Dot }
}

pub(super) fn mark(p: &Painter, c: Pos2, r: f32, color: Color32, kind: Mark) {
    let line = Stroke::new(1.25, color);
    let at = |x: f32, y: f32| c + vec2(x * r, y * r);
    match kind {
        Mark::Dot => { p.circle_filled(c, r, color); }
        Mark::Ring | Mark::Clock => {
            p.circle_stroke(c, r - 0.5, line);
            if kind == Mark::Clock { p.add(egui::Shape::line(vec![at(0.,-0.55),c,at(0.46,0.18)],Stroke::new(1.,color))); }
        }
        Mark::Arc => {
            let points = (0..=12).map(|n| {
                let angle = n as f32 * std::f32::consts::PI / 8.;
                at(0.82 * angle.cos(), 0.82 * angle.sin())
            }).collect();
            p.add(egui::Shape::line(points, Stroke::new(1.5, color)));
        }
        Mark::Diamond => { p.add(egui::Shape::convex_polygon(vec![at(0.,-1.),at(1.,0.),at(0.,1.),at(-1.,0.)], color, Stroke::NONE)); }
        Mark::Alert => {
            p.line_segment([at(0.,-0.95),at(0.,0.23)],Stroke::new(1.9,color));
            p.circle_filled(at(0.,0.86),1.,color);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn segment_preserves_baseline_hit_rect_and_keyboard_focus() {
        // 仅在内存里的 egui 中运行：不建 eframe、原生窗口、渲染器或桌面输入。
        let measure = |candidate: bool, selected: bool, label: &str| {
            let ctx = egui::Context::default();
            super::super::apply_theme(&ctx);
            let mut rects: Vec<(egui::Rect, egui::Rect, bool, bool, bool, bool)> = Vec::new();
            for frame in 0..4 {
                let mut input = egui::RawInput::default();
                if frame > 0 {
                    let pos = rects[0].0.center();
                    input.events.push(egui::Event::PointerMoved(pos));
                    if frame >= 2 {
                        input.events.push(egui::Event::PointerButton { pos, button: egui::PointerButton::Primary,
                            pressed: frame == 2, modifiers: egui::Modifiers::NONE });
                    }
                }
                let mut output = ctx.run_ui(input, |ui| {
                    let response = if candidate { segment(ui, label, selected) } else {
                        ui.add(egui::Button::new(egui::RichText::new(label).size(FS_BODY))
                            .fill(if selected { theme::accent_soft() } else { Color32::TRANSPARENT })
                            .stroke(Stroke::NONE).corner_radius(8.).min_size(vec2(84., BTN_H)))
                    };
                    if frame == 0 { response.request_focus(); }
                    rects.push((response.rect, response.interact_rect, response.has_focus(), response.hovered(), response.is_pointer_button_down_on(), response.clicked()));
                });
                // 内存测试不渲染：显式丢弃纹理增量，避免 epaint 在 Drop 时断言「deltas 未处理」。
                output.textures_delta.clear();
            }
            rects
        };
        for label in ["概览", "版本", "Overview", "Versions"] {
            for selected in [false, true] {
                let original = measure(false, selected, label);
                let current = measure(true, selected, label);
                assert_eq!(original, current);
                assert!(current.iter().any(|r| r.2));
                assert!(current.iter().any(|r| r.3));
                assert!(current.iter().any(|r| r.4));
                assert!(current.iter().any(|r| r.5));
                assert!(current.iter().all(|r| r.0 == current[0].0 && r.1 == current[0].1));
            }
        }
    }
    fn lum(hex: u32) -> f64 {
        let ch = |n: u32| {
            let c = ((hex >> n) & 255) as f64 / 255.;
            if c <= 0.04045 { c / 12.92 } else { ((c + 0.055) / 1.055).powf(2.4) }
        };
        0.2126 * ch(16) + 0.7152 * ch(8) + 0.0722 * ch(0)
    }
    #[test]
    fn contrast_for_primary_labels_and_boundaries() {
        let ratio = |a, b| (lum(a).max(lum(b)) + 0.05) / (lum(a).min(lum(b)) + 0.05);
        // 实蓝 / 实绿 / 实红（浅色与深色）上的白字都要 ≥ 4.5:1。
        for c in [0x1d4ed8, 0x2563eb, 0x047857, 0xb91c1c] {
            assert!(ratio(c, 0xffffff) >= 4.5);
        }
        assert!(ratio(0x7a899f,0xffffff) >= 3.0);
        assert!(ratio(0x8396b1,0x1e293b) >= 3.0);
    }

    #[test]
    fn compact_chip_is_28_to_30_high_and_keeps_hover_press_focus_and_click() {
        let ctx = egui::Context::default();
        super::super::apply_theme(&ctx);
        let mut rects: Vec<(egui::Rect, bool, bool, bool, bool)> = Vec::new();
        for frame in 0..4 {
            let mut input = egui::RawInput::default();
            if frame > 0 {
                let pos = rects[0].0.center();
                input.events.push(egui::Event::PointerMoved(pos));
                if frame >= 2 {
                    input.events.push(egui::Event::PointerButton { pos, button: egui::PointerButton::Primary,
                        pressed: frame == 2, modifiers: egui::Modifiers::NONE });
                }
            }
            let mut output = ctx.run_ui(input, |ui| {
                let response = chip(ui, "全部", false);
                if frame == 0 { response.request_focus(); }
                rects.push((response.rect, response.has_focus(), response.hovered(),
                    response.is_pointer_button_down_on(), response.clicked()));
            });
            output.textures_delta.clear();
        }
        assert!(
            rects.iter().all(|r| (28.0..=30.0).contains(&r.0.height())),
            "紧凑气泡高度应在 28–30：{:?}",
            rects.iter().map(|r| r.0.height()).collect::<Vec<_>>()
        );
        assert!(rects.iter().any(|r| r.1), "应可获得键盘焦点");
        assert!(rects.iter().any(|r| r.2), "应响应悬停");
        assert!(rects.iter().any(|r| r.3), "应响应按下");
        assert!(rects.iter().any(|r| r.4), "应可点击");
    }
}
