use std::collections::HashMap;
use std::io::Cursor;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Bytes;
use axum::extract::ws::{Message, Utf8Bytes, WebSocket, WebSocketUpgrade};
use axum::extract::{Json, Path as AxumPath, State};
use axum::http::{StatusCode, header};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use eframe::egui;
use image::{ImageFormat, ImageReader};
use serde::{Deserialize, Serialize};
use tokio::net::TcpListener;
use tokio::sync::broadcast;

use crate::audio::bpm::{self, TapTempo};
use crate::audio::dsp::{EQ_MAX_DB, EQ_MIN_DB};
use crate::audio::waveform::CompactRgbWaveform;
use crate::audio::{
    AudioEngine, DECK_MAX_GAIN, DECK_MIN_GAIN, DECK_NUDGE_DOWN_MULTIPLIER,
    DECK_NUDGE_UP_MULTIPLIER, DeckId, EqBand,
};
use crate::config::{
    AppConfig, AppMode, MAX_PLAYBACK_SPEED, MIN_PLAYBACK_SPEED, SoundItem, ThemeConfig,
};

/// Hex-encoded UI theme colors synchronized live from desktop Settings to mobile web clients.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SyncThemeDto {
    pub bg_main: String,
    pub bg_toolbar: String,
    pub toolbar_divider: String,
    pub icon_primary: String,
    pub icon_secondary: String,
    pub gauge_and_track: String,
    pub accent_color: String,
    pub pad_card_bg: String,
    pub pad_card_hover: String,
    pub pad_text: String,
}

impl SyncThemeDto {
    pub fn from_theme(theme: &ThemeConfig) -> Self {
        Self {
            bg_main: rgb_to_hex(theme.bg_main),
            bg_toolbar: rgb_to_hex(theme.bg_toolbar),
            toolbar_divider: rgb_to_hex(theme.toolbar_divider),
            icon_primary: rgb_to_hex(theme.icon_primary),
            icon_secondary: rgb_to_hex(theme.icon_secondary),
            gauge_and_track: rgb_to_hex(theme.gauge_and_track),
            accent_color: rgb_to_hex(theme.accent_color),
            pad_card_bg: rgb_to_hex(theme.pad_card_bg),
            pad_card_hover: rgb_to_hex(theme.pad_card_hover),
            pad_text: rgb_to_hex(theme.pad_text),
        }
    }
}

fn rgb_to_hex(rgb: [u8; 3]) -> String {
    format!("#{:02X}{:02X}{:02X}", rgb[0], rgb[1], rgb[2])
}

/// Sound entry serialized for mobile / Android companion clients.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SyncSoundDto {
    pub id: String,
    pub title: String,
    pub duration: String,
    pub duration_secs: f32,
    pub has_thumbnail: bool,
    pub thumbnail_url: Option<String>,
}

fn default_active_mode() -> String {
    "soundboard".to_string()
}

fn mode_to_str(mode: AppMode) -> &'static str {
    match mode {
        AppMode::Soundboard => "soundboard",
        AppMode::DjMode => "dj",
    }
}

fn parse_deck(deck: &str) -> Option<DeckId> {
    if deck.eq_ignore_ascii_case("a") {
        Some(DeckId::A)
    } else if deck.eq_ignore_ascii_case("b") {
        Some(DeckId::B)
    } else {
        None
    }
}

fn parse_eq_band(band: &str) -> Option<EqBand> {
    if band.eq_ignore_ascii_case("high") || band.eq_ignore_ascii_case("hi") {
        Some(EqBand::High)
    } else if band.eq_ignore_ascii_case("mid") {
        Some(EqBand::Mid)
    } else if band.eq_ignore_ascii_case("low") {
        Some(EqBand::Low)
    } else {
        None
    }
}

#[inline]
fn round3(v: f32) -> f32 {
    if v.is_finite() {
        (v * 1000.0).round() / 1000.0
    } else {
        0.0
    }
}

/// Complete initial snapshot sent upon WebSocket connection or `/api/state`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SyncStatePayload {
    pub sounds: Vec<SyncSoundDto>,
    pub active_sound_id: Option<String>,
    pub selected_sound_id: Option<String>,
    pub is_playing: bool,
    pub allow_overlap: bool,
    pub progress: f32,
    pub duration_secs: f32,
    pub speed: f32,
    pub mic_enabled: bool,
    pub headphones_enabled: bool,
    pub mic_volume: f32,
    pub headphones_volume: f32,
    pub theme: SyncThemeDto,
    pub revision: u64,
    #[serde(default = "default_active_mode")]
    pub active_mode: String,
}

/// Structural update broadcast ONLY when sounds (add/edit/delete/reorder) or theme colors change.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SoundsListPayload {
    pub sounds: Vec<SyncSoundDto>,
    pub theme: SyncThemeDto,
    pub revision: u64,
}

/// Lightweight telemetry broadcast during playback, seeking, pitch changes, or mute toggles.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PlaybackTickPayload {
    pub active_sound_id: Option<String>,
    pub selected_sound_id: Option<String>,
    pub is_playing: bool,
    pub allow_overlap: bool,
    pub progress: f32,
    pub duration_secs: f32,
    pub speed: f32,
    pub mic_enabled: bool,
    pub headphones_enabled: bool,
}

/// Per-deck DJ telemetry snapshot pushed at 20 Hz while DJ Mode is active.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DjDeckStateDto {
    pub track_id: Option<String>,
    pub title: Option<String>,
    pub duration_sec: f32,
    pub position_sec: f32,
    pub is_playing: bool,
    pub delay_countdown_sec: Option<f32>,
    pub cue_point_sec: f32,
    pub loop_enabled: bool,
    pub loop_start_sec: Option<f32>,
    pub loop_end_sec: Option<f32>,
    pub loop_beats: Option<f32>,
    pub hot_cues: [Option<f32>; 4],
    pub base_bpm: Option<f32>,
    pub beat_offset_sec: f32,
    pub downbeat: Option<u8>,
    pub synced: bool,
    pub can_sync: bool,
    pub analyzing: bool,
    pub effective_bpm: Option<f32>,
    pub pitch: f32,
    pub key_lock: bool,
    pub pfl_cue: bool,
    pub echo_out: bool,
    pub eq_high: f32,
    pub eq_mid: f32,
    pub eq_low: f32,
    pub kill_high: bool,
    pub kill_mid: bool,
    pub kill_low: bool,
    pub filter: f32,
    pub volume: f32,
    pub peak_level: f32,
    pub loop_roll_beats: Option<f32>,
}

/// Dual-deck DJ telemetry snapshot pushed over WebSocket to connected tablet/phone remotes.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DjStatePayload {
    pub active_mode: String,
    pub deck_a: DjDeckStateDto,
    pub deck_b: DjDeckStateDto,
    pub crossfader: f32,
}

/// Compact Base64-packed RGB waveform pushed once when a track loads into Deck A or B.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DjWaveformPayload {
    pub deck: String,
    pub track_id: String,
    pub bins: usize,
    /// Base64-encoded interleaved bytes `[peak, low, mid, high]` per bin (4 * bins bytes raw).
    pub data: String,
}

/// WebSocket event envelope pushed from PC -> Mobile companion.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", content = "payload")]
pub enum SyncEvent {
    StateUpdated(SyncStatePayload),
    SoundsListUpdated(SoundsListPayload),
    PlaybackTick(PlaybackTickPayload),
    DjState(DjStatePayload),
    DjWaveform(DjWaveformPayload),
}

/// WebSocket commands accepted from Mobile companion -> PC.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "cmd")]
pub enum RemoteCommand {
    PlaySound {
        id: String,
    },
    Stop,
    Rewind,
    FastForward,
    Seek {
        progress: f32,
    },
    SetPitch {
        #[serde(alias = "value")]
        speed: f32,
    },
    ToggleMic,
    ToggleHeadphones,
    ToggleOverlap,
    Reorder {
        from: usize,
        to: usize,
    },
    #[serde(rename = "dj_load_track")]
    DjLoadTrack {
        deck: String,
        sound_id: String,
    },
    #[serde(rename = "dj_play_pause")]
    DjPlayPause {
        deck: String,
    },
    #[serde(rename = "dj_stop")]
    DjStop {
        deck: String,
    },
    #[serde(rename = "dj_delay_play")]
    DjDelayPlay {
        deck: String,
    },
    #[serde(rename = "dj_cue")]
    DjCue {
        deck: String,
        #[serde(default)]
        set: bool,
    },
    #[serde(rename = "dj_loop_toggle")]
    DjLoopToggle {
        deck: String,
    },
    #[serde(rename = "dj_loop_in")]
    DjLoopIn {
        deck: String,
    },
    #[serde(rename = "dj_loop_out")]
    DjLoopOut {
        deck: String,
    },
    #[serde(rename = "dj_loop_scale")]
    DjLoopScale {
        deck: String,
        factor: f32,
    },
    #[serde(rename = "dj_loop_clear")]
    DjLoopClear {
        deck: String,
    },
    #[serde(rename = "dj_loop_range")]
    DjLoopRange {
        deck: String,
        start_sec: f32,
        end_sec: f32,
    },
    #[serde(rename = "dj_seek")]
    DjSeek {
        deck: String,
        position_sec: f32,
    },
    #[serde(rename = "dj_set_pitch")]
    DjSetPitch {
        deck: String,
        pitch: f32,
    },
    #[serde(rename = "dj_nudge")]
    DjNudge {
        deck: String,
        dir: i8,
    },
    #[serde(rename = "dj_sync")]
    DjSync {
        deck: String,
    },
    #[serde(rename = "dj_analyze")]
    DjAnalyze { deck: String },
    #[serde(rename = "dj_bpm_half")]
    DjBpmHalf {
        deck: String,
    },
    #[serde(rename = "dj_bpm_double")]
    DjBpmDouble {
        deck: String,
    },
    #[serde(rename = "dj_bpm_tap")]
    DjBpmTap {
        deck: String,
    },
    #[serde(rename = "dj_key_lock")]
    DjKeyLock {
        deck: String,
    },
    #[serde(rename = "dj_pfl_cue")]
    DjPflCue {
        deck: String,
    },
    #[serde(rename = "dj_echo_out")]
    DjEchoOut {
        deck: String,
    },
    #[serde(rename = "dj_hot_cue")]
    DjHotCue {
        deck: String,
        slot: usize,
        action: String,
    },
    #[serde(rename = "dj_loop_roll")]
    DjLoopRoll {
        deck: String,
        beats: Option<f32>,
    },
    #[serde(rename = "dj_set_eq")]
    DjSetEq {
        deck: String,
        band: String,
        db: f32,
    },
    #[serde(rename = "dj_toggle_kill")]
    DjToggleKill {
        deck: String,
        band: String,
    },
    #[serde(rename = "dj_set_filter")]
    DjSetFilter {
        deck: String,
        value: f32,
    },
    #[serde(rename = "dj_set_volume")]
    DjSetVolume {
        deck: String,
        volume: f32,
    },
    #[serde(rename = "dj_set_crossfader")]
    DjSetCrossfader {
        value: f32,
    },
    #[serde(rename = "dj_set_mode")]
    DjSetMode {
        mode: String,
    },
}

#[derive(Debug, Clone, Deserialize)]
struct ReorderRequest {
    from: usize,
    to: usize,
}

#[derive(Debug, Clone, Deserialize)]
struct LegacyReorderMessage {
    #[serde(rename = "type")]
    kind: String,
    from: usize,
    to: usize,
}

/// Configuration synchronization notices applied on the desktop UI thread.
#[derive(Debug, Clone, PartialEq)]
pub enum DesktopSyncNotice {
    SelectSound(String),
    SetPitch(f32),
    SetMicEnabled(bool),
    SetHeadphonesEnabled(bool),
    SetAllowOverlap(bool),
    ReorderSounds { from: usize, to: usize },
    SetSoundBpm { sound_id: String, grid: bpm::BeatGrid },
    AnalyzeDeck { deck: DeckId, force: bool },
    SetHotCue { sound_id: String, slot: usize, secs: f32 },
    ClearHotCue { sound_id: String, slot: usize },
}

struct CachedThumbBytes {
    source_path: PathBuf,
    content_type: &'static str,
    bytes: Bytes,
}

struct SyncShared {
    audio: AudioEngine,
    sounds: RwLock<Vec<SoundItem>>,
    selected_sound_id: RwLock<Option<String>>,
    theme: RwLock<ThemeConfig>,
    active_mode: RwLock<AppMode>,
    remote_dj_active: AtomicBool,
    allow_overlap: AtomicBool,
    thumb_cache: RwLock<HashMap<String, CachedThumbBytes>>,
    dj_waveform_cache: RwLock<HashMap<String, CompactRgbWaveform>>,
    last_sent_deck_tracks: Mutex<[Option<String>; 2]>,
    last_dj_state: Mutex<Option<DjStatePayload>>,
    tap_tempos: Mutex<[TapTempo; 2]>,
    latest_state: RwLock<SyncStatePayload>,
    struct_revision: AtomicU64,
    bound_port: AtomicU16,
    connected_clients: AtomicUsize,
    egui_ctx: Mutex<Option<egui::Context>>,
    desktop_notices: Mutex<Vec<DesktopSyncNotice>>,
    broadcast_tx: broadcast::Sender<String>,
}

impl SyncShared {
    fn new(initial_config: &AppConfig, audio: AudioEngine) -> Self {
        audio.set_allow_overlap(initial_config.allow_overlap);
        let (broadcast_tx, _) = broadcast::channel::<String>(128);
        let initial_payload = build_state_payload(
            &initial_config.sounds,
            initial_config.selected_sound_id.clone(),
            &initial_config.theme,
            initial_config.allow_overlap,
            initial_config.active_mode,
            &audio,
            1,
        );

        Self {
            audio,
            sounds: RwLock::new(initial_config.sounds.clone()),
            selected_sound_id: RwLock::new(initial_config.selected_sound_id.clone()),
            theme: RwLock::new(initial_config.theme.clone()),
            active_mode: RwLock::new(initial_config.active_mode),
            remote_dj_active: AtomicBool::new(initial_config.active_mode == AppMode::DjMode),
            allow_overlap: AtomicBool::new(initial_config.allow_overlap),
            thumb_cache: RwLock::new(HashMap::new()),
            dj_waveform_cache: RwLock::new(HashMap::new()),
            last_sent_deck_tracks: Mutex::new([None, None]),
            last_dj_state: Mutex::new(None),
            tap_tempos: Mutex::new([TapTempo::default(), TapTempo::default()]),
            latest_state: RwLock::new(initial_payload),
            struct_revision: AtomicU64::new(1),
            bound_port: AtomicU16::new(initial_config.audio.sync_port),
            connected_clients: AtomicUsize::new(0),
            egui_ctx: Mutex::new(None),
            desktop_notices: Mutex::new(Vec::new()),
            broadcast_tx,
        }
    }

    fn request_desktop_repaint(&self) {
        if let Ok(guard) = self.egui_ctx.lock()
            && let Some(ctx) = guard.as_ref()
        {
            ctx.request_repaint();
        }
    }

    fn push_desktop_notice(&self, notice: DesktopSyncNotice) {
        if let Ok(mut guard) = self.desktop_notices.lock() {
            guard.push(notice);
        }
        self.request_desktop_repaint();
    }

    /// Broadcasts a structural `SoundsListUpdated` event (incrementing `struct_revision`)
    /// followed by a `PlaybackTick`, used only when the sound list or theme changes.
    fn broadcast_structural_update(&self) {
        let rev = self.struct_revision.fetch_add(1, Ordering::AcqRel) + 1;
        let sounds = self.sounds.read().map(|g| g.clone()).unwrap_or_default();
        let selected = self
            .selected_sound_id
            .read()
            .ok()
            .and_then(|g| g.clone());
        let theme = self
            .theme
            .read()
            .map(|g| g.clone())
            .unwrap_or_default();
        let allow_overlap = self.allow_overlap.load(Ordering::Acquire);

        let active_mode = self
            .active_mode
            .read()
            .map(|g| *g)
            .unwrap_or(AppMode::Soundboard);
        let full_payload = build_state_payload(
            &sounds,
            selected,
            &theme,
            allow_overlap,
            active_mode,
            &self.audio,
            rev,
        );
        let list_payload = SoundsListPayload {
            sounds: full_payload.sounds.clone(),
            theme: full_payload.theme.clone(),
            revision: rev,
        };
        let tick_payload = tick_from_state(&full_payload);

        if let Ok(mut guard) = self.latest_state.write() {
            *guard = full_payload;
        }

        if let Ok(json) = serde_json::to_string(&SyncEvent::SoundsListUpdated(list_payload)) {
            let _ = self.broadcast_tx.send(json);
        }
        if let Ok(json) = serde_json::to_string(&SyncEvent::PlaybackTick(tick_payload)) {
            let _ = self.broadcast_tx.send(json);
        }
    }

    /// Broadcasts a lightweight `PlaybackTick` event without bumping `struct_revision`
    /// or re-sending the sound list / thumbnail URLs.
    fn broadcast_playback_tick(&self) {
        let sounds = self.sounds.read().map(|g| g.clone()).unwrap_or_default();
        let selected = self
            .selected_sound_id
            .read()
            .ok()
            .and_then(|g| g.clone());
        let allow_overlap = self.allow_overlap.load(Ordering::Acquire);
        let tick = build_playback_tick(&sounds, selected, allow_overlap, &self.audio);

        if let Ok(mut guard) = self.latest_state.write() {
            guard.active_sound_id = tick.active_sound_id.clone();
            guard.selected_sound_id = tick.selected_sound_id.clone();
            guard.is_playing = tick.is_playing;
            guard.allow_overlap = tick.allow_overlap;
            guard.progress = tick.progress;
            guard.duration_secs = tick.duration_secs;
            guard.speed = tick.speed;
            guard.mic_enabled = tick.mic_enabled;
            guard.headphones_enabled = tick.headphones_enabled;
            guard.mic_volume = self.audio.mic_volume();
            guard.headphones_volume = self.audio.headphones_volume();
        }

        if let Ok(json) = serde_json::to_string(&SyncEvent::PlaybackTick(tick)) {
            let _ = self.broadcast_tx.send(json);
        }
    }

    fn build_deck_dto(&self, deck: DeckId, sounds: &[SoundItem]) -> DjDeckStateDto {
        let snap = self.audio.deck_snapshot(deck);
        let delay_countdown_sec = self.audio.deck_delay_countdown_secs(deck).map(round3);
        let hot_cues = snap
            .sound_id
            .as_deref()
            .and_then(|id| sounds.iter().find(|s| s.id == id))
            .map(|s| s.hot_cues.map(|c| c.map(round3)))
            .unwrap_or([None; 4]);

        let can_sync = snap.can_sync_to(&self.audio.deck_snapshot(deck.other()));
        DjDeckStateDto {
            track_id: snap.sound_id,
            title: snap.title,
            duration_sec: round3(snap.duration_secs),
            position_sec: round3(snap.position_secs),
            is_playing: snap.is_playing,
            delay_countdown_sec,
            cue_point_sec: round3(snap.cue_secs),
            loop_enabled: snap.loop_enabled,
            loop_start_sec: snap.loop_start_secs.map(round3),
            loop_end_sec: snap.loop_end_secs.map(round3),
            loop_beats: snap.loop_beats,
            hot_cues,
            base_bpm: snap.base_bpm,
            beat_offset_sec: snap.beat_offset_secs,
            downbeat: snap.downbeat,
            synced: snap.synced,
            can_sync,
            analyzing: snap.bpm_analyzing,
            effective_bpm: snap.effective_bpm,
            pitch: round3(snap.pitch),
            key_lock: snap.key_lock,
            pfl_cue: snap.pfl_cue,
            echo_out: snap.echo_out,
            eq_high: round3(snap.eq_high_db),
            eq_mid: round3(snap.eq_mid_db),
            eq_low: round3(snap.eq_low_db),
            kill_high: snap.kill_high,
            kill_mid: snap.kill_mid,
            kill_low: snap.kill_low,
            filter: round3(snap.filter),
            volume: round3(snap.gain),
            peak_level: round3(snap.peak_level),
            loop_roll_beats: snap.loop_roll_beats,
        }
    }

    fn build_dj_state(&self) -> DjStatePayload {
        let sounds = self.sounds.read().map(|g| g.clone()).unwrap_or_default();
        let active_mode = self
            .active_mode
            .read()
            .map(|g| *g)
            .unwrap_or(AppMode::Soundboard);
        DjStatePayload {
            active_mode: mode_to_str(active_mode).to_string(),
            deck_a: self.build_deck_dto(DeckId::A, &sounds),
            deck_b: self.build_deck_dto(DeckId::B, &sounds),
            crossfader: round3(self.audio.crossfader()),
        }
    }

    fn broadcast_dj_state(&self) {
        let state = self.build_dj_state();
        if let Ok(mut last) = self.last_dj_state.lock() {
            *last = Some(state.clone());
        }
        if let Ok(json) = serde_json::to_string(&SyncEvent::DjState(state)) {
            let _ = self.broadcast_tx.send(json);
        }
    }

    fn waveform_for_track(&self, sound_id: &str) -> Option<CompactRgbWaveform> {
        if let Ok(cache) = self.dj_waveform_cache.read()
            && let Some(wf) = cache.get(sound_id)
        {
            return Some(wf.clone());
        }
        let audio_path = self
            .sounds
            .read()
            .ok()
            .and_then(|list| list.iter().find(|s| s.id == sound_id).map(|s| s.audio_path.clone()));
        let wf = self
            .audio
            .dj_rgb_waveform(sound_id, audio_path.as_deref())?;
        if let Ok(mut cache) = self.dj_waveform_cache.write() {
            cache.insert(sound_id.to_string(), wf.clone());
        }
        Some(wf)
    }

    fn sync_and_broadcast_deck_waveform(&self, deck: DeckId, force: bool) -> Option<String> {
        let track_id = self.audio.deck_snapshot(deck).sound_id;
        let changed = if let Ok(mut guard) = self.last_sent_deck_tracks.lock() {
            if force || guard[deck.index()] != track_id {
                guard[deck.index()] = track_id.clone();
                true
            } else {
                false
            }
        } else {
            force
        };
        if changed
            && let Some(ref tid) = track_id
            && let Some(wf) = self.waveform_for_track(tid)
        {
            let payload = DjWaveformPayload {
                deck: if deck == DeckId::A { "A" } else { "B" }.to_string(),
                track_id: tid.clone(),
                bins: wf.bins,
                data: wf.data,
            };
            if let Ok(json) = serde_json::to_string(&SyncEvent::DjWaveform(payload)) {
                let _ = self.broadcast_tx.send(json);
            }
        }
        track_id
    }

    fn latest_dj_event_json(&self) -> Option<String> {
        serde_json::to_string(&SyncEvent::DjState(self.build_dj_state())).ok()
    }

    fn latest_event_json(&self) -> anyhow::Result<String> {
        let mode = self
            .active_mode
            .read()
            .map(|g| *g)
            .unwrap_or(AppMode::Soundboard);
        let payload = self
            .latest_state
            .read()
            .map(|g| g.clone())
            .unwrap_or_else(|_| {
                build_state_payload(
                    &[],
                    None,
                    &ThemeConfig::default(),
                    self.allow_overlap.load(Ordering::Acquire),
                    mode,
                    &self.audio,
                    0,
                )
            });
        Ok(serde_json::to_string(&SyncEvent::StateUpdated(payload))?)
    }
}

fn tick_from_state(state: &SyncStatePayload) -> PlaybackTickPayload {
    PlaybackTickPayload {
        active_sound_id: state.active_sound_id.clone(),
        selected_sound_id: state.selected_sound_id.clone(),
        is_playing: state.is_playing,
        allow_overlap: state.allow_overlap,
        progress: state.progress,
        duration_secs: state.duration_secs,
        speed: state.speed,
        mic_enabled: state.mic_enabled,
        headphones_enabled: state.headphones_enabled,
    }
}

fn build_playback_tick(
    sounds: &[SoundItem],
    selected_sound_id: Option<String>,
    allow_overlap: bool,
    audio: &AudioEngine,
) -> PlaybackTickPayload {
    let is_playing = audio.is_playing();
    let active_sound_id = audio.active_sound_id();
    let duration_secs = if is_playing {
        audio.active_sound_duration_secs()
    } else if let Some(sel_id) = selected_sound_id.as_deref() {
        sounds
            .iter()
            .find(|s| s.id == sel_id)
            .map(|s| s.trimmed_duration_secs())
            .unwrap_or(0.0)
    } else {
        0.0
    };

    PlaybackTickPayload {
        active_sound_id,
        selected_sound_id,
        is_playing,
        allow_overlap,
        progress: if is_playing {
            audio.playback_progress()
        } else {
            0.0
        },
        duration_secs,
        speed: audio.speed(),
        mic_enabled: audio.mic_enabled(),
        headphones_enabled: audio.headphones_enabled(),
    }
}

fn build_state_payload(
    sounds: &[SoundItem],
    selected_sound_id: Option<String>,
    theme: &ThemeConfig,
    allow_overlap: bool,
    active_mode: AppMode,
    audio: &AudioEngine,
    revision: u64,
) -> SyncStatePayload {
    let dtos = sounds
        .iter()
        .map(|s| {
            let has_thumb = s.resolved_image_path().is_some_and(|p| p.exists());
            SyncSoundDto {
                id: s.id.clone(),
                title: s.title.clone(),
                duration: s.formatted_duration(),
                duration_secs: s.trimmed_duration_secs(),
                has_thumbnail: has_thumb,
                thumbnail_url: has_thumb.then(|| format!("/api/thumbnails/{}?v={revision}", s.id)),
            }
        })
        .collect();

    let tick = build_playback_tick(sounds, selected_sound_id, allow_overlap, audio);

    SyncStatePayload {
        sounds: dtos,
        active_sound_id: tick.active_sound_id,
        selected_sound_id: tick.selected_sound_id,
        is_playing: tick.is_playing,
        allow_overlap: tick.allow_overlap,
        progress: tick.progress,
        duration_secs: tick.duration_secs,
        speed: tick.speed,
        mic_enabled: tick.mic_enabled,
        headphones_enabled: tick.headphones_enabled,
        mic_volume: audio.mic_volume(),
        headphones_volume: audio.headphones_volume(),
        theme: SyncThemeDto::from_theme(theme),
        revision,
        active_mode: mode_to_str(active_mode).to_string(),
    }
}

/// Handle to the embedded Tokio + Axum Android/iOS companion synchronization server.
#[derive(Clone)]
pub struct SyncServerHandle {
    shared: Arc<SyncShared>,
}

impl SyncServerHandle {
    /// Starts the embedded Tokio + Axum server on a background thread.
    pub fn start(initial_config: &AppConfig, audio: AudioEngine) -> Self {
        let preferred_port = initial_config.audio.sync_port;
        let shared = Arc::new(SyncShared::new(initial_config, audio));
        let server_shared = Arc::clone(&shared);
        let (port_tx, port_rx) = mpsc::sync_channel::<u16>(1);

        let spawn_result = thread::Builder::new()
            .name("wawefx-sync-server".to_string())
            .spawn(move || {
                let rt = match tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2)
                    .enable_all()
                    .build()
                {
                    Ok(rt) => rt,
                    Err(err) => {
                        tracing::error!("Failed to build Tokio runtime for sync server: {err}");
                        let _ = port_tx.send(0);
                        return;
                    }
                };

                rt.block_on(async move {
                    let listener = match bind_with_fallback(preferred_port).await {
                        Ok(l) => l,
                        Err(err) => {
                            tracing::warn!("Sync server failed to bind HTTP/WS port: {err}");
                            let _ = port_tx.send(0);
                            return;
                        }
                    };

                    let actual_port = listener.local_addr().map(|a| a.port()).unwrap_or(0);
                    server_shared.bound_port.store(actual_port, Ordering::Release);
                    let _ = port_tx.send(actual_port);

                    // Background 20 Hz (50 ms) telemetry & delay-play ticker.
                    let ticker_shared = Arc::clone(&server_shared);
                    tokio::spawn(async move {
                        let mut interval = tokio::time::interval(Duration::from_millis(50));
                        let mut was_sb_playing = false;
                        let mut tick_count: u64 = 0;
                        loop {
                            interval.tick().await;
                            tick_count = tick_count.wrapping_add(1);
                            let delay_active = ticker_shared.audio.tick_deck_delay_play();

                            let clients = ticker_shared.connected_clients.load(Ordering::Acquire);
                            if clients == 0 {
                                was_sb_playing = ticker_shared.audio.is_playing();
                                continue;
                            }

                            ticker_shared.sync_and_broadcast_deck_waveform(DeckId::A, false);
                            ticker_shared.sync_and_broadcast_deck_waveform(DeckId::B, false);

                            let dj_state = ticker_shared.build_dj_state();
                            let dj_active = delay_active
                                || dj_state.deck_a.is_playing
                                || dj_state.deck_b.is_playing
                                || dj_state.deck_a.delay_countdown_sec.is_some()
                                || dj_state.deck_b.delay_countdown_sec.is_some()
                                || dj_state.deck_a.peak_level > 0.002
                                || dj_state.deck_b.peak_level > 0.002;
                            let changed = ticker_shared
                                .last_dj_state
                                .lock()
                                .ok()
                                .is_none_or(|g| g.as_ref() != Some(&dj_state));
                            if dj_active || changed {
                                if let Ok(mut g) = ticker_shared.last_dj_state.lock() {
                                    *g = Some(dj_state.clone());
                                }
                                if let Ok(json) = serde_json::to_string(&SyncEvent::DjState(dj_state))
                                {
                                    let _ = ticker_shared.broadcast_tx.send(json);
                                }
                            }

                            if tick_count % 3 == 0 {
                                let sb_playing = ticker_shared.audio.is_playing();
                                if sb_playing || was_sb_playing {
                                    ticker_shared.broadcast_playback_tick();
                                }
                                was_sb_playing = sb_playing;
                            }
                        }
                    });

                    let app = build_router(server_shared);
                    if let Err(err) = axum::serve(listener, app).await {
                        tracing::warn!("Sync server terminated: {err}");
                    }
                });
            });

        if spawn_result.is_ok() {
            if let Ok(bound) = port_rx.recv_timeout(Duration::from_millis(800)) {
                shared.bound_port.store(bound, Ordering::Release);
            }
        } else {
            shared.bound_port.store(0, Ordering::Release);
        }

        Self { shared }
    }

    /// Registers the desktop `egui::Context` so incoming remote WebSocket commands wake the UI.
    pub fn register_egui_ctx(&self, ctx: egui::Context) {
        if let Ok(mut guard) = self.shared.egui_ctx.lock()
            && guard.is_none()
        {
            *guard = Some(ctx);
        }
    }

    /// Updates the shared snapshot from desktop state and emits either `SoundsListUpdated`
    /// (if sounds or theme changed) or a lightweight `PlaybackTick`.
    pub fn publish_state(&self, config: &AppConfig, _audio: &AudioEngine) {
        let mut structural_changed = false;

        if let Ok(mut sounds_guard) = self.shared.sounds.write() {
            if *sounds_guard != config.sounds {
                *sounds_guard = config.sounds.clone();
                structural_changed = true;
            }
        }
        if let Ok(mut sel_guard) = self.shared.selected_sound_id.write() {
            *sel_guard = config.selected_sound_id.clone();
        }
        if let Ok(mut theme_guard) = self.shared.theme.write() {
            if *theme_guard != config.theme {
                *theme_guard = config.theme.clone();
                structural_changed = true;
            }
        }
        self.shared
            .allow_overlap
            .store(config.allow_overlap, Ordering::Release);
        if let Ok(mut mode_guard) = self.shared.active_mode.write()
            && *mode_guard != config.active_mode
        {
            *mode_guard = config.active_mode;
            if config.active_mode == AppMode::DjMode {
                self.shared.remote_dj_active.store(true, Ordering::Release);
            }
            structural_changed = true;
        }

        if structural_changed {
            self.shared.broadcast_structural_update();
        } else {
            self.shared.broadcast_playback_tick();
        }
        self.shared.sync_and_broadcast_deck_waveform(DeckId::A, false);
        self.shared.sync_and_broadcast_deck_waveform(DeckId::B, false);
        self.shared.broadcast_dj_state();
    }

    /// Invalidates cached HTTP thumbnail and waveform bytes when a sound changes or is removed.
    pub fn invalidate_thumbnail(&self, sound_id: &str) {
        if let Ok(mut guard) = self.shared.thumb_cache.write() {
            guard.remove(sound_id);
        }
        if let Ok(mut wf) = self.shared.dj_waveform_cache.write() {
            wf.remove(sound_id);
        }
        if let Ok(mut sent) = self.shared.last_sent_deck_tracks.lock() {
            for slot in sent.iter_mut() {
                if slot.as_deref() == Some(sound_id) {
                    *slot = None;
                }
            }
        }
    }

    /// Drains queued remote changes so the desktop UI can sync `AppConfig` and save to disk.
    pub fn poll_desktop_notices(&self) -> Vec<DesktopSyncNotice> {
        let Ok(mut guard) = self.shared.desktop_notices.lock() else {
            return Vec::new();
        };
        std::mem::take(&mut *guard)
    }

    /// Returns the actual TCP port bound by the Axum server (or `0` if bind failed).
    pub fn bound_port(&self) -> u16 {
        self.shared.bound_port.load(Ordering::Acquire)
    }

    /// Returns the local LAN IPv4 address for mobile pairing QR codes.
    pub fn local_ip(&self) -> String {
        local_ip_address::local_ip()
            .map(|ip| ip.to_string())
            .unwrap_or_else(|_| "127.0.0.1".to_string())
    }

    /// Full HTTP URL encoded into the companion QR code.
    pub fn pairing_url(&self) -> String {
        let port = self.bound_port();
        let ip = self.local_ip();
        if port == 0 {
            format!("http://{ip}/")
        } else {
            format!("http://{ip}:{port}/")
        }
    }

    /// Number of currently connected mobile WebSocket clients.
    pub fn connected_clients(&self) -> usize {
        self.shared.connected_clients.load(Ordering::Acquire)
    }
}

async fn bind_with_fallback(preferred_port: u16) -> std::io::Result<TcpListener> {
    let preferred_addr = SocketAddr::from(([0, 0, 0, 0], preferred_port));
    match TcpListener::bind(preferred_addr).await {
        Ok(listener) => Ok(listener),
        Err(_) => {
            let ephemeral_addr = SocketAddr::from(([0, 0, 0, 0], 0));
            TcpListener::bind(ephemeral_addr).await
        }
    }
}

fn build_router(shared: Arc<SyncShared>) -> Router {
    Router::new()
        .route("/", get(serve_mobile_index))
        .route("/api/state", get(serve_api_state))
        .route("/api/dj/waveform/{id}", get(serve_dj_waveform))
        .route("/api/reorder", post(handle_api_reorder))
        .route("/api/thumbnails/{id}", get(serve_thumbnail))
        .route("/ws", get(ws_handler))
        .with_state(shared)
}

#[derive(Serialize)]
struct DjWaveformResponse {
    track_id: String,
    bins: usize,
    data: String,
}

async fn serve_dj_waveform(
    AxumPath(id): AxumPath<String>,
    State(shared): State<Arc<SyncShared>>,
) -> Response {
    let shared_for_task = Arc::clone(&shared);
    let id_for_task = id.clone();
    let res = tokio::task::spawn_blocking(move || shared_for_task.waveform_for_track(&id_for_task)).await;
    match res {
        Ok(Some(wf)) => match serde_json::to_string(&DjWaveformResponse {
            track_id: id,
            bins: wf.bins,
            data: wf.data,
        }) {
            Ok(json) => (
                StatusCode::OK,
                [(header::CONTENT_TYPE, "application/json")],
                json,
            )
                .into_response(),
            Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        },
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn handle_api_reorder(
    State(shared): State<Arc<SyncShared>>,
    Json(req): Json<ReorderRequest>,
) -> StatusCode {
    if apply_remote_reorder(&shared, req.from, req.to) {
        StatusCode::OK
    } else {
        StatusCode::BAD_REQUEST
    }
}

async fn serve_mobile_index() -> Html<&'static str> {
    Html(MOBILE_WEB_HTML)
}

async fn serve_api_state(State(shared): State<Arc<SyncShared>>) -> Response {
    let mode = shared
        .active_mode
        .read()
        .map(|g| *g)
        .unwrap_or(AppMode::Soundboard);
    let payload = shared
        .latest_state
        .read()
        .map(|g| g.clone())
        .unwrap_or_else(|_| {
            build_state_payload(
                &[],
                None,
                &ThemeConfig::default(),
                shared.allow_overlap.load(Ordering::Acquire),
                mode,
                &shared.audio,
                0,
            )
        });

    match serde_json::to_string(&payload) {
        Ok(json) => (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "application/json")],
            json,
        )
            .into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

async fn serve_thumbnail(
    AxumPath(id): AxumPath<String>,
    State(shared): State<Arc<SyncShared>>,
) -> Response {
    let image_path = {
        let Ok(sounds) = shared.sounds.read() else {
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        };
        sounds
            .iter()
            .find(|s| s.id == id)
            .and_then(|s| s.resolved_image_path())
    };

    let Some(path) = image_path else {
        return StatusCode::NOT_FOUND.into_response();
    };

    if let Ok(cache) = shared.thumb_cache.read()
        && let Some(entry) = cache.get(&id)
        && entry.source_path == path
    {
        return (
            StatusCode::OK,
            [
                (header::CONTENT_TYPE, entry.content_type),
                (header::CACHE_CONTROL, "public, max-age=300"),
            ],
            entry.bytes.clone(),
        )
            .into_response();
    }

    let path_for_task = path.clone();
    let encoded = tokio::task::spawn_blocking(move || encode_resized_thumbnail(&path_for_task)).await;

    match encoded {
        Ok(Some((content_type, bytes))) => {
            if let Ok(mut cache) = shared.thumb_cache.write() {
                cache.insert(
                    id,
                    CachedThumbBytes {
                        source_path: path,
                        content_type,
                        bytes: bytes.clone(),
                    },
                );
            }
            (
                StatusCode::OK,
                [
                    (header::CONTENT_TYPE, content_type),
                    (header::CACHE_CONTROL, "public, max-age=300"),
                ],
                bytes,
            )
                .into_response()
        }
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}

fn encode_resized_thumbnail(path: &Path) -> Option<(&'static str, Bytes)> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase());

    let reader = ImageReader::open(path).ok()?.with_guessed_format().ok()?;
    if reader.format() == Some(ImageFormat::Gif) || ext.as_deref() == Some("gif") {
        let gif_bytes = std::fs::read(path).ok()?;
        if image::codecs::gif::GifDecoder::new(Cursor::new(gif_bytes.as_slice())).is_ok() {
            return Some(("image/gif", Bytes::from(gif_bytes)));
        }
        return None;
    }

    let decoded = reader.decode().ok()?;
    let resized = decoded.thumbnail(256, 256);
    let mut cursor = Cursor::new(Vec::new());

    match ext.as_deref() {
        Some("jpg" | "jpeg") => {
            resized
                .to_rgb8()
                .write_to(&mut cursor, ImageFormat::Jpeg)
                .ok()?;
            Some(("image/jpeg", Bytes::from(cursor.into_inner())))
        }
        _ => {
            resized
                .to_rgba8()
                .write_to(&mut cursor, ImageFormat::Png)
                .ok()?;
            Some(("image/png", Bytes::from(cursor.into_inner())))
        }
    }
}

async fn ws_handler(
    ws: WebSocketUpgrade,
    State(shared): State<Arc<SyncShared>>,
) -> Response {
    ws.on_upgrade(move |socket| handle_ws_client(socket, shared))
}

#[derive(Debug, Default)]
struct ClientHoldState {
    held_nudge: [bool; 2],
    held_roll: [bool; 2],
}

impl ClientHoldState {
    fn has_active_holds(&self) -> bool {
        self.held_nudge[0] || self.held_nudge[1] || self.held_roll[0] || self.held_roll[1]
    }
}

struct ClientGuard {
    shared: Arc<SyncShared>,
    holds: ClientHoldState,
}

impl ClientGuard {
    fn enter(shared: Arc<SyncShared>) -> Self {
        shared.connected_clients.fetch_add(1, Ordering::AcqRel);
        shared.request_desktop_repaint();
        Self {
            shared,
            holds: ClientHoldState::default(),
        }
    }

    fn has_active_holds(&self) -> bool {
        self.holds.has_active_holds()
    }
}

impl Drop for ClientGuard {
    fn drop(&mut self) {
        let mut released_any = false;
        for deck in [DeckId::A, DeckId::B] {
            let idx = deck.index();
            if self.holds.held_nudge[idx] {
                self.shared.audio.deck_set_nudge_multiplier(deck, 1.0);
                self.holds.held_nudge[idx] = false;
                released_any = true;
            }
            if self.holds.held_roll[idx] {
                self.shared.audio.deck_set_loop_roll(deck, None);
                self.holds.held_roll[idx] = false;
                released_any = true;
            }
        }
        if released_any {
            self.shared.broadcast_dj_state();
        }
        self.shared.connected_clients.fetch_sub(1, Ordering::AcqRel);
        self.shared.request_desktop_repaint();
    }
}

async fn handle_ws_client(mut socket: WebSocket, shared: Arc<SyncShared>) {
    let mut guard = ClientGuard::enter(Arc::clone(&shared));
    let mut rx = shared.broadcast_tx.subscribe();

    if let Ok(initial_json) = shared.latest_event_json()
        && socket
            .send(Message::Text(Utf8Bytes::from(initial_json)))
            .await
            .is_err()
    {
        return;
    }

    if let Some(dj_json) = shared.latest_dj_event_json()
        && socket
            .send(Message::Text(Utf8Bytes::from(dj_json)))
            .await
            .is_err()
    {
        return;
    }

    for deck in [DeckId::A, DeckId::B] {
        if let Some(track_id) = shared.audio.deck_snapshot(deck).sound_id
            && let Some(wf) = shared.waveform_for_track(&track_id)
        {
            let wf_ev = SyncEvent::DjWaveform(DjWaveformPayload {
                deck: if deck == DeckId::A { "A" } else { "B" }.to_string(),
                track_id,
                bins: wf.bins,
                data: wf.data,
            });
            if let Ok(wf_json) = serde_json::to_string(&wf_ev)
                && socket
                    .send(Message::Text(Utf8Bytes::from(wf_json)))
                    .await
                    .is_err()
            {
                return;
            }
        }
    }

    let mut last_rx = Instant::now();
    let mut heartbeat = tokio::time::interval(Duration::from_secs(2));
    heartbeat.tick().await;

    loop {
        tokio::select! {
            incoming = socket.recv() => {
                match incoming {
                    Some(Ok(Message::Text(text))) => {
                        last_rx = Instant::now();
                        handle_ws_command_with_holds(&shared, text.as_str(), Some(&mut guard.holds));
                    }
                    Some(Ok(Message::Binary(_)))
                    | Some(Ok(Message::Ping(_)))
                    | Some(Ok(Message::Pong(_))) => {
                        last_rx = Instant::now();
                    }
                    Some(Ok(Message::Close(_))) | None => break,
                    Some(Err(_)) => break,
                }
            }
            _ = heartbeat.tick() => {
                if guard.has_active_holds() {
                    if last_rx.elapsed() >= Duration::from_secs(4) {
                        tracing::warn!("Dropping unresponsive remote client with active holds");
                        break;
                    }
                    if socket.send(Message::Ping(Bytes::new())).await.is_err() {
                        break;
                    }
                }
            }
            broadcast_msg = rx.recv() => {
                match broadcast_msg {
                    Ok(json_text) => {
                        if socket.send(Message::Text(Utf8Bytes::from(json_text))).await.is_err() {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        if let Ok(latest) = shared.latest_event_json()
                            && socket.send(Message::Text(Utf8Bytes::from(latest))).await.is_err()
                        {
                            break;
                        }
                        if let Some(dj_latest) = shared.latest_dj_event_json()
                            && socket.send(Message::Text(Utf8Bytes::from(dj_latest))).await.is_err()
                        {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        }
    }
}

fn parse_ws_command(raw_json: &str) -> Result<RemoteCommand, serde_json::Error> {
    if let Ok(cmd) = serde_json::from_str::<RemoteCommand>(raw_json) {
        return Ok(cmd);
    }
    if let Ok(legacy) = serde_json::from_str::<LegacyReorderMessage>(raw_json)
        && legacy.kind.eq_ignore_ascii_case("reorder")
    {
        return Ok(RemoteCommand::Reorder {
            from: legacy.from,
            to: legacy.to,
        });
    }
    serde_json::from_str::<RemoteCommand>(raw_json)
}

fn apply_remote_reorder(shared: &SyncShared, from: usize, to: usize) -> bool {
    let reordered = if let Ok(mut guard) = shared.sounds.write() {
        if from < guard.len() && to < guard.len() && from != to {
            let item = guard.remove(from);
            guard.insert(to, item);
            true
        } else {
            false
        }
    } else {
        false
    };

    if reordered {
        shared.push_desktop_notice(DesktopSyncNotice::ReorderSounds { from, to });
        shared.broadcast_structural_update();
    }
    reordered
}

fn apply_remote_deck_bpm(shared: &SyncShared, deck: DeckId, bpm_val: f32, tapped: bool) {
    let snap = shared.audio.deck_snapshot(deck);
    let Some(grid) = snap.corrected_grid(bpm_val, tapped) else {
        return;
    };
    shared.audio.deck_set_grid(deck, grid);
    if let Some(sound_id) = snap.sound_id {
        if let Ok(mut list) = shared.sounds.write()
            && let Some(item) = list.iter_mut().find(|s| s.id == sound_id)
        {
            item.save_beat_grid(grid, true);
        }
        let other = deck.other();
        if shared.audio.deck_snapshot(other).sound_id.as_deref() == Some(sound_id.as_str()) {
            shared.audio.deck_set_grid(other, grid);
        }
        shared.push_desktop_notice(DesktopSyncNotice::SetSoundBpm { sound_id, grid });
    }
}

#[cfg(test)]
fn handle_ws_command(shared: &Arc<SyncShared>, raw_json: &str) {
    handle_ws_command_with_holds(shared, raw_json, None);
}

fn handle_ws_command_with_holds(
    shared: &Arc<SyncShared>,
    raw_json: &str,
    holds: Option<&mut ClientHoldState>,
) {
    let cmd: RemoteCommand = match parse_ws_command(raw_json) {
        Ok(c) => c,
        Err(err) => {
            tracing::warn!("Ignored malformed WebSocket command '{raw_json}': {err}");
            return;
        }
    };

    match cmd {
        RemoteCommand::PlaySound { id } => {
            let item = shared
                .sounds
                .read()
                .ok()
                .and_then(|list| list.iter().find(|s| s.id == id).cloned());
            if let Some(sound) = item {
                if let Err(err) = shared.audio.play_item(&sound) {
                    tracing::warn!("Remote PlaySound({}) failed: {err}", sound.title);
                } else {
                    if let Ok(mut sel) = shared.selected_sound_id.write() {
                        *sel = Some(id.clone());
                    }
                    shared.push_desktop_notice(DesktopSyncNotice::SelectSound(id));
                    shared.broadcast_playback_tick();
                }
            }
        }
        RemoteCommand::Stop => {
            shared.audio.stop();
            shared.request_desktop_repaint();
            shared.broadcast_playback_tick();
        }
        RemoteCommand::Rewind => {
            shared.audio.rewind();
            shared.request_desktop_repaint();
            shared.broadcast_playback_tick();
        }
        RemoteCommand::FastForward => {
            shared.audio.fast_forward();
            shared.request_desktop_repaint();
            shared.broadcast_playback_tick();
        }
        RemoteCommand::Seek { progress } => {
            if !progress.is_finite() {
                return;
            }
            shared.audio.seek_to_progress(progress);
            shared.request_desktop_repaint();
            shared.broadcast_playback_tick();
        }
        RemoteCommand::SetPitch { speed } => {
            if !speed.is_finite() {
                return;
            }
            let clamped = speed.clamp(MIN_PLAYBACK_SPEED, MAX_PLAYBACK_SPEED);
            shared.audio.set_speed(clamped);
            shared.push_desktop_notice(DesktopSyncNotice::SetPitch(clamped));
            shared.broadcast_playback_tick();
        }
        RemoteCommand::ToggleMic => {
            let next = !shared.audio.mic_enabled();
            shared.audio.set_mic_enabled(next);
            shared.push_desktop_notice(DesktopSyncNotice::SetMicEnabled(next));
            shared.broadcast_playback_tick();
        }
        RemoteCommand::ToggleHeadphones => {
            let next = !shared.audio.headphones_enabled();
            shared.audio.set_headphones_enabled(next);
            shared.push_desktop_notice(DesktopSyncNotice::SetHeadphonesEnabled(next));
            shared.broadcast_playback_tick();
        }
        RemoteCommand::ToggleOverlap => {
            let next = !shared.allow_overlap.load(Ordering::Acquire);
            shared.allow_overlap.store(next, Ordering::Release);
            shared.audio.set_allow_overlap(next);
            shared.push_desktop_notice(DesktopSyncNotice::SetAllowOverlap(next));
            shared.broadcast_playback_tick();
        }
        RemoteCommand::Reorder { from, to } => {
            apply_remote_reorder(shared, from, to);
        }
        RemoteCommand::DjLoadTrack { deck, sound_id } => {
            let Some(deck_id) = parse_deck(&deck) else {
                return;
            };
            let item = shared
                .sounds
                .read()
                .ok()
                .and_then(|list| list.iter().find(|s| s.id == sound_id).cloned());
            if let Some(sound) = item {
                if let Err(err) = shared.audio.load_deck_track(deck_id, &sound) {
                    tracing::warn!("Remote dj_load_track({}) failed: {err}", sound.title);
                    return;
                }
                if let Ok(mut taps) = shared.tap_tempos.lock() {
                    taps[deck_id.index()] = TapTempo::default();
                }
                if sound.needs_beat_analysis() {
                    shared.push_desktop_notice(DesktopSyncNotice::AnalyzeDeck {
                        deck: deck_id,
                        force: false,
                    });
                }
                let cached_wf = shared
                    .dj_waveform_cache
                    .read()
                    .ok()
                    .is_some_and(|c| c.contains_key(&sound.id));
                if cached_wf {
                    shared.sync_and_broadcast_deck_waveform(deck_id, true);
                } else {
                    if let Ok(mut guard) = shared.last_sent_deck_tracks.lock() {
                        guard[deck_id.index()] = Some(sound.id.clone());
                    }
                    let bg_shared = Arc::clone(shared);
                    let tid = sound.id.clone();
                    let _ = thread::Builder::new()
                        .name("wawefx-remote-wf".to_string())
                        .spawn(move || {
                            if let Some(wf) = bg_shared.waveform_for_track(&tid)
                                && bg_shared.audio.deck_snapshot(deck_id).sound_id.as_deref()
                                    == Some(tid.as_str())
                            {
                                let payload = DjWaveformPayload {
                                    deck: if deck_id == DeckId::A { "A" } else { "B" }.to_string(),
                                    track_id: tid,
                                    bins: wf.bins,
                                    data: wf.data,
                                };
                                if let Ok(json) = serde_json::to_string(&SyncEvent::DjWaveform(payload)) {
                                    let _ = bg_shared.broadcast_tx.send(json);
                                }
                            }
                        });
                }
                shared.broadcast_dj_state();
                shared.request_desktop_repaint();
            }
        }
        RemoteCommand::DjPlayPause { deck } => {
            if let Some(deck_id) = parse_deck(&deck) {
                shared.audio.deck_play_pause(deck_id);
                shared.broadcast_dj_state();
                shared.request_desktop_repaint();
            }
        }
        RemoteCommand::DjStop { deck } => {
            if let Some(deck_id) = parse_deck(&deck) {
                shared.audio.deck_stop(deck_id);
                shared.broadcast_dj_state();
                shared.request_desktop_repaint();
            }
        }
        RemoteCommand::DjDelayPlay { deck } => {
            if let Some(deck_id) = parse_deck(&deck) {
                shared.audio.deck_toggle_delay_play(deck_id);
                shared.broadcast_dj_state();
                shared.request_desktop_repaint();
            }
        }
        RemoteCommand::DjCue { deck, set } => {
            if let Some(deck_id) = parse_deck(&deck) {
                if set {
                    shared.audio.deck_set_cue_point(deck_id);
                } else {
                    shared.audio.deck_jump_to_cue(deck_id);
                }
                shared.broadcast_dj_state();
                shared.request_desktop_repaint();
            }
        }
        RemoteCommand::DjLoopToggle { deck } => {
            if let Some(deck_id) = parse_deck(&deck) {
                shared.audio.deck_toggle_loop(deck_id);
                shared.broadcast_dj_state();
                shared.request_desktop_repaint();
            }
        }
        RemoteCommand::DjLoopIn { deck } => {
            if let Some(deck_id) = parse_deck(&deck) {
                shared.audio.deck_set_loop_in(deck_id);
                shared.broadcast_dj_state();
                shared.request_desktop_repaint();
            }
        }
        RemoteCommand::DjLoopOut { deck } => {
            if let Some(deck_id) = parse_deck(&deck) {
                shared.audio.deck_set_loop_out(deck_id);
                shared.broadcast_dj_state();
                shared.request_desktop_repaint();
            }
        }
        RemoteCommand::DjLoopScale { deck, factor } => {
            if let Some(deck_id) = parse_deck(&deck) {
                shared.audio.deck_scale_loop(deck_id, factor);
                shared.broadcast_dj_state();
                shared.request_desktop_repaint();
            }
        }
        RemoteCommand::DjLoopClear { deck } => {
            if let Some(deck_id) = parse_deck(&deck) {
                shared.audio.deck_clear_custom_loop(deck_id);
                shared.broadcast_dj_state();
                shared.request_desktop_repaint();
            }
        }
        RemoteCommand::DjLoopRange {
            deck,
            start_sec,
            end_sec,
        } => {
            if let Some(deck_id) = parse_deck(&deck) {
                shared
                    .audio
                    .deck_set_custom_loop_range(deck_id, start_sec, end_sec);
                shared.broadcast_dj_state();
                shared.request_desktop_repaint();
            }
        }
        RemoteCommand::DjSeek { deck, position_sec } => {
            if !position_sec.is_finite() {
                return;
            }
            if let Some(deck_id) = parse_deck(&deck) {
                shared.audio.deck_seek(deck_id, position_sec);
                shared.broadcast_dj_state();
                shared.request_desktop_repaint();
            }
        }
        RemoteCommand::DjSetPitch { deck, pitch } => {
            if !pitch.is_finite() {
                return;
            }
            if let Some(deck_id) = parse_deck(&deck) {
                shared.audio.deck_set_pitch(deck_id, pitch);
                shared.broadcast_dj_state();
                shared.request_desktop_repaint();
            }
        }
        RemoteCommand::DjNudge { deck, dir } => {
            if let Some(deck_id) = parse_deck(&deck) {
                let mult = if dir < 0 {
                    DECK_NUDGE_DOWN_MULTIPLIER
                } else if dir > 0 {
                    DECK_NUDGE_UP_MULTIPLIER
                } else {
                    1.0
                };
                if let Some(h) = holds {
                    h.held_nudge[deck_id.index()] = dir != 0;
                }
                shared.audio.deck_set_nudge_multiplier(deck_id, mult);
                shared.broadcast_dj_state();
                shared.request_desktop_repaint();
            }
        }
        RemoteCommand::DjSync { deck } => {
            if let Some(deck_id) = parse_deck(&deck) {
                shared.audio.deck_sync_to_other(deck_id);
                shared.broadcast_dj_state();
                shared.request_desktop_repaint();
            }
        }
        RemoteCommand::DjAnalyze { deck } => {
            if let Some(deck) = parse_deck(&deck) {
                shared.push_desktop_notice(DesktopSyncNotice::AnalyzeDeck { deck, force: true });
            }
        }
        RemoteCommand::DjBpmHalf { deck } => {
            if let Some(deck_id) = parse_deck(&deck)
                && let Some(base) = shared.audio.deck_snapshot(deck_id).base_bpm
            {
                apply_remote_deck_bpm(shared, deck_id, base * 0.5, false);
                shared.broadcast_dj_state();
                shared.request_desktop_repaint();
            }
        }
        RemoteCommand::DjBpmDouble { deck } => {
            if let Some(deck_id) = parse_deck(&deck)
                && let Some(base) = shared.audio.deck_snapshot(deck_id).base_bpm
            {
                apply_remote_deck_bpm(shared, deck_id, base * 2.0, false);
                shared.broadcast_dj_state();
                shared.request_desktop_repaint();
            }
        }
        RemoteCommand::DjBpmTap { deck } => {
            if let Some(deck_id) = parse_deck(&deck) {
                let tapped = shared
                    .tap_tempos
                    .lock()
                    .ok()
                    .and_then(|mut arr| arr[deck_id.index()].tap());
                if let Some(eff_bpm) = tapped {
                    let pitch = shared.audio.deck_snapshot(deck_id).pitch.max(0.1);
                    apply_remote_deck_bpm(shared, deck_id, eff_bpm / pitch, true);
                    shared.broadcast_dj_state();
                    shared.request_desktop_repaint();
                }
            }
        }
        RemoteCommand::DjKeyLock { deck } => {
            if let Some(deck_id) = parse_deck(&deck) {
                shared.audio.deck_toggle_key_lock(deck_id);
                shared.broadcast_dj_state();
                shared.request_desktop_repaint();
            }
        }
        RemoteCommand::DjPflCue { deck } => {
            if let Some(deck_id) = parse_deck(&deck) {
                shared.audio.deck_toggle_pfl(deck_id);
                shared.broadcast_dj_state();
                shared.request_desktop_repaint();
            }
        }
        RemoteCommand::DjEchoOut { deck } => {
            if let Some(deck_id) = parse_deck(&deck) {
                shared.audio.deck_toggle_echo_out(deck_id);
                shared.broadcast_dj_state();
                shared.request_desktop_repaint();
            }
        }
        RemoteCommand::DjHotCue { deck, slot, action } => {
            if let Some(deck_id) = parse_deck(&deck)
                && slot < 4
            {
                let snap = shared.audio.deck_snapshot(deck_id);
                if let Some(track_id) = snap.sound_id {
                    if action.eq_ignore_ascii_case("clear") {
                        if let Ok(mut list) = shared.sounds.write()
                            && let Some(item) = list.iter_mut().find(|s| s.id == track_id)
                        {
                            item.hot_cues[slot] = None;
                        }
                        shared.push_desktop_notice(DesktopSyncNotice::ClearHotCue {
                            sound_id: track_id,
                            slot,
                        });
                    } else {
                        let existing = shared.sounds.read().ok().and_then(|list| {
                            list.iter()
                                .find(|s| s.id == track_id)
                                .and_then(|item| item.hot_cues[slot])
                        });
                        if let Some(target_secs) = existing {
                            shared.audio.deck_seek(deck_id, target_secs);
                            shared.audio.deck_play(deck_id);
                        } else {
                            let clamped = if snap.duration_secs > 0.0 {
                                snap.position_secs.clamp(0.0, snap.duration_secs)
                            } else {
                                snap.position_secs.max(0.0)
                            };
                            if let Ok(mut list) = shared.sounds.write()
                                && let Some(item) = list.iter_mut().find(|s| s.id == track_id)
                            {
                                item.hot_cues[slot] = Some(clamped);
                            }
                            shared.push_desktop_notice(DesktopSyncNotice::SetHotCue {
                                sound_id: track_id,
                                slot,
                                secs: clamped,
                            });
                        }
                    }
                    shared.broadcast_dj_state();
                    shared.request_desktop_repaint();
                }
            }
        }
        RemoteCommand::DjLoopRoll { deck, beats } => {
            if let Some(deck_id) = parse_deck(&deck) {
                let sanitized = beats.filter(|b| b.is_finite() && *b > 0.0);
                if let Some(h) = holds {
                    h.held_roll[deck_id.index()] = sanitized.is_some();
                }
                shared.audio.deck_set_loop_roll(deck_id, sanitized);
                shared.broadcast_dj_state();
                shared.request_desktop_repaint();
            }
        }
        RemoteCommand::DjSetEq { deck, band, db } => {
            if !db.is_finite() {
                return;
            }
            if let (Some(deck_id), Some(eq_band)) = (parse_deck(&deck), parse_eq_band(&band)) {
                shared
                    .audio
                    .deck_set_eq(deck_id, eq_band, db.clamp(EQ_MIN_DB, EQ_MAX_DB));
                shared.broadcast_dj_state();
                shared.request_desktop_repaint();
            }
        }
        RemoteCommand::DjToggleKill { deck, band } => {
            if let (Some(deck_id), Some(eq_band)) = (parse_deck(&deck), parse_eq_band(&band)) {
                shared.audio.deck_toggle_eq_kill(deck_id, eq_band);
                shared.broadcast_dj_state();
                shared.request_desktop_repaint();
            }
        }
        RemoteCommand::DjSetFilter { deck, value } => {
            if !value.is_finite() {
                return;
            }
            if let Some(deck_id) = parse_deck(&deck) {
                shared
                    .audio
                    .deck_set_filter(deck_id, value.clamp(-1.0, 1.0));
                shared.broadcast_dj_state();
                shared.request_desktop_repaint();
            }
        }
        RemoteCommand::DjSetVolume { deck, volume } => {
            if !volume.is_finite() {
                return;
            }
            if let Some(deck_id) = parse_deck(&deck) {
                shared
                    .audio
                    .deck_set_gain(deck_id, volume.clamp(DECK_MIN_GAIN, DECK_MAX_GAIN));
                shared.broadcast_dj_state();
                shared.request_desktop_repaint();
            }
        }
        RemoteCommand::DjSetCrossfader { value } => {
            if !value.is_finite() {
                return;
            }
            shared.audio.set_crossfader(value.clamp(-1.0, 1.0));
            shared.broadcast_dj_state();
            shared.request_desktop_repaint();
        }
        RemoteCommand::DjSetMode { mode } => {
            let is_dj = mode.eq_ignore_ascii_case("dj") || mode.eq_ignore_ascii_case("djmode");
            shared.remote_dj_active.store(is_dj, Ordering::Release);
            if is_dj {
                shared.sync_and_broadcast_deck_waveform(DeckId::A, true);
                shared.sync_and_broadcast_deck_waveform(DeckId::B, true);
                shared.broadcast_dj_state();
            }
        }
    }
}

const MOBILE_WEB_HTML: &str = include_str!("remote_ui.html");

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_command_deserializes_all_variants() {
        let play: RemoteCommand =
            serde_json::from_str(r#"{"cmd":"PlaySound","id":"abc-123"}"#).unwrap();
        assert_eq!(
            play,
            RemoteCommand::PlaySound {
                id: "abc-123".to_string()
            }
        );

        let stop: RemoteCommand = serde_json::from_str(r#"{"cmd":"Stop"}"#).unwrap();
        assert_eq!(stop, RemoteCommand::Stop);

        let seek: RemoteCommand =
            serde_json::from_str(r#"{"cmd":"Seek","progress":0.42}"#).unwrap();
        assert_eq!(seek, RemoteCommand::Seek { progress: 0.42 });

        let pitch: RemoteCommand =
            serde_json::from_str(r#"{"cmd":"SetPitch","speed":1.45}"#).unwrap();
        assert_eq!(pitch, RemoteCommand::SetPitch { speed: 1.45 });

        let pitch_alias: RemoteCommand =
            serde_json::from_str(r#"{"cmd":"SetPitch","value":0.75}"#).unwrap();
        assert_eq!(pitch_alias, RemoteCommand::SetPitch { speed: 0.75 });

        let mic: RemoteCommand = serde_json::from_str(r#"{"cmd":"ToggleMic"}"#).unwrap();
        assert_eq!(mic, RemoteCommand::ToggleMic);

        let hp: RemoteCommand = serde_json::from_str(r#"{"cmd":"ToggleHeadphones"}"#).unwrap();
        assert_eq!(hp, RemoteCommand::ToggleHeadphones);

        let overlap: RemoteCommand = serde_json::from_str(r#"{"cmd":"ToggleOverlap"}"#).unwrap();
        assert_eq!(overlap, RemoteCommand::ToggleOverlap);

        let reorder_ws = parse_ws_command(r#"{"cmd":"Reorder","from":0,"to":2}"#).unwrap();
        assert_eq!(reorder_ws, RemoteCommand::Reorder { from: 0, to: 2 });

        let reorder_type = parse_ws_command(r#"{"type":"reorder","from":1,"to":0}"#).unwrap();
        assert_eq!(reorder_type, RemoteCommand::Reorder { from: 1, to: 0 });
    }

    #[test]
    fn remote_reorder_shifts_sounds_and_notifies_desktop() {
        let mut cfg = AppConfig::default();
        cfg.sounds.push(SoundItem::new("First", PathBuf::from("1.wav"), None, 1.0));
        cfg.sounds.push(SoundItem::new("Second", PathBuf::from("2.wav"), None, 1.0));
        cfg.sounds.push(SoundItem::new("Third", PathBuf::from("3.wav"), None, 1.0));
        let engine = AudioEngine::new(&cfg.audio);
        let shared = SyncShared::new(&cfg, engine);

        assert!(apply_remote_reorder(&shared, 0, 2));
        let titles: Vec<String> = shared
            .sounds
            .read()
            .unwrap()
            .iter()
            .map(|s| s.title.clone())
            .collect();
        assert_eq!(titles, vec!["Second", "Third", "First"]);

        let notices = shared.desktop_notices.lock().unwrap();
        assert_eq!(
            notices.as_slice(),
            &[DesktopSyncNotice::ReorderSounds { from: 0, to: 2 }]
        );
    }

    #[test]
    fn sync_events_separate_structural_updates_from_playback_ticks() {
        let theme = ThemeConfig::default();
        let list_ev = SyncEvent::SoundsListUpdated(SoundsListPayload {
            sounds: vec![SyncSoundDto {
                id: "1".to_string(),
                title: "Horn".to_string(),
                duration: "00:03".to_string(),
                duration_secs: 3.0,
                has_thumbnail: true,
                thumbnail_url: Some("/api/thumbnails/1?v=2".to_string()),
            }],
            theme: SyncThemeDto::from_theme(&theme),
            revision: 2,
        });
        let list_json = serde_json::to_string(&list_ev).unwrap();
        assert!(list_json.contains(r#""type":"SoundsListUpdated""#));
        assert!(list_json.contains(r##""bg_main":"#181B22""##));
        assert!(list_json.contains(r##""pad_card_bg":"#242936""##));
        assert!(list_json.contains(r##""accent_color":"#38BDF8""##));

        let custom_named = crate::config::NamedTheme {
            name: "Amber".to_string(),
            theme: ThemeConfig {
                bg_main: [0x12, 0x34, 0x56],
                accent_color: [0xFE, 0xDC, 0xBA],
                ..ThemeConfig::midnight_dark()
            },
        };
        let mut custom_theme = ThemeConfig::default();
        custom_theme.apply_named_preset(&custom_named);
        let custom_dto = SyncThemeDto::from_theme(&custom_theme);
        assert_eq!(custom_dto.bg_main, "#123456");
        assert_eq!(custom_dto.accent_color, "#FEDCBA");

        let tick_ev = SyncEvent::PlaybackTick(PlaybackTickPayload {
            active_sound_id: Some("1".to_string()),
            selected_sound_id: Some("1".to_string()),
            is_playing: true,
            allow_overlap: true,
            progress: 0.5,
            duration_secs: 3.0,
            speed: 1.25,
            mic_enabled: true,
            headphones_enabled: false,
        });
        let tick_json = serde_json::to_string(&tick_ev).unwrap();
        assert!(tick_json.contains(r#""type":"PlaybackTick""#));
        assert!(tick_json.contains(r#""allow_overlap":true"#));
        assert!(tick_json.contains(r#""progress":0.5"#));
        assert!(!tick_json.contains("thumbnail_url"));
    }

    #[test]
    fn remote_toggle_overlap_updates_audio_state_and_notifies_desktop() {
        let cfg = AppConfig::default();
        assert!(cfg.allow_overlap);
        let engine = AudioEngine::new(&cfg.audio);
        let shared = Arc::new(SyncShared::new(&cfg, engine));
        assert!(shared.audio.allow_overlap());

        handle_ws_command(&shared, r#"{"cmd":"ToggleOverlap"}"#);
        assert!(!shared.allow_overlap.load(Ordering::Acquire));
        assert!(!shared.audio.allow_overlap());
        assert!(!shared.latest_state.read().unwrap().allow_overlap);

        handle_ws_command(&shared, r#"{"cmd":"ToggleOverlap"}"#);
        assert!(shared.allow_overlap.load(Ordering::Acquire));
        assert!(shared.audio.allow_overlap());
        assert!(shared.latest_state.read().unwrap().allow_overlap);

        let notices = shared.desktop_notices.lock().unwrap();
        assert_eq!(
            notices.as_slice(),
            &[
                DesktopSyncNotice::SetAllowOverlap(false),
                DesktopSyncNotice::SetAllowOverlap(true),
            ]
        );
    }

    #[test]
    fn encodes_resized_png_thumbnail_bytes() {
        let temp_img =
            std::env::temp_dir().join(format!("wawefx_thumb_{}.png", uuid::Uuid::new_v4()));
        let img = image::RgbaImage::from_pixel(512, 512, image::Rgba([255, 127, 80, 255]));
        img.save(&temp_img).expect("save temp png");

        let encoded = encode_resized_thumbnail(&temp_img);
        let _ = std::fs::remove_file(&temp_img);

        let (ctype, bytes) = encoded.expect("thumbnail encoded");
        assert_eq!(ctype, "image/png");
        assert!(!bytes.is_empty());
    }

    #[test]
    fn serves_gif_thumbnails_with_image_gif_content_type() {
        let temp_gif =
            std::env::temp_dir().join(format!("wawefx_thumb_{}.gif", uuid::Uuid::new_v4()));
        let mut gif_bytes = Vec::new();
        {
            let mut encoder = image::codecs::gif::GifEncoder::new(&mut gif_bytes);
            let f1 = image::Frame::from_parts(
                image::RgbaImage::from_pixel(16, 16, image::Rgba([255, 0, 128, 255])),
                0,
                0,
                image::Delay::from_numer_denom_ms(50, 1),
            );
            let f2 = image::Frame::from_parts(
                image::RgbaImage::from_pixel(16, 16, image::Rgba([0, 200, 255, 255])),
                0,
                0,
                image::Delay::from_numer_denom_ms(50, 1),
            );
            encoder.encode_frames([f1, f2]).expect("encode gif");
        }
        std::fs::write(&temp_gif, &gif_bytes).expect("write temp gif");

        let encoded = encode_resized_thumbnail(&temp_gif);
        let _ = std::fs::remove_file(&temp_gif);

        let (ctype, served_bytes) = encoded.expect("gif thumbnail encoded");
        assert_eq!(ctype, "image/gif");
        assert_eq!(served_bytes.as_ref(), gif_bytes.as_slice());
    }

    #[test]
    fn dj_remote_commands_deserialize_all_variants() {
        let cmds = [
            r#"{"cmd":"dj_load_track","deck":"A","sound_id":"s1"}"#,
            r#"{"cmd":"dj_play_pause","deck":"A"}"#,
            r#"{"cmd":"dj_stop","deck":"B"}"#,
            r#"{"cmd":"dj_delay_play","deck":"A"}"#,
            r#"{"cmd":"dj_cue","deck":"A"}"#,
            r#"{"cmd":"dj_cue","deck":"B","set":true}"#,
            r#"{"cmd":"dj_loop_toggle","deck":"A"}"#,
            r#"{"cmd":"dj_loop_in","deck":"A"}"#,
            r#"{"cmd":"dj_loop_out","deck":"A"}"#,
            r#"{"cmd":"dj_loop_scale","deck":"A","factor":0.5}"#,
            r#"{"cmd":"dj_loop_clear","deck":"A"}"#,
            r#"{"cmd":"dj_loop_range","deck":"B","start_sec":2.0,"end_sec":6.0}"#,
            r#"{"cmd":"dj_seek","deck":"B","position_sec":12.5}"#,
            r#"{"cmd":"dj_set_pitch","deck":"A","pitch":1.08}"#,
            r#"{"cmd":"dj_nudge","deck":"A","dir":-1}"#,
            r#"{"cmd":"dj_sync","deck":"A"}"#,
            r#"{"cmd":"dj_analyze","deck":"A"}"#,
            r#"{"cmd":"dj_bpm_half","deck":"B"}"#,
            r#"{"cmd":"dj_bpm_double","deck":"B"}"#,
            r#"{"cmd":"dj_bpm_tap","deck":"A"}"#,
            r#"{"cmd":"dj_key_lock","deck":"A"}"#,
            r#"{"cmd":"dj_pfl_cue","deck":"B"}"#,
            r#"{"cmd":"dj_echo_out","deck":"A"}"#,
            r#"{"cmd":"dj_hot_cue","deck":"A","slot":2,"action":"trigger"}"#,
            r#"{"cmd":"dj_hot_cue","deck":"A","slot":2,"action":"clear"}"#,
            r#"{"cmd":"dj_loop_roll","deck":"B","beats":0.5}"#,
            r#"{"cmd":"dj_loop_roll","deck":"B","beats":null}"#,
            r#"{"cmd":"dj_set_eq","deck":"A","band":"high","db":-12.0}"#,
            r#"{"cmd":"dj_toggle_kill","deck":"B","band":"low"}"#,
            r#"{"cmd":"dj_set_filter","deck":"A","value":-0.65}"#,
            r#"{"cmd":"dj_set_volume","deck":"B","volume":1.2}"#,
            r#"{"cmd":"dj_set_crossfader","value":0.35}"#,
            r#"{"cmd":"dj_set_mode","mode":"dj"}"#,
        ];
        for raw in cmds {
            let parsed = parse_ws_command(raw).unwrap_or_else(|e| panic!("failed {raw}: {e}"));
            assert!(matches!(parsed, RemoteCommand::DjLoadTrack { .. } | RemoteCommand::DjPlayPause { .. } | RemoteCommand::DjStop { .. } | RemoteCommand::DjDelayPlay { .. } | RemoteCommand::DjCue { .. } | RemoteCommand::DjLoopToggle { .. } | RemoteCommand::DjLoopIn { .. } | RemoteCommand::DjLoopOut { .. } | RemoteCommand::DjLoopScale { .. } | RemoteCommand::DjLoopClear { .. } | RemoteCommand::DjLoopRange { .. } | RemoteCommand::DjSeek { .. } | RemoteCommand::DjSetPitch { .. } | RemoteCommand::DjNudge { .. } | RemoteCommand::DjSync { .. } | RemoteCommand::DjAnalyze { .. } | RemoteCommand::DjBpmHalf { .. } | RemoteCommand::DjBpmDouble { .. } | RemoteCommand::DjBpmTap { .. } | RemoteCommand::DjKeyLock { .. } | RemoteCommand::DjPflCue { .. } | RemoteCommand::DjEchoOut { .. } | RemoteCommand::DjHotCue { .. } | RemoteCommand::DjLoopRoll { .. } | RemoteCommand::DjSetEq { .. } | RemoteCommand::DjToggleKill { .. } | RemoteCommand::DjSetFilter { .. } | RemoteCommand::DjSetVolume { .. } | RemoteCommand::DjSetCrossfader { .. } | RemoteCommand::DjSetMode { .. }));
        }
    }

    #[test]
    fn dj_state_and_waveform_events_serialize_compact_payloads() {
        let cfg = AppConfig::default();
        let engine = AudioEngine::new(&cfg.audio);
        let shared = Arc::new(SyncShared::new(&cfg, engine));
        let state_ev = SyncEvent::DjState(shared.build_dj_state());
        let state_json = serde_json::to_string(&state_ev).unwrap();
        assert!(state_json.contains(r#""type":"DjState""#));
        assert!(state_json.contains(r#""deck_a""#));
        assert!(state_json.contains(r#""deck_b""#));
        assert!(state_json.contains(r#""crossfader":0.0"#));

        let sample_raw = [200u8, 255, 120, 40, 180, 30, 90, 240];
        let wf_compact = CompactRgbWaveform {
            bins: 2,
            data: crate::audio::waveform::encode_base64(&sample_raw),
        };
        let wf_ev = SyncEvent::DjWaveform(DjWaveformPayload {
            deck: "A".to_string(),
            track_id: "track-1".to_string(),
            bins: wf_compact.bins,
            data: wf_compact.data.clone(),
        });
        let wf_json = serde_json::to_string(&wf_ev).unwrap();
        assert!(wf_json.contains(r#""type":"DjWaveform""#));
        assert!(wf_json.contains(r#""track_id":"track-1""#));
        assert!(wf_json.contains(r#""bins":2"#));
        assert!(wf_json.contains(r#""data":"#));
        assert_eq!(
            crate::audio::waveform::decode_base64(&wf_compact.data).as_deref(),
            Some(sample_raw.as_slice())
        );
    }

    #[test]
    fn dj_remote_commands_mutate_audio_decks_and_notify_desktop() {
        let mut cfg = AppConfig::default();
        let mut s1 = SoundItem::new("Track 1", PathBuf::from("t1.wav"), None, 1.0);
        s1.bpm = Some(128.0);
        s1.duration_secs = 60.0;
        let sound_id = s1.id.clone();
        cfg.sounds.push(s1.clone());

        let engine = AudioEngine::new(&cfg.audio);
        let active = Arc::new(crate::audio::ActiveSoundData {
            id: sound_id.clone(),
            title: s1.title.clone(),
            samples: Arc::new(vec![0.25; 96_000]),
            frame_count: 48_000,
            trim_start_frame: 0,
            trim_end_frame: 48_000,
            volume_trim: 1.0,
        });
        // Preload Deck A directly into engine backend for deterministic offline testing.
        let shared = Arc::new(SyncShared::new(&cfg, engine));
        shared.audio.deck_set_base_bpm(DeckId::A, Some(128.0));
        shared.audio.stop(); // no-op safety check

        // Mutate mixer & deck controls via WebSocket commands.
        handle_ws_command(&shared, r#"{"cmd":"dj_set_eq","deck":"A","band":"high","db":-10.5}"#);
        handle_ws_command(&shared, r#"{"cmd":"dj_toggle_kill","deck":"A","band":"low"}"#);
        handle_ws_command(&shared, r#"{"cmd":"dj_set_filter","deck":"A","value":0.45}"#);
        handle_ws_command(&shared, r#"{"cmd":"dj_set_volume","deck":"A","volume":1.25}"#);
        handle_ws_command(&shared, r#"{"cmd":"dj_set_pitch","deck":"A","pitch":1.10}"#);
        handle_ws_command(&shared, r#"{"cmd":"dj_nudge","deck":"A","dir":1}"#);
        handle_ws_command(&shared, r#"{"cmd":"dj_key_lock","deck":"A"}"#);
        handle_ws_command(&shared, r#"{"cmd":"dj_pfl_cue","deck":"A"}"#);
        handle_ws_command(&shared, r#"{"cmd":"dj_echo_out","deck":"A"}"#);
        handle_ws_command(&shared, r#"{"cmd":"dj_set_crossfader","value":-0.75}"#);

        let snap = shared.audio.deck_snapshot(DeckId::A);
        assert!((snap.eq_high_db - (-10.5)).abs() < 1e-4);
        assert!(snap.kill_low);
        assert!((snap.filter - 0.45).abs() < 1e-4);
        assert!((snap.gain - 1.25).abs() < 1e-4);
        assert!((snap.pitch - 1.10).abs() < 1e-4);
        assert!((snap.nudge_multiplier - DECK_NUDGE_UP_MULTIPLIER).abs() < 1e-4);
        assert!(snap.key_lock);
        assert!(snap.pfl_cue);
        assert!(snap.echo_out);
        assert!((shared.audio.crossfader() - (-0.75)).abs() < 1e-4);

        handle_ws_command(&shared, r#"{"cmd":"dj_nudge","deck":"A","dir":0}"#);
        assert!((shared.audio.deck_snapshot(DeckId::A).nudge_multiplier - 1.0).abs() < 1e-4);

        handle_ws_command(&shared, r#"{"cmd":"dj_bpm_half","deck":"A"}"#);
        assert_eq!(shared.audio.deck_snapshot(DeckId::A).base_bpm, Some(64.0));
        handle_ws_command(&shared, r#"{"cmd":"dj_bpm_double","deck":"A"}"#);
        assert_eq!(shared.audio.deck_snapshot(DeckId::A).base_bpm, Some(128.0));

        // Simulate loaded sound on Deck A using a minimal valid 48 kHz stereo PCM WAV and test Hot Cue + Delay Play.
        let temp_wav = std::env::temp_dir().join(format!("wawefx_dj_{}.wav", uuid::Uuid::new_v4()));
        {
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
            for _ in 0..frames {
                wav.extend_from_slice(&1000i16.to_le_bytes());
                wav.extend_from_slice(&1000i16.to_le_bytes());
            }
            std::fs::write(&temp_wav, &wav).unwrap();
        }
        shared.sounds.write().unwrap()[0].audio_path = temp_wav.clone();
        let load_cmd = format!(r#"{{"cmd":"dj_load_track","deck":"A","sound_id":"{sound_id}"}}"#);
        handle_ws_command(&shared, &load_cmd);
        assert!(shared.audio.deck_snapshot(DeckId::A).bpm_analyzing);
        assert!(
            shared
                .desktop_notices
                .lock()
                .unwrap()
                .contains(&DesktopSyncNotice::AnalyzeDeck {
                    deck: DeckId::A,
                    force: false
                })
        );
        let grid = bpm::BeatGrid::new(128.725, 0.175)
            .unwrap()
            .with_downbeat(Some(2));
        shared.audio.deck_set_grid(DeckId::A, grid);
        {
            let mut list = shared.sounds.write().unwrap();
            list[0].save_beat_grid(grid, false);
        }
        let load_b = format!(r#"{{"cmd":"dj_load_track","deck":"B","sound_id":"{sound_id}"}}"#);
        handle_ws_command(&shared, &load_b);
        let state = shared.build_dj_state();
        assert_eq!(state.deck_b.beat_offset_sec, grid.offset_secs);
        assert_eq!(state.deck_b.downbeat, Some(2));
        assert!(!state.deck_b.analyzing && state.deck_b.can_sync && !state.deck_b.synced);
        handle_ws_command(&shared, r#"{"cmd":"dj_sync","deck":"B"}"#);
        let state = shared.build_dj_state();
        assert!(state.deck_b.synced && !state.deck_a.synced);
        assert_eq!(state.deck_a.effective_bpm, state.deck_b.effective_bpm);
        handle_ws_command(&shared, r#"{"cmd":"dj_sync","deck":"B"}"#);
        assert!(!shared.build_dj_state().deck_b.synced);
        let _ = std::fs::remove_file(&temp_wav);
        drop(active);

        handle_ws_command(&shared, r#"{"cmd":"dj_seek","deck":"A","position_sec":0.5}"#);
        handle_ws_command(&shared, r#"{"cmd":"dj_hot_cue","deck":"A","slot":0,"action":"trigger"}"#);
        assert!(shared.sounds.read().unwrap()[0].hot_cues[0].is_some());

        handle_ws_command(&shared, r#"{"cmd":"dj_delay_play","deck":"A"}"#);
        assert!(shared.audio.deck_delay_countdown_secs(DeckId::A).is_some());
        handle_ws_command(&shared, r#"{"cmd":"dj_delay_play","deck":"A"}"#);
        assert!(shared.audio.deck_delay_countdown_secs(DeckId::A).is_none());

        handle_ws_command(&shared, r#"{"cmd":"dj_hot_cue","deck":"A","slot":0,"action":"clear"}"#);
        assert!(shared.sounds.read().unwrap()[0].hot_cues[0].is_none());

        let notices = shared.desktop_notices.lock().unwrap();
        assert!(notices.iter().any(|n| matches!(n, DesktopSyncNotice::SetHotCue { slot: 0, .. })));
        assert!(notices.iter().any(|n| matches!(n, DesktopSyncNotice::ClearHotCue { slot: 0, .. })));
    }

    #[test]
    fn client_guard_drop_releases_only_its_own_held_nudge_and_loop_roll() {
        let cfg = AppConfig::default();
        let audio = AudioEngine::new(&cfg.audio);
        let shared = Arc::new(SyncShared::new(&cfg, audio));

        // Simulate Deck B having an independent hold from desktop or another client.
        shared.audio.deck_set_nudge_multiplier(DeckId::B, DECK_NUDGE_UP_MULTIPLIER);
        shared.audio.deck_set_loop_roll(DeckId::B, Some(0.5));

        {
            let mut guard = ClientGuard::enter(Arc::clone(&shared));
            handle_ws_command_with_holds(
                &shared,
                r#"{"cmd":"dj_nudge","deck":"A","dir":1}"#,
                Some(&mut guard.holds),
            );
            handle_ws_command_with_holds(
                &shared,
                r#"{"cmd":"dj_loop_roll","deck":"A","beats":0.25}"#,
                Some(&mut guard.holds),
            );
            assert!(guard.has_active_holds());
            assert!(shared.audio.deck_snapshot(DeckId::A).nudge_multiplier > 1.01);
            assert_eq!(shared.audio.deck_snapshot(DeckId::A).loop_roll_beats, Some(0.25));
        }

        // Dropping the disconnected client releases Deck A holds, leaving Deck B untouched.
        assert!((shared.audio.deck_snapshot(DeckId::A).nudge_multiplier - 1.0).abs() < 1e-4);
        assert_eq!(shared.audio.deck_snapshot(DeckId::A).loop_roll_beats, None);
        assert!(shared.audio.deck_snapshot(DeckId::B).nudge_multiplier > 1.01);
        assert_eq!(shared.audio.deck_snapshot(DeckId::B).loop_roll_beats, Some(0.5));
    }

    #[test]
    fn invalidate_thumbnail_clears_last_sent_deck_tracks_and_caches() {
        let cfg = AppConfig::default();
        let audio = AudioEngine::new(&cfg.audio);
        let shared = Arc::new(SyncShared::new(&cfg, audio));
        let handle = SyncServerHandle {
            shared: Arc::clone(&shared),
        };
        shared.thumb_cache.write().unwrap().insert(
            "t1".to_string(),
            CachedThumbBytes {
                source_path: PathBuf::from("a.png"),
                content_type: "image/png",
                bytes: Bytes::from_static(b"png"),
            },
        );
        shared.dj_waveform_cache.write().unwrap().insert(
            "t1".to_string(),
            CompactRgbWaveform {
                bins: 1,
                data: "AAAA".to_string(),
            },
        );
        {
            let mut sent = shared.last_sent_deck_tracks.lock().unwrap();
            sent[0] = Some("t1".to_string());
            sent[1] = Some("t2".to_string());
        }

        handle.invalidate_thumbnail("t1");
        assert!(!shared.thumb_cache.read().unwrap().contains_key("t1"));
        assert!(!shared.dj_waveform_cache.read().unwrap().contains_key("t1"));
        let sent = shared.last_sent_deck_tracks.lock().unwrap();
        assert_eq!(sent[0], None);
        assert_eq!(sent[1].as_deref(), Some("t2"));
    }

    #[test]
    fn invalid_loop_roll_does_not_arm_client_hold_state() {
        let cfg = AppConfig::default();
        let audio = AudioEngine::new(&cfg.audio);
        let shared = Arc::new(SyncShared::new(&cfg, audio));
        let mut guard = ClientGuard::enter(Arc::clone(&shared));

        handle_ws_command_with_holds(
            &shared,
            r#"{"cmd":"dj_loop_roll","deck":"A","beats":0.0}"#,
            Some(&mut guard.holds),
        );
        assert!(!guard.has_active_holds());
        assert_eq!(shared.audio.deck_snapshot(DeckId::A).loop_roll_beats, None);

        handle_ws_command_with_holds(
            &shared,
            r#"{"cmd":"dj_loop_roll","deck":"A","beats":-1.0}"#,
            Some(&mut guard.holds),
        );
        assert!(!guard.has_active_holds());
        assert_eq!(shared.audio.deck_snapshot(DeckId::A).loop_roll_beats, None);
    }
}
