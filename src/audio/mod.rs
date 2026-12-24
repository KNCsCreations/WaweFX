pub mod apo_installer;
pub mod bpm;
pub mod dsp;
pub mod mixer;
pub mod timestretch;
pub mod waveform;
pub mod yt_downloader;

pub use dsp::{
    FX_ECHO_BEAT_DIVISIONS, FX_REVERB_MAX_DECAY, FX_REVERB_MIN_DECAY, FxEffectType, FxRoute,
    FxUnitId, FxUnitParams,
};

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use anyhow::Result;

use crate::config::{AppConfig, AudioRoutingConfig, SoundItem, sanitize_trim_range};

/// Special sound ID used while auditioning trimmed slices inside the sound editor modal.
pub const PREVIEW_SOUND_ID: &str = "__wawefx_trim_preview__";

/// Allowed per-deck gain range (`0.0` muted to `1.5` boost) in DJ Mode.
pub const DECK_MIN_GAIN: f32 = 0.0;
pub const DECK_MAX_GAIN: f32 = 1.5;
/// Momentary -6% / +6% pitch-bend multipliers applied while holding DJ `Nudge -` / `Nudge +`.
pub const DECK_NUDGE_DOWN_MULTIPLIER: f32 = 0.94;
pub const DECK_NUDGE_UP_MULTIPLIER: f32 = 1.06;
pub const DECK_NUDGE_MIN_MULTIPLIER: f32 = 0.85;
pub const DECK_NUDGE_MAX_MULTIPLIER: f32 = 1.15;
/// Duration of the per-deck Delayed Play countdown timer.
pub const DELAY_PLAY_DURATION: Duration = Duration::from_secs(3);

/// Selects one of the 3 DJ channel EQ bands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EqBand {
    High,
    Mid,
    Low,
}

/// Identifies one of the two independent DJ Mode playback decks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DeckId {
    A = 0,
    B = 1,
}

impl DeckId {
    /// Zero-based deck array index (`0` for Deck A, `1` for Deck B).
    pub const fn index(self) -> usize {
        self as usize
    }

    /// Returns the opposite DJ deck (`A <-> B`).
    pub const fn other(self) -> Self {
        match self {
            DeckId::A => DeckId::B,
            DeckId::B => DeckId::A,
        }
    }

    /// Display label (`Deck A` or `Deck B`).
    pub const fn label(self) -> &'static str {
        match self {
            DeckId::A => "Deck A",
            DeckId::B => "Deck B",
        }
    }
}

/// Computes equal-power cosine/sine `(deck_a_gain, deck_b_gain)` weights from crossfader position
/// in `[-1.0, +1.0]` (`-1.0` = full Deck A, `0.0` = equal-power center, `+1.0` = full Deck B).
pub fn crossfader_gains(crossfader: f32) -> (f32, f32) {
    let t = (crossfader.clamp(-1.0, 1.0) + 1.0) * 0.5;
    let angle = t * std::f32::consts::FRAC_PI_2;
    (angle.cos().max(0.0), angle.sin().max(0.0))
}

/// Live UI telemetry snapshot for one DJ deck.
#[derive(Debug, Clone)]
pub struct DeckSnapshot {
    pub sound_id: Option<String>,
    pub title: Option<String>,
    pub duration_secs: f32,
    pub position_secs: f32,
    pub cue_secs: f32,
    pub trim_start_secs: f32,
    pub trim_end_secs: f32,
    pub is_playing: bool,
    pub loop_enabled: bool,
    pub loop_start_secs: Option<f32>,
    pub loop_end_secs: Option<f32>,
    pub loop_beats: Option<f32>,
    pub pitch: f32,
    pub gain: f32,
    pub peak_level: f32,
    pub base_bpm: Option<f32>,
    pub beat_offset_secs: f32,
    pub downbeat: Option<u8>,
    pub synced: bool,
    pub effective_bpm: Option<f32>,
    pub bpm_analyzing: bool,
    pub nudge_multiplier: f32,
    pub eq_high_db: f32,
    pub eq_mid_db: f32,
    pub eq_low_db: f32,
    pub kill_high: bool,
    pub kill_mid: bool,
    pub kill_low: bool,
    pub filter: f32,
    pub echo_out: bool,
    pub key_lock: bool,
    pub pfl_cue: bool,
    pub loop_roll_beats: Option<f32>,
}

impl DeckSnapshot {
    pub fn grid(&self) -> Option<bpm::BeatGrid> {
        bpm::BeatGrid::new(self.base_bpm?, self.beat_offset_secs as f64)
            .map(|grid| grid.with_downbeat(self.downbeat))
    }

    pub fn can_sync_to(&self, other: &Self) -> bool {
        if self.synced {
            return true;
        }
        if self.bpm_analyzing
            || other.bpm_analyzing
            || self.sound_id.is_none()
            || other.sound_id.is_none()
        {
            return false;
        }
        let (Some(a), Some(b)) = (self.base_bpm, other.base_bpm) else {
            return false;
        };
        (crate::config::MIN_PLAYBACK_SPEED..=crate::config::MAX_PLAYBACK_SPEED)
            .contains(&(b * other.pitch / a))
    }

    pub fn corrected_grid(&self, bpm: f32, tapped: bool) -> Option<bpm::BeatGrid> {
        if (!tapped || !self.is_playing)
            && let Some(grid) = self.grid()
        {
            return grid.retime(bpm, self.position_secs);
        }
        bpm::BeatGrid::new(bpm, self.position_secs as f64)
    }
}

impl Default for DeckSnapshot {
    fn default() -> Self {
        Self {
            sound_id: None,
            title: None,
            duration_secs: 0.0,
            position_secs: 0.0,
            cue_secs: 0.0,
            trim_start_secs: 0.0,
            trim_end_secs: 0.0,
            is_playing: false,
            loop_enabled: false,
            loop_start_secs: None,
            loop_end_secs: None,
            loop_beats: None,
            pitch: 1.0,
            gain: 1.0,
            peak_level: 0.0,
            base_bpm: None,
            beat_offset_secs: 0.0,
            downbeat: None,
            synced: false,
            effective_bpm: None,
            bpm_analyzing: false,
            nudge_multiplier: 1.0,
            eq_high_db: 0.0,
            eq_mid_db: 0.0,
            eq_low_db: 0.0,
            kill_high: false,
            kill_mid: false,
            kill_low: false,
            filter: 0.0,
            echo_out: false,
            key_lock: false,
            pfl_cue: false,
            loop_roll_beats: None,
        }
    }
}

/// Decoded and normalized stereo 48 kHz PCM audio buffer held in memory.
#[derive(Debug, Clone)]
pub struct DecodedSoundBuffer {
    /// Interleaved stereo (`L, R`) samples normalized to [`crate::config::TARGET_SAMPLE_RATE`].
    pub samples: Arc<Vec<f32>>,
    /// Number of stereo frames (`samples.len() / 2`).
    pub frame_count: usize,
    /// Duration of the normalized buffer in seconds at 1.0x speed.
    pub duration_secs: f32,
}

/// Immutable handle to the currently playing sound passed to audio callbacks.
#[derive(Debug, Clone)]
pub struct ActiveSoundData {
    pub id: String,
    pub title: String,
    pub samples: Arc<Vec<f32>>,
    pub frame_count: usize,
    pub trim_start_frame: usize,
    pub trim_end_frame: usize,
    pub volume_trim: f32,
}

impl ActiveSoundData {
    /// Returns clamped `[start_frame, end_frame)` playback bounds with at least 1 frame when non-empty.
    pub fn effective_frame_bounds(&self) -> (usize, usize) {
        let total = self.frame_count.min(self.samples.len() / 2);
        if total == 0 {
            return (0, 0);
        }
        let raw_end = if self.trim_end_frame == 0 {
            total
        } else {
            self.trim_end_frame.min(total)
        };
        let start = self.trim_start_frame.min(total.saturating_sub(1));
        let end = raw_end.max(start + 1).min(total);
        (start, end)
    }

    /// Returns the number of active frames in the `[trim_start_frame, trim_end_frame)` slice.
    pub fn trimmed_frame_count(&self) -> usize {
        let (start, end) = self.effective_frame_bounds();
        end.saturating_sub(start)
    }
}

/// Converts normalized `trim_start..trim_end` fractions into `[start_frame, end_frame)` frame bounds.
pub fn compute_trim_frame_bounds(
    frame_count: usize,
    trim_start: f32,
    trim_end: f32,
) -> (usize, usize) {
    if frame_count == 0 {
        return (0, 0);
    }
    let (norm_s, norm_e) = sanitize_trim_range(trim_start, trim_end);
    let start = ((norm_s as f64 * frame_count as f64).round() as usize)
        .min(frame_count.saturating_sub(1));
    let end = ((norm_e as f64 * frame_count as f64).round() as usize)
        .max(start + 1)
        .min(frame_count);
    (start, end)
}

pub type ActiveSound = Arc<ActiveSoundData>;

/// Enumerated OS audio input and output device names.
#[derive(Debug, Clone, Default)]
pub struct AudioDeviceList {
    pub input_devices: Vec<String>,
    pub output_devices: Vec<String>,
}

/// Diagnostic snapshot exposed to the toolbar `!` status indicator and Settings modal.
#[derive(Debug, Clone, Default)]
pub struct AudioEngineStatus {
    pub backend_name: &'static str,
    pub has_warning: bool,
    pub summary: String,
    pub warnings: Vec<String>,
    pub active_mic_input: Option<String>,
    pub active_virtual_mic_output: Option<String>,
    pub active_headphones_output: Option<String>,
    pub mic_ring_fill_ms: f32,
    pub measured_mic_in_fps: u32,
    pub measured_vmic_out_fps: u32,
}

/// Abstraction over WaweFX audio routing backends (Software Mixer vs. future Windows APO hook).
pub trait AudioBackend: Send + Sync {
    fn backend_name(&self) -> &'static str;
    fn apply_routing_config(&self, config: &AudioRoutingConfig);
    fn play_sound(&self, sound: ActiveSound);
    fn stop(&self);
    fn seek_relative_secs(&self, delta_secs: f32);
    fn seek_to_progress(&self, progress: f32);
    fn set_scrub_paused(&self, paused: bool);
    fn set_speed(&self, speed: f32);
    fn speed(&self) -> f32;
    fn set_mic_volume(&self, volume: f32);
    fn mic_volume(&self) -> f32;
    fn set_headphones_volume(&self, volume: f32);
    fn headphones_volume(&self) -> f32;
    fn set_mic_enabled(&self, enabled: bool);
    fn mic_enabled(&self) -> bool;
    fn set_headphones_enabled(&self, enabled: bool);
    fn headphones_enabled(&self) -> bool;
    fn set_allow_overlap(&self, allow: bool);
    fn allow_overlap(&self) -> bool;
    fn is_playing(&self) -> bool;
    fn playback_progress(&self) -> f32;
    fn active_sound_duration_secs(&self) -> f32;
    fn active_sound_id(&self) -> Option<String>;
    fn status_snapshot(&self) -> AudioEngineStatus;
    fn available_devices(&self) -> AudioDeviceList;

    // --- Dual-Deck DJ Mode controls ---
    fn deck_load(&self, _deck: DeckId, _sound: ActiveSound) {}
    fn deck_unload(&self, _deck: DeckId) {}
    fn deck_play(&self, _deck: DeckId) {}
    fn deck_play_pause(&self, _deck: DeckId) {}
    fn deck_stop(&self, _deck: DeckId) {}
    fn deck_seek(&self, _deck: DeckId, _seconds: f32) {}
    fn deck_set_cue_point(&self, _deck: DeckId) {}
    fn deck_jump_to_cue(&self, _deck: DeckId) {}
    fn deck_toggle_loop(&self, _deck: DeckId) {}
    fn deck_set_loop_in(&self, _deck: DeckId) {}
    fn deck_set_loop_out(&self, _deck: DeckId) {}
    fn deck_set_custom_loop_range(&self, _deck: DeckId, _start_secs: f32, _end_secs: f32) {}
    fn deck_scale_loop(&self, _deck: DeckId, _factor: f32) {}
    fn deck_clear_custom_loop(&self, _deck: DeckId) {}
    fn deck_set_pitch(&self, _deck: DeckId, _pitch: f32) {}
    fn deck_set_gain(&self, _deck: DeckId, _gain: f32) {}
    fn deck_set_base_bpm(&self, _deck: DeckId, _bpm: Option<f32>) {}
    fn deck_set_grid(&self, deck: DeckId, grid: bpm::BeatGrid) {
        self.deck_set_base_bpm(deck, Some(grid.bpm));
    }
    fn deck_set_bpm_analyzing(&self, _deck: DeckId, _analyzing: bool) {}
    fn deck_set_nudge_multiplier(&self, _deck: DeckId, _multiplier: f32) {}
    fn deck_sync_to_other(&self, _deck: DeckId) -> bool {
        false
    }
    fn deck_set_eq(&self, _deck: DeckId, _band: EqBand, _db: f32) {}
    fn deck_toggle_eq_kill(&self, _deck: DeckId, _band: EqBand) {}
    fn deck_set_filter(&self, _deck: DeckId, _value: f32) {}
    fn deck_toggle_echo_out(&self, _deck: DeckId) {}
    fn deck_toggle_key_lock(&self, _deck: DeckId) {}
    fn deck_toggle_pfl(&self, _deck: DeckId) {}
    fn deck_set_loop_roll(&self, _deck: DeckId, _beats: Option<f32>) {}
    fn deck_snapshot(&self, _deck: DeckId) -> DeckSnapshot {
        DeckSnapshot::default()
    }
    fn set_crossfader(&self, _value: f32) {}
    fn crossfader(&self) -> f32 {
        0.0
    }
    fn any_deck_playing(&self) -> bool {
        false
    }
    fn fx_snapshot(&self, unit: FxUnitId) -> FxUnitParams {
        FxUnitParams::default_for(unit)
    }
    fn fx_set_enabled(&self, _unit: FxUnitId, _enabled: bool) {}
    fn fx_toggle_enabled(&self, _unit: FxUnitId) {}
    fn fx_set_effect(&self, _unit: FxUnitId, _effect: FxEffectType) {}
    fn fx_set_route(&self, _unit: FxUnitId, _route: FxRoute) {}
    fn fx_set_wet(&self, _unit: FxUnitId, _wet: f32) {}
    fn fx_set_decay(&self, _unit: FxUnitId, _decay: f32) {}
    fn fx_set_echo_beats(&self, _unit: FxUnitId, _beats: f32) {}
}

/// High-level WaweFX audio controller coordinating decoded buffers and backend routing.
#[derive(Clone)]
pub struct AudioEngine {
    backend: Arc<dyn AudioBackend>,
    decoded_cache: Arc<RwLock<HashMap<String, DecodedSoundBuffer>>>,
    waveform_cache: Arc<RwLock<HashMap<PathBuf, Arc<Vec<f32>>>>>,
    rgb_waveform_cache: Arc<RwLock<HashMap<PathBuf, Arc<Vec<waveform::RgbWaveformBin>>>>>,
    rgb_waveform_pending: Arc<Mutex<HashSet<PathBuf>>>,
    last_preview_buffer: Arc<Mutex<Option<(PathBuf, DecodedSoundBuffer)>>>,
    delay_play_timers: Arc<Mutex<[Option<(String, Instant)>; 2]>>,
}

impl AudioEngine {
    /// Initializes the default real-time software mixer backend with the persisted routing config.
    pub fn new(config: &AudioRoutingConfig) -> Self {
        let backend: Arc<dyn AudioBackend> = Arc::new(mixer::SoftwareMixerBackend::new(config));
        Self {
            backend,
            decoded_cache: Arc::new(RwLock::new(HashMap::new())),
            waveform_cache: Arc::new(RwLock::new(HashMap::new())),
            rgb_waveform_cache: Arc::new(RwLock::new(HashMap::new())),
            rgb_waveform_pending: Arc::new(Mutex::new(HashSet::new())),
            last_preview_buffer: Arc::new(Mutex::new(None)),
            delay_play_timers: Arc::new(Mutex::new([None, None])),
        }
    }

    /// Wraps a specific [`AudioBackend`] implementation and applies the initial routing config.
    pub fn with_backend(backend: Arc<dyn AudioBackend>, config: &AudioRoutingConfig) -> Self {
        backend.apply_routing_config(config);
        Self {
            backend,
            decoded_cache: Arc::new(RwLock::new(HashMap::new())),
            waveform_cache: Arc::new(RwLock::new(HashMap::new())),
            rgb_waveform_cache: Arc::new(RwLock::new(HashMap::new())),
            rgb_waveform_pending: Arc::new(Mutex::new(HashSet::new())),
            last_preview_buffer: Arc::new(Mutex::new(None)),
            delay_play_timers: Arc::new(Mutex::new([None, None])),
        }
    }

    /// Probes an audio file's duration (seconds) by decoding and normalizing offline.
    pub fn probe_audio_duration(path: &Path) -> Result<f32> {
        let decoded = mixer::decode_audio_file(path)?;
        Ok(decoded.duration_secs)
    }

    /// Probes an audio file's duration and downsampled waveform peaks, caching both peaks and preview PCM.
    pub fn probe_audio_with_peaks(&self, path: &Path) -> Result<(f32, Arc<Vec<f32>>)> {
        let resolved = AppConfig::resolve_asset_path(path);
        let decoded = mixer::decode_audio_file(&resolved)?;
        let duration = decoded.duration_secs;
        let peaks = Arc::new(mixer::compute_waveform_peaks(
            &decoded.samples,
            mixer::WAVEFORM_BAR_COUNT,
        ));
        if let Ok(mut wf_guard) = self.waveform_cache.write() {
            wf_guard.insert(resolved.clone(), Arc::clone(&peaks));
        }
        if let Ok(mut prev_guard) = self.last_preview_buffer.lock() {
            *prev_guard = Some((resolved, decoded));
        }
        Ok((duration, peaks))
    }

    /// Returns cached downsampled waveform peaks for `path` without blocking on file decode.
    pub fn cached_waveform_peaks(&self, path: &Path) -> Option<Arc<Vec<f32>>> {
        let resolved = AppConfig::resolve_asset_path(path);
        self.waveform_cache
            .read()
            .ok()
            .and_then(|guard| guard.get(&resolved).cloned())
    }

    /// Returns cached downsampled waveform peaks for `path`, decoding once if not cached yet.
    pub fn waveform_peaks_for_path(&self, path: &Path) -> Result<Arc<Vec<f32>>> {
        let resolved = AppConfig::resolve_asset_path(path);
        if let Some(cached) = self
            .waveform_cache
            .read()
            .ok()
            .and_then(|guard| guard.get(&resolved).cloned())
        {
            return Ok(cached);
        }
        let (_, peaks) = self.probe_audio_with_peaks(&resolved)?;
        Ok(peaks)
    }

    /// Previews a trimmed `[trim_start, trim_end]` slice directly from `path` inside the editor modal.
    pub fn preview_trimmed_file(
        &self,
        path: &Path,
        volume_trim: f32,
        trim_start: f32,
        trim_end: f32,
    ) -> Result<()> {
        let resolved = AppConfig::resolve_asset_path(path);
        let buffer = if let Some(cached) = self
            .last_preview_buffer
            .lock()
            .ok()
            .and_then(|guard| {
                guard
                    .as_ref()
                    .filter(|(p, _)| p == &resolved)
                    .map(|(_, b)| b.clone())
            }) {
            cached
        } else {
            let decoded = mixer::decode_audio_file(&resolved)?;
            if let Ok(mut prev_guard) = self.last_preview_buffer.lock() {
                *prev_guard = Some((resolved.clone(), decoded.clone()));
            }
            decoded
        };

        let (trim_start_frame, trim_end_frame) =
            compute_trim_frame_bounds(buffer.frame_count, trim_start, trim_end);
        let active = Arc::new(ActiveSoundData {
            id: PREVIEW_SOUND_ID.to_string(),
            title: "Trim Preview".to_string(),
            samples: buffer.samples,
            frame_count: buffer.frame_count,
            trim_start_frame,
            trim_end_frame,
            volume_trim: volume_trim.clamp(0.0, 2.0),
        });
        self.stop();
        self.backend.play_sound(active);
        Ok(())
    }

    /// Decodes a [`SoundItem`] offline into a 48 kHz stereo buffer and stores it in the cache.
    pub fn decode_and_cache(&self, sound: &SoundItem) -> Result<DecodedSoundBuffer> {
        let resolved_path = sound.resolved_audio_path();
        let decoded = mixer::decode_audio_file(&resolved_path)?;
        if let Ok(mut guard) = self.decoded_cache.write() {
            guard.insert(sound.id.clone(), decoded.clone());
        }
        let peaks = Arc::new(mixer::compute_waveform_peaks(
            &decoded.samples,
            mixer::WAVEFORM_BAR_COUNT,
        ));
        if let Ok(mut wf_guard) = self.waveform_cache.write() {
            wf_guard.entry(resolved_path).or_insert(peaks);
        }
        Ok(decoded)
    }

    /// Drops a cached sound buffer (for example after a sound is removed or its file changes).
    pub fn invalidate_cached_sound(&self, sound_id: &str) {
        if let Ok(mut guard) = self.decoded_cache.write() {
            guard.remove(sound_id);
        }
    }

    /// Plays a soundboard item immediately, decoding and caching on first play if needed.
    pub fn play_item(&self, sound: &SoundItem) -> Result<()> {
        let cached = self
            .decoded_cache
            .read()
            .ok()
            .and_then(|guard| guard.get(&sound.id).cloned());

        let buffer = match cached {
            Some(buf) => buf,
            None => self.decode_and_cache(sound)?,
        };

        let (trim_start_frame, trim_end_frame) =
            compute_trim_frame_bounds(buffer.frame_count, sound.trim_start, sound.trim_end);

        let active = Arc::new(ActiveSoundData {
            id: sound.id.clone(),
            title: sound.title.clone(),
            samples: buffer.samples,
            frame_count: buffer.frame_count,
            trim_start_frame,
            trim_end_frame,
            volume_trim: sound.volume_trim,
        });
        self.backend.play_sound(active);
        Ok(())
    }

    pub fn stop(&self) {
        self.backend.stop();
    }

    /// Rewinds active playback by 5 seconds.
    pub fn rewind(&self) {
        self.backend.seek_relative_secs(-5.0);
    }

    /// Fast-forwards active playback by 5 seconds.
    pub fn fast_forward(&self) {
        self.backend.seek_relative_secs(5.0);
    }

    /// Seeks directly to a normalized playback position in `0.0..=1.0`.
    pub fn seek_to_progress(&self, progress: f32) {
        self.backend.seek_to_progress(progress);
    }

    /// Mutes/pauses sound playback temporarily during timeline scrubbing without clearing the active sound.
    pub fn set_scrub_paused(&self, paused: bool) {
        self.backend.set_scrub_paused(paused);
    }

    pub fn apply_routing_config(&self, config: &AudioRoutingConfig) {
        self.backend.apply_routing_config(config);
    }

    pub fn set_speed(&self, speed: f32) {
        self.backend.set_speed(speed);
    }

    pub fn speed(&self) -> f32 {
        self.backend.speed()
    }

    pub fn set_mic_volume(&self, volume: f32) {
        self.backend.set_mic_volume(volume);
    }

    pub fn mic_volume(&self) -> f32 {
        self.backend.mic_volume()
    }

    pub fn set_headphones_volume(&self, volume: f32) {
        self.backend.set_headphones_volume(volume);
    }

    pub fn headphones_volume(&self) -> f32 {
        self.backend.headphones_volume()
    }

    pub fn set_mic_enabled(&self, enabled: bool) {
        self.backend.set_mic_enabled(enabled);
    }

    pub fn mic_enabled(&self) -> bool {
        self.backend.mic_enabled()
    }

    pub fn set_headphones_enabled(&self, enabled: bool) {
        self.backend.set_headphones_enabled(enabled);
    }

    pub fn headphones_enabled(&self) -> bool {
        self.backend.headphones_enabled()
    }

    pub fn set_allow_overlap(&self, allow: bool) {
        self.backend.set_allow_overlap(allow);
    }

    pub fn allow_overlap(&self) -> bool {
        self.backend.allow_overlap()
    }

    pub fn is_playing(&self) -> bool {
        self.backend.is_playing()
    }

    pub fn playback_progress(&self) -> f32 {
        self.backend.playback_progress()
    }

    pub fn active_sound_duration_secs(&self) -> f32 {
        self.backend.active_sound_duration_secs()
    }

    pub fn active_sound_id(&self) -> Option<String> {
        self.backend.active_sound_id()
    }

    pub fn status_snapshot(&self) -> AudioEngineStatus {
        self.backend.status_snapshot()
    }

    pub fn available_devices(&self) -> AudioDeviceList {
        self.backend.available_devices()
    }

    /// Loads a [`SoundItem`] into DJ Deck A or B (decoding and caching PCM/waveform on first load).
    pub fn load_deck_track(&self, deck: DeckId, sound: &SoundItem) -> Result<()> {
        let cached = self
            .decoded_cache
            .read()
            .ok()
            .and_then(|guard| guard.get(&sound.id).cloned());

        let buffer = match cached {
            Some(buf) => buf,
            None => self.decode_and_cache(sound)?,
        };

        let (trim_start_frame, trim_end_frame) =
            compute_trim_frame_bounds(buffer.frame_count, sound.trim_start, sound.trim_end);

        let active = Arc::new(ActiveSoundData {
            id: sound.id.clone(),
            title: sound.title.clone(),
            samples: buffer.samples,
            frame_count: buffer.frame_count,
            trim_start_frame,
            trim_end_frame,
            volume_trim: sound.volume_trim,
        });
        self.deck_cancel_delay_play(deck);
        self.backend.deck_load(deck, active);
        if let Some(mut grid) = sound
            .bpm
            .zip(sound.beat_offset_secs)
            .and_then(|(bpm, offset)| bpm::BeatGrid::new(bpm, offset as f64))
        {
            if let crate::config::BeatGridSource::PercussionV2 { downbeat } = sound.grid_source {
                grid = grid.with_downbeat(downbeat);
            }
            self.backend.deck_set_grid(deck, grid);
        } else {
            self.backend.deck_set_base_bpm(deck, sound.bpm);
        }
        self.backend.deck_set_bpm_analyzing(deck, sound.needs_beat_analysis());
        Ok(())
    }

    pub fn unload_deck_track(&self, deck: DeckId) {
        self.deck_cancel_delay_play(deck);
        self.backend.deck_unload(deck);
    }

    pub fn deck_play(&self, deck: DeckId) {
        self.deck_cancel_delay_play(deck);
        self.backend.deck_play(deck);
    }

    pub fn deck_play_pause(&self, deck: DeckId) {
        self.deck_cancel_delay_play(deck);
        self.backend.deck_play_pause(deck);
    }

    pub fn deck_stop(&self, deck: DeckId) {
        self.deck_cancel_delay_play(deck);
        self.backend.deck_stop(deck);
    }

    pub fn deck_seek(&self, deck: DeckId, seconds: f32) {
        self.backend.deck_seek(deck, seconds);
    }

    pub fn deck_set_cue_point(&self, deck: DeckId) {
        self.backend.deck_set_cue_point(deck);
    }

    pub fn deck_jump_to_cue(&self, deck: DeckId) {
        self.backend.deck_jump_to_cue(deck);
    }

    pub fn deck_toggle_loop(&self, deck: DeckId) {
        self.backend.deck_toggle_loop(deck);
    }

    pub fn deck_set_loop_in(&self, deck: DeckId) {
        self.backend.deck_set_loop_in(deck);
    }

    pub fn deck_set_loop_out(&self, deck: DeckId) {
        self.backend.deck_set_loop_out(deck);
    }

    pub fn deck_set_custom_loop_range(&self, deck: DeckId, start_secs: f32, end_secs: f32) {
        self.backend
            .deck_set_custom_loop_range(deck, start_secs, end_secs);
    }

    pub fn deck_scale_loop(&self, deck: DeckId, factor: f32) {
        self.backend.deck_scale_loop(deck, factor);
    }

    pub fn deck_clear_custom_loop(&self, deck: DeckId) {
        self.backend.deck_clear_custom_loop(deck);
    }

    pub fn deck_set_pitch(&self, deck: DeckId, pitch: f32) {
        self.backend.deck_set_pitch(deck, pitch);
    }

    pub fn deck_set_gain(&self, deck: DeckId, gain: f32) {
        self.backend.deck_set_gain(deck, gain);
    }

    pub fn deck_snapshot(&self, deck: DeckId) -> DeckSnapshot {
        self.backend.deck_snapshot(deck)
    }

    pub fn set_crossfader(&self, value: f32) {
        self.backend.set_crossfader(value);
    }

    pub fn crossfader(&self) -> f32 {
        self.backend.crossfader()
    }

    /// Returns the already-decoded stereo 48 kHz samples for `sound_id` if cached in memory.
    pub fn cached_decoded_samples(&self, sound_id: &str) -> Option<Arc<Vec<f32>>> {
        self.decoded_cache
            .read()
            .ok()
            .and_then(|guard| guard.get(sound_id).map(|b| Arc::clone(&b.samples)))
    }

    pub fn deck_set_base_bpm(&self, deck: DeckId, bpm: Option<f32>) {
        self.backend.deck_set_base_bpm(deck, bpm);
    }

    pub fn deck_set_grid(&self, deck: DeckId, grid: bpm::BeatGrid) {
        self.backend.deck_set_grid(deck, grid);
    }

    pub fn deck_set_bpm_analyzing(&self, deck: DeckId, analyzing: bool) {
        self.backend.deck_set_bpm_analyzing(deck, analyzing);
    }

    pub fn deck_set_nudge_multiplier(&self, deck: DeckId, multiplier: f32) {
        self.backend.deck_set_nudge_multiplier(deck, multiplier);
    }

    pub fn deck_sync_to_other(&self, deck: DeckId) -> bool {
        self.backend.deck_sync_to_other(deck)
    }

    pub fn deck_set_eq(&self, deck: DeckId, band: EqBand, db: f32) {
        self.backend.deck_set_eq(deck, band, db);
    }

    pub fn deck_toggle_eq_kill(&self, deck: DeckId, band: EqBand) {
        self.backend.deck_toggle_eq_kill(deck, band);
    }

    pub fn deck_set_filter(&self, deck: DeckId, value: f32) {
        self.backend.deck_set_filter(deck, value);
    }

    pub fn deck_toggle_echo_out(&self, deck: DeckId) {
        self.backend.deck_toggle_echo_out(deck);
    }

    pub fn deck_toggle_key_lock(&self, deck: DeckId) {
        self.backend.deck_toggle_key_lock(deck);
    }

    pub fn deck_toggle_pfl(&self, deck: DeckId) {
        self.backend.deck_toggle_pfl(deck);
    }

    pub fn deck_set_loop_roll(&self, deck: DeckId, beats: Option<f32>) {
        self.backend.deck_set_loop_roll(deck, beats);
    }

    pub fn any_deck_playing(&self) -> bool {
        self.backend.any_deck_playing()
    }

    pub fn fx_snapshot(&self, unit: FxUnitId) -> FxUnitParams {
        self.backend.fx_snapshot(unit)
    }

    pub fn fx_set_enabled(&self, unit: FxUnitId, enabled: bool) {
        self.backend.fx_set_enabled(unit, enabled);
    }

    pub fn fx_toggle_enabled(&self, unit: FxUnitId) {
        self.backend.fx_toggle_enabled(unit);
    }

    pub fn fx_set_effect(&self, unit: FxUnitId, effect: FxEffectType) {
        self.backend.fx_set_effect(unit, effect);
    }

    pub fn fx_set_route(&self, unit: FxUnitId, route: FxRoute) {
        self.backend.fx_set_route(unit, route);
    }

    pub fn fx_set_wet(&self, unit: FxUnitId, wet: f32) {
        self.backend.fx_set_wet(unit, wet);
    }

    pub fn fx_set_decay(&self, unit: FxUnitId, decay: f32) {
        self.backend.fx_set_decay(unit, decay);
    }

    pub fn fx_set_echo_beats(&self, unit: FxUnitId, beats: f32) {
        self.backend.fx_set_echo_beats(unit, beats);
    }

    /// Arms or cancels the shared 3-second Delayed Play countdown for `deck`.
    pub fn deck_toggle_delay_play(&self, deck: DeckId) {
        let snap = self.backend.deck_snapshot(deck);
        let Some(track_id) = snap.sound_id else {
            self.deck_cancel_delay_play(deck);
            return;
        };
        if snap.is_playing {
            self.deck_cancel_delay_play(deck);
            return;
        }
        if let Ok(mut guard) = self.delay_play_timers.lock() {
            let slot = &mut guard[deck.index()];
            if slot.as_ref().is_some_and(|(id, _)| id == &track_id) {
                *slot = None;
            } else {
                *slot = Some((track_id, Instant::now() + DELAY_PLAY_DURATION));
            }
        }
    }

    /// Cancels any active Delayed Play countdown on `deck`.
    pub fn deck_cancel_delay_play(&self, deck: DeckId) {
        if let Ok(mut guard) = self.delay_play_timers.lock() {
            guard[deck.index()] = None;
        }
    }

    /// Remaining seconds (`0.0..=3.0`) on `deck`'s active Delayed Play timer, or `None`.
    pub fn deck_delay_countdown_secs(&self, deck: DeckId) -> Option<f32> {
        let snap = self.backend.deck_snapshot(deck);
        if snap.is_playing {
            return None;
        }
        let current_id = snap.sound_id?;
        let guard = self.delay_play_timers.lock().ok()?;
        let (timer_id, deadline) = guard[deck.index()].as_ref()?;
        if timer_id != &current_id {
            return None;
        }
        Some(
            deadline
                .saturating_duration_since(Instant::now())
                .as_secs_f32()
                .clamp(0.0, DELAY_PLAY_DURATION.as_secs_f32()),
        )
    }

    /// Advances both decks' Delayed Play timers, starting playback upon expiry.
    /// Returns `true` while at least one countdown remains active.
    pub fn tick_deck_delay_play(&self) -> bool {
        let now = Instant::now();
        let mut to_fire = [false; 2];
        let mut any_active = false;
        let snaps = [
            self.backend.deck_snapshot(DeckId::A),
            self.backend.deck_snapshot(DeckId::B),
        ];

        if let Ok(mut guard) = self.delay_play_timers.lock() {
            for (idx, snap) in snaps.iter().enumerate() {
                let Some((timer_id, deadline)) = guard[idx].as_ref() else {
                    continue;
                };
                let valid = !snap.is_playing
                    && snap
                        .sound_id
                        .as_deref()
                        .is_some_and(|id| id == timer_id.as_str());
                if !valid {
                    guard[idx] = None;
                } else if now >= *deadline {
                    guard[idx] = None;
                    to_fire[idx] = true;
                } else {
                    any_active = true;
                }
            }
        }

        if to_fire[0] {
            self.deck_play(DeckId::A);
        }
        if to_fire[1] {
            self.deck_play(DeckId::B);
        }
        any_active
    }

    /// Returns cached 3-band RGB waveform bins for `path` without blocking the UI thread.
    pub fn cached_rgb_waveform(&self, path: &Path) -> Option<Arc<Vec<waveform::RgbWaveformBin>>> {
        let resolved = AppConfig::resolve_asset_path(path);
        self.rgb_waveform_cache
            .read()
            .ok()
            .and_then(|guard| guard.get(&resolved).cloned())
    }

    /// Removes any cached 3-band RGB waveform for `path` so modified audio regenerates cleanly.
    pub fn invalidate_rgb_waveform(&self, path: &Path) {
        if path.as_os_str().is_empty() {
            return;
        }
        let resolved = AppConfig::resolve_asset_path(path);
        if let Ok(mut guard) = self.rgb_waveform_cache.write() {
            guard.remove(&resolved);
        }
    }

    /// Computes and caches the high-resolution 3-band RGB waveform on a background thread
    /// as a read-only visual job completely separate from BPM / BeatGrid analysis.
    pub fn ensure_rgb_waveform_async(
        &self,
        sound_id: &str,
        path: &Path,
        on_ready: impl FnOnce() + Send + 'static,
    ) {
        let resolved = AppConfig::resolve_asset_path(path);
        if self
            .rgb_waveform_cache
            .read()
            .ok()
            .is_some_and(|guard| guard.contains_key(&resolved))
        {
            return;
        }
        let inserted = self
            .rgb_waveform_pending
            .lock()
            .ok()
            .is_some_and(|mut pending| pending.insert(resolved.clone()));
        if !inserted {
            return;
        }

        let cached_samples = self.cached_decoded_samples(sound_id);
        let cache = Arc::clone(&self.rgb_waveform_cache);
        let pending = Arc::clone(&self.rgb_waveform_pending);
        let resolved_for_thread = resolved.clone();

        let spawned = std::thread::Builder::new()
            .name("wawefx-rgb-waveform".to_string())
            .spawn(move || {
                let bins = if let Some(samples) = cached_samples {
                    let bars = waveform::desktop_bar_count(
                        samples.len() / 2,
                        crate::config::TARGET_SAMPLE_RATE,
                    );
                    Some(waveform::compute_rgb_waveform(
                        &samples,
                        crate::config::TARGET_SAMPLE_RATE,
                        bars,
                    ))
                } else {
                    mixer::decode_audio_file(&resolved_for_thread)
                        .ok()
                        .map(|decoded| {
                            let bars = waveform::desktop_bar_count(
                                decoded.samples.len() / 2,
                                crate::config::TARGET_SAMPLE_RATE,
                            );
                            waveform::compute_rgb_waveform(
                                &decoded.samples,
                                crate::config::TARGET_SAMPLE_RATE,
                                bars,
                            )
                        })
                };

                if let Some(bins) = bins
                    && !bins.is_empty()
                    && let Ok(mut guard) = cache.write()
                {
                    guard.insert(resolved_for_thread.clone(), Arc::new(bins));
                }
                if let Ok(mut p) = pending.lock() {
                    p.remove(&resolved_for_thread);
                }
                on_ready();
            });

        if spawned.is_err()
            && let Ok(mut p) = self.rgb_waveform_pending.lock()
        {
            p.remove(&resolved);
        }
    }

    /// Computes compact Base64-packed 3-band RGB waveform data for remote DJ clients,
    /// reusing and populating the shared high-resolution desktop RGB cache.
    pub fn dj_rgb_waveform(
        &self,
        sound_id: &str,
        audio_path: Option<&Path>,
    ) -> Option<waveform::CompactRgbWaveform> {
        let resolved = audio_path.map(AppConfig::resolve_asset_path);
        let full_bins = if let Some(ref res_path) = resolved
            && let Some(cached) = self
                .rgb_waveform_cache
                .read()
                .ok()
                .and_then(|guard| guard.get(res_path).cloned())
        {
            cached
        } else {
            let computed = if let Some(samples) = self.cached_decoded_samples(sound_id) {
                let bars = waveform::desktop_bar_count(
                    samples.len() / 2,
                    crate::config::TARGET_SAMPLE_RATE,
                );
                waveform::compute_rgb_waveform(
                    &samples,
                    crate::config::TARGET_SAMPLE_RATE,
                    bars,
                )
            } else {
                let res_path = resolved.as_deref()?;
                let decoded = mixer::decode_audio_file(res_path).ok()?;
                let bars = waveform::desktop_bar_count(
                    decoded.samples.len() / 2,
                    crate::config::TARGET_SAMPLE_RATE,
                );
                waveform::compute_rgb_waveform(
                    &decoded.samples,
                    crate::config::TARGET_SAMPLE_RATE,
                    bars,
                )
            };
            if computed.is_empty() {
                return None;
            }
            let arc_bins = Arc::new(computed);
            if let Some(res_path) = resolved
                && let Ok(mut guard) = self.rgb_waveform_cache.write()
            {
                guard.insert(res_path, Arc::clone(&arc_bins));
            }
            arc_bins
        };

        let target_bars = (full_bins.len() * 3 / 4)
            .clamp(waveform::DJ_REMOTE_MIN_BARS, waveform::DJ_REMOTE_MAX_BARS)
            .min(full_bins.len());
        let resampled = waveform::resample_rgb_waveform(&full_bins, target_bars);
        Some(waveform::CompactRgbWaveform::from_bins(&resampled))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_delay_play_timer_toggles_expires_and_cancels_on_track_change() {
        let engine = AudioEngine::new(&AudioRoutingConfig::default());
        let sound_a = SoundItem::new("Track A", PathBuf::from("a.wav"), None, 1.0);
        let sound_b = SoundItem::new("Track B", PathBuf::from("b.wav"), None, 1.0);
        let active_a = Arc::new(ActiveSoundData {
            id: sound_a.id.clone(),
            title: sound_a.title.clone(),
            samples: Arc::new(vec![0.1; 4_800]),
            frame_count: 2_400,
            trim_start_frame: 0,
            trim_end_frame: 2_400,
            volume_trim: 1.0,
        });
        let active_b = Arc::new(ActiveSoundData {
            id: sound_b.id.clone(),
            title: sound_b.title.clone(),
            samples: Arc::new(vec![0.1; 4_800]),
            frame_count: 2_400,
            trim_start_frame: 0,
            trim_end_frame: 2_400,
            volume_trim: 1.0,
        });

        engine.backend.deck_load(DeckId::A, active_a);
        assert!(engine.deck_delay_countdown_secs(DeckId::A).is_none());

        engine.deck_toggle_delay_play(DeckId::A);
        let rem = engine
            .deck_delay_countdown_secs(DeckId::A)
            .expect("countdown active");
        assert!(rem > 2.5 && rem <= 3.0);
        assert!(engine.tick_deck_delay_play());

        // Toggling again cancels cleanly.
        engine.deck_toggle_delay_play(DeckId::A);
        assert!(engine.deck_delay_countdown_secs(DeckId::A).is_none());

        // Expired deadline triggers playback on tick.
        if let Ok(mut guard) = engine.delay_play_timers.lock() {
            guard[DeckId::A.index()] =
                Some((sound_a.id.clone(), Instant::now() - Duration::from_millis(10)));
        }
        assert!(!engine.tick_deck_delay_play());
        assert!(engine.deck_snapshot(DeckId::A).is_playing);

        // Switching track cancels any pending timer for the old track.
        engine.deck_stop(DeckId::A);
        engine.deck_toggle_delay_play(DeckId::A);
        assert!(engine.deck_delay_countdown_secs(DeckId::A).is_some());
        engine.backend.deck_load(DeckId::A, active_b);
        assert!(engine.deck_delay_countdown_secs(DeckId::A).is_none());
        assert!(!engine.tick_deck_delay_play());
    }
}
