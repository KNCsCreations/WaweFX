use std::path::PathBuf;
use std::time::Duration;

use eframe::egui::{
    self, Color32, CornerRadius, Id, LayerId, Order, Pos2, Rect, Sense, Stroke, StrokeKind, Vec2,
};

use crate::audio::bpm::{self, TapTempo};
use crate::audio::dsp::{
    EQ_MAX_DB, EQ_MIN_DB, FX_ECHO_BEAT_DIVISIONS, FX_REVERB_MAX_DECAY, FX_REVERB_MIN_DECAY,
    FxEffectType, FxRoute, FxUnitId,
};
use crate::audio::waveform::{self, RgbWaveformBin};
use crate::audio::{
    AudioEngine, DECK_MAX_GAIN, DECK_MIN_GAIN, DECK_NUDGE_DOWN_MULTIPLIER,
    DECK_NUDGE_UP_MULTIPLIER, DeckId, DeckSnapshot, EqBand,
};
use crate::config::{
    AppConfig, MAX_PLAYBACK_SPEED, MIN_PLAYBACK_SPEED, MidiTarget, SoundItem, rgb_to_color32,
};
use crate::midi::{deck_id_to_midi_deck, fx_unit_id_to_midi_fx_unit};
use crate::ui::ThumbnailLoader;
use crate::ui::midi_learn::{self, MidiLearnAction, MidiLearnContext};

/// User actions emitted by the DJ Mode workspace on a single frame.
#[derive(Debug, Default)]
pub struct DjAction {
    pub play_jingle_id: Option<String>,
    pub load_deck: Option<(DeckId, String)>,
    pub set_grid: Option<(DeckId, bpm::BeatGrid)>,
    pub reanalyze: Option<DeckId>,
    pub set_hot_cue: Option<(DeckId, usize, f32)>,
    pub clear_hot_cue: Option<(DeckId, usize)>,
    pub midi_learn: MidiLearnAction,
}

const HOT_CUE_COLORS: [Color32; 4] = [
    Color32::from_rgb(184, 59, 68),   // 1: Muted Crimson Red
    Color32::from_rgb(58, 114, 184),  // 2: Royal Blue
    Color32::from_rgb(46, 142, 123),  // 3: Teal / Emerald
    Color32::from_rgb(184, 134, 50),  // 4: Warm Amber / Gold
];

const LOOP_ROLL_BEATS: [(&str, f32); 4] = [("1/4", 0.25), ("1/2", 0.5), ("1", 1.0), ("4", 4.0)];

/// Advances shared 3-second Delayed Play timers and requests UI repaints while counting down.
pub fn tick_delay_play_timers(ctx: &egui::Context, audio: &AudioEngine) {
    if audio.tick_deck_delay_play() {
        ctx.request_repaint_after(Duration::from_millis(33));
    }
}

/// Releases any local mouse-held DJ Nudge or Loop Roll states (e.g. when leaving DJ Mode,
/// opening a modal, or activating MIDI Learn) so decks never stay stuck nudging or rolling.
pub fn release_local_hold_states(ctx: &egui::Context, audio: &AudioEngine) -> bool {
    let mut released = false;
    for deck in [DeckId::A, DeckId::B] {
        let roll_key = Id::new(("dj_local_roll_held", deck.index()));
        let prev_roll: Option<f32> = ctx.data(|d| d.get_temp(roll_key)).unwrap_or(None);
        if prev_roll.is_some() {
            ctx.data_mut(|d| d.insert_temp(roll_key, Option::<f32>::None));
            audio.deck_set_loop_roll(deck, None);
            released = true;
        }

        let nudge_key = Id::new(("dj_local_nudge_held", deck.index()));
        let prev_nudge: f32 = ctx.data(|d| d.get_temp(nudge_key)).unwrap_or(1.0);
        if (prev_nudge - 1.0).abs() > 1e-4 {
            ctx.data_mut(|d| d.insert_temp(nudge_key, 1.0_f32));
            audio.deck_set_nudge_multiplier(deck, 1.0);
            released = true;
        }
    }
    released
}

#[derive(Clone, Default)]
struct DjPadDragState {
    sound_id: String,
    title: String,
    press_pos: Pos2,
    active: bool,
}

/// Renders the 3-tier Rekordbox-style DJ Mode console:
/// 1) Full-width stacked RGB waveforms with shared centered playhead
/// 2) 3-column Deck A | Center Mixer | Deck B console (with FX Units, rotary EQ/FLT & tactile pads)
/// 3) Bottom Sound Library & Quick Jingle Dock
pub fn render_dj_mode(
    ui: &mut egui::Ui,
    config: &AppConfig,
    audio: &AudioEngine,
    thumbnails: &mut ThumbnailLoader,
    midi_learn: &MidiLearnContext,
) -> DjAction {
    let mut action = DjAction::default();
    let theme = &config.theme;
    let accent_a = rgb_to_color32(theme.accent_color);
    let accent_b = complementary_deck_b_accent(accent_a);
    let card_bg = rgb_to_color32(theme.pad_card_bg);
    let card_hover = rgb_to_color32(theme.pad_card_hover);
    let surface = rgb_to_color32(theme.bg_toolbar);
    let divider = rgb_to_color32(theme.toolbar_divider);
    let track_col = rgb_to_color32(theme.gauge_and_track);
    let text_col = rgb_to_color32(theme.pad_text);

    let avail = ui.available_rect_before_wrap();
    let tier_gap = 8.0;
    let col_gap = 8.0;

    let dock_h = (avail.height() * 0.145).clamp(120.0, 140.0);
    let base_wf_h = (avail.height() * 0.30).clamp(165.0, 340.0);
    let raw_mid_h = (avail.height() - base_wf_h - dock_h - tier_gap * 2.0).max(276.0);
    let mid_h = raw_mid_h.min(424.0);
    let surplus = (raw_mid_h - mid_h).max(0.0);
    let max_wf_h = (avail.height() * 0.40).clamp(240.0, 420.0);
    let wf_extra = surplus.min((max_wf_h - base_wf_h).max(0.0));
    let top_wf_h = base_wf_h + wf_extra;
    let remaining_surplus = (surplus - wf_extra).max(0.0);

    let top_wf_rect = Rect::from_min_size(avail.min, Vec2::new(avail.width(), top_wf_h));
    let mid_w = avail.width().min(1560.0);
    let mid_x = avail.min.x + (avail.width() - mid_w) * 0.5;
    let mid_y = top_wf_rect.max.y + tier_gap + remaining_surplus * 0.5;
    let mid_rect = Rect::from_min_size(Pos2::new(mid_x, mid_y), Vec2::new(mid_w, mid_h));
    let dock_y = (avail.max.y - dock_h).max(mid_rect.max.y + tier_gap);
    let dock_rect = Rect::from_min_size(
        Pos2::new(avail.min.x, dock_y),
        Vec2::new(avail.width(), (avail.max.y - dock_y).max(dock_h)),
    );

    let wf_inner = top_wf_rect.shrink(6.0);
    let wf_gap = 3.0;
    let wf_half_h = ((wf_inner.height() - wf_gap) * 0.5).max(58.0);
    let wf_a_rect = Rect::from_min_size(wf_inner.min, Vec2::new(wf_inner.width(), wf_half_h));
    let wf_b_rect = Rect::from_min_max(
        Pos2::new(wf_inner.min.x, wf_a_rect.max.y + wf_gap),
        wf_inner.max,
    );

    let mixer_w = (mid_rect.width() * 0.245).clamp(256.0, 356.0);
    let deck_w = ((mid_rect.width() - mixer_w - col_gap * 2.0) * 0.5).max(240.0);

    let deck_a_rect = Rect::from_min_size(mid_rect.min, Vec2::new(deck_w, mid_rect.height()));
    let mixer_rect = Rect::from_min_size(
        Pos2::new(deck_a_rect.max.x + col_gap, mid_rect.min.y),
        Vec2::new(mixer_w, mid_rect.height()),
    );
    let deck_b_rect = Rect::from_min_size(
        Pos2::new(mixer_rect.max.x + col_gap, mid_rect.min.y),
        Vec2::new(deck_w, mid_rect.height()),
    );

    let drop_a_rects = [wf_a_rect, deck_a_rect];
    let drop_b_rects = [wf_b_rect, deck_b_rect];

    let drag_key = Id::new("wawefx_dj_pad_drag");
    let allow_drag = ui.is_enabled() && !midi_learn.active;
    let current_drag: Option<DjPadDragState> = if allow_drag {
        ui.data(|d| d.get_temp(drag_key))
    } else {
        None
    };
    let pointer_pos = ui.input(|i| i.pointer.interact_pos().or(i.pointer.latest_pos()));

    let drop_hover_a = current_drag.as_ref().is_some_and(|d| {
        d.active
            && pointer_pos.is_some_and(|p| drop_a_rects.iter().any(|r| r.contains(p)))
    });
    let drop_hover_b = current_drag.as_ref().is_some_and(|d| {
        d.active
            && pointer_pos.is_some_and(|p| drop_b_rects.iter().any(|r| r.contains(p)))
    });

    let snap_a = audio.deck_snapshot(DeckId::A);
    let snap_b = audio.deck_snapshot(DeckId::B);

    let find_sound_meta = |sound_id: Option<&str>| -> (Option<PathBuf>, [Option<f32>; 4]) {
        let Some(id) = sound_id else {
            return (None, [None; 4]);
        };
        config
            .sounds
            .iter()
            .find(|s| s.id == id)
            .map(|s| (Some(s.audio_path.clone()), s.hot_cues))
            .unwrap_or((None, [None; 4]))
    };
    let (path_a, hot_cues_a) = find_sound_meta(snap_a.sound_id.as_deref());
    let (path_b, hot_cues_b) = find_sound_meta(snap_b.sound_id.as_deref());

    // Tier 1: Full-width stacked RGB waveforms with shared centered playhead
    render_stacked_waveforms(
        ui,
        top_wf_rect,
        wf_a_rect,
        wf_b_rect,
        &snap_a,
        &snap_b,
        path_a.as_deref(),
        path_b.as_deref(),
        hot_cues_a,
        hot_cues_b,
        audio,
        accent_a,
        accent_b,
        surface,
        card_bg,
        divider,
        track_col,
        text_col,
        drop_hover_a,
        drop_hover_b,
    );

    // Tier 2: Deck A | Center Mixer | Deck B
    render_deck_panel(
        ui,
        DeckId::A,
        FxUnitId::Fx1,
        deck_a_rect,
        &snap_a,
        &snap_b,
        hot_cues_a,
        audio,
        accent_a,
        surface,
        card_bg,
        divider,
        track_col,
        text_col,
        drop_hover_a,
        midi_learn,
        &mut action,
    );

    render_mixer_panel(
        ui,
        mixer_rect,
        audio,
        &snap_a,
        &snap_b,
        accent_a,
        accent_b,
        surface,
        card_bg,
        divider,
        track_col,
        text_col,
        midi_learn,
        &mut action,
    );

    render_deck_panel(
        ui,
        DeckId::B,
        FxUnitId::Fx2,
        deck_b_rect,
        &snap_b,
        &snap_a,
        hot_cues_b,
        audio,
        accent_b,
        surface,
        card_bg,
        divider,
        track_col,
        text_col,
        drop_hover_b,
        midi_learn,
        &mut action,
    );

    // Tier 3: Sound Library & Quick Jingle Dock
    render_library_dock(
        ui,
        dock_rect,
        config,
        audio,
        thumbnails,
        &snap_a,
        &snap_b,
        drop_a_rects,
        drop_b_rects,
        accent_a,
        accent_b,
        surface,
        card_bg,
        card_hover,
        divider,
        text_col,
        midi_learn,
        &mut action,
    );

    action
}

#[allow(clippy::too_many_arguments)]
fn render_stacked_waveforms(
    ui: &mut egui::Ui,
    container_rect: Rect,
    wf_a_rect: Rect,
    wf_b_rect: Rect,
    snap_a: &DeckSnapshot,
    snap_b: &DeckSnapshot,
    path_a: Option<&std::path::Path>,
    path_b: Option<&std::path::Path>,
    hot_cues_a: [Option<f32>; 4],
    hot_cues_b: [Option<f32>; 4],
    audio: &AudioEngine,
    accent_a: Color32,
    accent_b: Color32,
    surface: Color32,
    card_bg: Color32,
    divider: Color32,
    track_col: Color32,
    text_col: Color32,
    drop_hover_a: bool,
    drop_hover_b: bool,
) {
    let painter = ui.painter();
    painter.rect_filled(container_rect, CornerRadius::same(10), card_bg);
    painter.rect_stroke(
        container_rect,
        CornerRadius::same(10),
        Stroke::new(1.0_f32, divider),
        StrokeKind::Inside,
    );

    let header_h = 16.0;
    let draw_wf_header = |ui: &mut egui::Ui, deck: DeckId, snap: &DeckSnapshot, rect: Rect, accent: Color32| {
        let badge_w = 48.0;
        let badge = Rect::from_min_size(rect.min, Vec2::new(badge_w, header_h - 1.0));
        ui.painter().rect_filled(badge, CornerRadius::same(4), accent);
        ui.painter().text(
            badge.center(),
            egui::Align2::CENTER_CENTER,
            deck.label().to_ascii_uppercase(),
            egui::FontId::proportional(9.5),
            contrast_fg(accent),
        );
        let bpm_txt = if snap.sound_id.is_none() {
            String::new()
        } else if snap.bpm_analyzing {
            "  [Analyzing...]".to_string()
        } else if let Some(eff) = snap.effective_bpm {
            format!("  [{eff:.2} BPM]")
        } else {
            "  [--.- BPM]".to_string()
        };
        let title_str = snap
            .title
            .as_deref()
            .unwrap_or("Drop track or click A / B below");
        let text_rect = Rect::from_min_max(
            Pos2::new(badge.max.x + 7.0, rect.min.y),
            rect.max,
        );
        ui.allocate_new_ui(egui::UiBuilder::new().max_rect(text_rect), |ui| {
            ui.horizontal_centered(|ui| {
                ui.spacing_mut().item_spacing.x = 0.0;
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(title_str)
                            .size(10.5)
                            .strong()
                            .color(if snap.sound_id.is_some() {
                                text_col
                            } else {
                                dim_color(text_col, 0.5)
                            }),
                    )
                    .truncate(),
                );
                if !bpm_txt.is_empty() {
                    ui.label(
                        egui::RichText::new(bpm_txt)
                            .size(10.0)
                            .monospace()
                            .color(dim_color(accent, 0.92)),
                    );
                }
            });
        });
    };

    let fetch_wave = |deck_snap: &DeckSnapshot, path: Option<&std::path::Path>| {
        let peaks = path.and_then(|p| audio.cached_waveform_peaks(p));
        let rgb = path.and_then(|p| audio.cached_rgb_waveform(p));
        if rgb.is_none()
            && let (Some(sid), Some(p)) = (deck_snap.sound_id.as_deref(), path)
        {
            let repaint_ctx = ui.ctx().clone();
            audio.ensure_rgb_waveform_async(sid, p, move || repaint_ctx.request_repaint());
        }
        (peaks, rgb)
    };
    let (peaks_a, rgb_a) = fetch_wave(snap_a, path_a);
    let (peaks_b, rgb_b) = fetch_wave(snap_b, path_b);

    // Deck A: header -> overview bar -> zoomed scrolling waveform
    let hdr_a = Rect::from_min_size(wf_a_rect.min, Vec2::new(wf_a_rect.width(), header_h));
    let wave_a = Rect::from_min_max(
        Pos2::new(wf_a_rect.min.x, hdr_a.max.y + 2.0),
        wf_a_rect.max,
    );
    draw_wf_header(ui, DeckId::A, snap_a, hdr_a, accent_a);
    let (zoom_a_rect, zoom_a_centered) = render_waveform_scrubber(
        ui,
        DeckId::A,
        wave_a,
        snap_a,
        hot_cues_a,
        rgb_a.as_deref().map(|v| v.as_slice()),
        peaks_a.as_deref().map(|v| v.as_slice()),
        audio,
        accent_a,
        surface,
        track_col,
        text_col,
        drop_hover_a,
        false,
    );

    // Deck B (mirrored Rekordbox stack): zoomed scrolling waveform -> overview bar -> header
    let hdr_b = Rect::from_min_max(
        Pos2::new(wf_b_rect.min.x, (wf_b_rect.max.y - header_h).max(wf_b_rect.min.y + 32.0)),
        wf_b_rect.max,
    );
    let wave_b = Rect::from_min_max(
        wf_b_rect.min,
        Pos2::new(wf_b_rect.max.x, (hdr_b.min.y - 2.0).max(wf_b_rect.min.y + 30.0)),
    );
    let (zoom_b_rect, zoom_b_centered) = render_waveform_scrubber(
        ui,
        DeckId::B,
        wave_b,
        snap_b,
        hot_cues_b,
        rgb_b.as_deref().map(|v| v.as_slice()),
        peaks_b.as_deref().map(|v| v.as_slice()),
        audio,
        accent_b,
        surface,
        track_col,
        text_col,
        drop_hover_b,
        true,
    );
    draw_wf_header(ui, DeckId::B, snap_b, hdr_b, accent_b);

    // Subtle divider + shared centered vertical playhead bridge across Deck A and Deck B zoomed waves.
    let mid_y = (wf_a_rect.max.y + wf_b_rect.min.y) * 0.5;
    ui.painter().line_segment(
        [Pos2::new(wf_a_rect.min.x, mid_y), Pos2::new(wf_a_rect.max.x, mid_y)],
        Stroke::new(1.0_f32, dim_color(divider, 0.85)),
    );
    if zoom_a_centered || zoom_b_centered {
        let cx = (zoom_a_rect.center().x + zoom_b_rect.center().x) * 0.5;
        ui.painter().line_segment(
            [Pos2::new(cx, zoom_a_rect.max.y - 1.0), Pos2::new(cx, zoom_b_rect.min.y + 1.0)],
            Stroke::new(1.75_f32, Color32::from_rgba_unmultiplied(245, 248, 255, 210)),
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn render_deck_panel(
    ui: &mut egui::Ui,
    deck: DeckId,
    fx_unit: FxUnitId,
    rect: Rect,
    snap: &DeckSnapshot,
    other_snap: &DeckSnapshot,
    hot_cues: [Option<f32>; 4],
    audio: &AudioEngine,
    deck_accent: Color32,
    surface: Color32,
    card_bg: Color32,
    divider: Color32,
    track_col: Color32,
    text_col: Color32,
    drop_hover: bool,
    midi_learn: &MidiLearnContext,
    action: &mut DjAction,
) {
    let painter = ui.painter();
    painter.rect_filled(rect, CornerRadius::same(10), card_bg);
    let border_stroke = if drop_hover {
        Stroke::new(2.2_f32, deck_accent)
    } else if snap.is_playing {
        Stroke::new(1.5_f32, dim_color(deck_accent, 0.78))
    } else {
        Stroke::new(1.0_f32, divider)
    };
    painter.rect_stroke(rect, CornerRadius::same(10), border_stroke, StrokeKind::Inside);

    let inner = rect.shrink(9.0);
    let header_h = 20.0;
    let header_rect = Rect::from_min_size(inner.min, Vec2::new(inner.width(), header_h));
    let bpm_bar_h = 24.0;
    let bpm_bar_rect = Rect::from_min_size(
        Pos2::new(inner.min.x, header_rect.max.y + 4.0),
        Vec2::new(inner.width(), bpm_bar_h),
    );
    let body_rect = Rect::from_min_max(
        Pos2::new(inner.min.x, bpm_bar_rect.max.y + 6.0),
        inner.max,
    );

    // Header: Deck badge, loaded title, timestamp, and pitch readout
    let badge_rect = Rect::from_min_size(header_rect.min, Vec2::new(50.0, 18.0));
    let badge_fg = contrast_fg(deck_accent);
    ui.painter()
        .rect_filled(badge_rect, CornerRadius::same(5), deck_accent);
    ui.painter().text(
        badge_rect.center(),
        egui::Align2::CENTER_CENTER,
        deck.label().to_ascii_uppercase(),
        egui::FontId::proportional(10.0),
        badge_fg,
    );

    let time_str = format!(
        "{} / {}",
        format_mm_ss(snap.position_secs),
        format_mm_ss(snap.duration_secs)
    );
    let right_meta = format!("{time_str}  {:.2}x", snap.pitch);
    let meta_font = egui::FontId::monospace(10.0);
    let meta_galley = ui
        .painter()
        .layout_no_wrap(right_meta, meta_font, dim_color(text_col, 0.85));
    let meta_w = meta_galley.size().x;
    let meta_pos = Pos2::new(
        header_rect.max.x - meta_w,
        badge_rect.center().y - meta_galley.size().y * 0.5,
    );
    ui.painter().galley(meta_pos, meta_galley, text_col);

    let title_left = badge_rect.max.x + 8.0;
    let title_right = (meta_pos.x - 8.0).max(title_left + 30.0);
    let title_rect = Rect::from_min_max(
        Pos2::new(title_left, header_rect.min.y),
        Pos2::new(title_right, badge_rect.max.y),
    );
    let title_text = snap
        .title
        .as_deref()
        .unwrap_or("Drop track or click A / B below");
    let title_col = if snap.sound_id.is_some() {
        text_col
    } else {
        dim_color(text_col, 0.55)
    };
    ui.allocate_new_ui(egui::UiBuilder::new().max_rect(title_rect), |ui| {
        ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
            ui.add(
                egui::Label::new(egui::RichText::new(title_text).strong().size(11.5).color(title_col))
                    .truncate(),
            );
        });
    });

    // BPM Readout, Manual Correction (÷2, ×2, TAP), KEY LOCK, and SYNC Row
    render_deck_bpm_bar(
        ui,
        deck,
        bpm_bar_rect,
        snap,
        other_snap,
        audio,
        deck_accent,
        surface,
        text_col,
        midi_learn,
        action,
    );

    // Split body into left main deck controls and right vertical PITCH strip
    let pitch_strip_w = (rect.width() * 0.115).clamp(56.0, 66.0);
    let pitch_rect = Rect::from_min_max(
        Pos2::new((body_rect.max.x - pitch_strip_w).max(body_rect.min.x + 120.0), body_rect.min.y),
        body_rect.max,
    );
    let main_rect = Rect::from_min_max(
        body_rect.min,
        Pos2::new((pitch_rect.min.x - 8.0).max(body_rect.min.x + 60.0), body_rect.max.y),
    );

    // Proportioned vertical stack inside main_rect: FX Unit | 4 Large Hot Cues + × | ROLL | LOOP | Transport
    // Fills main_rect cleanly with zero empty void below the transport row.
    let body_h = main_rect.height().max(200.0);
    let row_gap = (body_h * 0.025).clamp(5.0, 9.0);
    let transport_h = (body_h * 0.115).clamp(28.0, 40.0);
    let roll_h = (body_h * 0.095).clamp(24.0, 34.0);
    let loop_h = roll_h;
    let hc_h = (body_h * 0.155).clamp(36.0, 54.0);
    let fx_h = (body_h - transport_h - roll_h - loop_h - hc_h - row_gap * 4.0).max(68.0);

    let fx_rect = Rect::from_min_size(main_rect.min, Vec2::new(main_rect.width(), fx_h));
    let hc_rect = Rect::from_min_size(
        Pos2::new(main_rect.min.x, fx_rect.max.y + row_gap),
        Vec2::new(main_rect.width(), hc_h),
    );
    let roll_rect = Rect::from_min_size(
        Pos2::new(main_rect.min.x, hc_rect.max.y + row_gap),
        Vec2::new(main_rect.width(), roll_h),
    );
    let loop_rect = Rect::from_min_size(
        Pos2::new(main_rect.min.x, roll_rect.max.y + row_gap),
        Vec2::new(main_rect.width(), loop_h),
    );
    let transport_rect = Rect::from_min_max(
        Pos2::new(main_rect.min.x, loop_rect.max.y + row_gap),
        Pos2::new(main_rect.max.x, (loop_rect.max.y + row_gap + transport_h).max(main_rect.max.y)),
    );

    render_fx_unit_card(
        ui,
        fx_unit,
        fx_rect,
        audio,
        deck_accent,
        surface,
        divider,
        track_col,
        text_col,
        midi_learn,
        &mut action.midi_learn,
    );

    render_performance_pads(
        ui,
        deck,
        hc_rect,
        roll_rect,
        loop_rect,
        snap,
        hot_cues,
        audio,
        deck_accent,
        surface,
        text_col,
        midi_learn,
        action,
    );

    render_deck_transport(
        ui,
        deck,
        transport_rect,
        snap,
        audio,
        deck_accent,
        surface,
        text_col,
        midi_learn,
        action,
    );

    render_vertical_pitch_strip(
        ui,
        deck,
        pitch_rect,
        snap.pitch,
        snap.nudge_multiplier,
        snap.sound_id.is_some(),
        audio,
        deck_accent,
        surface,
        track_col,
        text_col,
        midi_learn,
        action,
    );
}

#[allow(clippy::too_many_arguments)]
fn render_fx_unit_card(
    ui: &mut egui::Ui,
    unit: FxUnitId,
    rect: Rect,
    audio: &AudioEngine,
    deck_accent: Color32,
    surface: Color32,
    divider: Color32,
    track_col: Color32,
    text_col: Color32,
    midi_learn: &MidiLearnContext,
    learn_out: &mut MidiLearnAction,
) {
    let m_fx = fx_unit_id_to_midi_fx_unit(unit);
    let params = audio.fx_snapshot(unit);
    let inset_bg = Color32::from_rgba_unmultiplied(
        (surface.r() as u16 * 82 / 100) as u8,
        (surface.g() as u16 * 82 / 100) as u8,
        (surface.b() as u16 * 82 / 100) as u8,
        245,
    );
    let border_col = if params.enabled {
        dim_color(deck_accent, 0.72)
    } else {
        dim_color(divider, 0.85)
    };
    let p = ui.painter();
    p.rect_filled(rect, CornerRadius::same(7), inset_bg);
    p.rect_stroke(rect, CornerRadius::same(7), Stroke::new(1.0_f32, border_col), StrokeKind::Inside);

    let inner = rect.shrink2(Vec2::new(8.0, 6.0));
    let hdr_h = 18.0;
    let hdr_rect = Rect::from_min_size(inner.min, Vec2::new(inner.width(), hdr_h));
    let body_rect = Rect::from_min_max(
        Pos2::new(inner.min.x, hdr_rect.max.y + 5.0),
        inner.max,
    );

    // Header: "FX 1: REVERB" (left) | [A] [B] [MST] route buttons (right)
    p.text(
        Pos2::new(hdr_rect.min.x, hdr_rect.center().y),
        egui::Align2::LEFT_CENTER,
        format!("{}: {}", unit.label(), params.effect.label()),
        egui::FontId::proportional(9.5),
        dim_color(text_col, 0.82),
    );

    let route_buttons = [
        (FxRoute::DeckA, 22.0),
        (FxRoute::DeckB, 22.0),
        (FxRoute::Master, 32.0),
    ];
    let route_gap = 3.0;
    let total_route_w: f32 = route_buttons.iter().map(|(_, w)| *w).sum::<f32>() + route_gap * 2.0;
    let mut rx = hdr_rect.max.x - total_route_w;
    for (route, w) in route_buttons {
        let btn_rect = Rect::from_min_size(Pos2::new(rx, hdr_rect.min.y + 1.0), Vec2::new(w, hdr_h - 2.0));
        let resp = ui
            .interact(btn_rect, ui.id().with(("dj_fx_route", unit.index(), route as u8)), Sense::click())
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .on_hover_text(format!("Route {} post-fader to {}", unit.label(), match route {
                FxRoute::DeckA => "Deck A",
                FxRoute::DeckB => "Deck B",
                FxRoute::Master => "Master Bus (A + B)",
            }));
        let active = params.route == route;
        let fill = if active {
            deck_accent
        } else if resp.hovered() {
            dim_color(deck_accent, 0.25)
        } else {
            surface
        };
        let fg = if active {
            contrast_fg(deck_accent)
        } else {
            dim_color(text_col, 0.72)
        };
        ui.painter().rect_filled(btn_rect, CornerRadius::same(4), fill);
        ui.painter().rect_stroke(
            btn_rect,
            CornerRadius::same(4),
            Stroke::new(1.0_f32, if active { deck_accent } else { dim_color(divider, 0.7) }),
            StrokeKind::Inside,
        );
        ui.painter().text(
            btn_rect.center(),
            egui::Align2::CENTER_CENTER,
            route.label(),
            egui::FontId::proportional(9.0),
            fg,
        );
        let route_target = match route {
            FxRoute::DeckA => MidiTarget::FxRouteA(m_fx),
            FxRoute::DeckB => MidiTarget::FxRouteB(m_fx),
            FxRoute::Master => MidiTarget::FxRouteMaster(m_fx),
        };
        if !midi_learn::handle_learn_response(
            ui,
            btn_rect,
            &resp,
            route_target,
            midi_learn,
            learn_out,
        ) && resp.clicked()
        {
            audio.fx_set_route(unit, route);
        }
        rx += w + route_gap;
    }

    // Body: left-to-right grouped layout [ON] [Effect Dropdown]   (WET knob)  (DECAY/BEAT knob)
    let spacious = body_rect.width() >= 340.0;
    let knob_diam = (body_rect.height() - 24.0).clamp(28.0, 44.0);
    let mut on_w = if spacious { 52.0 } else { 42.0 };
    let on_h = (body_rect.height() * 0.48).clamp(24.0, 32.0);
    let mut combo_w = if spacious { 104.0 } else { 82.0 };
    let mut ctrl_gap = if spacious { 14.0 } else { 8.0 };
    let mut knob_lead_gap = if spacious { 20.0 } else { 10.0 };
    let mut knob_gap = if spacious { 16.0 } else { 8.0 };
    let mut wet_slot_w = (knob_diam + 22.0).max(54.0);
    let mut param2_slot_w = if params.effect == FxEffectType::Echo {
        (knob_diam + 34.0).max(66.0)
    } else {
        wet_slot_w
    };

    // Compress spacing smoothly on narrow windows so nothing ever overflows body_rect.
    let needed = on_w + ctrl_gap + combo_w + knob_lead_gap + wet_slot_w + knob_gap + param2_slot_w;
    if needed > body_rect.width() && needed > 1.0 {
        let scale = (body_rect.width() / needed).clamp(0.65, 1.0);
        on_w = (on_w * scale).max(34.0);
        combo_w = (combo_w * scale).max(66.0);
        ctrl_gap = (ctrl_gap * scale).max(5.0);
        knob_lead_gap = (knob_lead_gap * scale).max(6.0);
        knob_gap = (knob_gap * scale).max(5.0);
        wet_slot_w = (wet_slot_w * scale).max(42.0);
        param2_slot_w = (param2_slot_w * scale).max(48.0);
    }

    let on_rect = Rect::from_center_size(
        Pos2::new(body_rect.min.x + on_w * 0.5, body_rect.center().y),
        Vec2::new(on_w, on_h),
    );
    let on_resp = ui
        .interact(on_rect, ui.id().with(("dj_fx_on", unit.index())), Sense::click())
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text(format!("Toggle {} {} on/off (tail decays naturally)", unit.label(), params.effect.label()));
    let on_fill = if params.enabled {
        deck_accent
    } else if on_resp.hovered() {
        dim_color(deck_accent, 0.28)
    } else {
        surface
    };
    let on_fg = if params.enabled {
        contrast_fg(deck_accent)
    } else {
        dim_color(text_col, 0.8)
    };
    ui.painter().rect_filled(on_rect, CornerRadius::same(6), on_fill);
    if params.enabled {
        ui.painter().rect_stroke(
            on_rect,
            CornerRadius::same(6),
            Stroke::new(1.0_f32, brighten_color(deck_accent, 25)),
            StrokeKind::Inside,
        );
    }
    ui.painter().text(
        on_rect.center(),
        egui::Align2::CENTER_CENTER,
        "ON",
        egui::FontId::proportional(10.5),
        on_fg,
    );
    if !midi_learn::handle_learn_response(
        ui,
        on_rect,
        &on_resp,
        MidiTarget::FxToggle(m_fx),
        midi_learn,
        learn_out,
    ) && on_resp.clicked()
    {
        audio.fx_toggle_enabled(unit);
    }

    // Effect type dropdown (becomes a direct learnable button during MIDI Learn mode)
    let combo_x = on_rect.max.x + ctrl_gap;
    let combo_rect = Rect::from_center_size(
        Pos2::new(combo_x + combo_w * 0.5, body_rect.center().y),
        Vec2::new(combo_w, 24.0),
    );
    if midi_learn.active {
        let combo_resp = ui
            .interact(combo_rect, ui.id().with(("dj_fx_effect_learn", unit.index())), Sense::click())
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .on_hover_text(format!("Map MIDI button to cycle {} effect (REVERB / ECHO)", unit.label()));
        ui.painter().rect_filled(combo_rect, CornerRadius::same(4), surface);
        ui.painter().rect_stroke(
            combo_rect,
            CornerRadius::same(4),
            Stroke::new(1.0_f32, dim_color(divider, 0.9)),
            StrokeKind::Inside,
        );
        ui.painter().text(
            Pos2::new(combo_rect.min.x + 8.0, combo_rect.center().y),
            egui::Align2::LEFT_CENTER,
            params.effect.label(),
            egui::FontId::proportional(9.5),
            text_col,
        );
        ui.painter().text(
            Pos2::new(combo_rect.max.x - 8.0, combo_rect.center().y),
            egui::Align2::RIGHT_CENTER,
            "▾",
            egui::FontId::proportional(9.5),
            dim_color(text_col, 0.7),
        );
        midi_learn::handle_learn_response(
            ui,
            combo_rect,
            &combo_resp,
            MidiTarget::FxCycleEffect(m_fx),
            midi_learn,
            learn_out,
        );
    } else {
        ui.allocate_new_ui(egui::UiBuilder::new().max_rect(combo_rect), |ui| {
            egui::ComboBox::from_id_salt(("dj_fx_effect_combo", unit.index()))
                .width(combo_w)
                .selected_text(egui::RichText::new(params.effect.label()).size(9.5).strong())
                .show_ui(ui, |ui| {
                    for eff in [FxEffectType::Reverb, FxEffectType::Echo] {
                        if ui
                            .selectable_label(params.effect == eff, eff.label())
                            .clicked()
                        {
                            audio.fx_set_effect(unit, eff);
                        }
                    }
                });
        });
    }

    // Two rotary knobs grouped cleanly right after the dropdown
    let wet_x = combo_rect.max.x + knob_lead_gap;
    let wet_slot = Rect::from_min_size(
        Pos2::new(wet_x, body_rect.min.y),
        Vec2::new(wet_slot_w.min((body_rect.max.x - wet_x).max(0.0)), body_rect.height()),
    );
    let param2_x = wet_slot.max.x + knob_gap;
    let param2_slot = Rect::from_min_size(
        Pos2::new(param2_x, body_rect.min.y),
        Vec2::new(param2_slot_w.min((body_rect.max.x - param2_x).max(0.0)), body_rect.height()),
    );

    let mut cur_wet = params.wet;
    let wet_tip = format!("{} Wet/Dry Mix: {:.0}% (drag vertically, double-click to reset)", unit.label(), params.wet * 100.0);
    if paint_rotary_knob(
        ui,
        ("dj_fx_wet", unit.index()),
        wet_slot,
        knob_diam,
        "WET",
        &mut cur_wet,
        0.0,
        1.0,
        0.35,
        false,
        deck_accent,
        deck_accent,
        surface,
        track_col,
        text_col,
        &wet_tip,
        Some((MidiTarget::FxWet(m_fx), midi_learn, learn_out)),
    ) {
        audio.fx_set_wet(unit, cur_wet);
    }

    match params.effect {
        FxEffectType::Reverb => {
            let mut cur_decay = params.decay;
            let decay_tip = format!(
                "{} Reverb Decay: {:.0}% (drag vertically, double-click to reset)",
                unit.label(),
                params.decay * 100.0
            );
            if paint_rotary_knob(
                ui,
                ("dj_fx_decay", unit.index()),
                param2_slot,
                knob_diam,
                "DECAY",
                &mut cur_decay,
                FX_REVERB_MIN_DECAY,
                FX_REVERB_MAX_DECAY,
                0.65,
                false,
                deck_accent,
                deck_accent,
                surface,
                track_col,
                text_col,
                &decay_tip,
                Some((MidiTarget::FxParam2(m_fx), midi_learn, learn_out)),
            ) {
                audio.fx_set_decay(unit, cur_decay);
            }
        }
        FxEffectType::Echo => {
            let mut cur_beats = params.echo_beats;
            if paint_stepped_beat_knob(
                ui,
                ("dj_fx_beat", unit.index()),
                param2_slot,
                knob_diam,
                &mut cur_beats,
                deck_accent,
                surface,
                track_col,
                text_col,
                &format!("{} Echo Beat Division (click or drag to step, double-click for 1/2)", unit.label()),
                Some((MidiTarget::FxParam2(m_fx), midi_learn, learn_out)),
            ) {
                audio.fx_set_echo_beats(unit, cur_beats);
            }
        }
    }
}

/// Custom vector rotary knob supporting smooth vertical drag, Shift fine adjust,
/// double-click reset, unipolar/bipolar arcs, and optional MIDI Learn integration.
#[allow(clippy::too_many_arguments)]
fn paint_rotary_knob(
    ui: &mut egui::Ui,
    id_salt: impl std::hash::Hash,
    slot_rect: Rect,
    diam: f32,
    label: &str,
    value: &mut f32,
    min: f32,
    max: f32,
    default_val: f32,
    bipolar: bool,
    left_col: Color32,
    right_col: Color32,
    surface: Color32,
    track_col: Color32,
    text_col: Color32,
    tooltip: &str,
    midi: Option<(MidiTarget, &MidiLearnContext, &mut MidiLearnAction)>,
) -> bool {
    let mut changed = false;
    let label_h = 12.0;
    let knob_center = Pos2::new(
        slot_rect.center().x,
        (slot_rect.min.y + (slot_rect.height() - label_h) * 0.5).max(slot_rect.min.y + diam * 0.5),
    );
    let r = (diam * 0.5).max(10.0);
    let knob_rect = Rect::from_center_size(knob_center, Vec2::splat(r * 2.0));
    let resp = ui.interact(
        knob_rect.expand(4.0),
        ui.id().with(id_salt),
        Sense::click_and_drag(),
    );

    let span = (max - min).max(1e-4);
    let learn_active = midi.as_ref().is_some_and(|(_, ctx, _)| ctx.active);
    if !learn_active {
        if resp.double_clicked() {
            *value = default_val;
            changed = true;
        } else if resp.dragged() {
            let fine = if ui.input(|i| i.modifiers.shift) { 0.25 } else { 1.0 };
            let delta_y = resp.drag_delta().y;
            if delta_y.abs() > 0.01 {
                let mut next = (*value - (delta_y / 120.0) * span * fine).clamp(min, max);
                if bipolar && (next - default_val).abs() < span * 0.022 {
                    next = default_val;
                }
                *value = next;
                changed = true;
            }
        }
    }

    let norm = ((*value - min) / span).clamp(0.0, 1.0);
    let start_ang = std::f32::consts::FRAC_PI_2 + std::f32::consts::FRAC_PI_4; // 135° (bottom-left)
    let sweep = 1.5 * std::f32::consts::PI; // 270° clockwise sweep
    let angle = start_ang + norm * sweep;
    let arc_r = r + 1.5;

    let painter = ui.painter();
    let paint_arc = |a0: f32, a1: f32, color: Color32, width: f32| {
        if (a1 - a0).abs() < 0.01 {
            return;
        }
        let steps = (((a1 - a0).abs() / 0.14).ceil() as usize).clamp(2, 28);
        let pts: Vec<Pos2> = (0..=steps)
            .map(|i| {
                let t = i as f32 / steps as f32;
                let a = a0 + (a1 - a0) * t;
                Pos2::new(knob_center.x + a.cos() * arc_r, knob_center.y + a.sin() * arc_r)
            })
            .collect();
        painter.add(egui::Shape::line(pts, Stroke::new(width, color)));
    };

    // Background arc track
    paint_arc(start_ang, start_ang + sweep, dim_color(track_col, 0.38), 2.3);

    // Value arc fill
    if bipolar {
        let mid_norm = ((default_val - min) / span).clamp(0.0, 1.0);
        let mid_ang = start_ang + mid_norm * sweep;
        let active_col = if *value < default_val { left_col } else { right_col };
        paint_arc(mid_ang.min(angle), mid_ang.max(angle), active_col, 2.5);
    } else {
        paint_arc(start_ang, angle, right_col, 2.5);
    }

    // Recessed circular cap
    let cap_bg = if resp.hovered() || resp.dragged() {
        brighten_color(surface, 14)
    } else {
        surface
    };
    painter.circle_filled(knob_center, (r - 2.0).max(6.0), cap_bg);
    painter.circle_stroke(
        knob_center,
        (r - 2.0).max(6.0),
        Stroke::new(1.0_f32, Color32::from_white_alpha(28)),
    );

    // Radial pointer line
    let p_in = Pos2::new(
        knob_center.x + angle.cos() * (r * 0.18),
        knob_center.y + angle.sin() * (r * 0.18),
    );
    let p_out = Pos2::new(
        knob_center.x + angle.cos() * (r - 3.0).max(4.0),
        knob_center.y + angle.sin() * (r - 3.0).max(4.0),
    );
    painter.line_segment([p_in, p_out], Stroke::new(1.9_f32, Color32::WHITE));

    // Label below knob
    let lbl_pos = Pos2::new(slot_rect.center().x, (knob_center.y + r + 7.5).min(slot_rect.max.y - 3.0));
    painter.text(
        lbl_pos,
        egui::Align2::CENTER_CENTER,
        label,
        egui::FontId::proportional(8.8),
        dim_color(text_col, 0.78),
    );

    let resp = resp
        .on_hover_cursor(egui::CursorIcon::ResizeVertical)
        .on_hover_text(tooltip);
    if let Some((target, midi_learn, learn_out)) = midi
        && midi_learn::handle_learn_response(ui, knob_rect.expand(2.0), &resp, target, midi_learn, learn_out)
    {
        return false;
    }
    changed
}

/// Custom stepped rotary knob for FX Echo beat divisions (`1/4`, `1/2`, `3/4`, `1/1`).
#[allow(clippy::too_many_arguments)]
fn paint_stepped_beat_knob(
    ui: &mut egui::Ui,
    id_salt: impl std::hash::Hash,
    slot_rect: Rect,
    diam: f32,
    beats: &mut f32,
    accent: Color32,
    surface: Color32,
    track_col: Color32,
    text_col: Color32,
    tooltip: &str,
    midi: Option<(MidiTarget, &MidiLearnContext, &mut MidiLearnAction)>,
) -> bool {
    const LABELS: [&str; 4] = ["1/4", "1/2", "3/4", "1/1"];
    let mut cur_idx = 0usize;
    let mut best_d = f32::MAX;
    for (i, &div) in FX_ECHO_BEAT_DIVISIONS.iter().enumerate() {
        let d = (*beats - div).abs();
        if d < best_d {
            best_d = d;
            cur_idx = i;
        }
    }

    let label_h = 12.0;
    let knob_center = Pos2::new(
        slot_rect.center().x,
        (slot_rect.min.y + (slot_rect.height() - label_h) * 0.5).max(slot_rect.min.y + diam * 0.5),
    );
    let r = (diam * 0.46).max(9.0);
    let knob_rect = Rect::from_center_size(knob_center, Vec2::splat(r * 2.0));
    let resp = ui.interact(
        knob_rect.expand(6.0),
        ui.id().with(id_salt),
        Sense::click_and_drag(),
    );

    let mut next_idx = cur_idx;
    let learn_active = midi.as_ref().is_some_and(|(_, ctx, _)| ctx.active);
    let accum_key = resp.id.with("dj_fx_beat_drag_accum");
    if !learn_active {
        if resp.double_clicked() {
            next_idx = 1; // 1/2 beat default
        } else if resp.clicked() {
            next_idx = (cur_idx + 1) % FX_ECHO_BEAT_DIVISIONS.len();
        } else if resp.dragged_by(egui::PointerButton::Primary) {
            let mut accum: f32 = ui.data(|d| d.get_temp(accum_key)).unwrap_or(0.0);
            accum -= resp.drag_delta().y;
            if accum > 18.0 {
                next_idx = (cur_idx + 1).min(FX_ECHO_BEAT_DIVISIONS.len() - 1);
                accum = 0.0;
            } else if accum < -18.0 {
                next_idx = cur_idx.saturating_sub(1);
                accum = 0.0;
            }
            ui.data_mut(|d| d.insert_temp(accum_key, accum));
        } else {
            ui.data_mut(|d| d.remove::<f32>(accum_key));
        }
    } else {
        ui.data_mut(|d| d.remove::<f32>(accum_key));
    }

    let start_ang = std::f32::consts::FRAC_PI_2 + std::f32::consts::FRAC_PI_4;
    let sweep = 1.5 * std::f32::consts::PI;
    let painter = ui.painter();

    // Draw subtle ring + 4 tick labels around knob
    let ring_r = r + 1.5;
    let steps = 24usize;
    let ring_pts: Vec<Pos2> = (0..=steps)
        .map(|i| {
            let a = start_ang + (i as f32 / steps as f32) * sweep;
            Pos2::new(knob_center.x + a.cos() * ring_r, knob_center.y + a.sin() * ring_r)
        })
        .collect();
    painter.add(egui::Shape::line(
        ring_pts,
        Stroke::new(2.0_f32, dim_color(track_col, 0.35)),
    ));

    let label_r = r + 11.5;
    for (i, lbl) in LABELS.iter().enumerate() {
        let frac = i as f32 / 3.0;
        let a = start_ang + frac * sweep;
        let lp = Pos2::new(knob_center.x + a.cos() * label_r, knob_center.y + a.sin() * label_r);
        let active = i == next_idx;
        painter.text(
            lp,
            egui::Align2::CENTER_CENTER,
            *lbl,
            egui::FontId::monospace(7.5),
            if active { accent } else { dim_color(text_col, 0.45) },
        );
    }

    let sel_ang = start_ang + (next_idx as f32 / 3.0) * sweep;
    let cap_bg = if resp.hovered() || resp.dragged() {
        brighten_color(surface, 14)
    } else {
        surface
    };
    painter.circle_filled(knob_center, (r - 1.5).max(5.5), cap_bg);
    painter.circle_stroke(
        knob_center,
        (r - 1.5).max(5.5),
        Stroke::new(1.0_f32, Color32::from_white_alpha(28)),
    );
    let p_in = Pos2::new(
        knob_center.x + sel_ang.cos() * (r * 0.16),
        knob_center.y + sel_ang.sin() * (r * 0.16),
    );
    let p_out = Pos2::new(
        knob_center.x + sel_ang.cos() * (r - 2.5).max(4.0),
        knob_center.y + sel_ang.sin() * (r - 2.5).max(4.0),
    );
    painter.line_segment([p_in, p_out], Stroke::new(1.9_f32, Color32::WHITE));

    let lbl_pos = Pos2::new(slot_rect.center().x, (knob_center.y + r + 8.5).min(slot_rect.max.y - 3.0));
    painter.text(
        lbl_pos,
        egui::Align2::CENTER_CENTER,
        "BEAT",
        egui::FontId::proportional(8.8),
        dim_color(text_col, 0.78),
    );

    let resp = resp
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text(tooltip);
    if let Some((target, midi_learn, learn_out)) = midi
        && midi_learn::handle_learn_response(ui, knob_rect.expand(2.0), &resp, target, midi_learn, learn_out)
    {
        return false;
    }

    if next_idx != cur_idx {
        *beats = FX_ECHO_BEAT_DIVISIONS[next_idx];
        true
    } else {
        false
    }
}

#[allow(clippy::too_many_arguments)]
fn render_deck_bpm_bar(
    ui: &mut egui::Ui,
    deck: DeckId,
    rect: Rect,
    snap: &DeckSnapshot,
    other_snap: &DeckSnapshot,
    audio: &AudioEngine,
    deck_accent: Color32,
    surface: Color32,
    text_col: Color32,
    midi_learn: &MidiLearnContext,
    action: &mut DjAction,
) {
    let loaded = snap.sound_id.is_some();
    let can_sync = snap.can_sync_to(other_snap);

    let compact_bpm = rect.width() < 265.0;
    let bpm_label = if !loaded {
        if compact_bpm { "--.-" } else { "--.- BPM" }.to_string()
    } else if snap.bpm_analyzing {
        if compact_bpm { "BPM..." } else { "Analyzing..." }.to_string()
    } else if let Some(eff) = snap.effective_bpm {
        if compact_bpm {
            format!("{eff:.2}")
        } else {
            format!("{eff:.2} BPM")
        }
    } else if compact_bpm {
        "--.-".to_string()
    } else {
        "--.- BPM".to_string()
    };

    let bpm_color = if !loaded || (snap.effective_bpm.is_none() && !snap.bpm_analyzing) {
        dim_color(text_col, 0.52)
    } else if snap.bpm_analyzing {
        deck_accent
    } else {
        text_col
    };

    ui.allocate_new_ui(egui::UiBuilder::new().max_rect(rect), |ui| {
        ui.horizontal_centered(|ui| {
            ui.spacing_mut().item_spacing.x = 3.0;
            let text = egui::RichText::new(bpm_label)
                .monospace()
                .strong()
                .size(11.5)
                .color(bpm_color);
            let label = ui.add(egui::Label::new(text).sense(Sense::click()));
            if loaded && !snap.bpm_analyzing {
                let label = label.on_hover_text("Right-click to analyze tempo again or set a beat at the playhead");
                label.context_menu(|ui| {
                    if ui.button("Analyze BPM and beats again").clicked() {
                        action.reanalyze = Some(deck);
                        ui.close_menu();
                    }
                    if let Some(bpm) = snap.base_bpm
                        && ui.button("Set beat at playhead").clicked()
                    {
                        action.set_grid = bpm::BeatGrid::new(bpm, snap.position_secs as f64)
                            .map(|grid| (deck, grid));
                        ui.close_menu();
                    }
                });
            }

            let has_bpm = loaded && snap.base_bpm.is_some();
            if ui
                .add_enabled(
                    has_bpm,
                    egui::Button::new(egui::RichText::new("\u{00f7}2").size(10.0))
                        .min_size(Vec2::new(21.0, 19.0)),
                )
                .on_hover_text("Halve detected BPM (\u{00f7}2)")
                .clicked()
                && let Some(base) = snap.base_bpm
                && let Some(grid) = snap.corrected_grid(base * 0.5, false)
            {
                action.set_grid = Some((deck, grid));
            }

            if ui
                .add_enabled(
                    has_bpm,
                    egui::Button::new(egui::RichText::new("\u{00d7}2").size(10.0))
                        .min_size(Vec2::new(21.0, 19.0)),
                )
                .on_hover_text("Double detected BPM (\u{00d7}2)")
                .clicked()
                && let Some(base) = snap.base_bpm
                && let Some(grid) = snap.corrected_grid(base * 2.0, false)
            {
                action.set_grid = Some((deck, grid));
            }

            if ui
                .add_enabled(
                    loaded,
                    egui::Button::new(egui::RichText::new("TAP").size(9.5).strong())
                        .min_size(Vec2::new(28.0, 19.0)),
                )
                .on_hover_text("Tap repeatedly to set track BPM manually")
                .clicked()
            {
                let tap_key = Id::new(("dj_tap_tempo", deck.index(), &snap.sound_id));
                let mut tap: TapTempo = ui.data(|d| d.get_temp(tap_key)).unwrap_or_default();
                let tapped = tap.tap();
                ui.data_mut(|d| d.insert_temp(tap_key, tap));
                if let Some(eff_tapped) = tapped
                    && let Some(base) = bpm::clamp_and_round_bpm(eff_tapped / snap.pitch.max(0.1))
                {
                    action.set_grid = snap.corrected_grid(base, true).map(|grid| (deck, grid));
                }
            }

            let m_deck = deck_id_to_midi_deck(deck);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 3.0;
                let sync_fill = if snap.synced {
                    deck_accent
                } else {
                    surface
                };
                let sync_fg = if snap.synced {
                    contrast_fg(deck_accent)
                } else {
                    text_col
                };
                let sync_stroke = if can_sync && !snap.synced {
                    Stroke::new(1.0_f32, dim_color(deck_accent, 0.7))
                } else {
                    Stroke::NONE
                };
                let sync_resp = ui
                    .add_enabled(
                        can_sync || midi_learn.active,
                        egui::Button::new(
                            egui::RichText::new("SYNC").size(10.0).strong().color(sync_fg),
                        )
                        .fill(sync_fill)
                        .stroke(sync_stroke)
                        .min_size(Vec2::new(40.0, 19.0)),
                    )
                    .on_hover_text(format!(
                        "Toggle beat sync. {} follows the tempo and beats of {}. Press again to unlink.",
                        deck.label(),
                        deck.other().label()
                    ));
                if !midi_learn::handle_learn_response(
                    ui,
                    sync_resp.rect,
                    &sync_resp,
                    MidiTarget::DeckSync(m_deck),
                    midi_learn,
                    &mut action.midi_learn,
                ) && can_sync
                    && sync_resp.clicked()
                {
                    audio.deck_sync_to_other(deck);
                }

                let kl_label = if rect.width() < 260.0 { "KL" } else { "KEY LOCK" };
                let kl_fill = if snap.key_lock { deck_accent } else { surface };
                let kl_fg = if snap.key_lock {
                    contrast_fg(deck_accent)
                } else {
                    dim_color(text_col, 0.85)
                };
                let kl_resp = ui
                    .add(
                        egui::Button::new(
                            egui::RichText::new(kl_label).size(9.5).strong().color(kl_fg),
                        )
                        .fill(kl_fill)
                        .min_size(Vec2::new(if rect.width() < 260.0 { 24.0 } else { 58.0 }, 19.0)),
                    )
                    .on_hover_text("Key Lock / Master Tempo (preserve musical pitch when changing speed)");
                if !midi_learn::handle_learn_response(
                    ui,
                    kl_resp.rect,
                    &kl_resp,
                    MidiTarget::DeckKeyLock(m_deck),
                    midi_learn,
                    &mut action.midi_learn,
                ) && kl_resp.clicked()
                {
                    audio.deck_toggle_key_lock(deck);
                }
            });
        });
    });
}

const WF_DEFAULT_ZOOM_SECS: f32 = 8.0;
const WF_MIN_ZOOM_SECS: f32 = 3.0;

#[derive(Clone, Copy, Debug, PartialEq)]
enum WaveformZoom {
    Fit,
    Seconds(f32),
}

fn clamp_zoom_window(secs: f32, dur: f32) -> Option<f32> {
    if !secs.is_finite() || !dur.is_finite() || dur <= WF_MIN_ZOOM_SECS + 0.2 {
        return None;
    }
    let clamped = secs.clamp(WF_MIN_ZOOM_SECS, dur);
    if clamped >= dur * 0.98 {
        None
    } else {
        Some(clamped)
    }
}

fn zoom_out_step(zoom: WaveformZoom, dur: f32) -> WaveformZoom {
    match zoom {
        WaveformZoom::Fit => WaveformZoom::Fit,
        WaveformZoom::Seconds(secs) => match clamp_zoom_window(secs * 1.5, dur) {
            Some(next) if next < dur * 0.95 => WaveformZoom::Seconds(next),
            _ => WaveformZoom::Fit,
        },
    }
}

fn zoom_toggle_fit(zoom: WaveformZoom, dur: f32) -> WaveformZoom {
    match zoom {
        WaveformZoom::Fit => match clamp_zoom_window(WF_DEFAULT_ZOOM_SECS, dur) {
            Some(win) => WaveformZoom::Seconds(win),
            None => WaveformZoom::Fit,
        },
        WaveformZoom::Seconds(_) => WaveformZoom::Fit,
    }
}

fn zoom_in_step(zoom: WaveformZoom, dur: f32) -> WaveformZoom {
    let target = match zoom {
        WaveformZoom::Fit => (dur * 0.45).min(24.0),
        WaveformZoom::Seconds(secs) => secs / 1.5,
    };
    match clamp_zoom_window(target, dur) {
        Some(win) => WaveformZoom::Seconds(win),
        None => WaveformZoom::Fit,
    }
}

fn zoom_scale(zoom: WaveformZoom, factor: f32, dur: f32) -> WaveformZoom {
    if !factor.is_finite() || !dur.is_finite() || dur <= WF_MIN_ZOOM_SECS + 0.2 {
        return WaveformZoom::Fit;
    }
    let cur = match zoom {
        WaveformZoom::Fit => dur,
        WaveformZoom::Seconds(s) => clamp_zoom_window(s, dur).unwrap_or(dur),
    };
    match clamp_zoom_window(cur * factor, dur) {
        Some(win) => WaveformZoom::Seconds(win),
        None => WaveformZoom::Fit,
    }
}

fn format_zoom_label(zoom: WaveformZoom, dur: f32) -> String {
    match zoom {
        WaveformZoom::Fit => "Fit".to_string(),
        WaveformZoom::Seconds(secs) => {
            let w = secs.clamp(WF_MIN_ZOOM_SECS, dur.max(WF_MIN_ZOOM_SECS));
            if w < 10.0 {
                format!("{w:.1}s")
            } else {
                format!("{w:.0}s")
            }
        }
    }
}

#[inline]
fn push_aa_wave_segment(
    mesh: &mut egui::Mesh,
    x0: f32,
    h0: f32,
    c0: Color32,
    x1: f32,
    h1: f32,
    c1: Color32,
    cy: f32,
) {
    const AA_FRINGE: f32 = 0.85;
    let base = mesh.vertices.len() as u32;
    let c0_zero = Color32::from_rgba_unmultiplied(c0.r(), c0.g(), c0.b(), 0);
    let c1_zero = Color32::from_rgba_unmultiplied(c1.r(), c1.g(), c1.b(), 0);
    let uv = Pos2::ZERO;

    mesh.vertices.push(egui::epaint::Vertex {
        pos: Pos2::new(x0, cy - h0 - AA_FRINGE),
        uv,
        color: c0_zero,
    });
    mesh.vertices.push(egui::epaint::Vertex {
        pos: Pos2::new(x0, cy - h0),
        uv,
        color: c0,
    });
    mesh.vertices.push(egui::epaint::Vertex {
        pos: Pos2::new(x0, cy + h0),
        uv,
        color: c0,
    });
    mesh.vertices.push(egui::epaint::Vertex {
        pos: Pos2::new(x0, cy + h0 + AA_FRINGE),
        uv,
        color: c0_zero,
    });
    mesh.vertices.push(egui::epaint::Vertex {
        pos: Pos2::new(x1, cy - h1 - AA_FRINGE),
        uv,
        color: c1_zero,
    });
    mesh.vertices.push(egui::epaint::Vertex {
        pos: Pos2::new(x1, cy - h1),
        uv,
        color: c1,
    });
    mesh.vertices.push(egui::epaint::Vertex {
        pos: Pos2::new(x1, cy + h1),
        uv,
        color: c1,
    });
    mesh.vertices.push(egui::epaint::Vertex {
        pos: Pos2::new(x1, cy + h1 + AA_FRINGE),
        uv,
        color: c1_zero,
    });

    // Top AA fringe, solid body, bottom AA fringe.
    mesh.indices.extend_from_slice(&[
        base,
        base + 4,
        base + 5,
        base,
        base + 5,
        base + 1,
        base + 1,
        base + 5,
        base + 6,
        base + 1,
        base + 6,
        base + 2,
        base + 2,
        base + 6,
        base + 7,
        base + 2,
        base + 7,
        base + 3,
    ]);
}

#[inline]
fn wave_color_from_rgb(rgb: [u8; 3], played: bool) -> Color32 {
    if played {
        Color32::from_rgba_unmultiplied(
            (rgb[0] as f32 * 0.50).round() as u8,
            (rgb[1] as f32 * 0.50).round() as u8,
            (rgb[2] as f32 * 0.50).round() as u8,
            205,
        )
    } else {
        Color32::from_rgba_unmultiplied(rgb[0], rgb[1], rgb[2], 238)
    }
}

/// Renders a continuous, gap-free, track-time-locked RGB waveform as an anti-aliased `egui::Mesh`.
#[allow(clippy::too_many_arguments)]
fn render_continuous_rgb_mesh(
    painter: &egui::Painter,
    rect: Rect,
    bins: &[RgbWaveformBin],
    dur: f32,
    view_start: f32,
    view_end: f32,
    play_pos: f32,
    max_half_h: f32,
    cy: f32,
) {
    let n = bins.len();
    if n < 2 || dur <= 0.0 {
        return;
    }
    let view_span = (view_end - view_start).max(1e-4);
    let w = rect.width().max(1.0);
    let bins_per_px = ((view_span / dur) * n as f32) / w;

    // Power-of-two track-aligned stride stays constant during playback so heights/colors never boil.
    let mut stride: usize = 1;
    while (stride as f32) < bins_per_px * 0.75 && stride * 2 < n {
        stride *= 2;
    }

    let num_chunks = n.div_ceil(stride);
    let first_raw = ((view_start / dur) * n as f32 / stride as f32).floor() as isize;
    let last_raw = ((view_end / dur) * n as f32 / stride as f32).ceil() as isize;
    let first_chunk = (first_raw - 1).clamp(0, num_chunks.saturating_sub(1) as isize) as usize;
    let last_chunk = (last_raw + 1).clamp(0, num_chunks.saturating_sub(1) as isize) as usize;
    if last_chunk <= first_chunk {
        return;
    }

    #[derive(Clone, Copy)]
    struct WavePt {
        t: f32,
        x: f32,
        h: f32,
        rgb: [u8; 3],
    }

    let mut pts = Vec::with_capacity(last_chunk - first_chunk + 1);
    for c in first_chunk..=last_chunk {
        let k0 = c * stride;
        let k1 = (k0 + stride).min(n);
        let agg = if stride == 1 {
            bins[k0]
        } else {
            let mut sum_l = 0.0f32;
            let mut sum_m = 0.0f32;
            let mut sum_h = 0.0f32;
            let mut sum_t = 0.0f32;
            let mut peak = 0.0f32;
            for b in &bins[k0..k1] {
                sum_l += b.low * b.low;
                sum_m += b.mid * b.mid;
                sum_h += b.high * b.high;
                sum_t += b.total;
                peak = peak.max(b.total);
            }
            let inv = 1.0 / (k1 - k0).max(1) as f32;
            let avg_t = sum_t * inv;
            RgbWaveformBin {
                low: (sum_l * inv).sqrt(),
                mid: (sum_m * inv).sqrt(),
                high: (sum_h * inv).sqrt(),
                total: peak * 0.65 + avg_t * 0.35,
            }
        };
        let t = (((k0 + k1) as f32 * 0.5) / n as f32) * dur;
        let x = rect.min.x + ((t - view_start) / view_span) * w;
        let h = (agg.total.clamp(0.025, 1.0) * max_half_h).max(1.0);
        let rgb = waveform::rgb_for_bin(agg);
        pts.push(WavePt { t, x, h, rgb });
    }

    if pts.len() < 2 {
        return;
    }

    let mut mesh = egui::Mesh::default();
    let segs = pts.len() - 1;
    mesh.vertices.reserve(segs * 8 + 8);
    mesh.indices.reserve(segs * 18 + 18);

    for pair in pts.windows(2) {
        let p0 = pair[0];
        let p1 = pair[1];
        if p0.t < play_pos && p1.t > play_pos {
            let dt = (p1.t - p0.t).max(1e-6);
            let frac = ((play_pos - p0.t) / dt).clamp(0.0, 1.0);
            let mx = p0.x + (p1.x - p0.x) * frac;
            let mh = p0.h + (p1.h - p0.h) * frac;
            let mrgb = [
                (p0.rgb[0] as f32 + (p1.rgb[0] as f32 - p0.rgb[0] as f32) * frac).round() as u8,
                (p0.rgb[1] as f32 + (p1.rgb[1] as f32 - p0.rgb[1] as f32) * frac).round() as u8,
                (p0.rgb[2] as f32 + (p1.rgb[2] as f32 - p0.rgb[2] as f32) * frac).round() as u8,
            ];
            push_aa_wave_segment(
                &mut mesh,
                p0.x,
                p0.h,
                wave_color_from_rgb(p0.rgb, true),
                mx,
                mh,
                wave_color_from_rgb(mrgb, true),
                cy,
            );
            push_aa_wave_segment(
                &mut mesh,
                mx,
                mh,
                wave_color_from_rgb(mrgb, false),
                p1.x,
                p1.h,
                wave_color_from_rgb(p1.rgb, false),
                cy,
            );
        } else {
            let c0 = wave_color_from_rgb(p0.rgb, p0.t < play_pos);
            let c1 = wave_color_from_rgb(p1.rgb, p1.t < play_pos);
            push_aa_wave_segment(&mut mesh, p0.x, p0.h, c0, p1.x, p1.h, c1, cy);
        }
    }

    painter.add(egui::Shape::mesh(mesh));
}

/// Renders fallback peak slices (before RGB analysis finishes) as a continuous anti-aliased mesh.
#[allow(clippy::too_many_arguments)]
fn render_continuous_peaks_mesh(
    painter: &egui::Painter,
    rect: Rect,
    peaks: &[f32],
    dur: f32,
    view_start: f32,
    view_end: f32,
    play_pos: f32,
    max_half_h: f32,
    cy: f32,
    played_col: Color32,
    unplayed_col: Color32,
) {
    let view_span = (view_end - view_start).max(1e-4);
    let w = rect.width().max(1.0);
    if peaks.len() < 2 || dur <= 0.0 {
        let h = (0.18 * max_half_h).max(1.5);
        let x0 = rect.min.x + ((0.0 - view_start) / view_span) * w;
        let x1 = rect.min.x + ((dur - view_start) / view_span) * w;
        let xp = rect.min.x + ((play_pos - view_start) / view_span) * w;
        let mut mesh = egui::Mesh::default();
        if xp > x0 {
            push_aa_wave_segment(&mut mesh, x0, h, played_col, xp.min(x1), h, played_col, cy);
        }
        if x1 > xp {
            push_aa_wave_segment(&mut mesh, xp.max(x0), h, unplayed_col, x1, h, unplayed_col, cy);
        }
        painter.add(egui::Shape::mesh(mesh));
        return;
    }

    let n = peaks.len();
    let bins_per_px = ((view_span / dur) * n as f32) / w;
    let mut stride: usize = 1;
    while (stride as f32) < bins_per_px * 0.75 && stride * 2 < n {
        stride *= 2;
    }
    let num_chunks = n.div_ceil(stride);
    let first_raw = ((view_start / dur) * n as f32 / stride as f32).floor() as isize;
    let last_raw = ((view_end / dur) * n as f32 / stride as f32).ceil() as isize;
    let first_chunk = (first_raw - 1).clamp(0, num_chunks.saturating_sub(1) as isize) as usize;
    let last_chunk = (last_raw + 1).clamp(0, num_chunks.saturating_sub(1) as isize) as usize;
    if last_chunk <= first_chunk {
        return;
    }

    let mut pts = Vec::with_capacity(last_chunk - first_chunk + 1);
    for c in first_chunk..=last_chunk {
        let k0 = c * stride;
        let k1 = (k0 + stride).min(n);
        let mut sum = 0.0f32;
        let mut peak = 0.0f32;
        for &p in &peaks[k0..k1] {
            sum += p;
            peak = peak.max(p);
        }
        let avg = sum / (k1 - k0).max(1) as f32;
        let amp = (peak * 0.65 + avg * 0.35).clamp(0.03, 1.0);
        let t = (((k0 + k1) as f32 * 0.5) / n as f32) * dur;
        let x = rect.min.x + ((t - view_start) / view_span) * w;
        let h = (amp * max_half_h).max(1.0);
        pts.push((t, x, h));
    }

    let mut mesh = egui::Mesh::default();
    for pair in pts.windows(2) {
        let (t0, x0, h0) = pair[0];
        let (t1, x1, h1) = pair[1];
        if t0 < play_pos && t1 > play_pos {
            let frac = ((play_pos - t0) / (t1 - t0).max(1e-6)).clamp(0.0, 1.0);
            let mx = x0 + (x1 - x0) * frac;
            let mh = h0 + (h1 - h0) * frac;
            push_aa_wave_segment(&mut mesh, x0, h0, played_col, mx, mh, played_col, cy);
            push_aa_wave_segment(&mut mesh, mx, mh, unplayed_col, x1, h1, unplayed_col, cy);
        } else {
            let c = if t0 < play_pos { played_col } else { unplayed_col };
            push_aa_wave_segment(&mut mesh, x0, h0, c, x1, h1, c, cy);
        }
    }
    painter.add(egui::Shape::mesh(mesh));
}

#[allow(clippy::too_many_arguments)]
fn render_waveform_scrubber(
    ui: &mut egui::Ui,
    deck: DeckId,
    rect: Rect,
    snap: &DeckSnapshot,
    hot_cues: [Option<f32>; 4],
    rgb_bins: Option<&[RgbWaveformBin]>,
    peaks: Option<&[f32]>,
    audio: &AudioEngine,
    deck_accent: Color32,
    surface: Color32,
    track_col: Color32,
    text_col: Color32,
    drop_hover: bool,
    overview_on_bottom: bool,
) -> (Rect, bool) {
    let has_track = snap.sound_id.is_some() && snap.duration_secs.is_finite() && snap.duration_secs > 0.0;

    let wf_bg = Color32::from_rgba_unmultiplied(
        (surface.r() as u16 * 3 / 4) as u8,
        (surface.g() as u16 * 3 / 4) as u8,
        (surface.b() as u16 * 3 / 4) as u8,
        255,
    );
    let painter = ui.painter();

    if drop_hover {
        painter.rect_filled(rect, CornerRadius::same(7), wf_bg);
        painter.rect_filled(
            rect,
            CornerRadius::same(7),
            Color32::from_rgba_unmultiplied(deck_accent.r(), deck_accent.g(), deck_accent.b(), 32),
        );
        painter.text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            format!("Release to load into {}", deck.label()),
            egui::FontId::proportional(13.0),
            deck_accent,
        );
        return (rect, false);
    }

    let loop_sel_id = egui::Id::new(("dj_wf_loop_sel", deck.index()));
    let drag_id = egui::Id::new(("dj_wf_drag", deck.index()));
    let track_id_key = egui::Id::new(("dj_wf_track_id", deck.index()));
    let prev_track_id: Option<String> = ui.ctx().data(|d| d.get_temp(track_id_key));
    if prev_track_id != snap.sound_id {
        ui.ctx().data_mut(|d| {
            d.remove::<(f32, f32)>(loop_sel_id);
            d.remove::<(f32, f32)>(drag_id);
            match snap.sound_id.clone() {
                Some(id) => d.insert_temp(track_id_key, id),
                None => d.remove::<String>(track_id_key),
            }
        });
    }

    if !has_track {
        painter.rect_filled(rect, CornerRadius::same(7), wf_bg);
        painter.line_segment(
            [
                Pos2::new(rect.min.x + 10.0, rect.center().y),
                Pos2::new(rect.max.x - 10.0, rect.center().y),
            ],
            Stroke::new(1.0_f32, dim_color(track_col, 0.35)),
        );
        painter.text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            format!("No track loaded on {}", deck.label()),
            egui::FontId::proportional(11.5),
            dim_color(text_col, 0.5),
        );
        return (rect, false);
    }

    let dur = snap.duration_secs.max(1e-4);
    let play_pos = if snap.position_secs.is_finite() {
        snap.position_secs.clamp(0.0, dur)
    } else {
        0.0
    };
    let play_frac = (play_pos / dur).clamp(0.0, 1.0);
    let cue_pos = if snap.cue_secs.is_finite() {
        snap.cue_secs.clamp(0.0, dur)
    } else {
        0.0
    };
    let cue_frac = (cue_pos / dur).clamp(0.0, 1.0);

    // Split waveform region into thin Overview Bar + main Zoomed Scrolling Waveform.
    let overview_h = (rect.height() * 0.24).clamp(15.0, 20.0);
    let gap = 2.5;
    let (overview_rect, zoom_rect) = if overview_on_bottom {
        let ov = Rect::from_min_max(
            Pos2::new(rect.min.x, (rect.max.y - overview_h).max(rect.min.y + 18.0)),
            rect.max,
        );
        let zm = Rect::from_min_max(
            rect.min,
            Pos2::new(rect.max.x, (ov.min.y - gap).max(rect.min.y + 1.0)),
        );
        (ov, zm)
    } else {
        let ov = Rect::from_min_size(rect.min, Vec2::new(rect.width(), overview_h));
        let zm = Rect::from_min_max(
            Pos2::new(rect.min.x, (ov.max.y + gap).min(rect.max.y - 1.0)),
            rect.max,
        );
        (ov, zm)
    };

    // Persistent per-deck zoom state (default 8.0s scrolling window when track is long enough).
    let zoom_id = egui::Id::new(("dj_wf_zoom", deck.index()));
    let mut zoom = ui
        .ctx()
        .data_mut(|d| *d.get_temp_mut_or(zoom_id, WaveformZoom::Seconds(WF_DEFAULT_ZOOM_SECS)));

    // Register waveform areas FIRST so the zoom overlay pill buttons win egui hit-testing on top.
    let overview_resp = ui.interact(
        overview_rect,
        ui.id().with(("dj_wf_overview", deck.index())),
        Sense::click_and_drag(),
    );
    let zoom_resp = ui.interact(
        zoom_rect,
        ui.id().with(("dj_waveform", deck.index())),
        Sense::click_and_drag(),
    );

    // Register compact zoom overlay pill buttons AFTER zoom_rect so they receive hover/clicks.
    let pill_w = 86.0;
    let pill_h = 18.0;
    let pill_rect = Rect::from_min_size(
        Pos2::new(zoom_rect.max.x - pill_w - 4.0, zoom_rect.min.y + 4.0),
        Vec2::new(pill_w, pill_h),
    );
    let z_minus_rect = Rect::from_min_size(pill_rect.min, Vec2::new(22.0, pill_h));
    let z_label_rect = Rect::from_min_size(
        Pos2::new(z_minus_rect.max.x, pill_rect.min.y),
        Vec2::new(42.0, pill_h),
    );
    let z_plus_rect = Rect::from_min_size(
        Pos2::new(z_label_rect.max.x, pill_rect.min.y),
        Vec2::new(22.0, pill_h),
    );
    let z_minus_resp = ui.interact(
        z_minus_rect,
        ui.id().with(("dj_wf_zminus", deck.index())),
        Sense::click(),
    );
    let z_label_resp = ui.interact(
        z_label_rect,
        ui.id().with(("dj_wf_zfit", deck.index())),
        Sense::click(),
    );
    let z_plus_resp = ui.interact(
        z_plus_rect,
        ui.id().with(("dj_wf_zplus", deck.index())),
        Sense::click(),
    );
    let pill_interacted = z_minus_resp.clicked()
        || z_label_resp.clicked()
        || z_plus_resp.clicked()
        || z_minus_resp.hovered()
        || z_label_resp.hovered()
        || z_plus_resp.hovered()
        || ui.rect_contains_pointer(pill_rect);

    if z_minus_resp.clicked() {
        zoom = zoom_out_step(zoom, dur);
        ui.ctx().request_repaint();
    } else if z_label_resp.clicked() {
        zoom = zoom_toggle_fit(zoom, dur);
        ui.ctx().request_repaint();
    } else if z_plus_resp.clicked() {
        zoom = zoom_in_step(zoom, dur);
        ui.ctx().request_repaint();
    }

    // Smooth mouse wheel / trackpad zoom when hovering zoomed waveform.
    let pointer_in_zoom = ui.rect_contains_pointer(zoom_rect);
    if pointer_in_zoom {
        let (pinch, scroll_y) = ui.input(|i| {
            let sy = if i.raw_scroll_delta.y.abs() > 0.01 {
                i.raw_scroll_delta.y
            } else {
                i.smooth_scroll_delta.y
            };
            (i.zoom_delta(), sy)
        });
        let scale_factor = if (pinch - 1.0).abs() > 0.01 {
            Some((1.0 / pinch.powf(1.5)).clamp(0.35, 2.85))
        } else if scroll_y.abs() > 0.1 {
            Some((-scroll_y * 0.0085).exp().clamp(0.35, 2.85))
        } else {
            None
        };
        if let Some(factor) = scale_factor && dur > WF_MIN_ZOOM_SECS + 0.2 {
            zoom = zoom_scale(zoom, factor, dur);
            ui.ctx().request_repaint();
        }
    }

    // Normalize effective zoom state (treat as Fit when track is very short or window covers track).
    let effective_window_secs = match zoom {
        WaveformZoom::Fit => None,
        WaveformZoom::Seconds(secs) => clamp_zoom_window(secs, dur),
    };
    let is_fit = effective_window_secs.is_none();
    ui.ctx().data_mut(|d| d.insert_temp(zoom_id, zoom));

    let (view_start, view_end, window_secs, play_x) = match effective_window_secs {
        None => (
            0.0,
            dur,
            dur,
            zoom_rect.min.x + play_frac * zoom_rect.width(),
        ),
        Some(win) => (
            play_pos - win * 0.5,
            play_pos + win * 0.5,
            win,
            zoom_rect.center().x,
        ),
    };
    let view_span = (view_end - view_start).max(1e-4);

    // ---- 1. Top Overview Bar (full track) ----
    let ov_p = painter.with_clip_rect(overview_rect);
    ov_p.rect_filled(overview_rect, CornerRadius::same(5), wf_bg);

    let trim_s_frac = (snap.trim_start_secs / dur).clamp(0.0, 1.0);
    let trim_e_frac = (snap.trim_end_secs / dur).clamp(0.0, 1.0);
    let ov_trim_x0 = overview_rect.min.x + trim_s_frac * overview_rect.width();
    let ov_trim_x1 = overview_rect.min.x + trim_e_frac * overview_rect.width();
    if ov_trim_x1 > ov_trim_x0 + 1.0
        && (trim_s_frac > 0.005 || trim_e_frac < 0.995 || snap.loop_enabled)
    {
        let loop_alpha = if snap.loop_enabled { 42 } else { 16 };
        ov_p.rect_filled(
            Rect::from_min_max(
                Pos2::new(ov_trim_x0, overview_rect.min.y),
                Pos2::new(ov_trim_x1, overview_rect.max.y),
            ),
            CornerRadius::ZERO,
            Color32::from_rgba_unmultiplied(
                deck_accent.r(),
                deck_accent.g(),
                deck_accent.b(),
                loop_alpha,
            ),
        );
    }

    let ov_cy = overview_rect.center().y;
    let ov_max_half_h = (overview_rect.height() * 0.42).max(3.0);
    ov_p.line_segment(
        [
            Pos2::new(overview_rect.min.x + 2.0, ov_cy),
            Pos2::new(overview_rect.max.x - 2.0, ov_cy),
        ],
        Stroke::new(1.0_f32, Color32::from_white_alpha(18)),
    );

    if let Some(bins) = rgb_bins
        && !bins.is_empty()
    {
        render_continuous_rgb_mesh(
            &ov_p,
            overview_rect,
            bins,
            dur,
            0.0,
            dur,
            play_pos,
            ov_max_half_h,
            ov_cy,
        );
    } else {
        let bars: &[f32] = peaks.unwrap_or(&[]);
        render_continuous_peaks_mesh(
            &ov_p,
            overview_rect,
            bars,
            dur,
            0.0,
            dur,
            play_pos,
            ov_max_half_h,
            ov_cy,
            dim_color(deck_accent, 0.72),
            dim_color(track_col, 0.48),
        );
    }

    // Overview custom loop / armed IN region
    let loop_emerald = Color32::from_rgb(52, 211, 153);
    let loop_amber = Color32::from_rgb(251, 191, 36);
    if let (Some(ls), Some(le)) = (snap.loop_start_secs, snap.loop_end_secs) {
        let lx0 = overview_rect.min.x + (ls / dur).clamp(0.0, 1.0) * overview_rect.width();
        let lx1 = overview_rect.min.x + (le / dur).clamp(0.0, 1.0) * overview_rect.width();
        if lx1 > lx0 + 0.5 {
            let alpha = if snap.loop_enabled { 56 } else { 22 };
            ov_p.rect_filled(
                Rect::from_min_max(
                    Pos2::new(lx0, overview_rect.min.y),
                    Pos2::new(lx1, overview_rect.max.y),
                ),
                CornerRadius::ZERO,
                Color32::from_rgba_unmultiplied(
                    loop_emerald.r(),
                    loop_emerald.g(),
                    loop_emerald.b(),
                    alpha,
                ),
            );
            let edge_col = if snap.loop_enabled {
                loop_emerald
            } else {
                dim_color(loop_emerald, 0.55)
            };
            ov_p.line_segment(
                [Pos2::new(lx0, overview_rect.min.y), Pos2::new(lx0, overview_rect.max.y)],
                Stroke::new(1.5_f32, edge_col),
            );
            ov_p.line_segment(
                [Pos2::new(lx1, overview_rect.min.y), Pos2::new(lx1, overview_rect.max.y)],
                Stroke::new(1.5_f32, edge_col),
            );
        }
    } else if let Some(ls) = snap.loop_start_secs {
        let lx = overview_rect.min.x + (ls / dur).clamp(0.0, 1.0) * overview_rect.width();
        ov_p.line_segment(
            [Pos2::new(lx, overview_rect.min.y), Pos2::new(lx, overview_rect.max.y)],
            Stroke::new(1.5_f32, loop_amber),
        );
    }

    // Highlighted viewport bracket on overview when zoomed.
    if !is_fit {
        let win_x0 = overview_rect.min.x + (view_start.clamp(0.0, dur) / dur) * overview_rect.width();
        let win_x1 = overview_rect.min.x + (view_end.clamp(0.0, dur) / dur) * overview_rect.width();
        let win_rect = Rect::from_min_max(
            Pos2::new(win_x0, overview_rect.min.y + 0.5),
            Pos2::new(win_x1.max(win_x0 + 2.0), overview_rect.max.y - 0.5),
        );
        ov_p.rect_filled(
            win_rect,
            CornerRadius::same(2),
            Color32::from_white_alpha(28),
        );
        ov_p.rect_stroke(
            win_rect,
            CornerRadius::same(2),
            Stroke::new(1.0_f32, Color32::from_white_alpha(170)),
            egui::StrokeKind::Inside,
        );
    }

    // Overview Cue & Hot Cue ticks.
    let cue_col = Color32::from_rgb(251, 191, 36);
    let ov_min_x = overview_rect.min.x + 1.0;
    let ov_max_x = (overview_rect.max.x - 1.0).max(ov_min_x);
    let ov_cue_x = (overview_rect.min.x + cue_frac * overview_rect.width()).clamp(ov_min_x, ov_max_x);
    ov_p.line_segment(
        [
            Pos2::new(ov_cue_x, overview_rect.min.y + 1.0),
            Pos2::new(ov_cue_x, overview_rect.max.y - 1.0),
        ],
        Stroke::new(1.5_f32, cue_col),
    );
    for (slot_idx, cue_opt) in hot_cues.iter().enumerate() {
        if let Some(t) = cue_opt {
            let hx = (overview_rect.min.x + (*t / dur).clamp(0.0, 1.0) * overview_rect.width())
                .clamp(ov_min_x, ov_max_x);
            ov_p.line_segment(
                [
                    Pos2::new(hx, overview_rect.min.y + 1.0),
                    Pos2::new(hx, overview_rect.max.y - 1.0),
                ],
                Stroke::new(1.5_f32, HOT_CUE_COLORS[slot_idx]),
            );
        }
    }
    let ov_play_x = (overview_rect.min.x + play_frac * overview_rect.width()).clamp(ov_min_x, ov_max_x);
    ov_p.line_segment(
        [
            Pos2::new(ov_play_x, overview_rect.min.y),
            Pos2::new(ov_play_x, overview_rect.max.y),
        ],
        Stroke::new(1.8_f32, Color32::WHITE),
    );

    // ---- 2. Main Zoomed Scrolling Waveform ----
    let zp = painter.with_clip_rect(zoom_rect);
    zp.rect_filled(zoom_rect, CornerRadius::same(7), wf_bg);

    let time_to_x = |t: f32| zoom_rect.min.x + ((t - view_start) / view_span) * zoom_rect.width();

    let trim_x0 = time_to_x(snap.trim_start_secs.clamp(0.0, dur));
    let trim_x1 = time_to_x(snap.trim_end_secs.clamp(0.0, dur));
    if trim_x1 > trim_x0 + 1.0 && (trim_s_frac > 0.005 || trim_e_frac < 0.995 || snap.loop_enabled)
    {
        let loop_alpha = if snap.loop_enabled { 36 } else { 14 };
        zp.rect_filled(
            Rect::from_min_max(
                Pos2::new(trim_x0.max(zoom_rect.min.x), zoom_rect.min.y),
                Pos2::new(trim_x1.min(zoom_rect.max.x), zoom_rect.max.y),
            ),
            CornerRadius::ZERO,
            Color32::from_rgba_unmultiplied(
                deck_accent.r(),
                deck_accent.g(),
                deck_accent.b(),
                loop_alpha,
            ),
        );
    }

    let max_half_h = (zoom_rect.height() * 0.42).max(6.0);
    let cy = zoom_rect.center().y;

    // Subtle horizontal center line (0.0) so quiet sections remain readable without visual noise.
    zp.line_segment(
        [
            Pos2::new(zoom_rect.min.x + 2.0, cy),
            Pos2::new(zoom_rect.max.x - 2.0, cy),
        ],
        Stroke::new(1.0_f32, Color32::from_white_alpha(18)),
    );

    if let Some(bins) = rgb_bins
        && !bins.is_empty()
    {
        render_continuous_rgb_mesh(
            &zp,
            zoom_rect,
            bins,
            dur,
            view_start,
            view_end,
            play_pos,
            max_half_h,
            cy,
        );
    } else {
        let bars: &[f32] = peaks.unwrap_or(&[]);
        render_continuous_peaks_mesh(
            &zp,
            zoom_rect,
            bars,
            dur,
            view_start,
            view_end,
            play_pos,
            max_half_h,
            cy,
            dim_color(deck_accent, 0.72),
            dim_color(track_col, 0.48),
        );
    }

    // BeatGrid ticks strictly from existing snap.grid(), accented on downbeats.
    if let Some(grid) = snap.grid() {
        let beat = 60.0 / grid.bpm;
        let spacing = zoom_rect.width() * beat / view_span;
        let step = (6.0 / spacing.max(1e-4)).ceil().max(1.0) as usize;
        let vis_s = view_start.max(0.0);
        let vis_e = view_end.min(dur);
        let i_start = (((vis_s - grid.offset_secs) / beat).floor().max(0.0)) as usize;
        let i_end = (((vis_e - grid.offset_secs) / beat).ceil().max(0.0)) as usize;
        let (first, stride) = match grid.downbeat {
            Some(accent) if step > 1 => {
                let st = step.div_ceil(4).saturating_mul(4);
                let rem = (i_start as isize - accent as isize).rem_euclid(4) as usize;
                let adj = if rem == 0 { i_start } else { i_start + (4 - rem) };
                (adj, st)
            }
            _ => {
                let rem = i_start % step;
                let adj = if rem == 0 { i_start } else { i_start + (step - rem) };
                (adj, step)
            }
        };
        let draw_guides = spacing >= 12.0;
        for i in (first..=i_end).step_by(stride) {
            let t = grid.offset_secs + i as f32 * beat;
            if t < 0.0 || t > dur {
                continue;
            }
            let x = time_to_x(t);
            let bar = grid.downbeat == Some((i % 4) as u8);
            if draw_guides {
                zp.line_segment(
                    [
                        Pos2::new(x, zoom_rect.min.y + 1.0),
                        Pos2::new(x, zoom_rect.max.y - 1.0),
                    ],
                    Stroke::new(
                        if bar { 1.2_f32 } else { 1.0_f32 },
                        Color32::from_white_alpha(if bar { 80 } else { 30 }),
                    ),
                );
            }
            let height = if bar { 12.0 } else { 7.0 };
            zp.line_segment(
                [
                    Pos2::new(x, zoom_rect.max.y - height),
                    Pos2::new(x, zoom_rect.max.y - 1.0),
                ],
                Stroke::new(
                    if bar { 1.5_f32 } else { 1.0_f32 },
                    Color32::from_white_alpha(if bar { 225 } else { 155 }),
                ),
            );
        }
    }

    // Cue marker (amber) if inside visible window.
    if cue_pos >= view_start - 0.1 && cue_pos <= view_end + 0.1 {
        let cue_x = time_to_x(cue_pos);
        zp.line_segment(
            [
                Pos2::new(cue_x, zoom_rect.min.y + 2.0),
                Pos2::new(cue_x, zoom_rect.max.y - 2.0),
            ],
            Stroke::new(1.5_f32, cue_col),
        );
        zp.add(egui::Shape::convex_polygon(
            vec![
                Pos2::new(cue_x - 4.0, zoom_rect.min.y + 2.0),
                Pos2::new(cue_x + 4.0, zoom_rect.min.y + 2.0),
                Pos2::new(cue_x, zoom_rect.min.y + 7.5),
            ],
            cue_col,
            Stroke::NONE,
        ));
    }

    // 4 Color-Coded Hot Cue flag markers inside visible window.
    for (slot_idx, cue_opt) in hot_cues.iter().enumerate() {
        if let Some(t) = cue_opt
            && *t >= view_start - 0.2
            && *t <= view_end + 0.2
        {
            let hc_x = time_to_x(*t);
            let hc_col = HOT_CUE_COLORS[slot_idx];
            zp.line_segment(
                [
                    Pos2::new(hc_x, zoom_rect.min.y + 2.0),
                    Pos2::new(hc_x, zoom_rect.max.y - 2.0),
                ],
                Stroke::new(1.5_f32, hc_col),
            );
            let flag =
                Rect::from_min_size(Pos2::new(hc_x, zoom_rect.min.y + 2.0), Vec2::new(10.0, 11.0));
            zp.rect_filled(flag, CornerRadius::same(2), hc_col);
            zp.text(
                flag.center(),
                egui::Align2::CENTER_CENTER,
                format!("{}", slot_idx + 1),
                egui::FontId::proportional(8.5),
                contrast_fg(hc_col),
            );
        }
    }

    // Custom loop region & live Shift+Drag beat-quantized preview on zoomed waveform
    let active_loop_sel: Option<(f32, f32)> = ui.ctx().data(|d| d.get_temp(loop_sel_id));
    if let (Some(ls), Some(le)) = (snap.loop_start_secs, snap.loop_end_secs) {
        let lx0 = time_to_x(ls.clamp(0.0, dur));
        let lx1 = time_to_x(le.clamp(0.0, dur));
        if lx1 > zoom_rect.min.x && lx0 < zoom_rect.max.x {
            let alpha = if snap.loop_enabled { 48 } else { 18 };
            let edge_col = if snap.loop_enabled {
                loop_emerald
            } else {
                dim_color(loop_emerald, 0.55)
            };
            let cx0 = lx0.max(zoom_rect.min.x);
            let cx1 = lx1.min(zoom_rect.max.x);
            if cx1 > cx0 {
                zp.rect_filled(
                    Rect::from_min_max(
                        Pos2::new(cx0, zoom_rect.min.y),
                        Pos2::new(cx1, zoom_rect.max.y),
                    ),
                    CornerRadius::ZERO,
                    Color32::from_rgba_unmultiplied(
                        loop_emerald.r(),
                        loop_emerald.g(),
                        loop_emerald.b(),
                        alpha,
                    ),
                );
            }
            if lx0 >= zoom_rect.min.x - 1.0 && lx0 <= zoom_rect.max.x + 1.0 {
                zp.line_segment(
                    [Pos2::new(lx0, zoom_rect.min.y), Pos2::new(lx0, zoom_rect.max.y)],
                    Stroke::new(2.0_f32, edge_col),
                );
            }
            if lx1 >= zoom_rect.min.x - 1.0 && lx1 <= zoom_rect.max.x + 1.0 {
                zp.line_segment(
                    [Pos2::new(lx1, zoom_rect.min.y), Pos2::new(lx1, zoom_rect.max.y)],
                    Stroke::new(2.0_f32, edge_col),
                );
            }
            let badge_txt = snap
                .loop_beats
                .map(format_loop_beats)
                .unwrap_or_else(|| "LOOP".to_string());
            let badge_w = if badge_txt.len() >= 4 { 32.0 } else { 24.0 };
            let badge_x = lx0.max(zoom_rect.min.x + 2.0);
            if badge_x + badge_w <= cx1 + 2.0 && badge_x + badge_w <= zoom_rect.max.x {
                let badge = Rect::from_min_size(
                    Pos2::new(badge_x + 2.0, zoom_rect.min.y + 3.0),
                    Vec2::new(badge_w, 13.0),
                );
                zp.rect_filled(badge, CornerRadius::same(3), edge_col);
                zp.text(
                    badge.center(),
                    egui::Align2::CENTER_CENTER,
                    badge_txt,
                    egui::FontId::monospace(8.5),
                    contrast_fg(loop_emerald),
                );
            }
        }
    } else if let Some(ls) = snap.loop_start_secs {
        let lx = time_to_x(ls.clamp(0.0, dur));
        if lx >= zoom_rect.min.x - 1.0 && lx <= zoom_rect.max.x + 1.0 {
            zp.line_segment(
                [Pos2::new(lx, zoom_rect.min.y), Pos2::new(lx, zoom_rect.max.y)],
                Stroke::new(2.0_f32, loop_amber),
            );
            let flag = Rect::from_min_size(
                Pos2::new(lx + 2.0, zoom_rect.min.y + 3.0),
                Vec2::new(18.0, 12.0),
            );
            zp.rect_filled(flag, CornerRadius::same(2), loop_amber);
            zp.text(
                flag.center(),
                egui::Align2::CENTER_CENTER,
                "IN",
                egui::FontId::monospace(8.0),
                contrast_fg(loop_amber),
            );
        }
    }

    if let Some((sel_a, sel_b)) = active_loop_sel
        && let Some((qs, qe, qbeats)) =
            crate::audio::mixer::quantize_loop_range_secs(sel_a, sel_b, snap.grid(), dur)
    {
        let px0 = time_to_x(qs).max(zoom_rect.min.x);
        let px1 = time_to_x(qe).min(zoom_rect.max.x);
        if px1 > px0 {
            let preview_rect = Rect::from_min_max(
                Pos2::new(px0, zoom_rect.min.y),
                Pos2::new(px1, zoom_rect.max.y),
            );
            zp.rect_filled(
                preview_rect,
                CornerRadius::ZERO,
                Color32::from_rgba_unmultiplied(
                    loop_emerald.r(),
                    loop_emerald.g(),
                    loop_emerald.b(),
                    68,
                ),
            );
            zp.rect_stroke(
                preview_rect,
                CornerRadius::ZERO,
                Stroke::new(1.5_f32, loop_emerald),
                StrokeKind::Inside,
            );
            let label = qbeats
                .map(|b| format!("LOOP {}", format_loop_beats(b)))
                .unwrap_or_else(|| "LOOP".to_string());
            let badge = Rect::from_min_size(
                Pos2::new(px0 + 3.0, zoom_rect.min.y + 3.0),
                Vec2::new(if label.len() > 6 { 54.0 } else { 36.0 }, 14.0),
            );
            zp.rect_filled(badge, CornerRadius::same(3), loop_emerald);
            zp.text(
                badge.center(),
                egui::Align2::CENTER_CENTER,
                label,
                egui::FontId::monospace(8.5),
                contrast_fg(loop_emerald),
            );
        }
    }

    // Clean crisp playhead (centered when zoomed) without harsh thick white glow.
    let zp_min_x = zoom_rect.min.x + 1.5;
    let zp_max_x = (zoom_rect.max.x - 1.5).max(zp_min_x);
    let clamped_play_x = play_x.clamp(zp_min_x, zp_max_x);
    let playhead_col = Color32::from_rgba_unmultiplied(245, 248, 255, 235);
    zp.line_segment(
        [
            Pos2::new(clamped_play_x, zoom_rect.min.y + 1.0),
            Pos2::new(clamped_play_x, zoom_rect.max.y - 1.0),
        ],
        Stroke::new(1.75_f32, playhead_col),
    );
    if !is_fit {
        zp.add(egui::Shape::convex_polygon(
            vec![
                Pos2::new(clamped_play_x - 3.5, zoom_rect.min.y + 1.0),
                Pos2::new(clamped_play_x + 3.5, zoom_rect.min.y + 1.0),
                Pos2::new(clamped_play_x, zoom_rect.min.y + 5.5),
            ],
            playhead_col,
            Stroke::NONE,
        ));
    }

    // ---- 3. Compact translucent zoom pill overlay ----
    let pill_bg = Color32::from_rgba_unmultiplied(12, 16, 24, 200);
    let pill_border = Color32::from_white_alpha(48);
    let pill_hover = Color32::from_white_alpha(38);
    painter.rect_filled(pill_rect, CornerRadius::same(5), pill_bg);
    if z_minus_resp.hovered() {
        painter.rect_filled(z_minus_rect, CornerRadius::same(5), pill_hover);
    }
    if z_label_resp.hovered() {
        painter.rect_filled(z_label_rect, CornerRadius::same(2), pill_hover);
    }
    if z_plus_resp.hovered() {
        painter.rect_filled(z_plus_rect, CornerRadius::same(5), pill_hover);
    }
    painter.rect_stroke(
        pill_rect,
        CornerRadius::same(5),
        Stroke::new(1.0_f32, pill_border),
        egui::StrokeKind::Inside,
    );
    painter.line_segment(
        [
            Pos2::new(z_minus_rect.max.x, pill_rect.min.y + 3.0),
            Pos2::new(z_minus_rect.max.x, pill_rect.max.y - 3.0),
        ],
        Stroke::new(1.0_f32, Color32::from_white_alpha(32)),
    );
    painter.line_segment(
        [
            Pos2::new(z_label_rect.max.x, pill_rect.min.y + 3.0),
            Pos2::new(z_label_rect.max.x, pill_rect.max.y - 3.0),
        ],
        Stroke::new(1.0_f32, Color32::from_white_alpha(32)),
    );
    painter.text(
        z_minus_rect.center(),
        egui::Align2::CENTER_CENTER,
        "−",
        egui::FontId::proportional(11.5),
        Color32::WHITE,
    );
    let display_zoom = if is_fit {
        WaveformZoom::Fit
    } else {
        WaveformZoom::Seconds(window_secs)
    };
    painter.text(
        z_label_rect.center(),
        egui::Align2::CENTER_CENTER,
        format_zoom_label(display_zoom, dur),
        egui::FontId::monospace(9.5),
        Color32::WHITE,
    );
    painter.text(
        z_plus_rect.center(),
        egui::Align2::CENTER_CENTER,
        "+",
        egui::FontId::proportional(11.5),
        Color32::WHITE,
    );

    // ---- 4. Pointer Scrub Interactions ----
    if (overview_resp.clicked() || overview_resp.dragged_by(egui::PointerButton::Primary))
        && let Some(pos) = overview_resp.interact_pointer_pos()
    {
        let target_frac = ((pos.x - overview_rect.min.x) / overview_rect.width().max(1.0)).clamp(0.0, 1.0);
        audio.deck_seek(deck, target_frac * dur);
        ui.ctx().request_repaint();
    }

    let shift_down = ui.input(|i| i.modifiers.shift);
    let primary_down = ui.input(|i| i.pointer.primary_down());
    let primary_dragged = zoom_resp.dragged_by(egui::PointerButton::Primary);
    let time_at_x = |x: f32| {
        (view_start + ((x - zoom_rect.min.x) / zoom_rect.width().max(1.0)) * view_span)
            .clamp(0.0, dur)
    };
    // Always continue/finalize an already-started Shift+Drag loop selection even if the pointer
    // crosses over the top-right zoom pill.
    if let Some((anchor, prev_cur)) = active_loop_sel {
        let cur = zoom_resp
            .interact_pointer_pos()
            .or_else(|| ui.input(|i| i.pointer.latest_pos()))
            .map(|p| time_at_x(p.x))
            .unwrap_or(prev_cur);
        if primary_dragged && primary_down {
            ui.ctx().data_mut(|d| d.insert_temp(loop_sel_id, (anchor, cur)));
            ui.ctx().request_repaint();
        } else if zoom_resp.drag_stopped() || !primary_down {
            let min_span_px = ((cur - anchor).abs() / view_span) * zoom_rect.width();
            if (cur - anchor).abs() >= 0.05 || min_span_px >= 6.0 {
                audio.deck_set_custom_loop_range(deck, anchor, cur);
            }
            ui.ctx().data_mut(|d| d.remove::<(f32, f32)>(loop_sel_id));
            ui.ctx().request_repaint();
        }
    } else if !pill_interacted {
        if zoom_resp.drag_started_by(egui::PointerButton::Primary)
            && shift_down
            && let Some(pos) = zoom_resp.interact_pointer_pos()
        {
            let t = time_at_x(pos.x);
            ui.ctx().data_mut(|d| d.insert_temp(loop_sel_id, (t, t)));
            ui.ctx().request_repaint();
        } else if is_fit {
            if (zoom_resp.clicked() || primary_dragged)
                && let Some(pos) = zoom_resp.interact_pointer_pos()
            {
                let target_frac =
                    ((pos.x - zoom_rect.min.x) / zoom_rect.width().max(1.0)).clamp(0.0, 1.0);
                audio.deck_seek(deck, target_frac * dur);
                ui.ctx().request_repaint();
            }
        } else {
            if zoom_resp.drag_started_by(egui::PointerButton::Primary)
                && let Some(pos) = zoom_resp.interact_pointer_pos()
            {
                ui.ctx().data_mut(|d| d.insert_temp(drag_id, (pos.x, play_pos)));
            }
            if primary_dragged
                && let Some(pos) = zoom_resp.interact_pointer_pos()
                && let Some((start_x, start_pos)) =
                    ui.ctx().data(|d| d.get_temp::<(f32, f32)>(drag_id))
            {
                let dx = pos.x - start_x;
                let target = (start_pos - (dx / zoom_rect.width().max(1.0)) * window_secs)
                    .clamp(0.0, dur);
                audio.deck_seek(deck, target);
                ui.ctx().request_repaint();
            } else {
                if !primary_down {
                    ui.ctx().data_mut(|d| d.remove::<(f32, f32)>(drag_id));
                }
                if zoom_resp.clicked()
                    && let Some(pos) = zoom_resp.interact_pointer_pos()
                {
                    let target = time_at_x(pos.x);
                    audio.deck_seek(deck, target);
                    ui.ctx().request_repaint();
                }
            }
        }
    } else if !primary_down {
        ui.ctx().data_mut(|d| d.remove::<(f32, f32)>(drag_id));
    }

    overview_resp
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text("Click or drag overview to jump");
    z_minus_resp
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text("Zoom out");
    z_label_resp
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text("Toggle Fit / Zoomed view");
    z_plus_resp
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text("Zoom in");
    zoom_resp
        .on_hover_cursor(if active_loop_sel.is_some() || shift_down {
            egui::CursorIcon::Text
        } else if is_fit {
            egui::CursorIcon::PointingHand
        } else {
            egui::CursorIcon::Grab
        })
        .on_hover_text(if is_fit {
            "Click or drag to scrub • Shift+Drag to beat-loop • Scroll to zoom"
        } else {
            "Drag to scrub • Click to jump • Shift+Drag to beat-loop • Scroll to zoom"
        });
    (zoom_rect, !is_fit)
}

fn format_loop_beats(beats: f32) -> String {
    if (beats - 0.25).abs() < 0.01 {
        "1/4B".to_string()
    } else if (beats - 0.5).abs() < 0.01 {
        "1/2B".to_string()
    } else {
        format!("{}B", beats.round() as u32)
    }
}

#[allow(clippy::too_many_arguments)]
fn render_performance_pads(
    ui: &mut egui::Ui,
    deck: DeckId,
    hc_row: Rect,
    roll_row: Rect,
    loop_row: Rect,
    snap: &DeckSnapshot,
    hot_cues: [Option<f32>; 4],
    audio: &AudioEngine,
    deck_accent: Color32,
    surface: Color32,
    text_col: Color32,
    midi_learn: &MidiLearnContext,
    action: &mut DjAction,
) {
    let loaded = snap.sound_id.is_some();
    let m_deck = deck_id_to_midi_deck(deck);
    let shift_down = ui.input(|i| i.modifiers.shift);

    // Per-deck clear-mode toggle armed by the '×' button next to Hot Cue 4
    let clear_mode_id = Id::new(("dj_hc_clear_mode", deck.index()));
    let mut clear_mode: bool = ui.data(|d| d.get_temp(clear_mode_id)).unwrap_or(false);
    if !loaded {
        clear_mode = false;
        ui.data_mut(|d| d.insert_temp(clear_mode_id, false));
    }

    // Row 1: 4 Large Tactile Color-Coded Hot Cue Pads + '×' Clear Toggle
    let pad_gap = 6.0;
    let clear_btn_w = 26.0;
    let pad_w = ((hc_row.width() - clear_btn_w - pad_gap * 4.0) / 4.0).max(28.0);
    let pad_h = hc_row.height().max(26.0);
    let mut hx = hc_row.min.x;

    for (slot_idx, cue_opt) in hot_cues.iter().enumerate() {
        let col = HOT_CUE_COLORS[slot_idx];
        let btn_rect = Rect::from_min_size(Pos2::new(hx, hc_row.min.y), Vec2::new(pad_w, pad_h));
        let resp = ui.interact(
            btn_rect,
            ui.id().with(("dj_hotcue_pad", deck.index(), slot_idx)),
            Sense::click(),
        );
        let (fill, fg, stroke) = match cue_opt {
            Some(_) => (
                if resp.hovered() {
                    brighten_color(col, 16)
                } else {
                    col
                },
                Color32::WHITE,
                if clear_mode {
                    Stroke::new(1.8_f32, Color32::from_rgb(248, 113, 113))
                } else {
                    Stroke::new(1.0_f32, Color32::from_white_alpha(38))
                },
            ),
            None => (
                Color32::from_rgba_unmultiplied(
                    (col.r() as u16 * 52 / 100 + surface.r() as u16 * 48 / 100) as u8,
                    (col.g() as u16 * 52 / 100 + surface.g() as u16 * 48 / 100) as u8,
                    (col.b() as u16 * 52 / 100 + surface.b() as u16 * 48 / 100) as u8,
                    if loaded { 225 } else { 115 },
                ),
                if loaded {
                    Color32::from_white_alpha(230)
                } else {
                    dim_color(text_col, 0.35)
                },
                Stroke::new(
                    1.0_f32,
                    if loaded {
                        dim_color(col, 0.65)
                    } else {
                        dim_color(text_col, 0.2)
                    },
                ),
            ),
        };
        ui.painter().rect_filled(btn_rect, CornerRadius::same(6), fill);
        ui.painter()
            .rect_stroke(btn_rect, CornerRadius::same(6), stroke, StrokeKind::Inside);

        let num_y = if cue_opt.is_some() && pad_h >= 34.0 {
            btn_rect.center().y - 5.0
        } else {
            btn_rect.center().y
        };
        ui.painter().text(
            Pos2::new(btn_rect.center().x, num_y),
            egui::Align2::CENTER_CENTER,
            format!("{}", slot_idx + 1),
            egui::FontId::proportional(13.0),
            fg,
        );
        if let Some(t) = cue_opt
            && pad_h >= 34.0
        {
            ui.painter().text(
                Pos2::new(btn_rect.center().x, btn_rect.center().y + 8.5),
                egui::Align2::CENTER_CENTER,
                format_mm_ss(*t),
                egui::FontId::monospace(8.5),
                Color32::from_white_alpha(210),
            );
        }

        let tip = match cue_opt {
            Some(t) => format!(
                "Hot Cue {} ({}) — Click to jump & play, Right-click / Shift+Click or arm × to clear",
                slot_idx + 1,
                format_mm_ss(*t)
            ),
            None => format!(
                "Hot Cue {} (Empty) — Click to store playhead ({})",
                slot_idx + 1,
                format_mm_ss(snap.position_secs)
            ),
        };
        let resp = resp.on_hover_text(tip);
        if midi_learn::handle_learn_response(
            ui,
            btn_rect,
            &resp,
            MidiTarget::DeckHotCue {
                deck: m_deck,
                slot: slot_idx as u8,
            },
            midi_learn,
            &mut action.midi_learn,
        ) {
            hx += pad_w + pad_gap;
            continue;
        }
        if loaded {
            let resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
            if resp.secondary_clicked()
                || (resp.clicked() && (shift_down || clear_mode) && cue_opt.is_some())
            {
                action.clear_hot_cue = Some((deck, slot_idx));
                if clear_mode {
                    ui.data_mut(|d| d.insert_temp(clear_mode_id, false));
                }
            } else if resp.clicked() {
                match cue_opt {
                    Some(target_secs) => {
                        audio.deck_cancel_delay_play(deck);
                        audio.deck_seek(deck, *target_secs);
                        audio.deck_play(deck);
                    }
                    None => {
                        action.set_hot_cue = Some((deck, slot_idx, snap.position_secs));
                    }
                }
            }
        }
        hx += pad_w + pad_gap;
    }

    // Clear-mode '×' toggle button
    let clr_rect = Rect::from_min_size(Pos2::new(hx, hc_row.min.y), Vec2::new(clear_btn_w, pad_h));
    let clr_resp = ui
        .interact(clr_rect, ui.id().with(("dj_hc_clear_btn", deck.index())), Sense::click())
        .on_hover_text(if clear_mode {
            "Clear mode active — click a Hot Cue pad to clear it (or click × to cancel)"
        } else {
            "Toggle Hot Cue clear mode"
        });
    let has_any_cue = hot_cues.iter().any(|c| c.is_some());
    let clr_red = Color32::from_rgb(220, 68, 72);
    let clr_fill = if clear_mode {
        clr_red
    } else if clr_resp.hovered() && has_any_cue {
        dim_color(clr_red, 0.28)
    } else {
        surface
    };
    let clr_fg = if clear_mode {
        Color32::WHITE
    } else if has_any_cue {
        text_col
    } else {
        dim_color(text_col, 0.35)
    };
    ui.painter().rect_filled(clr_rect, CornerRadius::same(6), clr_fill);
    ui.painter().rect_stroke(
        clr_rect,
        CornerRadius::same(6),
        Stroke::new(1.0_f32, if clear_mode { clr_red } else { Color32::from_white_alpha(26) }),
        StrokeKind::Inside,
    );
    ui.painter().text(
        clr_rect.center(),
        egui::Align2::CENTER_CENTER,
        "×",
        egui::FontId::proportional(14.0),
        clr_fg,
    );
    if has_any_cue && clr_resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
        ui.data_mut(|d| d.insert_temp(clear_mode_id, !clear_mode));
    }

    // Row 2: Momentary Beat-Synced Loop Roll (1/4, 1/2, 1, 4 beats) — full deck width
    let mut held_roll: Option<f32> = None;
    let lbl_w = 34.0;
    let lbl_gap = 6.0;
    let row_btn_gap = 6.0;
    let row_border = Stroke::new(1.0_f32, Color32::from_white_alpha(18));

    ui.painter().text(
        Pos2::new(roll_row.min.x, roll_row.center().y),
        egui::Align2::LEFT_CENTER,
        "ROLL",
        egui::FontId::proportional(9.5),
        dim_color(text_col, 0.68),
    );
    let roll_x0 = roll_row.min.x + lbl_w + lbl_gap;
    let roll_btns_w = (roll_row.max.x - roll_x0).max(80.0);
    let roll_btn_w = ((roll_btns_w - row_btn_gap * 3.0) / 4.0).max(24.0);
    let roll_btn_h = roll_row.height().clamp(22.0, 34.0);
    let roll_font_sz = if roll_btn_h >= 28.0 { 10.5 } else { 9.5 };
    let roll_y = roll_row.center().y - roll_btn_h * 0.5;
    let mut rx = roll_x0;

    for (slot_idx, &(label, beats)) in LOOP_ROLL_BEATS.iter().enumerate() {
        let w = if slot_idx == 3 {
            (roll_row.max.x - rx).max(roll_btn_w)
        } else {
            roll_btn_w
        };
        let btn_rect = Rect::from_min_size(Pos2::new(rx, roll_y), Vec2::new(w, roll_btn_h));
        let resp = ui.interact(
            btn_rect,
            ui.id().with(("dj_roll_btn", deck.index(), slot_idx)),
            Sense::click_and_drag(),
        );
        let held = ui.is_enabled()
            && !midi_learn.active
            && loaded
            && resp.is_pointer_button_down_on()
            && ui.input(|i| i.pointer.primary_down());
        if held {
            held_roll = Some(beats);
            ui.ctx().request_repaint();
        }
        let remote_active = loaded
            && snap
                .loop_roll_beats
                .is_some_and(|b| (b - beats).abs() <= 1e-3);
        let active = held || remote_active;
        let fill = if active {
            deck_accent
        } else if resp.hovered() && loaded {
            dim_color(deck_accent, 0.30)
        } else {
            surface
        };
        let fg = if active {
            contrast_fg(deck_accent)
        } else if loaded {
            text_col
        } else {
            dim_color(text_col, 0.35)
        };
        ui.painter().rect_filled(btn_rect, CornerRadius::same(5), fill);
        ui.painter()
            .rect_stroke(btn_rect, CornerRadius::same(5), row_border, StrokeKind::Inside);
        ui.painter().text(
            btn_rect.center(),
            egui::Align2::CENTER_CENTER,
            label,
            egui::FontId::monospace(roll_font_sz),
            fg,
        );
        let r = resp.on_hover_text(format!(
            "Hold for {label}-beat Slip Loop Roll (resumes in-time on release)"
        ));
        if !midi_learn::handle_learn_response(
            ui,
            btn_rect,
            &r,
            MidiTarget::DeckLoopRoll {
                deck: m_deck,
                slot: slot_idx as u8,
            },
            midi_learn,
            &mut action.midi_learn,
        ) && loaded
        {
            r.on_hover_cursor(egui::CursorIcon::PointingHand);
        }
        rx += w + row_btn_gap;
    }

    let cur_local_roll = if loaded { held_roll } else { None };
    let local_roll_key = Id::new(("dj_local_roll_held", deck.index()));
    let prev_local_roll: Option<f32> = ui.data(|d| d.get_temp(local_roll_key)).unwrap_or(None);
    let local_changed = match (cur_local_roll, prev_local_roll) {
        (Some(a), Some(b)) => (a - b).abs() > 1e-3,
        (None, None) => false,
        _ => true,
    };
    if local_changed {
        ui.data_mut(|d| {
            d.insert_temp(local_roll_key, cur_local_roll);
        });
        audio.deck_set_loop_roll(deck, cur_local_roll);
    }

    // Row 3: Beat-Quantized Custom Loop (IN / OUT / ÷2 / ×2 / Active Beat Badge) — full deck width
    let loop_emerald = Color32::from_rgb(52, 211, 153);
    let loop_amber = Color32::from_rgb(251, 191, 36);
    let has_in = snap.loop_start_secs.is_some();
    let has_custom = has_in && snap.loop_end_secs.is_some();
    let in_pending = has_in && !has_custom;

    ui.painter().text(
        Pos2::new(loop_row.min.x, loop_row.center().y),
        egui::Align2::LEFT_CENTER,
        "LOOP",
        egui::FontId::proportional(9.5),
        dim_color(text_col, 0.68),
    );
    let loop_x0 = loop_row.min.x + lbl_w + lbl_gap;
    let loop_btns_w = (loop_row.max.x - loop_x0).max(80.0);
    let loop_btn_w = ((loop_btns_w - row_btn_gap * 4.0) / 5.0).max(22.0);
    let loop_btn_h = loop_row.height().clamp(22.0, 34.0);
    let loop_font_sz = if loop_btn_h >= 28.0 { 10.5 } else { 9.5 };
    let loop_y = loop_row.center().y - loop_btn_h * 0.5;

    let draw_loop_btn = |ui: &mut egui::Ui, idx: usize, x: f32, w: f32, label: &str, enabled: bool, fill: Color32, fg: Color32, tip: &str, target: MidiTarget, learn_out: &mut MidiLearnAction| {
        let btn_rect = Rect::from_min_size(Pos2::new(x, loop_y), Vec2::new(w, loop_btn_h));
        let resp = ui.interact(
            btn_rect,
            ui.id().with(("dj_loop_row_btn", deck.index(), idx)),
            Sense::click(),
        );
        ui.painter().rect_filled(btn_rect, CornerRadius::same(5), fill);
        ui.painter()
            .rect_stroke(btn_rect, CornerRadius::same(5), row_border, StrokeKind::Inside);
        ui.painter().text(
            btn_rect.center(),
            egui::Align2::CENTER_CENTER,
            label,
            egui::FontId::monospace(loop_font_sz),
            fg,
        );
        let resp = resp.on_hover_text(tip);
        if midi_learn::handle_learn_response(ui, btn_rect, &resp, target, midi_learn, learn_out) {
            return None;
        }
        if enabled {
            Some(resp.on_hover_cursor(egui::CursorIcon::PointingHand))
        } else {
            Some(resp)
        }
    };

    let mut lx = loop_x0;
    let in_fill = if has_custom && snap.loop_enabled {
        loop_emerald
    } else if in_pending {
        loop_amber
    } else {
        surface
    };
    let in_fg = if (has_custom && snap.loop_enabled) || in_pending {
        contrast_fg(in_fill)
    } else if loaded {
        text_col
    } else {
        dim_color(text_col, 0.35)
    };
    if let Some(resp) = draw_loop_btn(
        ui,
        0,
        lx,
        loop_btn_w,
        "IN",
        loaded,
        in_fill,
        in_fg,
        "Set beat-snapped loop IN point at playhead",
        MidiTarget::DeckLoopIn(m_deck),
        &mut action.midi_learn,
    ) && loaded
        && resp.clicked()
    {
        audio.deck_set_loop_in(deck);
    }
    lx += loop_btn_w + row_btn_gap;

    let out_fill = if has_custom && snap.loop_enabled {
        loop_emerald
    } else {
        surface
    };
    let out_fg = if has_custom && snap.loop_enabled {
        contrast_fg(loop_emerald)
    } else if loaded {
        text_col
    } else {
        dim_color(text_col, 0.35)
    };
    if let Some(resp) = draw_loop_btn(
        ui,
        1,
        lx,
        loop_btn_w,
        "OUT",
        loaded,
        out_fill,
        out_fg,
        "Lock beat-quantized loop OUT point and start looping",
        MidiTarget::DeckLoopOut(m_deck),
        &mut action.midi_learn,
    ) && loaded
        && resp.clicked()
    {
        audio.deck_set_loop_out(deck);
    }
    lx += loop_btn_w + row_btn_gap;

    let scale_fg = if loaded {
        text_col
    } else {
        dim_color(text_col, 0.35)
    };
    if let Some(resp) = draw_loop_btn(
        ui,
        2,
        lx,
        loop_btn_w,
        "÷2",
        loaded,
        surface,
        scale_fg,
        "Halve beat-quantized loop length (or start a 2-beat loop)",
        MidiTarget::DeckLoopHalve(m_deck),
        &mut action.midi_learn,
    ) && loaded
        && resp.clicked()
    {
        audio.deck_scale_loop(deck, 0.5);
    }
    lx += loop_btn_w + row_btn_gap;

    if let Some(resp) = draw_loop_btn(
        ui,
        3,
        lx,
        loop_btn_w,
        "×2",
        loaded,
        surface,
        scale_fg,
        "Double beat-quantized loop length (or start a 4-beat loop)",
        MidiTarget::DeckLoopDouble(m_deck),
        &mut action.midi_learn,
    ) && loaded
        && resp.clicked()
    {
        audio.deck_scale_loop(deck, 2.0);
    }
    lx += loop_btn_w + row_btn_gap;

    let badge_txt = snap
        .loop_beats
        .map(format_loop_beats)
        .unwrap_or_else(|| if in_pending { "IN" } else { "--" }.to_string());
    let badge_fill = if has_custom && snap.loop_enabled {
        dim_color(loop_emerald, 0.30)
    } else if in_pending {
        dim_color(loop_amber, 0.25)
    } else {
        surface
    };
    let badge_fg = if has_custom && snap.loop_enabled {
        loop_emerald
    } else if in_pending {
        loop_amber
    } else {
        dim_color(text_col, 0.55)
    };
    let badge_w = (loop_row.max.x - lx).max(loop_btn_w);
    if let Some(badge_resp) = draw_loop_btn(
        ui,
        4,
        lx,
        badge_w,
        &badge_txt,
        has_in,
        badge_fill,
        badge_fg,
        if has_in {
            "Active loop beats — click or right-click to clear custom loop"
        } else {
            "No custom loop set"
        },
        MidiTarget::DeckLoopClear(m_deck),
        &mut action.midi_learn,
    ) && has_in
        && (badge_resp.clicked() || badge_resp.secondary_clicked())
    {
        audio.deck_clear_custom_loop(deck);
    }
}

#[allow(clippy::too_many_arguments)]
fn render_deck_transport(
    ui: &mut egui::Ui,
    deck: DeckId,
    rect: Rect,
    snap: &DeckSnapshot,
    audio: &AudioEngine,
    deck_accent: Color32,
    surface: Color32,
    text_col: Color32,
    midi_learn: &MidiLearnContext,
    action: &mut DjAction,
) {
    let loaded = snap.sound_id.is_some();
    let m_deck = deck_id_to_midi_deck(deck);
    let countdown_rem = audio.deck_delay_countdown_secs(deck);
    let gap = 5.0;
    let btn_w = ((rect.width() - gap * 4.0) / 5.0).max(36.0);
    let btn_h = rect.height().clamp(26.0, 40.0);
    let font_sz = if btn_h >= 34.0 { 11.5 } else { 10.5 };
    let mut x = rect.min.x;

    // 1. Play / Pause
    let play_rect = Rect::from_min_size(Pos2::new(x, rect.min.y), Vec2::new(btn_w, btn_h));
    let play_label = if snap.is_playing { "Pause" } else { "Play" };
    let play_fill = if snap.is_playing { deck_accent } else { surface };
    let play_fg = if snap.is_playing { contrast_fg(deck_accent) } else if loaded { text_col } else { dim_color(text_col, 0.4) };
    let play_resp = ui.interact(play_rect, ui.id().with(("dj_play", deck.index())), Sense::click());
    ui.painter().rect_filled(play_rect, CornerRadius::same(6), if play_resp.hovered() && loaded && !snap.is_playing { dim_color(deck_accent, 0.25) } else { play_fill });
    ui.painter().rect_stroke(play_rect, CornerRadius::same(6), Stroke::new(1.0_f32, Color32::from_white_alpha(20)), StrokeKind::Inside);
    ui.painter().text(play_rect.center(), egui::Align2::CENTER_CENTER, play_label, egui::FontId::proportional(font_sz + 0.5), play_fg);
    if !midi_learn::handle_learn_response(
        ui,
        play_rect,
        &play_resp,
        MidiTarget::DeckPlayPause(m_deck),
        midi_learn,
        &mut action.midi_learn,
    ) && loaded
        && play_resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked()
    {
        audio.deck_cancel_delay_play(deck);
        audio.deck_play_pause(deck);
    }
    x += btn_w + gap;

    // 2. Delay 3s
    let delay_rect = Rect::from_min_size(Pos2::new(x, rect.min.y), Vec2::new(btn_w, btn_h));
    let delay_active = countdown_rem.is_some();
    let delay_amber = Color32::from_rgb(245, 158, 11);
    let delay_label = if let Some(rem) = countdown_rem {
        format!("{rem:.1}s")
    } else if btn_w < 54.0 {
        "3s".to_string()
    } else {
        "Delay 3s".to_string()
    };
    let delay_enabled = delay_active || (loaded && !snap.is_playing);
    let delay_fill = if delay_active { delay_amber } else { surface };
    let delay_fg = if delay_active { contrast_fg(delay_amber) } else if delay_enabled { text_col } else { dim_color(text_col, 0.4) };
    let delay_tip = if delay_active {
        "Click to cancel delayed play countdown"
    } else {
        "Start a 3.0s countdown before playing this deck"
    };
    let delay_resp = ui
        .interact(delay_rect, ui.id().with(("dj_delay_play", deck.index())), Sense::click())
        .on_hover_text(delay_tip);
    ui.painter().rect_filled(delay_rect, CornerRadius::same(6), delay_fill);
    ui.painter().rect_stroke(
        delay_rect,
        CornerRadius::same(6),
        Stroke::new(1.0_f32, if delay_active { Color32::from_rgb(253, 224, 71) } else { Color32::from_white_alpha(20) }),
        StrokeKind::Inside,
    );
    ui.painter().text(delay_rect.center(), egui::Align2::CENTER_CENTER, delay_label, egui::FontId::proportional(font_sz), delay_fg);
    if !midi_learn::handle_learn_response(
        ui,
        delay_rect,
        &delay_resp,
        MidiTarget::DeckDelayPlay(m_deck),
        midi_learn,
        &mut action.midi_learn,
    ) && delay_enabled
        && delay_resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked()
    {
        audio.deck_toggle_delay_play(deck);
        ui.ctx().request_repaint();
    }
    x += btn_w + gap;

    // 3. Cue
    let cue_rect = Rect::from_min_size(Pos2::new(x, rect.min.y), Vec2::new(btn_w, btn_h));
    let cue_resp = ui
        .interact(cue_rect, ui.id().with(("dj_cue", deck.index())), Sense::click())
        .on_hover_text("Jump immediately to stored Cue point");
    ui.painter().rect_filled(cue_rect, CornerRadius::same(6), if cue_resp.hovered() && loaded { brighten_color(surface, 14) } else { surface });
    ui.painter().rect_stroke(cue_rect, CornerRadius::same(6), Stroke::new(1.0_f32, Color32::from_white_alpha(20)), StrokeKind::Inside);
    ui.painter().text(cue_rect.center(), egui::Align2::CENTER_CENTER, "Cue", egui::FontId::proportional(font_sz), if loaded { text_col } else { dim_color(text_col, 0.4) });
    if !midi_learn::handle_learn_response(
        ui,
        cue_rect,
        &cue_resp,
        MidiTarget::DeckCue(m_deck),
        midi_learn,
        &mut action.midi_learn,
    ) && loaded
        && cue_resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked()
    {
        audio.deck_jump_to_cue(deck);
    }
    x += btn_w + gap;

    // 4. Set Cue
    let set_rect = Rect::from_min_size(Pos2::new(x, rect.min.y), Vec2::new(btn_w, btn_h));
    let set_resp = ui
        .interact(set_rect, ui.id().with(("dj_set_cue", deck.index())), Sense::click())
        .on_hover_text("Save current playhead as Cue point");
    ui.painter().rect_filled(set_rect, CornerRadius::same(6), if set_resp.hovered() && loaded { brighten_color(surface, 14) } else { surface });
    ui.painter().rect_stroke(set_rect, CornerRadius::same(6), Stroke::new(1.0_f32, Color32::from_white_alpha(20)), StrokeKind::Inside);
    ui.painter().text(set_rect.center(), egui::Align2::CENTER_CENTER, if btn_w < 54.0 { "Set" } else { "Set Cue" }, egui::FontId::proportional(font_sz), if loaded { text_col } else { dim_color(text_col, 0.4) });
    if !midi_learn::handle_learn_response(
        ui,
        set_rect,
        &set_resp,
        MidiTarget::DeckSetCue(m_deck),
        midi_learn,
        &mut action.midi_learn,
    ) && loaded
        && set_resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked()
    {
        audio.deck_set_cue_point(deck);
    }
    x += btn_w + gap;

    // 5. Loop Toggle
    let loop_rect = Rect::from_min_size(Pos2::new(x, rect.min.y), Vec2::new((rect.max.x - x).max(btn_w), btn_h));
    let loop_fill = if snap.loop_enabled {
        if snap.loop_end_secs.is_some() {
            Color32::from_rgb(52, 211, 153)
        } else {
            deck_accent
        }
    } else {
        surface
    };
    let loop_fg = if snap.loop_enabled {
        contrast_fg(loop_fill)
    } else if loaded {
        text_col
    } else {
        dim_color(text_col, 0.4)
    };
    let loop_tip = if snap.loop_end_secs.is_some() {
        "Toggle custom beat-quantized loop (Right-click to clear)"
    } else {
        "Loop track between trim bounds (or full track)"
    };
    let loop_resp = ui
        .interact(loop_rect, ui.id().with(("dj_loop_btn", deck.index())), Sense::click())
        .on_hover_text(loop_tip);
    ui.painter().rect_filled(loop_rect, CornerRadius::same(6), loop_fill);
    ui.painter().rect_stroke(loop_rect, CornerRadius::same(6), Stroke::new(1.0_f32, Color32::from_white_alpha(20)), StrokeKind::Inside);
    ui.painter().text(loop_rect.center(), egui::Align2::CENTER_CENTER, "Loop", egui::FontId::proportional(font_sz), loop_fg);
    if !midi_learn::handle_learn_response(
        ui,
        loop_rect,
        &loop_resp,
        MidiTarget::DeckLoop(m_deck),
        midi_learn,
        &mut action.midi_learn,
    ) && loaded
    {
        let loop_resp = loop_resp.on_hover_cursor(egui::CursorIcon::PointingHand);
        if loop_resp.secondary_clicked() && snap.loop_start_secs.is_some() {
            audio.deck_clear_custom_loop(deck);
        } else if loop_resp.clicked() {
            audio.deck_toggle_loop(deck);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn render_vertical_pitch_strip(
    ui: &mut egui::Ui,
    deck: DeckId,
    rect: Rect,
    pitch: f32,
    current_nudge_mult: f32,
    loaded: bool,
    audio: &AudioEngine,
    deck_accent: Color32,
    surface: Color32,
    track_col: Color32,
    text_col: Color32,
    midi_learn: &MidiLearnContext,
    action: &mut DjAction,
) {
    let m_deck = deck_id_to_midi_deck(deck);
    let label_rect = Rect::from_min_size(rect.min, Vec2::new(rect.width(), 13.0));
    ui.painter().text(
        label_rect.center(),
        egui::Align2::CENTER_CENTER,
        "PITCH",
        egui::FontId::proportional(9.5),
        dim_color(text_col, 0.72),
    );

    let btn_h = (rect.height() * 0.072).clamp(18.0, 24.0);
    let reset_h = btn_h;
    let nudge_h = btn_h;
    let nudge_gap = 4.0;
    let reset_rect = Rect::from_min_max(
        Pos2::new(rect.min.x + 1.0, rect.max.y - reset_h),
        Pos2::new(rect.max.x - 1.0, rect.max.y),
    );
    let nudge_plus_rect = Rect::from_min_max(
        Pos2::new(rect.min.x + 1.0, reset_rect.min.y - nudge_gap - nudge_h),
        Pos2::new(rect.max.x - 1.0, reset_rect.min.y - nudge_gap),
    );
    let nudge_minus_rect = Rect::from_min_max(
        Pos2::new(rect.min.x + 1.0, nudge_plus_rect.min.y - nudge_gap - nudge_h),
        Pos2::new(rect.max.x - 1.0, nudge_plus_rect.min.y - nudge_gap),
    );
    let slider_top = label_rect.max.y + 4.0;
    let slider_bottom = (nudge_minus_rect.min.y - 5.0).max(slider_top);
    let slider_rect = Rect::from_min_max(
        Pos2::new(rect.min.x + 10.0, slider_top),
        Pos2::new(rect.max.x - 10.0, slider_bottom),
    );

    let mut cur_pitch = pitch;
    let tip = format!("{} Pitch: {:.2}x (double-click to reset)", deck.label(), pitch);
    if paint_vertical_fader(
        ui,
        ("dj_pitch", deck.index()),
        slider_rect,
        &mut cur_pitch,
        MIN_PLAYBACK_SPEED,
        MAX_PLAYBACK_SPEED,
        1.0,
        deck_accent,
        surface,
        track_col,
        &tip,
        Some(MidiTarget::DeckPitch(m_deck)),
        midi_learn,
        &mut action.midi_learn,
    ) {
        audio.deck_set_pitch(deck, cur_pitch);
    }

    let nudge_minus_held = paint_momentary_nudge_button(
        ui,
        ("dj_nudge_minus", deck.index()),
        nudge_minus_rect,
        "Nudge -",
        loaded,
        loaded && current_nudge_mult < 0.99,
        deck_accent,
        surface,
        text_col,
        "Hold to temporarily bend tempo -6% (phase align)",
        MidiTarget::DeckNudgeDown(m_deck),
        midi_learn,
        &mut action.midi_learn,
    );
    let nudge_plus_held = paint_momentary_nudge_button(
        ui,
        ("dj_nudge_plus", deck.index()),
        nudge_plus_rect,
        "Nudge +",
        loaded,
        loaded && current_nudge_mult > 1.01,
        deck_accent,
        surface,
        text_col,
        "Hold to temporarily bend tempo +6% (phase align)",
        MidiTarget::DeckNudgeUp(m_deck),
        midi_learn,
        &mut action.midi_learn,
    );

    let cur_local_nudge = if !loaded {
        1.0
    } else if nudge_minus_held && !nudge_plus_held {
        DECK_NUDGE_DOWN_MULTIPLIER
    } else if nudge_plus_held && !nudge_minus_held {
        DECK_NUDGE_UP_MULTIPLIER
    } else {
        1.0
    };
    let local_nudge_key = Id::new(("dj_local_nudge_held", deck.index()));
    let prev_local_nudge: f32 = ui.data(|d| d.get_temp(local_nudge_key)).unwrap_or(1.0);
    if (cur_local_nudge - prev_local_nudge).abs() > 1e-4 {
        ui.data_mut(|d| {
            d.insert_temp(local_nudge_key, cur_local_nudge);
        });
        audio.deck_set_nudge_multiplier(deck, cur_local_nudge);
    }

    let reset_resp = ui
        .interact(reset_rect, ui.id().with(("dj_pitch_reset", deck.index())), Sense::click())
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text("Reset pitch to 1.00x");
    let reset_bg = if (pitch - 1.0).abs() <= 0.005 {
        surface
    } else if reset_resp.hovered() {
        deck_accent
    } else {
        dim_color(deck_accent, 0.25)
    };
    let reset_fg = if reset_resp.hovered() && (pitch - 1.0).abs() > 0.005 {
        contrast_fg(deck_accent)
    } else {
        text_col
    };
    ui.painter().rect_filled(reset_rect, CornerRadius::same(4), reset_bg);
    ui.painter().text(
        reset_rect.center(),
        egui::Align2::CENTER_CENTER,
        "1.00x",
        egui::FontId::monospace(9.5),
        reset_fg,
    );
    if !midi_learn::handle_learn_response(
        ui,
        reset_rect,
        &reset_resp,
        MidiTarget::DeckPitchReset(m_deck),
        midi_learn,
        &mut action.midi_learn,
    ) && reset_resp.clicked()
    {
        audio.deck_set_pitch(deck, 1.0);
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_momentary_nudge_button(
    ui: &mut egui::Ui,
    id_salt: impl std::hash::Hash,
    rect: Rect,
    label: &str,
    enabled: bool,
    active_highlight: bool,
    deck_accent: Color32,
    surface: Color32,
    text_col: Color32,
    tooltip: &str,
    midi_target: MidiTarget,
    midi_learn: &MidiLearnContext,
    learn_out: &mut MidiLearnAction,
) -> bool {
    let sense = if enabled || midi_learn.active {
        Sense::click_and_drag()
    } else {
        Sense::hover()
    };
    let resp = ui
        .interact(rect, ui.id().with(id_salt), sense)
        .on_hover_text(tooltip);
    let resp = if enabled || midi_learn.active {
        resp.on_hover_cursor(egui::CursorIcon::PointingHand)
    } else {
        resp
    };
    let held = ui.is_enabled()
        && !midi_learn.active
        && enabled
        && resp.is_pointer_button_down_on()
        && ui.input(|i| i.pointer.primary_down());
    if held {
        ui.ctx().request_repaint();
    }
    let lit = held || active_highlight;
    let fill = if lit {
        deck_accent
    } else if enabled && resp.hovered() {
        dim_color(deck_accent, 0.32)
    } else {
        surface
    };
    let fg = if lit {
        contrast_fg(deck_accent)
    } else if enabled {
        text_col
    } else {
        dim_color(text_col, 0.35)
    };
    ui.painter().rect_filled(rect, CornerRadius::same(4), fill);
    ui.painter().text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        label,
        egui::FontId::proportional(9.5),
        fg,
    );
    if midi_learn::handle_learn_response(ui, rect, &resp, midi_target, midi_learn, learn_out) {
        return false;
    }
    held
}

#[allow(clippy::too_many_arguments)]
fn render_mixer_panel(
    ui: &mut egui::Ui,
    rect: Rect,
    audio: &AudioEngine,
    snap_a: &DeckSnapshot,
    snap_b: &DeckSnapshot,
    accent_a: Color32,
    accent_b: Color32,
    surface: Color32,
    card_bg: Color32,
    divider: Color32,
    track_col: Color32,
    text_col: Color32,
    midi_learn: &MidiLearnContext,
    action: &mut DjAction,
) {
    let painter = ui.painter();
    painter.rect_filled(rect, CornerRadius::same(10), card_bg);
    painter.rect_stroke(
        rect,
        CornerRadius::same(10),
        Stroke::new(1.0_f32, divider),
        StrokeKind::Inside,
    );

    let inner = rect.shrink(9.0);
    let header_rect = Rect::from_min_size(inner.min, Vec2::new(inner.width(), 16.0));
    painter.text(
        header_rect.center(),
        egui::Align2::CENTER_CENTER,
        "MIXER",
        egui::FontId::proportional(10.0),
        dim_color(text_col, 0.78),
    );

    let xfade_h = (inner.height() * 0.135).clamp(46.0, 54.0);
    let xfade_block_rect = Rect::from_min_max(
        Pos2::new(inner.min.x, (inner.max.y - xfade_h).max(header_rect.max.y + 80.0)),
        inner.max,
    );
    let strips_rect = Rect::from_min_max(
        Pos2::new(inner.min.x, header_rect.max.y + 6.0),
        Pos2::new(inner.max.x, (xfade_block_rect.min.y - 6.0).max(header_rect.max.y + 84.0)),
    );

    // Side-by-side Mixer Channel Strips (Deck A Left | Deck B Right)
    let strip_gap = 8.0;
    let strip_w = ((strips_rect.width() - strip_gap) * 0.5).max(80.0);
    let strip_a = Rect::from_min_size(strips_rect.min, Vec2::new(strip_w, strips_rect.height()));
    let strip_b = Rect::from_min_size(
        Pos2::new(strip_a.max.x + strip_gap, strips_rect.min.y),
        Vec2::new(strip_w, strips_rect.height()),
    );

    render_mixer_channel_strip(
        ui,
        DeckId::A,
        strip_a,
        snap_a,
        audio,
        accent_a,
        surface,
        divider,
        track_col,
        text_col,
        midi_learn,
        action,
    );
    render_mixer_channel_strip(
        ui,
        DeckId::B,
        strip_b,
        snap_b,
        audio,
        accent_b,
        surface,
        divider,
        track_col,
        text_col,
        midi_learn,
        action,
    );

    render_crossfader(
        ui,
        xfade_block_rect,
        audio,
        accent_a,
        accent_b,
        surface,
        track_col,
        text_col,
        midi_learn,
        action,
    );
}

#[allow(clippy::too_many_arguments)]
fn render_mixer_channel_strip(
    ui: &mut egui::Ui,
    deck: DeckId,
    rect: Rect,
    snap: &DeckSnapshot,
    audio: &AudioEngine,
    deck_accent: Color32,
    surface: Color32,
    divider: Color32,
    track_col: Color32,
    text_col: Color32,
    midi_learn: &MidiLearnContext,
    action: &mut DjAction,
) {
    let strip_bg = Color32::from_rgba_unmultiplied(
        surface.r(),
        surface.g(),
        surface.b(),
        90,
    );
    ui.painter().rect_filled(rect, CornerRadius::same(7), strip_bg);
    ui.painter().rect_stroke(
        rect,
        CornerRadius::same(7),
        Stroke::new(1.0_f32, dim_color(divider, 0.7)),
        StrokeKind::Inside,
    );

    let inner = rect.shrink(6.0);

    // 1. Full-width PFL Headphone button at top
    let top_btn_h = (inner.height() * 0.085).clamp(22.0, 28.0);
    let pfl_rect = Rect::from_min_size(inner.min, Vec2::new(inner.width(), top_btn_h));
    paint_pfl_button(
        ui,
        deck,
        pfl_rect,
        snap.pfl_cue,
        audio,
        deck_accent,
        surface,
        text_col,
        midi_learn,
        &mut action.midi_learn,
    );

    // 2. Below PFL: Left rotary knob column (HI+K, MID+K, LOW+K, FLT) | Right VOL fader + Peak meter
    // Both columns share the exact same capped height so faders stay balanced with the knob stack.
    let body_top = pfl_rect.max.y + 8.0;
    let avail_body_h = (inner.max.y - body_top).max(140.0);
    let rows = 4usize;
    let row_h = (avail_body_h / rows as f32).clamp(34.0, 62.0);
    let knob_diam = (row_h - 15.0).clamp(22.0, 38.0);
    let controls_h = (row_h * rows as f32).min(avail_body_h);
    let controls_top = body_top + (avail_body_h - controls_h) * 0.5;
    let controls_rect = Rect::from_min_size(
        Pos2::new(inner.min.x, controls_top),
        Vec2::new(inner.width(), controls_h),
    );
    let col_gap = 6.0;
    let knobs_w = (controls_rect.width() * 0.58).clamp(58.0, 92.0);
    let knobs_rect = Rect::from_min_size(controls_rect.min, Vec2::new(knobs_w, controls_rect.height()));
    let fader_area = Rect::from_min_max(
        Pos2::new(knobs_rect.max.x + col_gap, controls_rect.min.y),
        controls_rect.max,
    );

    let m_deck = deck_id_to_midi_deck(deck);
    let kill_sz = Vec2::new(18.0, 17.0);
    let kill_red = Color32::from_rgb(220, 60, 60);

    let eq_rows = [
        ("HI", EqBand::High, snap.eq_high_db, snap.kill_high, MidiTarget::DeckEqHigh(m_deck), MidiTarget::DeckKillHigh(m_deck)),
        ("MID", EqBand::Mid, snap.eq_mid_db, snap.kill_mid, MidiTarget::DeckEqMid(m_deck), MidiTarget::DeckKillMid(m_deck)),
        ("LOW", EqBand::Low, snap.eq_low_db, snap.kill_low, MidiTarget::DeckEqLow(m_deck), MidiTarget::DeckKillLow(m_deck)),
    ];

    for (i, (lbl, band, db, killed, eq_target, kill_target)) in eq_rows.into_iter().enumerate() {
        let row_rect = Rect::from_min_size(
            Pos2::new(knobs_rect.min.x, knobs_rect.min.y + i as f32 * row_h),
            Vec2::new(knobs_rect.width(), row_h),
        );
        let knob_slot = Rect::from_min_max(
            row_rect.min,
            Pos2::new((row_rect.max.x - kill_sz.x - 3.0).max(row_rect.min.x + 28.0), row_rect.max.y),
        );
        let kill_rect = Rect::from_center_size(
            Pos2::new(row_rect.max.x - kill_sz.x * 0.5, row_rect.center().y - 3.0),
            kill_sz,
        );

        let mut cur_db = db;
        let tip = format!("{} {} EQ: {:+.1} dB (drag vertically, double-click to reset)", deck.label(), lbl, db);
        let col = if killed { dim_color(deck_accent, 0.35) } else { deck_accent };
        if paint_rotary_knob(
            ui,
            ("dj_eq_knob", deck.index(), lbl),
            knob_slot,
            knob_diam,
            lbl,
            &mut cur_db,
            EQ_MIN_DB,
            EQ_MAX_DB,
            0.0,
            true,
            col,
            col,
            surface,
            track_col,
            if killed { Color32::from_rgb(248, 113, 113) } else { text_col },
            &tip,
            Some((eq_target, midi_learn, &mut action.midi_learn)),
        ) {
            audio.deck_set_eq(deck, band, cur_db);
        }

        let kill_resp = ui
            .interact(kill_rect, ui.id().with(("dj_eq_kill", deck.index(), lbl)), Sense::click())
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .on_hover_text(format!("{} {} Kill (-60 dB isolation)", deck.label(), lbl));
        let k_fill = if killed {
            kill_red
        } else if kill_resp.hovered() {
            dim_color(kill_red, 0.35)
        } else {
            surface
        };
        let k_fg = if killed { Color32::WHITE } else { dim_color(text_col, 0.78) };
        ui.painter().rect_filled(kill_rect, CornerRadius::same(4), k_fill);
        ui.painter().text(
            kill_rect.center(),
            egui::Align2::CENTER_CENTER,
            "K",
            egui::FontId::proportional(9.0),
            k_fg,
        );
        if !midi_learn::handle_learn_response(
            ui,
            kill_rect,
            &kill_resp,
            kill_target,
            midi_learn,
            &mut action.midi_learn,
        ) && kill_resp.clicked()
        {
            audio.deck_toggle_eq_kill(deck, band);
        }
    }

    // Filter knob (bi-directional LPF cyan / HPF orange)
    let flt_row_rect = Rect::from_min_size(
        Pos2::new(knobs_rect.min.x, knobs_rect.min.y + 3.0 * row_h),
        Vec2::new(knobs_rect.width(), row_h),
    );
    let flt_slot = Rect::from_min_max(
        flt_row_rect.min,
        Pos2::new((flt_row_rect.max.x - kill_sz.x - 3.0).max(flt_row_rect.min.x + 28.0), flt_row_rect.max.y),
    );
    let lpf_col = Color32::from_rgb(56, 189, 248);
    let hpf_col = Color32::from_rgb(245, 158, 66);
    let flt_lbl = if snap.filter < -0.02 {
        "LPF"
    } else if snap.filter > 0.02 {
        "HPF"
    } else {
        "FLT"
    };
    let flt_tip = if snap.filter < -0.02 {
        format!("{} Low-Pass Filter ({:.0}%) — double-click to bypass", deck.label(), -snap.filter * 100.0)
    } else if snap.filter > 0.02 {
        format!("{} High-Pass Filter ({:.0}%) — double-click to bypass", deck.label(), snap.filter * 100.0)
    } else {
        format!("{} LPF / HPF Filter (Bypassed — double-click to center)", deck.label())
    };
    let mut cur_flt = snap.filter;
    if paint_rotary_knob(
        ui,
        ("dj_flt_knob", deck.index()),
        flt_slot,
        knob_diam,
        flt_lbl,
        &mut cur_flt,
        -1.0,
        1.0,
        0.0,
        true,
        lpf_col,
        hpf_col,
        surface,
        track_col,
        if snap.filter < -0.02 {
            lpf_col
        } else if snap.filter > 0.02 {
            hpf_col
        } else {
            text_col
        },
        &flt_tip,
        Some((MidiTarget::DeckFilter(m_deck), midi_learn, &mut action.midi_learn)),
    ) {
        audio.deck_set_filter(deck, cur_flt);
    }

    // 3. Vertical Channel Volume Fader + Live Peak Meter
    let meter_w = 10.0;
    let vol_gap = 5.0;
    let vol_w = (fader_area.width() - meter_w - vol_gap).max(24.0);
    let vol_rect = Rect::from_min_size(fader_area.min, Vec2::new(vol_w, fader_area.height()));
    let meter_rect = Rect::from_min_size(
        Pos2::new(vol_rect.max.x + vol_gap, fader_area.min.y),
        Vec2::new(meter_w, fader_area.height()),
    );

    let vol_label = match deck {
        DeckId::A => "VOL A",
        DeckId::B => "VOL B",
    };
    render_channel_fader_col(
        ui,
        deck,
        vol_label,
        vol_rect,
        snap.gain,
        audio,
        deck_accent,
        surface,
        track_col,
        text_col,
        midi_learn,
        &mut action.midi_learn,
    );
    render_peak_meter(ui.painter(), meter_rect, snap.peak_level / DECK_MAX_GAIN, surface);
}

#[allow(clippy::too_many_arguments)]
fn paint_pfl_button(
    ui: &mut egui::Ui,
    deck: DeckId,
    rect: Rect,
    active: bool,
    audio: &AudioEngine,
    deck_accent: Color32,
    surface: Color32,
    text_col: Color32,
    midi_learn: &MidiLearnContext,
    learn_out: &mut MidiLearnAction,
) {
    let resp = ui
        .interact(rect, ui.id().with(("dj_pfl", deck.index())), Sense::click())
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text(format!(
            "{} PFL: hear this deck in headphones only. Mute it on the virtual cable.",
            deck.label()
        ));
    let fill = if active {
        deck_accent
    } else if resp.hovered() {
        dim_color(deck_accent, 0.28)
    } else {
        surface
    };
    let fg = if active {
        contrast_fg(deck_accent)
    } else {
        text_col
    };
    let p = ui.painter();
    p.rect_filled(rect, CornerRadius::same(4), fill);

    // Draw clean minimalist headphone glyph + PFL label centered across the button
    let label_w = 24.0;
    let icon_c = Pos2::new(rect.center().x - label_w * 0.5 - 3.0, rect.center().y + 0.5);
    p.circle_stroke(icon_c, 4.2, Stroke::new(1.3_f32, fg));
    p.rect_filled(
        Rect::from_min_size(Pos2::new(icon_c.x - 5.2, icon_c.y - 0.5), Vec2::new(2.1, 4.0)),
        CornerRadius::same(1),
        fg,
    );
    p.rect_filled(
        Rect::from_min_size(Pos2::new(icon_c.x + 3.1, icon_c.y - 0.5), Vec2::new(2.1, 4.0)),
        CornerRadius::same(1),
        fg,
    );
    p.rect_filled(
        Rect::from_min_max(
            Pos2::new(icon_c.x - 2.9, icon_c.y + 2.4),
            Pos2::new(icon_c.x + 2.9, icon_c.y + 5.8),
        ),
        CornerRadius::ZERO,
        fill,
    );

    p.text(
        Pos2::new(icon_c.x + 9.0, rect.center().y),
        egui::Align2::LEFT_CENTER,
        "PFL",
        egui::FontId::proportional(9.5),
        fg,
    );

    if !midi_learn::handle_learn_response(
        ui,
        rect,
        &resp,
        MidiTarget::DeckPfl(deck_id_to_midi_deck(deck)),
        midi_learn,
        learn_out,
    ) && resp.clicked()
    {
        audio.deck_toggle_pfl(deck);
    }
}

#[allow(clippy::too_many_arguments)]
fn render_channel_fader_col(
    ui: &mut egui::Ui,
    deck: DeckId,
    label: &str,
    rect: Rect,
    gain: f32,
    audio: &AudioEngine,
    deck_accent: Color32,
    surface: Color32,
    track_col: Color32,
    text_col: Color32,
    midi_learn: &MidiLearnContext,
    learn_out: &mut MidiLearnAction,
) {
    let top_rect = Rect::from_min_size(rect.min, Vec2::new(rect.width(), 14.0));
    let bot_rect = Rect::from_min_max(
        Pos2::new(rect.min.x, rect.max.y - 14.0),
        rect.max,
    );
    let fader_rect = Rect::from_min_max(
        Pos2::new(rect.min.x, top_rect.max.y + 4.0),
        Pos2::new(rect.max.x, (bot_rect.min.y - 4.0).max(top_rect.max.y + 30.0)),
    );

    ui.painter().text(
        top_rect.center(),
        egui::Align2::CENTER_CENTER,
        label,
        egui::FontId::proportional(9.5),
        dim_color(text_col, 0.78),
    );

    let mut cur_gain = gain;
    let tip = format!("{} Volume: {:.0}% (double-click to reset)", deck.label(), gain * 100.0);
    if paint_vertical_fader(
        ui,
        ("dj_gain", deck.index()),
        fader_rect,
        &mut cur_gain,
        DECK_MIN_GAIN,
        DECK_MAX_GAIN,
        1.0,
        deck_accent,
        surface,
        track_col,
        &tip,
        Some(MidiTarget::DeckVolume(deck_id_to_midi_deck(deck))),
        midi_learn,
        learn_out,
    ) {
        audio.deck_set_gain(deck, cur_gain);
    }

    ui.painter().text(
        bot_rect.center(),
        egui::Align2::CENTER_CENTER,
        format!("{:.0}%", gain * 100.0),
        egui::FontId::monospace(9.5),
        dim_color(text_col, 0.85),
    );
}

fn render_peak_meter(painter: &egui::Painter, rect: Rect, normalized_level: f32, surface: Color32) {
    let meter_rect = Rect::from_min_max(
        Pos2::new(rect.min.x, rect.min.y + 18.0),
        Pos2::new(rect.max.x, (rect.max.y - 18.0).max(rect.min.y + 42.0)),
    );
    painter.rect_filled(meter_rect, CornerRadius::same(4), surface);

    let segments = 12usize;
    let pad = 2.0;
    let inner = meter_rect.shrink(pad);
    let seg_gap = 2.0;
    let seg_h = ((inner.height() - seg_gap * (segments - 1) as f32) / segments as f32).max(2.0);
    let level = normalized_level.clamp(0.0, 1.0);
    let lit = (level * segments as f32).ceil() as usize;

    for i in 0..segments {
        let seg_top = inner.max.y - (i + 1) as f32 * seg_h - i as f32 * seg_gap;
        let seg_rect = Rect::from_min_size(
            Pos2::new(inner.min.x, seg_top),
            Vec2::new(inner.width(), seg_h),
        );
        let active_col = if i >= 10 {
            Color32::from_rgb(248, 113, 113)
        } else if i >= 7 {
            Color32::from_rgb(251, 191, 36)
        } else {
            Color32::from_rgb(52, 211, 153)
        };
        let fill = if i < lit {
            active_col
        } else {
            dim_color(active_col, 0.14)
        };
        painter.rect_filled(seg_rect, CornerRadius::same(1), fill);
    }
}

#[allow(clippy::too_many_arguments)]
fn render_crossfader(
    ui: &mut egui::Ui,
    rect: Rect,
    audio: &AudioEngine,
    accent_a: Color32,
    accent_b: Color32,
    surface: Color32,
    track_col: Color32,
    text_col: Color32,
    midi_learn: &MidiLearnContext,
    action: &mut DjAction,
) {
    let label_rect = Rect::from_min_size(rect.min, Vec2::new(rect.width(), 16.0));
    let xfade = audio.crossfader();
    let status_text = if xfade.abs() < 0.03 {
        "XFADE (CENTER)".to_string()
    } else if xfade < 0.0 {
        format!("XFADE A {:.0}%", (-xfade) * 100.0)
    } else {
        format!("XFADE B {:.0}%", xfade * 100.0)
    };

    let p = ui.painter();
    p.text(
        Pos2::new(label_rect.min.x + 2.0, label_rect.center().y),
        egui::Align2::LEFT_CENTER,
        "A",
        egui::FontId::proportional(10.5),
        accent_a,
    );
    p.text(
        label_rect.center(),
        egui::Align2::CENTER_CENTER,
        status_text,
        egui::FontId::monospace(9.5),
        dim_color(text_col, 0.8),
    );
    p.text(
        Pos2::new(label_rect.max.x - 2.0, label_rect.center().y),
        egui::Align2::RIGHT_CENTER,
        "B",
        egui::FontId::proportional(10.5),
        accent_b,
    );

    let slider_rect = Rect::from_min_max(
        Pos2::new(rect.min.x, label_rect.max.y + 6.0),
        Pos2::new(rect.max.x, (label_rect.max.y + 36.0).min(rect.max.y)),
    );
    let resp = ui.interact(
        slider_rect.expand(4.0),
        ui.id().with("dj_crossfader"),
        Sense::click_and_drag(),
    );

    let cap_w = 18.0;
    let usable_min = slider_rect.min.x + cap_w * 0.5 + 4.0;
    let usable_max = (slider_rect.max.x - cap_w * 0.5 - 4.0).max(usable_min + 1.0);
    let cy = slider_rect.center().y;

    let painter = ui.painter();
    painter.rect_filled(slider_rect, CornerRadius::same(7), surface);
    painter.line_segment(
        [Pos2::new(usable_min, cy), Pos2::new(usable_max, cy)],
        Stroke::new(3.0_f32, dim_color(track_col, 0.6)),
    );

    // Center notch and evenly spaced side ticks
    let cx = (usable_min + usable_max) * 0.5;
    for t in 0..=10 {
        let tx = usable_min + (t as f32 / 10.0) * (usable_max - usable_min);
        let tick_h = if t == 5 { 6.0 } else { 3.5 };
        painter.line_segment(
            [Pos2::new(tx, slider_rect.min.y + tick_h - 1.0), Pos2::new(tx, slider_rect.min.y + 2.0)],
            Stroke::new(1.0_f32, dim_color(text_col, if t == 5 { 0.55 } else { 0.25 })),
        );
        painter.line_segment(
            [Pos2::new(tx, slider_rect.max.y - 2.0), Pos2::new(tx, slider_rect.max.y - tick_h + 1.0)],
            Stroke::new(1.0_f32, dim_color(text_col, if t == 5 { 0.55 } else { 0.25 })),
        );
    }
    painter.line_segment(
        [Pos2::new(cx, slider_rect.min.y + 2.0), Pos2::new(cx, slider_rect.max.y - 2.0)],
        Stroke::new(1.5_f32, dim_color(text_col, 0.45)),
    );

    let frac = (xfade.clamp(-1.0, 1.0) + 1.0) * 0.5;
    let cap_x = usable_min + frac * (usable_max - usable_min);
    let cap_rect = Rect::from_center_size(
        Pos2::new(cap_x, cy),
        Vec2::new(cap_w, (slider_rect.height() - 6.0).max(16.0)),
    );
    let cap_accent = if xfade < -0.05 {
        accent_a
    } else if xfade > 0.05 {
        accent_b
    } else {
        text_col
    };
    painter.rect_filled(cap_rect, CornerRadius::same(4), text_col);
    painter.line_segment(
        [Pos2::new(cap_x, cap_rect.min.y + 3.0), Pos2::new(cap_x, cap_rect.max.y - 3.0)],
        Stroke::new(2.0_f32, cap_accent),
    );

    if !midi_learn::handle_learn_response(
        ui,
        slider_rect,
        &resp,
        MidiTarget::Crossfader,
        midi_learn,
        &mut action.midi_learn,
    ) {
        if resp.double_clicked() {
            audio.set_crossfader(0.0);
        } else if (resp.clicked() || resp.dragged())
            && let Some(pos) = resp.interact_pointer_pos()
        {
            let next = (((pos.x - usable_min) / (usable_max - usable_min)) * 2.0 - 1.0).clamp(-1.0, 1.0);
            audio.set_crossfader(next);
        }
    }

    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text("Crossfader A <-> B (double-click to reset to center)");
}

#[allow(clippy::too_many_arguments)]
fn paint_vertical_fader(
    ui: &mut egui::Ui,
    id_salt: impl std::hash::Hash,
    rect: Rect,
    value: &mut f32,
    min: f32,
    max: f32,
    default_val: f32,
    accent: Color32,
    surface: Color32,
    track_col: Color32,
    tooltip: &str,
    midi_target: Option<MidiTarget>,
    midi_learn: &MidiLearnContext,
    learn_out: &mut MidiLearnAction,
) -> bool {
    let mut changed = false;
    let resp = ui.interact(rect.expand(4.0), ui.id().with(id_salt), Sense::click_and_drag());

    let thumb_h = 12.0;
    let track_top = rect.min.y + thumb_h * 0.5 + 3.0;
    let track_bot = (rect.max.y - thumb_h * 0.5 - 3.0).max(track_top + 1.0);
    let cx = rect.center().x;
    let span = (max - min).max(1e-4);

    if !midi_learn.active {
        if resp.double_clicked() {
            *value = default_val;
            changed = true;
        } else if (resp.clicked() || resp.dragged())
            && let Some(pos) = resp.interact_pointer_pos()
        {
            let frac = 1.0 - ((pos.y - track_top) / (track_bot - track_top)).clamp(0.0, 1.0);
            *value = (min + frac * span).clamp(min, max);
            changed = true;
        }
    }

    let frac = ((*value - min) / span).clamp(0.0, 1.0);
    let knob_y = track_bot - frac * (track_bot - track_top);
    let def_frac = ((default_val - min) / span).clamp(0.0, 1.0);
    let def_y = track_bot - def_frac * (track_bot - track_top);

    let painter = ui.painter();
    painter.rect_filled(rect, CornerRadius::same(6), surface);
    painter.line_segment(
        [Pos2::new(cx, track_top), Pos2::new(cx, track_bot)],
        Stroke::new(3.0_f32, dim_color(track_col, 0.55)),
    );
    painter.line_segment(
        [Pos2::new(cx - 8.0, def_y), Pos2::new(cx + 8.0, def_y)],
        Stroke::new(1.2_f32, dim_color(text_col_for_track(track_col), 0.5)),
    );
    if track_bot > knob_y {
        painter.line_segment(
            [Pos2::new(cx, track_bot), Pos2::new(cx, knob_y)],
            Stroke::new(3.5_f32, accent),
        );
    }

    let knob_rect = Rect::from_center_size(
        Pos2::new(cx, knob_y),
        Vec2::new((rect.width() - 6.0).clamp(16.0, 28.0), thumb_h),
    );
    painter.rect_filled(knob_rect, CornerRadius::same(3), Color32::WHITE);
    painter.line_segment(
        [Pos2::new(knob_rect.min.x + 3.0, knob_y), Pos2::new(knob_rect.max.x - 3.0, knob_y)],
        Stroke::new(1.5_f32, accent),
    );

    let resp = resp
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text(tooltip);
    if let Some(target) = midi_target
        && midi_learn::handle_learn_response(ui, rect, &resp, target, midi_learn, learn_out)
    {
        return false;
    }
    changed
}

#[allow(clippy::too_many_arguments)]
fn render_library_dock(
    ui: &mut egui::Ui,
    rect: Rect,
    config: &AppConfig,
    audio: &AudioEngine,
    thumbnails: &mut ThumbnailLoader,
    snap_a: &DeckSnapshot,
    snap_b: &DeckSnapshot,
    drop_a_rects: [Rect; 2],
    drop_b_rects: [Rect; 2],
    accent_a: Color32,
    accent_b: Color32,
    surface: Color32,
    card_bg: Color32,
    card_hover: Color32,
    divider: Color32,
    text_col: Color32,
    midi_learn: &MidiLearnContext,
    action: &mut DjAction,
) {
    let painter = ui.painter();
    painter.rect_filled(rect, CornerRadius::same(10), surface);
    painter.rect_stroke(
        rect,
        CornerRadius::same(10),
        Stroke::new(1.0_f32, divider),
        StrokeKind::Inside,
    );

    let inner = rect.shrink(10.0);
    let header_rect = Rect::from_min_size(inner.min, Vec2::new(inner.width(), 18.0));
    painter.text(
        Pos2::new(header_rect.min.x, header_rect.center().y),
        egui::Align2::LEFT_CENTER,
        "Sound Library & Quick Jingle Dock",
        egui::FontId::proportional(11.5),
        text_col,
    );
    painter.text(
        Pos2::new(header_rect.max.x, header_rect.center().y),
        egui::Align2::RIGHT_CENTER,
        "Click to trigger jingle • Drag onto Deck A / B or click A / B",
        egui::FontId::proportional(10.0),
        dim_color(text_col, 0.58),
    );

    let scroll_rect = Rect::from_min_max(
        Pos2::new(inner.min.x, header_rect.max.y + 6.0),
        inner.max,
    );

    let drag_key = Id::new("wawefx_dj_pad_drag");
    let primary_down = ui.input(|i| i.pointer.primary_down());
    let pointer_pos = ui.input(|i| i.pointer.interact_pos().or(i.pointer.latest_pos()));

    if config.sounds.is_empty() {
        ui.painter().text(
            scroll_rect.center(),
            egui::Align2::CENTER_CENTER,
            "No sounds yet — click (+) in the toolbar or drop audio/video files to add pads.",
            egui::FontId::proportional(12.0),
            dim_color(text_col, 0.6),
        );
        ui.data_mut(|d| d.remove::<DjPadDragState>(drag_key));
        return;
    }

    let tile_h = (scroll_rect.height() - 8.0).clamp(58.0, 92.0);
    let tile_w = (tile_h * 1.35).clamp(104.0, 124.0);
    let active_jingle_id = audio.active_sound_id();

    ui.allocate_new_ui(egui::UiBuilder::new().max_rect(scroll_rect), |ui| {
        egui::ScrollArea::horizontal()
            .id_salt("dj_library_dock_scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    for (pad_idx, sound) in config.sounds.iter().enumerate() {
                        render_dock_tile(
                            ui,
                            pad_idx,
                            sound,
                            tile_w,
                            tile_h,
                            thumbnails,
                            active_jingle_id.as_deref() == Some(sound.id.as_str()),
                            snap_a.sound_id.as_deref() == Some(sound.id.as_str()),
                            snap_b.sound_id.as_deref() == Some(sound.id.as_str()),
                            accent_a,
                            accent_b,
                            card_bg,
                            card_hover,
                            divider,
                            text_col,
                            drag_key,
                            midi_learn,
                            action,
                        );
                    }
                });
            });
    });

    // Manage active drag overlay and drop-to-deck completion
    let allow_drag = ui.is_enabled() && !midi_learn.active;
    if !allow_drag {
        ui.data_mut(|d| d.remove::<DjPadDragState>(drag_key));
    } else if let Some(ref mut drag) = ui.data(|d| d.get_temp::<DjPadDragState>(drag_key)) {
        if primary_down {
            if !drag.active
                && let Some(pos) = pointer_pos
                && pos.distance(drag.press_pos) > 6.0
            {
                drag.active = true;
            }
            if drag.active
                && let Some(pos) = pointer_pos
            {
                let over_a = drop_a_rects.iter().any(|r| r.contains(pos));
                let over_b = drop_b_rects.iter().any(|r| r.contains(pos));
                let target_label = if over_a {
                    format!("Load '{}' -> Deck A", drag.title)
                } else if over_b {
                    format!("Load '{}' -> Deck B", drag.title)
                } else {
                    format!("Drag onto Deck A or Deck B: {}", drag.title)
                };
                let ghost_painter = ui
                    .ctx()
                    .layer_painter(LayerId::new(Order::Tooltip, Id::new("dj_drag_ghost")));
                let pill = Rect::from_center_size(
                    pos + Vec2::new(14.0, -16.0),
                    Vec2::new(210.0, 26.0),
                );
                let pill_accent = if over_a {
                    accent_a
                } else if over_b {
                    accent_b
                } else {
                    divider
                };
                ghost_painter.rect_filled(pill, CornerRadius::same(8), card_hover);
                ghost_painter.rect_stroke(
                    pill,
                    CornerRadius::same(8),
                    Stroke::new(1.5_f32, pill_accent),
                    StrokeKind::Inside,
                );
                ghost_painter.text(
                    pill.center(),
                    egui::Align2::CENTER_CENTER,
                    target_label,
                    egui::FontId::proportional(11.0),
                    text_col,
                );
            }
            ui.data_mut(|d| d.insert_temp(drag_key, drag.clone()));
        } else {
            if drag.active
                && let Some(pos) = pointer_pos
            {
                if drop_a_rects.iter().any(|r| r.contains(pos)) {
                    action.load_deck = Some((DeckId::A, drag.sound_id.clone()));
                } else if drop_b_rects.iter().any(|r| r.contains(pos)) {
                    action.load_deck = Some((DeckId::B, drag.sound_id.clone()));
                }
            }
            ui.data_mut(|d| d.remove::<DjPadDragState>(drag_key));
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn render_dock_tile(
    ui: &mut egui::Ui,
    pad_idx: usize,
    sound: &SoundItem,
    tile_w: f32,
    tile_h: f32,
    thumbnails: &mut ThumbnailLoader,
    is_jingle_playing: bool,
    loaded_a: bool,
    loaded_b: bool,
    accent_a: Color32,
    accent_b: Color32,
    card_bg: Color32,
    card_hover: Color32,
    divider: Color32,
    text_col: Color32,
    drag_key: Id,
    midi_learn: &MidiLearnContext,
    action: &mut DjAction,
) {
    let (rect, tile_resp) = ui.allocate_exact_size(Vec2::new(tile_w, tile_h), Sense::click_and_drag());
    let hovered = tile_resp.hovered();
    let is_visible = rect.intersects(ui.clip_rect());

    let bg = if hovered { card_hover } else { card_bg };
    let painter = ui.painter();
    painter.rect_filled(rect, CornerRadius::same(7), bg);

    let cover_tex = if is_visible {
        thumbnails.texture_for(ui.ctx(), sound)
    } else {
        None
    };
    let has_cover = cover_tex.is_some();
    if let Some(tex) = cover_tex {
        let img_rect = rect.shrink(1.0);
        painter.image(
            tex.id(),
            img_rect,
            Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
            Color32::WHITE,
        );
        // Dark bottom scrim so title remains legible over bright cover images
        let scrim = Rect::from_min_max(
            Pos2::new(img_rect.min.x, img_rect.max.y - 26.0),
            img_rect.max,
        );
        painter.rect_filled(
            scrim,
            CornerRadius {
                nw: 0,
                ne: 0,
                sw: 6,
                se: 6,
            },
            Color32::from_black_alpha(175),
        );
    }

    let stroke = if is_jingle_playing {
        Stroke::new(2.0_f32, accent_a)
    } else if hovered {
        Stroke::new(1.4_f32, dim_color(text_col, 0.55))
    } else {
        Stroke::new(1.0_f32, divider)
    };
    painter.rect_stroke(rect, CornerRadius::same(7), stroke, StrokeKind::Inside);

    // Compact A / B load pills at top corners (disabled during MIDI Learn so they don't steal clicks)
    let pill_sz = Vec2::new(20.0, 16.0);
    let btn_a_rect = Rect::from_min_size(rect.min + Vec2::splat(4.0), pill_sz);
    let btn_b_rect = Rect::from_min_size(
        Pos2::new(rect.max.x - pill_sz.x - 4.0, rect.min.y + 4.0),
        pill_sz,
    );

    let (a_resp, b_resp) = if midi_learn.active {
        (None, None)
    } else {
        let a = ui
            .interact(btn_a_rect, ui.id().with(("dj_load_a", &sound.id)), Sense::click())
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .on_hover_text(format!("Load '{}' onto Deck A", sound.title));
        let b = ui
            .interact(btn_b_rect, ui.id().with(("dj_load_b", &sound.id)), Sense::click())
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .on_hover_text(format!("Load '{}' onto Deck B", sound.title));
        (Some(a), Some(b))
    };

    let show_pills = !midi_learn.active
        && (hovered
            || loaded_a
            || loaded_b
            || a_resp.as_ref().is_some_and(|r| r.hovered())
            || b_resp.as_ref().is_some_and(|r| r.hovered()));
    if show_pills {
        paint_deck_pill(
            ui.painter(),
            btn_a_rect,
            "A",
            accent_a,
            loaded_a || a_resp.as_ref().is_some_and(|r| r.hovered()),
            text_col,
        );
        paint_deck_pill(
            ui.painter(),
            btn_b_rect,
            "B",
            accent_b,
            loaded_b || b_resp.as_ref().is_some_and(|r| r.hovered()),
            text_col,
        );
    }

    let caption_fg = if has_cover { Color32::WHITE } else { text_col };
    let caption_rect = Rect::from_min_max(
        Pos2::new(rect.min.x + 5.0, rect.max.y - 24.0),
        Pos2::new(rect.max.x - 5.0, rect.max.y - 3.0),
    );
    ui.allocate_new_ui(egui::UiBuilder::new().max_rect(caption_rect), |ui| {
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            ui.add(
                egui::Label::new(
                    egui::RichText::new(&sound.title)
                        .size(10.5)
                        .strong()
                        .color(caption_fg),
                )
                .truncate(),
            );
            ui.label(
                egui::RichText::new(sound.formatted_duration())
                    .size(9.0)
                    .monospace()
                    .color(dim_color(caption_fg, 0.72)),
            );
        });
    });

    if midi_learn::handle_learn_response(
        ui,
        rect,
        &tile_resp,
        MidiTarget::TriggerPad(pad_idx),
        midi_learn,
        &mut action.midi_learn,
    ) {
        return;
    }

    if a_resp.as_ref().is_some_and(|r| r.clicked()) {
        action.load_deck = Some((DeckId::A, sound.id.clone()));
    } else if b_resp.as_ref().is_some_and(|r| r.clicked()) {
        action.load_deck = Some((DeckId::B, sound.id.clone()));
    } else if tile_resp.drag_started_by(egui::PointerButton::Primary)
        && let Some(pos) = ui.input(|i| i.pointer.interact_pos())
    {
        ui.data_mut(|d| {
            d.insert_temp(
                drag_key,
                DjPadDragState {
                    sound_id: sound.id.clone(),
                    title: sound.title.clone(),
                    press_pos: pos,
                    active: false,
                },
            );
        });
    } else if tile_resp.clicked() {
        action.play_jingle_id = Some(sound.id.clone());
    }
}

fn paint_deck_pill(
    painter: &egui::Painter,
    rect: Rect,
    label: &str,
    accent: Color32,
    highlighted: bool,
    text_col: Color32,
) {
    let fill = if highlighted {
        accent
    } else {
        Color32::from_black_alpha(170)
    };
    let fg = if highlighted {
        contrast_fg(accent)
    } else {
        text_col
    };
    painter.rect_filled(rect, CornerRadius::same(4), fill);
    painter.text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        label,
        egui::FontId::proportional(9.5),
        fg,
    );
}

fn complementary_deck_b_accent(accent_a: Color32) -> Color32 {
    if accent_a.b() > accent_a.r().saturating_add(20) {
        Color32::from_rgb(245, 158, 66)
    } else {
        Color32::from_rgb(56, 189, 248)
    }
}

fn contrast_fg(bg: Color32) -> Color32 {
    let luma = 0.299 * bg.r() as f32 + 0.587 * bg.g() as f32 + 0.114 * bg.b() as f32;
    if luma > 175.0 {
        Color32::from_rgb(0x2B, 0x25, 0x20)
    } else {
        Color32::WHITE
    }
}

fn text_col_for_track(track: Color32) -> Color32 {
    let luma = 0.299 * track.r() as f32 + 0.587 * track.g() as f32 + 0.114 * track.b() as f32;
    if luma > 160.0 {
        Color32::WHITE
    } else {
        Color32::from_rgb(220, 228, 240)
    }
}

fn format_mm_ss(secs: f32) -> String {
    let total = secs.max(0.0).floor() as u32;
    format!("{:02}:{:02}", total / 60, total % 60)
}

fn dim_color(color: Color32, factor: f32) -> Color32 {
    Color32::from_rgba_unmultiplied(
        color.r(),
        color.g(),
        color.b(),
        (color.a() as f32 * factor).clamp(0.0, 255.0) as u8,
    )
}

fn brighten_color(color: Color32, amount: u8) -> Color32 {
    Color32::from_rgb(
        color.r().saturating_add(amount),
        color.g().saturating_add(amount),
        color.b().saturating_add(amount),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zoom_helpers_never_panic_on_short_or_invalid_clips() {
        for dur in [0.0, 0.05, 1.2, 2.99, 3.0, 3.1, 3.2, f32::NAN, f32::INFINITY] {
            let z = WaveformZoom::Seconds(WF_DEFAULT_ZOOM_SECS);
            assert_eq!(clamp_zoom_window(WF_DEFAULT_ZOOM_SECS, dur), None);
            assert_eq!(clamp_zoom_window(WF_MIN_ZOOM_SECS, dur), None);
            assert_eq!(zoom_out_step(z, dur), WaveformZoom::Fit);
            assert_eq!(zoom_in_step(z, dur), WaveformZoom::Fit);
            assert_eq!(zoom_in_step(WaveformZoom::Fit, dur), WaveformZoom::Fit);
            assert_eq!(zoom_toggle_fit(WaveformZoom::Fit, dur), WaveformZoom::Fit);
            assert_eq!(zoom_scale(z, 0.5, dur), WaveformZoom::Fit);
            assert_eq!(zoom_scale(z, 2.0, dur), WaveformZoom::Fit);
            assert_eq!(zoom_scale(z, f32::NAN, dur), WaveformZoom::Fit);
        }

        // Normal tracks still zoom smoothly.
        assert_eq!(clamp_zoom_window(8.0, 180.0), Some(8.0));
        assert_eq!(zoom_in_step(WaveformZoom::Seconds(9.0), 180.0), WaveformZoom::Seconds(6.0));
        assert_eq!(zoom_out_step(WaveformZoom::Seconds(6.0), 180.0), WaveformZoom::Seconds(9.0));
        assert_eq!(zoom_toggle_fit(WaveformZoom::Seconds(6.0), 180.0), WaveformZoom::Fit);
        assert_eq!(zoom_toggle_fit(WaveformZoom::Fit, 180.0), WaveformZoom::Seconds(WF_DEFAULT_ZOOM_SECS));
        assert_eq!(clamp_zoom_window(1.0, 8.0), Some(WF_MIN_ZOOM_SECS));
        assert_eq!(clamp_zoom_window(7.9, 8.0), None);
    }

    #[test]
    fn release_local_hold_states_clears_stuck_nudge_and_loop_roll() {
        use crate::audio::AudioEngine;
        use crate::config::AudioRoutingConfig;

        let ctx = egui::Context::default();
        let audio = AudioEngine::new(&AudioRoutingConfig::default());
        let dir = std::env::temp_dir().join(format!("wawefx_dj_hold_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let wav_path = dir.join("t.wav");
        let frames = 48_000u32;
        let data_bytes = frames * 4;
        let mut wav = Vec::with_capacity(44 + data_bytes as usize);
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + data_bytes).to_le_bytes());
        wav.extend_from_slice(b"WAVE");
        wav.extend_from_slice(b"fmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&48_000u32.to_le_bytes());
        wav.extend_from_slice(&(48_000u32 * 4).to_le_bytes());
        wav.extend_from_slice(&4u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&data_bytes.to_le_bytes());
        wav.resize(44 + data_bytes as usize, 0);
        std::fs::write(&wav_path, &wav).unwrap();

        let item = SoundItem::new("Track", wav_path, None, 1.0);
        audio.load_deck_track(DeckId::A, &item).unwrap();
        audio.load_deck_track(DeckId::B, &item).unwrap();

        // Simulate held local UI Nudge on Deck A and Loop Roll on Deck B.
        ctx.data_mut(|d| {
            d.insert_temp(
                Id::new(("dj_local_nudge_held", DeckId::A.index())),
                DECK_NUDGE_UP_MULTIPLIER,
            );
            d.insert_temp(
                Id::new(("dj_local_roll_held", DeckId::B.index())),
                Some(0.5_f32),
            );
        });
        audio.deck_set_nudge_multiplier(DeckId::A, DECK_NUDGE_UP_MULTIPLIER);
        audio.deck_set_loop_roll(DeckId::B, Some(0.5));

        assert!(release_local_hold_states(&ctx, &audio));
        assert!((audio.deck_snapshot(DeckId::A).nudge_multiplier - 1.0).abs() < 1e-4);
        assert_eq!(audio.deck_snapshot(DeckId::B).loop_roll_beats, None);
        // Second call is a no-op returning false.
        assert!(!release_local_hold_states(&ctx, &audio));

        let _ = std::fs::remove_dir_all(dir);
    }
}
