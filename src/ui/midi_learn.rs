use std::collections::HashMap;

use eframe::egui::{self, Color32, CornerRadius, Pos2, Rect, Stroke, StrokeKind, Vec2};

use crate::config::{MidiBindingKey, MidiTarget};

/// Snapshot of the active MIDI Learn state passed down to toolbar, deck, mixer, and pad renderers.
pub struct MidiLearnContext {
    pub active: bool,
    pub armed_target: Option<MidiTarget>,
    pub mappings: HashMap<MidiBindingKey, MidiTarget>,
    pub connected: bool,
}

impl MidiLearnContext {
    pub fn new(
        active: bool,
        armed_target: Option<MidiTarget>,
        mappings: &HashMap<MidiBindingKey, MidiTarget>,
        connected: bool,
    ) -> Self {
        Self {
            active,
            armed_target,
            mappings: if active {
                mappings.clone()
            } else {
                HashMap::new()
            },
            connected,
        }
    }

    pub fn binding_for(&self, target: MidiTarget) -> Option<MidiBindingKey> {
        self.mappings
            .iter()
            .filter_map(|(k, v)| (*v == target).then_some(*k))
            .min()
    }
}

/// UI actions emitted when the user clicks or right-clicks a control while MIDI Learn is active.
#[derive(Debug, Default)]
pub struct MidiLearnAction {
    pub arm_target: Option<MidiTarget>,
    pub clear_target: Option<MidiTarget>,
}

impl MidiLearnAction {
    pub fn merge_from(&mut self, other: Self) {
        if other.arm_target.is_some() {
            self.arm_target = other.arm_target;
        }
        if other.clear_target.is_some() {
            self.clear_target = other.clear_target;
        }
    }
}

/// Highlights mappable controls during MIDI Learn mode and intercepts clicks (`left-click` to arm,
/// `right-click` to clear). Returns `true` when `learn.active` is `true` so callers suppress
/// normal widget playback/slider mutations.
pub fn handle_learn_response(
    ui: &egui::Ui,
    rect: Rect,
    resp: &egui::Response,
    target: MidiTarget,
    learn: &MidiLearnContext,
    out: &mut MidiLearnAction,
) -> bool {
    if !learn.active {
        return false;
    }

    let is_armed = learn.armed_target == Some(target);
    let binding = learn.binding_for(target);
    let painter = ui.painter();

    let (fill, stroke) = if is_armed {
        let pulse = (ui.input(|i| i.time) * 5.0).sin() as f32 * 0.5 + 0.5;
        let fill_alpha = (60.0 + pulse * 55.0) as u8;
        ui.ctx().request_repaint();
        (
            Color32::from_rgba_unmultiplied(245, 158, 11, fill_alpha),
            Stroke::new(2.0_f32, Color32::from_rgb(251, 191, 36)),
        )
    } else if binding.is_some() {
        let alpha = if resp.hovered() { 70 } else { 36 };
        (
            Color32::from_rgba_unmultiplied(16, 185, 129, alpha),
            Stroke::new(
                if resp.hovered() { 1.8_f32 } else { 1.2_f32 },
                Color32::from_rgb(52, 211, 153),
            ),
        )
    } else {
        let alpha = if resp.hovered() { 55 } else { 20 };
        (
            Color32::from_rgba_unmultiplied(245, 158, 11, alpha),
            Stroke::new(
                if resp.hovered() { 1.6_f32 } else { 1.0_f32 },
                Color32::from_rgba_unmultiplied(245, 158, 11, if resp.hovered() { 235 } else { 150 }),
            ),
        )
    };

    painter.rect_filled(rect, CornerRadius::same(4), fill);
    painter.rect_stroke(rect, CornerRadius::same(4), stroke, StrokeKind::Inside);

    if is_armed {
        paint_badge_pill(
            painter,
            rect,
            "...",
            Color32::from_rgb(245, 158, 11),
            Color32::from_rgb(24, 24, 27),
        );
    } else if let Some(key) = binding {
        paint_badge_pill(
            painter,
            rect,
            &key.short_label(),
            Color32::from_rgb(16, 185, 129),
            Color32::from_rgb(15, 23, 42),
        );
    }

    if resp.secondary_clicked() {
        out.clear_target = Some(target);
    } else if resp.clicked() || resp.drag_started_by(egui::PointerButton::Primary) {
        out.arm_target = Some(target);
    }

    true
}

fn paint_badge_pill(
    painter: &egui::Painter,
    host_rect: Rect,
    text: &str,
    bg: Color32,
    fg: Color32,
) {
    if host_rect.width() < 16.0 || host_rect.height() < 12.0 {
        return;
    }
    let font = egui::FontId::monospace(8.5);
    let galley = painter.layout_no_wrap(text.to_string(), font, fg);
    let pill_w = (galley.size().x + 6.0).min((host_rect.width() - 2.0).max(14.0));
    let pill_h = (galley.size().y + 2.0).min((host_rect.height() - 2.0).max(11.0));
    let pill_rect = Rect::from_min_size(
        Pos2::new(host_rect.max.x - pill_w - 1.0, host_rect.min.y + 1.0),
        Vec2::new(pill_w, pill_h),
    );
    painter.rect_filled(pill_rect, CornerRadius::same(3), bg);
    let text_pos = Pos2::new(
        pill_rect.center().x - galley.size().x * 0.5,
        pill_rect.center().y - galley.size().y * 0.5,
    );
    painter
        .with_clip_rect(pill_rect)
        .galley(text_pos, galley, fg);
}
