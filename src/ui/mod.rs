pub mod dj;
pub mod grid;
pub mod midi_learn;
pub mod modals;
pub mod toolbar;

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{BufRead, BufReader, Cursor, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::thread;
use std::time::{Duration, Instant};

use eframe::egui::{self, ColorImage, TextureHandle, TextureOptions};
use image::codecs::gif::GifDecoder;
use image::imageops::FilterType;
use image::{AnimationDecoder, DynamicImage, ImageFormat, ImageReader, RgbaImage};
use uuid::Uuid;

const COVER_THUMB_MAX_DIM: u32 = 256;
const MIN_GIF_DELAY: Duration = Duration::from_millis(20);
const FALLBACK_GIF_DELAY: Duration = Duration::from_millis(50);

/// Embedded WaweFX brand logo PNG bytes compiled directly into the standalone binary.
pub const LOGO_PNG_BYTES: &[u8] = include_bytes!("../../assets/logo.png");

use crate::audio::bpm;
use crate::audio::dsp::{
    EQ_MAX_DB, EQ_MIN_DB, FX_ECHO_BEAT_DIVISIONS, FX_REVERB_MAX_DECAY, FX_REVERB_MIN_DECAY,
    FxEffectType, FxRoute, FxUnitId,
};
use crate::audio::yt_downloader::{self, YoutubeDownloadEvent};
use crate::audio::{
    AudioDeviceList, AudioEngine, DECK_MAX_GAIN, DECK_MIN_GAIN, DECK_NUDGE_DOWN_MULTIPLIER,
    DECK_NUDGE_UP_MULTIPLIER, DeckId, EqBand, PREVIEW_SOUND_ID,
};
use crate::config::{
    AppConfig, AppMode, MAX_PLAYBACK_SPEED, MIN_PLAYBACK_SPEED, MidiBindingKey, MidiTarget,
    ShortcutOwner, SoundItem, TARGET_SAMPLE_RATE, ThemeConfig, rgb_to_color32,
    sanitize_trim_range, step_playback_speed,
};
use crate::hotkeys::{HotkeyAction, HotkeyService};
use crate::midi::{
    DeckLedState, FxLedState, MidiEvent, MidiLedSnapshot, MidiManager, midi_deck_to_deck_id,
    midi_fx_unit_to_fx_unit_id,
};
use crate::sync::{DesktopSyncNotice, SyncServerHandle};
use crate::ui::midi_learn::{MidiLearnAction, MidiLearnContext};
use crate::ui::modals::{ActiveModal, DriverSetupState, SoundModalDraft};
use crate::updater::UpdateChecker;

struct DecodeRequest {
    sound_id: String,
    path: PathBuf,
    ctx: egui::Context,
}

#[derive(Clone)]
struct DecodedGifFrame {
    image: ColorImage,
    delay: Duration,
}

#[derive(Clone)]
enum DecodedCover {
    Static(ColorImage),
    Animated {
        frames: Vec<DecodedGifFrame>,
        total_duration: Duration,
    },
}

struct GifFrame {
    handle: TextureHandle,
    delay: Duration,
}

enum CachedCover {
    Static(TextureHandle),
    Animated {
        frames: Vec<GifFrame>,
        total_duration: Duration,
    },
}

struct DecodedThumbnail {
    sound_id: String,
    path: PathBuf,
    cover: Option<DecodedCover>,
}

/// Non-blocking thumbnail loader that decodes and downscales images (and animated GIFs) on a worker thread.
pub struct ThumbnailLoader {
    req_tx: Sender<DecodeRequest>,
    res_rx: Receiver<DecodedThumbnail>,
    textures: HashMap<String, (PathBuf, CachedCover)>,
    pending: HashSet<(String, PathBuf)>,
    failed: HashSet<(String, PathBuf)>,
    generation: u64,
}

impl ThumbnailLoader {
    pub fn new() -> Self {
        let (req_tx, req_rx) = mpsc::channel::<DecodeRequest>();
        let (res_tx, res_rx) = mpsc::channel::<DecodedThumbnail>();

        thread::Builder::new()
            .name("wawefx-thumbnail-loader".to_string())
            .spawn(move || {
                while let Ok(req) = req_rx.recv() {
                    let cover = decode_cover_image(&req.path);
                    let decoded_ok = cover.is_some();
                    let ctx = req.ctx;
                    if res_tx
                        .send(DecodedThumbnail {
                            sound_id: req.sound_id,
                            path: req.path,
                            cover,
                        })
                        .is_ok()
                        && decoded_ok
                    {
                        ctx.request_repaint();
                    }
                }
            })
            .expect("failed to spawn thumbnail decoder thread");

        Self {
            req_tx,
            res_rx,
            textures: HashMap::new(),
            pending: HashSet::new(),
            failed: HashSet::new(),
            generation: 0,
        }
    }

    /// Drains completed background image decodes and uploads them as GPU textures.
    pub fn poll(&mut self, ctx: &egui::Context) {
        while let Ok(item) = self.res_rx.try_recv() {
            let key = (item.sound_id.clone(), item.path.clone());
            // Drop stale results whose request was invalidated, superseded, or removed.
            if !self.pending.remove(&key) {
                continue;
            }
            if let Some(cover) = item.cover {
                self.generation = self.generation.wrapping_add(1);
                let cached = upload_cover_texture(
                    ctx,
                    &format!("pad_thumb_{}", item.sound_id),
                    self.generation,
                    cover,
                );
                self.textures.insert(item.sound_id, (item.path, cached));
            } else {
                self.failed.insert(key);
            }
        }
    }

    /// Returns a cached texture if ready (advancing animated GIFs cleanly), or schedules an async decode.
    pub fn texture_for(&mut self, ctx: &egui::Context, sound: &SoundItem) -> Option<&TextureHandle> {
        let Some(path) = sound.resolved_image_path() else {
            self.textures.remove(&sound.id);
            self.pending.retain(|(id, _)| id != &sound.id);
            return None;
        };

        let cache_hit = self
            .textures
            .get(&sound.id)
            .is_some_and(|(cached_path, _)| *cached_path == path);
        if cache_hit {
            let (_, cached) = self.textures.get(&sound.id)?;
            return Some(select_cover_texture(cached, ctx));
        }
        self.textures.remove(&sound.id);
        self.pending
            .retain(|(id, pending_path)| id != &sound.id || *pending_path == path);

        let key = (sound.id.clone(), path.clone());
        if !self.pending.contains(&key) && !self.failed.contains(&key) {
            if path.exists() {
                if self
                    .req_tx
                    .send(DecodeRequest {
                        sound_id: sound.id.clone(),
                        path,
                        ctx: ctx.clone(),
                    })
                    .is_ok()
                {
                    self.pending.insert(key);
                } else {
                    self.failed.insert(key);
                }
            } else {
                self.failed.insert(key);
            }
        }

        None
    }

    /// Clears cached texture/failure state when a sound's image changes or the sound is removed.
    pub fn invalidate(&mut self, sound_id: &str) {
        self.textures.remove(sound_id);
        self.pending.retain(|(id, _)| id != sound_id);
        self.failed.retain(|(id, _)| id != sound_id);
    }

    /// Uploads a freshly decoded cover immediately as GPU texture(s) for zero-lag cover updates.
    fn set_decoded(
        &mut self,
        ctx: &egui::Context,
        sound_id: &str,
        path: PathBuf,
        cover: DecodedCover,
    ) {
        self.generation = self.generation.wrapping_add(1);
        let cached = upload_cover_texture(
            ctx,
            &format!("pad_thumb_{sound_id}"),
            self.generation,
            cover,
        );
        self.set_cached(sound_id, path, cached);
    }

    fn set_cached(&mut self, sound_id: &str, path: PathBuf, cached: CachedCover) {
        self.pending.retain(|(id, _)| id != sound_id);
        self.failed.retain(|(id, _)| id != sound_id);
        self.textures.insert(sound_id.to_string(), (path, cached));
    }
}

impl Default for ThumbnailLoader {
    fn default() -> Self {
        Self::new()
    }
}

fn rgba_to_color_image(thumb: RgbaImage) -> ColorImage {
    let size = [thumb.width() as usize, thumb.height() as usize];
    ColorImage::from_rgba_unmultiplied(size, thumb.as_raw())
}

fn normalize_gif_delay(delay: image::Delay) -> Duration {
    let raw = Duration::from(delay);
    if raw < MIN_GIF_DELAY {
        FALLBACK_GIF_DELAY
    } else {
        raw
    }
}

fn decode_gif_frames<R: BufRead + Seek>(reader: R) -> Option<DecodedCover> {
    let decoder = GifDecoder::new(reader).ok()?;
    let mut frames = Vec::new();
    let mut total_duration = Duration::ZERO;

    for frame_res in decoder.into_frames() {
        let Ok(frame) = frame_res else {
            break;
        };
        let delay = normalize_gif_delay(frame.delay());
        let thumb = DynamicImage::ImageRgba8(frame.into_buffer())
            .thumbnail(COVER_THUMB_MAX_DIM, COVER_THUMB_MAX_DIM)
            .to_rgba8();
        total_duration = total_duration.saturating_add(delay);
        frames.push(DecodedGifFrame {
            image: rgba_to_color_image(thumb),
            delay,
        });
    }

    match frames.len() {
        0 => None,
        1 => frames.into_iter().next().map(|f| DecodedCover::Static(f.image)),
        _ => Some(DecodedCover::Animated {
            frames,
            total_duration,
        }),
    }
}

fn decode_cover_from_reader<R: BufRead + Seek>(reader: R) -> Option<DecodedCover> {
    let img_reader = ImageReader::new(reader).with_guessed_format().ok()?;
    if img_reader.format() == Some(ImageFormat::Gif) {
        let mut inner = img_reader.into_inner();
        let _ = inner.seek(SeekFrom::Start(0));
        return decode_gif_frames(inner);
    }
    let decoded = img_reader.decode().ok()?;
    let thumb = decoded
        .thumbnail(COVER_THUMB_MAX_DIM, COVER_THUMB_MAX_DIM)
        .to_rgba8();
    Some(DecodedCover::Static(rgba_to_color_image(thumb)))
}

fn decode_cover_image(path: &Path) -> Option<DecodedCover> {
    let file = File::open(path).ok()?;
    decode_cover_from_reader(BufReader::new(file))
}

fn decode_cover_bytes(bytes: &[u8]) -> Option<DecodedCover> {
    decode_cover_from_reader(Cursor::new(bytes))
}

fn upload_cover_texture(
    ctx: &egui::Context,
    key_prefix: &str,
    generation: u64,
    cover: DecodedCover,
) -> CachedCover {
    match cover {
        DecodedCover::Static(image) => CachedCover::Static(ctx.load_texture(
            format!("{key_prefix}_{generation}_static"),
            image,
            TextureOptions::LINEAR,
        )),
        DecodedCover::Animated {
            frames,
            total_duration,
        } => {
            let uploaded = frames
                .into_iter()
                .enumerate()
                .map(|(idx, frame)| GifFrame {
                    handle: ctx.load_texture(
                        format!("{key_prefix}_{generation}_f{idx}"),
                        frame.image,
                        TextureOptions::LINEAR,
                    ),
                    delay: frame.delay,
                })
                .collect();
            CachedCover::Animated {
                frames: uploaded,
                total_duration,
            }
        }
    }
}

fn active_gif_frame_at<T>(
    frames: &[T],
    delay_of: impl Fn(&T) -> Duration,
    total_duration: Duration,
    time_secs: f64,
) -> (usize, Duration) {
    let total_secs = total_duration.as_secs_f64();
    if frames.len() <= 1 || total_secs <= 0.0 {
        return (0, Duration::ZERO);
    }
    let loop_pos = time_secs.max(0.0).rem_euclid(total_secs);
    let mut accum = 0.0;
    for (idx, frame) in frames.iter().enumerate() {
        let frame_end = accum + delay_of(frame).as_secs_f64();
        if loop_pos < frame_end {
            let remaining = Duration::from_secs_f64((frame_end - loop_pos).max(0.001));
            return (idx, remaining);
        }
        accum = frame_end;
    }
    (0, delay_of(&frames[0]))
}

fn select_cover_texture<'a>(cached: &'a CachedCover, ctx: &egui::Context) -> &'a TextureHandle {
    match cached {
        CachedCover::Static(handle) => handle,
        CachedCover::Animated {
            frames,
            total_duration,
        } => {
            let now = ctx.input(|i| i.time);
            let (idx, remaining) =
                active_gif_frame_at(frames, |f| f.delay, *total_duration, now);
            if !remaining.is_zero() {
                ctx.request_repaint_after(remaining);
            }
            &frames[idx].handle
        }
    }
}

/// Decodes the embedded `assets/logo.png` into a 256x256 RGBA [`egui::IconData`] for the
/// application window titlebar, Windows Taskbar, and non-bundled macOS runs.
pub fn build_window_icon() -> egui::IconData {
    if let Ok(decoded) = image::load_from_memory(LOGO_PNG_BYTES) {
        let resized = decoded
            .resize_exact(256, 256, FilterType::Lanczos3)
            .to_rgba8();
        return egui::IconData {
            rgba: resized.into_raw(),
            width: 256,
            height: 256,
        };
    }

    let size = 32usize;
    let rgba = vec![0xF4u8; size * size * 4];
    egui::IconData {
        rgba,
        width: size as u32,
        height: size as u32,
    }
}

struct PendingCoverDrop {
    managed_cover: PathBuf,
    cover: DecodedCover,
    preview_cached: Option<CachedCover>,
}

/// Root eframe application state for WaweFX.
pub struct WaweFxApp {
    pub config: AppConfig,
    pub audio: AudioEngine,
    pub sync: SyncServerHandle,
    pub thumbnails: ThumbnailLoader,
    pub active_modal: Option<ActiveModal>,
    pub cached_devices: AudioDeviceList,
    pub driver_setup: DriverSetupState,
    pub hotkeys: HotkeyService,
    pub midi: MidiManager,
    pub updater: UpdateChecker,
    pub local_ip: String,
    pub last_error: Option<String>,
    midi_learn_active: bool,
    midi_learn_armed: Option<MidiTarget>,
    midi_nudge_held: [[bool; 2]; 2],
    midi_roll_held: [[bool; 4]; 2],
    midi_cc_button_down: HashMap<MidiBindingKey, bool>,
    was_midi_connected: bool,
    last_hovered_image_pad_id: Option<String>,
    last_valid_pointer_pos: Option<egui::Pos2>,
    pending_cover_drop: Option<PendingCoverDrop>,
    pending_video_drops: Vec<PendingVideoDrop>,
    pending_bpm_jobs: Vec<PendingBpmJob>,
    status_toast: Option<(String, Instant)>,
    last_playback_state: (bool, Option<String>),
    applied_theme: Option<ThemeConfig>,
    window_geometry_dirty_since: Option<Instant>,
}

struct PendingBpmJob {
    deck: DeckId,
    sound_id: String,
    rx: Receiver<BpmAnalysisResult>,
}

struct BpmAnalysisResult {
    deck: DeckId,
    sound_id: String,
    path: PathBuf,
    previous: (Option<f32>, Option<f32>),
    grid: Option<bpm::BeatGrid>,
    force: bool,
}

struct PendingVideoDrop {
    source_name: String,
    status: String,
    rx: Receiver<YoutubeDownloadEvent>,
}

impl WaweFxApp {
    pub fn new(
        ctx: &egui::Context,
        config: AppConfig,
        audio: AudioEngine,
        sync: SyncServerHandle,
    ) -> Self {
        audio.set_allow_overlap(config.allow_overlap);
        let cached_devices = audio.available_devices();
        let local_ip = sync.local_ip();
        let last_playback_state = (audio.is_playing(), audio.active_sound_id());
        let mut hotkeys = HotkeyService::new(ctx);
        hotkeys.sync_bindings(&config);
        let midi = MidiManager::new(ctx.clone(), config.midi_device.clone());
        let was_midi_connected = midi.status().connected_device.is_some();
        let updater = UpdateChecker::spawn(ctx.clone());

        Self {
            config,
            audio,
            sync,
            thumbnails: ThumbnailLoader::new(),
            active_modal: None,
            cached_devices,
            driver_setup: DriverSetupState::default(),
            hotkeys,
            midi,
            updater,
            local_ip,
            last_error: None,
            midi_learn_active: false,
            midi_learn_armed: None,
            midi_nudge_held: [[false; 2]; 2],
            midi_roll_held: [[false; 4]; 2],
            midi_cc_button_down: HashMap::new(),
            was_midi_connected,
            last_hovered_image_pad_id: None,
            last_valid_pointer_pos: None,
            pending_cover_drop: None,
            pending_video_drops: Vec::new(),
            pending_bpm_jobs: Vec::new(),
            status_toast: None,
            last_playback_state,
            applied_theme: None,
            window_geometry_dirty_since: None,
        }
    }

    fn start_deck_bpm_analysis(
        &mut self,
        ctx: &egui::Context,
        deck: DeckId,
        sound: &SoundItem,
        force: bool,
    ) {
        if !force && !sound.needs_beat_analysis() {
            return;
        }
        let Some(samples) = self.audio.cached_decoded_samples(&sound.id) else {
            self.audio.deck_set_bpm_analyzing(deck, false);
            return;
        };
        self.audio.deck_set_bpm_analyzing(deck, true);
        let sound_id = sound.id.clone();
        let job_sound_id = sound_id.clone();
        let path = sound.audio_path.clone();
        let previous = (sound.bpm, sound.beat_offset_secs);
        let ui_ctx = ctx.clone();
        let (tx, rx) = mpsc::channel();
        if thread::Builder::new()
            .name("wawefx-beat-analysis".to_string())
            .spawn(move || {
                let grid = bpm::analyze_beats(&samples, TARGET_SAMPLE_RATE);
                let _ = tx.send(BpmAnalysisResult {
                    deck,
                    sound_id,
                    path,
                    previous,
                    grid,
                    force,
                });
                ui_ctx.request_repaint();
            })
            .is_ok()
        {
            self.pending_bpm_jobs.push(PendingBpmJob {
                deck,
                sound_id: job_sound_id,
                rx,
            });
        } else {
            self.audio.deck_set_bpm_analyzing(deck, false);
        }
    }

    fn analyze_loaded_track(&mut self, ctx: &egui::Context, deck: DeckId, force: bool) {
        let snap = self.audio.deck_snapshot(deck);
        if let Some(item) = self
            .config
            .sounds
            .iter()
            .find(|s| Some(&s.id) == snap.sound_id.as_ref())
            .cloned()
        {
            self.start_deck_bpm_analysis(ctx, deck, &item, force);
        }
    }

    fn poll_pending_bpm_jobs(&mut self) -> (bool, bool) {
        if self.pending_bpm_jobs.is_empty() {
            return (false, false);
        }

        let mut config_dirty = false;
        let mut sync_dirty = false;
        let mut remaining = Vec::with_capacity(self.pending_bpm_jobs.len());
        let jobs = std::mem::take(&mut self.pending_bpm_jobs);

        for job in jobs {
            match job.rx.try_recv() {
                Ok(res) => {
                    let (d_cfg, d_sync) = self.apply_bpm_analysis_result(res);
                    config_dirty |= d_cfg;
                    sync_dirty |= d_sync;
                }
                Err(TryRecvError::Empty) => remaining.push(job),
                Err(TryRecvError::Disconnected) => {
                    if self.audio.deck_snapshot(job.deck).sound_id.as_deref()
                        == Some(job.sound_id.as_str())
                    {
                        self.audio.deck_set_bpm_analyzing(job.deck, false);
                        sync_dirty = true;
                    }
                }
            }
        }

        self.pending_bpm_jobs = remaining;
        (config_dirty, sync_dirty)
    }

    fn apply_bpm_analysis_result(&mut self, res: BpmAnalysisResult) -> (bool, bool) {
        apply_bpm_analysis_result_to_state(&mut self.config, &self.audio, res)
    }

    fn capture_window_geometry(&mut self, ctx: &egui::Context) -> bool {
        let (minimized, maximized, inner_rect, outer_rect) = ctx.input(|i| {
            let vp = i.viewport();
            (
                vp.minimized.unwrap_or(false),
                vp.maximized.unwrap_or(false),
                vp.inner_rect,
                vp.outer_rect,
            )
        });

        if !minimized && !maximized {
            let inner_size = inner_rect.map(|r| [r.width(), r.height()]);
            let outer_pos = outer_rect.map(|r| [r.min.x, r.min.y]);
            if self.config.update_window_geometry(inner_size, outer_pos) {
                self.window_geometry_dirty_since = Some(Instant::now());
            }
        }

        self.window_geometry_dirty_since
            .is_some_and(|since| since.elapsed() >= Duration::from_millis(600))
    }

    fn poll_pending_video_drops(&mut self) -> bool {
        if self.pending_video_drops.is_empty() {
            return false;
        }

        let mut changed = false;
        let mut remaining = Vec::with_capacity(self.pending_video_drops.len());
        let jobs = std::mem::take(&mut self.pending_video_drops);

        for mut job in jobs {
            let mut done = false;
            loop {
                match job.rx.try_recv() {
                    Ok(YoutubeDownloadEvent::Progress(msg)) => {
                        job.status = msg;
                    }
                    Ok(YoutubeDownloadEvent::Completed {
                        audio_path,
                        clean_title,
                        duration_secs,
                        ..
                    }) => {
                        let item = SoundItem::new(
                            clean_title.clone(),
                            audio_path,
                            None,
                            duration_secs,
                        );
                        self.config.selected_sound_id = Some(item.id.clone());
                        self.config.sounds.push(item);
                        self.last_error = None;
                        self.status_toast = Some((
                            format!("Added '{clean_title}' from video"),
                            Instant::now(),
                        ));
                        changed = true;
                        done = true;
                        break;
                    }
                    Ok(YoutubeDownloadEvent::Failed(err)) => {
                        self.last_error = Some(err);
                        done = true;
                        break;
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        self.last_error = Some(format!(
                            "Video audio extraction for '{}' terminated unexpectedly.",
                            job.source_name
                        ));
                        done = true;
                        break;
                    }
                }
            }

            if !done {
                remaining.push(job);
            }
        }

        self.pending_video_drops = remaining;
        changed
    }

    fn set_target_pitch(&mut self, next_speed: f32) {
        let clamped = next_speed.clamp(
            crate::config::MIN_PLAYBACK_SPEED,
            crate::config::MAX_PLAYBACK_SPEED,
        );
        self.config.audio.playback_speed = clamped;
        self.audio.set_speed(clamped);
    }

    fn play_sound_by_id(&mut self, sound_id: &str) {
        if let Some(sound) = self.config.sounds.iter().find(|s| s.id == sound_id).cloned() {
            match self.audio.play_item(&sound) {
                Ok(()) => self.last_error = None,
                Err(err) => {
                    self.last_error = Some(format!("Playback failed for '{}': {err}", sound.title));
                }
            }
        }
    }

    fn remove_sound_by_id(&mut self, sound_id: &str) {
        if self.audio.active_sound_id().as_deref() == Some(sound_id) {
            self.audio.stop();
        }
        for deck in [DeckId::A, DeckId::B] {
            if self.audio.deck_snapshot(deck).sound_id.as_deref() == Some(sound_id) {
                self.audio.unload_deck_track(deck);
                self.midi_nudge_held[deck.index()] = [false; 2];
                self.midi_roll_held[deck.index()] = [false; 4];
            }
        }
        let removed_assets = self
            .config
            .sounds
            .iter()
            .find(|s| s.id == sound_id)
            .map(|s| (s.audio_path.clone(), s.image_path.clone()));

        self.audio.invalidate_cached_sound(sound_id);
        self.thumbnails.invalidate(sound_id);
        self.sync.invalidate_thumbnail(sound_id);
        self.config.sounds.retain(|s| s.id != sound_id);
        if self.config.selected_sound_id.as_deref() == Some(sound_id) {
            self.config.selected_sound_id = self.config.sounds.first().map(|s| s.id.clone());
        }

        if let Some((audio_path, image_path)) = removed_assets {
            let audio_still_used = self
                .config
                .sounds
                .iter()
                .any(|s| s.audio_path == audio_path);
            if !audio_still_used {
                self.audio.invalidate_rgb_waveform(&audio_path);
            }
            self.config.cleanup_managed_path(&audio_path);
            if let Some(img) = image_path {
                self.config.cleanup_managed_path(&img);
            }
        }
    }

    fn apply_saved_sound(&mut self, draft: SoundModalDraft) {
        let Some(selected_audio) = draft.audio_path else {
            return;
        };
        let audio_path = match AppConfig::import_sound_file(&selected_audio) {
            Ok(rel) => rel,
            Err(err) => {
                self.last_error = Some(format!("Failed to copy sound into WaweFX data folder: {err:#}"));
                return;
            }
        };
        let imported_image: Option<Option<PathBuf>> = match draft.image_path {
            Some(ref selected_img) => match AppConfig::import_cover_file(selected_img) {
                Ok(rel) => Some(Some(rel)),
                Err(err) => {
                    self.last_error = Some(format!("Failed to copy cover image into WaweFX data folder: {err:#}"));
                    None
                }
            },
            None => Some(None),
        };

        let title = if draft.title.trim().is_empty() {
            selected_audio
                .file_stem()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_else(|| "Untitled Sound".to_string())
        } else {
            draft.title.trim().to_string()
        };

        let normalized_shortcut = draft
            .shortcut
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| crate::hotkeys::normalize_shortcut(s).unwrap_or_else(|_| s.to_string()));

        let (trim_start, trim_end) = sanitize_trim_range(draft.trim_start, draft.trim_end);

        if let Some(edit_id) = draft.editing_id {
            if let Some(ref sc) = normalized_shortcut {
                self.config
                    .unbind_shortcut_conflicts(sc, Some(ShortcutOwner::Sound(&edit_id)));
            }
            let mut old_paths: Option<(PathBuf, Option<PathBuf>)> = None;
            if let Some(existing) = self.config.sounds.iter_mut().find(|s| s.id == edit_id) {
                let audio_changed = existing.audio_path != audio_path;
                let (next_image, removed_image) =
                    resolve_edited_image_path(&existing.image_path, imported_image);
                let image_changed = existing.image_path != next_image;
                old_paths = Some((
                    if audio_changed { existing.audio_path.clone() } else { PathBuf::new() },
                    removed_image,
                ));
                existing.title = title;
                existing.audio_path = audio_path;
                existing.image_path = next_image;
                existing.duration_secs = draft.duration_secs;
                existing.volume_trim = draft.volume_trim;
                existing.trim_start = trim_start;
                existing.trim_end = trim_end;
                existing.shortcut = normalized_shortcut;
                if audio_changed {
                    existing.bpm = None;
                    existing.beat_offset_secs = None;
                    existing.grid_source = crate::config::BeatGridSource::Legacy;
                    existing.hot_cues = [None; 4];
                    if self.audio.active_sound_id().as_deref() == Some(edit_id.as_str()) {
                        self.audio.stop();
                    }
                    for deck in [DeckId::A, DeckId::B] {
                        if self.audio.deck_snapshot(deck).sound_id.as_deref()
                            == Some(edit_id.as_str())
                        {
                            self.audio.unload_deck_track(deck);
                            self.midi_nudge_held[deck.index()] = [false; 2];
                            self.midi_roll_held[deck.index()] = [false; 4];
                        }
                    }
                    self.audio.invalidate_cached_sound(&edit_id);
                    if let Some((ref old_audio, _)) = old_paths {
                        self.audio.invalidate_rgb_waveform(old_audio);
                    }
                    self.audio.invalidate_rgb_waveform(&existing.audio_path);
                }
                if image_changed {
                    self.thumbnails.invalidate(&edit_id);
                    self.sync.invalidate_thumbnail(&edit_id);
                }
            }
            if let Some((old_audio, old_img)) = old_paths {
                self.config.cleanup_managed_path(&old_audio);
                if let Some(img) = old_img {
                    self.config.cleanup_managed_path(&img);
                }
            }
        } else {
            let new_id = Uuid::new_v4().to_string();
            if let Some(ref sc) = normalized_shortcut {
                self.config
                    .unbind_shortcut_conflicts(sc, Some(ShortcutOwner::Sound(&new_id)));
            }
            let new_item = SoundItem {
                id: new_id.clone(),
                title,
                audio_path,
                image_path: imported_image.flatten(),
                duration_secs: draft.duration_secs,
                volume_trim: draft.volume_trim,
                trim_start,
                trim_end,
                shortcut: normalized_shortcut,
                bpm: None,
                beat_offset_secs: None,
                grid_source: Default::default(),
                hot_cues: [None; 4],
            };
            self.config.sounds.push(new_item);
            self.config.selected_sound_id = Some(new_id);
        }
    }
}

fn apply_bpm_analysis_result_to_state(
    config: &mut AppConfig,
    audio: &AudioEngine,
    res: BpmAnalysisResult,
) -> (bool, bool) {
    let snap = audio.deck_snapshot(res.deck);
    let same_track = snap.sound_id.as_deref() == Some(&res.sound_id);
    let Some(item) = config
        .sounds
        .iter_mut()
        .find(|s| s.id == res.sound_id && s.audio_path == res.path)
    else {
        if same_track {
            audio.deck_set_bpm_analyzing(res.deck, false);
            return (false, true);
        }
        return (false, false);
    };
    // A TAP, a manual grid correction or an audio replacement wins a race
    // against an old job, including jobs started from the phone.
    if (item.bpm, item.beat_offset_secs) != res.previous || (same_track && !snap.bpm_analyzing) {
        if same_track {
            audio.deck_set_bpm_analyzing(res.deck, false);
        }
        return (false, true);
    }
    let Some(mut grid) = res.grid else {
        if same_track {
            audio.deck_set_bpm_analyzing(res.deck, false);
        }
        return (false, true);
    };
    // A repeating break with a verified downbeat is evidence for an octave
    // error in the old cache. Keep unrelated custom tempos on migration.
    if !res.force
        && let Some(old) = item.bpm
        && (old - grid.bpm).abs() > 1.5
        && !(grid.downbeat.is_some() && (old * 2.0 / grid.bpm - 1.0).abs() < 0.05)
    {
        grid = bpm::BeatGrid::new(
            old,
            item.beat_offset_secs.unwrap_or(grid.offset_secs) as f64,
        )
        .unwrap_or(grid);
    }
    item.save_beat_grid(grid, false);
    for deck in [res.deck, res.deck.other()] {
        if audio.deck_snapshot(deck).sound_id.as_deref() == Some(&res.sound_id) {
            audio.deck_set_grid(deck, grid);
        }
    }
    (true, true)
}

fn resolve_edited_image_path(
    existing: &Option<PathBuf>,
    imported: Option<Option<PathBuf>>,
) -> (Option<PathBuf>, Option<PathBuf>) {
    let next_image = imported.unwrap_or_else(|| existing.clone());
    let removed_image = if *existing != next_image {
        existing.clone()
    } else {
        None
    };
    (next_image, removed_image)
}

fn duplicate_sound_in_config(config: &mut AppConfig, sound_id: &str) -> bool {
    let Some(idx) = config.sounds.iter().position(|s| s.id == sound_id) else {
        return false;
    };
    let mut duplicated = config.sounds[idx].clone();
    let new_id = Uuid::new_v4().to_string();
    duplicated.id = new_id.clone();
    duplicated.title = format!("{} (Copy)", duplicated.title);
    duplicated.shortcut = None;
    config.sounds.insert(idx + 1, duplicated);
    config.selected_sound_id = Some(new_id);
    true
}

impl eframe::App for WaweFxApp {
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        rgb_to_color32(self.config.theme.bg_main).to_normalized_gamma_f32()
    }

    fn on_exit(&mut self) {
        if self.window_geometry_dirty_since.take().is_some()
            && let Err(err) = self.config.save()
        {
            tracing::warn!("Failed to save window geometry on exit: {err:#}");
        }
    }

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if self.applied_theme.as_ref() != Some(&self.config.theme) {
            modals::apply_theme_visuals(ctx, &self.config.theme);
            self.applied_theme = Some(self.config.theme.clone());
        }
        self.sync.register_egui_ctx(ctx.clone());
        self.thumbnails.poll(ctx);
        self.midi.maybe_auto_reconnect();

        let (hovered_files, dropped_files) =
            ctx.input(|i| (i.raw.hovered_files.clone(), i.raw.dropped_files.clone()));
        let active_file_drag = !hovered_files.is_empty() || !dropped_files.is_empty();
        let drop_pointer_pos = resolve_file_drop_pointer_pos(ctx, active_file_drag);
        if let Some(pos) = drop_pointer_pos
            && ctx.screen_rect().contains(pos)
        {
            self.last_valid_pointer_pos = Some(pos);
        }

        let mut config_dirty = false;
        let mut sync_dirty = false;

        if self.midi_learn_active
            && self.active_modal.is_none()
            && self.pending_cover_drop.is_none()
            && ctx.input(|i| i.key_pressed(egui::Key::Escape))
        {
            if self.midi_learn_armed.take().is_none() {
                self.midi_learn_active = false;
            }
        }

        let (midi_cfg_dirty, midi_sync_dirty) = self.poll_and_dispatch_midi(ctx);
        if midi_cfg_dirty {
            config_dirty = true;
        }
        if midi_sync_dirty {
            sync_dirty = true;
        }

        if self.capture_window_geometry(ctx) {
            config_dirty = true;
        }

        if self.poll_pending_video_drops() {
            config_dirty = true;
            sync_dirty = true;
        }
        let (bpm_cfg_dirty, bpm_sync_dirty) = self.poll_pending_bpm_jobs();
        if bpm_cfg_dirty {
            config_dirty = true;
        }
        if bpm_sync_dirty {
            sync_dirty = true;
        }

        self.hotkeys.sync_bindings(&self.config);
        for hk_action in self.hotkeys.poll_triggered() {
            match hk_action {
                HotkeyAction::PlaySound(id) => {
                    self.play_sound_by_id(&id);
                    self.config.selected_sound_id = Some(id);
                    sync_dirty = true;
                    ctx.request_repaint();
                }
                HotkeyAction::StopAll => {
                    self.audio.stop();
                    sync_dirty = true;
                    ctx.request_repaint();
                }
                HotkeyAction::PitchUp => {
                    let next = step_playback_speed(
                        self.config.audio.playback_speed,
                        self.config.audio.pitch_step,
                    );
                    self.set_target_pitch(next);
                    config_dirty = true;
                    sync_dirty = true;
                    ctx.request_repaint();
                }
                HotkeyAction::PitchDown => {
                    let next = step_playback_speed(
                        self.config.audio.playback_speed,
                        -self.config.audio.pitch_step,
                    );
                    self.set_target_pitch(next);
                    config_dirty = true;
                    sync_dirty = true;
                    ctx.request_repaint();
                }
                HotkeyAction::PitchReset => {
                    self.set_target_pitch(1.0);
                    config_dirty = true;
                    sync_dirty = true;
                    ctx.request_repaint();
                }
            }
        }

        for notice in self.sync.poll_desktop_notices() {
            match notice {
                DesktopSyncNotice::SelectSound(id) => {
                    if self.config.sounds.iter().any(|s| s.id == id) {
                        self.config.selected_sound_id = Some(id);
                    } else {
                        continue;
                    }
                }
                DesktopSyncNotice::SetPitch(speed) => {
                    self.config.audio.playback_speed = speed;
                }
                DesktopSyncNotice::SetMicEnabled(enabled) => {
                    self.config.audio.mic_stream_enabled = enabled;
                }
                DesktopSyncNotice::SetHeadphonesEnabled(enabled) => {
                    self.config.audio.headphones_stream_enabled = enabled;
                }
                DesktopSyncNotice::SetAllowOverlap(allow) => {
                    self.config.allow_overlap = allow;
                }
                DesktopSyncNotice::ReorderSounds { from, to } => {
                    if from < self.config.sounds.len()
                        && to < self.config.sounds.len()
                        && from != to
                    {
                        let item = self.config.sounds.remove(from);
                        self.config.sounds.insert(to, item);
                    }
                }
                DesktopSyncNotice::AnalyzeDeck { deck, force } => {
                    self.analyze_loaded_track(ctx, deck, force);
                    continue;
                }
                DesktopSyncNotice::SetSoundBpm { sound_id, grid } => {
                    if let Some(item) = self.config.sounds.iter_mut().find(|s| s.id == sound_id) {
                        item.save_beat_grid(grid, true);
                    }
                }
                DesktopSyncNotice::SetHotCue {
                    sound_id,
                    slot,
                    secs,
                } => {
                    if slot < 4
                        && let Some(item) =
                            self.config.sounds.iter_mut().find(|s| s.id == sound_id)
                    {
                        item.hot_cues[slot] = Some(secs);
                    }
                }
                DesktopSyncNotice::ClearHotCue { sound_id, slot } => {
                    if slot < 4
                        && let Some(item) =
                            self.config.sounds.iter_mut().find(|s| s.id == sound_id)
                    {
                        item.hot_cues[slot] = None;
                    }
                }
            }
            config_dirty = true;
        }

        let status = self.audio.status_snapshot();
        dj::tick_delay_play_timers(ctx, &self.audio);
        let show_alert_badge = status.has_warning
            || !modals::has_virtual_audio_device(&self.cached_devices)
            || !self.hotkeys.status().warnings.is_empty();
        let bg_toolbar = rgb_to_color32(self.config.theme.bg_toolbar);
        let bg_main = rgb_to_color32(self.config.theme.bg_main);
        let is_any_modal_open = self.active_modal.is_some() || self.pending_cover_drop.is_some();
        let midi_status = self.midi.status();
        let midi_connected = midi_status.connected_device.is_some();
        if self.was_midi_connected && !midi_connected {
            if self.release_all_midi_holds() {
                sync_dirty = true;
            }
        }
        self.was_midi_connected = midi_connected;
        let learn_ctx = MidiLearnContext::new(
            self.midi_learn_active,
            self.midi_learn_armed,
            &self.config.midi_mappings,
            midi_connected,
        );
        let mut pending_learn_action = MidiLearnAction::default();

        // Top Pixel-Accurate Toolbar
        let available_update = self.updater.available_update();
        let tb_action = egui::TopBottomPanel::top("wawefx_toolbar")
            .exact_height(toolbar::TOOLBAR_HEIGHT)
            .show_separator_line(false)
            .frame(egui::Frame::NONE.fill(bg_toolbar))
            .show(ctx, |ui| {
                if is_any_modal_open {
                    ui.disable();
                }
                toolbar::render_toolbar(
                    ui,
                    &mut self.config,
                    &self.audio,
                    show_alert_badge,
                    available_update.as_ref(),
                    &learn_ctx,
                )
            })
            .inner;

        pending_learn_action.merge_from(tb_action.midi_learn);
        if tb_action.toggle_midi_learn {
            self.midi_learn_active = !self.midi_learn_active;
            self.midi_learn_armed = None;
        }

        if tb_action.config_dirty {
            config_dirty = true;
            sync_dirty = true;
        }

        if tb_action.add_sound {
            self.active_modal = Some(ActiveModal::SoundEditor(SoundModalDraft::new_add()));
        }
        if tb_action.remove_selected
            && let Some(selected_id) = self.config.selected_sound_id.clone()
        {
            self.remove_sound_by_id(&selected_id);
            config_dirty = true;
            sync_dirty = true;
        }
        if tb_action.edit_selected
            && let Some(selected_id) = self.config.selected_sound_id.as_deref()
            && let Some(item) = self.config.sounds.iter().find(|s| s.id == selected_id)
        {
            self.active_modal = Some(ActiveModal::SoundEditor(SoundModalDraft::from_existing(item)));
        }
        if tb_action.play_selected
            && let Some(selected_id) = self.config.selected_sound_id.clone()
        {
            self.play_sound_by_id(&selected_id);
            sync_dirty = true;
        }
        if tb_action.stop_playback {
            self.audio.stop();
            sync_dirty = true;
        }
        if tb_action.seeked {
            sync_dirty = true;
        }
        if tb_action.open_alerts {
            self.cached_devices = self.audio.available_devices();
            self.active_modal = Some(ActiveModal::Alerts);
        }
        if tb_action.open_companion {
            self.local_ip = self.sync.local_ip();
            self.active_modal = Some(ActiveModal::CompanionPairing);
        }
        if tb_action.open_settings {
            self.cached_devices = self.audio.available_devices();
            self.midi.refresh_ports();
            self.active_modal = Some(ActiveModal::Settings);
        }

        let is_dj_mode = self.config.active_mode == AppMode::DjMode;
        if !is_dj_mode || is_any_modal_open || self.midi_learn_active {
            if dj::release_local_hold_states(ctx, &self.audio) {
                sync_dirty = true;
            }
        }

        // Right-Docked Vertical Pitch / Speed Slider (Soundboard mode only)
        if !is_dj_mode {
            let (pitch_changed, pitch_learn) = egui::SidePanel::right("wawefx_pitch_panel")
                .resizable(false)
                .exact_width(44.0)
                .show_separator_line(false)
                .frame(egui::Frame::NONE.fill(bg_main))
                .show(ctx, |ui| {
                    if is_any_modal_open {
                        ui.disable();
                    }
                    toolbar::render_vertical_pitch_panel(
                        ui,
                        &mut self.config,
                        &self.audio,
                        &learn_ctx,
                    )
                })
                .inner;
            pending_learn_action.merge_from(pitch_learn);
            if pitch_changed {
                config_dirty = true;
                sync_dirty = true;
            }
        }

        let accent = rgb_to_color32(self.config.theme.accent_color);
        let hovered_audio_drop = !is_any_modal_open
            && hovered_files.iter().any(|f| {
                f.path
                    .as_deref()
                    .is_some_and(|p| is_audio_file(p) || yt_downloader::is_video_file(p))
                    || f.mime.starts_with("audio/")
                    || f.mime.starts_with("video/")
            });
        let hovered_image_drop = !is_any_modal_open
            && hovered_files.iter().any(|f| {
                f.path.as_deref().is_some_and(is_image_file)
                    || f.mime.starts_with("image/")
                    || (f.path.is_none() && f.mime.is_empty())
            });

        // Main Workspace Canvas (Soundboard Grid or DJ Mode Console)
        let inner_margin = if !is_dj_mode && self.config.sounds.is_empty() && self.last_error.is_none()
        {
            0
        } else {
            16
        };
        let panel_resp = egui::CentralPanel::default()
            .frame(
                egui::Frame::NONE
                    .fill(bg_main)
                    .inner_margin(egui::Margin::same(inner_margin)),
            )
            .show(ctx, |ui| {
                if is_any_modal_open {
                    ui.disable();
                }
                if let Some(err) = self.last_error.clone() {
                    ui.horizontal(|ui| {
                        ui.colored_label(egui::Color32::from_rgb(200, 45, 45), err);
                        if ui.small_button("Dismiss").clicked() {
                            self.last_error = None;
                        }
                    });
                    ui.add_space(8.0);
                }

                if is_dj_mode {
                    (
                        grid::GridAction::default(),
                        dj::render_dj_mode(
                            ui,
                            &self.config,
                            &self.audio,
                            &mut self.thumbnails,
                            &learn_ctx,
                        ),
                    )
                } else {
                    (
                        grid::render_sound_grid(
                            ui,
                            &mut self.config,
                            &self.audio,
                            &mut self.thumbnails,
                            hovered_image_drop,
                            drop_pointer_pos,
                            &learn_ctx,
                        ),
                        dj::DjAction::default(),
                    )
                }
            });
        let central_rect = panel_resp.response.rect;
        let (grid_action, dj_action) = panel_resp.inner;
        pending_learn_action.merge_from(grid_action.midi_learn);
        pending_learn_action.merge_from(dj_action.midi_learn);
        let (learn_cfg_dirty, learn_sync_dirty) =
            self.apply_midi_learn_ui_action(pending_learn_action);
        config_dirty |= learn_cfg_dirty;
        sync_dirty |= learn_sync_dirty;

        if let Some(jingle_id) = dj_action.play_jingle_id {
            self.play_sound_by_id(&jingle_id);
            sync_dirty = true;
        }
        if let Some((deck, sound_id)) = dj_action.load_deck
            && let Some(sound) = self.config.sounds.iter().find(|s| s.id == sound_id).cloned()
        {
            match self.audio.load_deck_track(deck, &sound) {
                Ok(()) => {
                    self.last_error = None;
                    self.start_deck_bpm_analysis(ctx, deck, &sound, false);
                    let repaint_ctx = ctx.clone();
                    self.audio.ensure_rgb_waveform_async(
                        &sound.id,
                        &sound.audio_path,
                        move || repaint_ctx.request_repaint(),
                    );
                    sync_dirty = true;
                }
                Err(err) => {
                    self.last_error = Some(format!(
                        "Failed to load '{}' onto {}: {err:#}",
                        sound.title,
                        deck.label()
                    ));
                }
            }
        }
        if let Some(deck) = dj_action.reanalyze {
            self.analyze_loaded_track(ctx, deck, true);
        }
        if let Some((deck, grid)) = dj_action.set_grid {
            self.audio.deck_set_grid(deck, grid);
            sync_dirty = true;
            if let Some(sound_id) = self.audio.deck_snapshot(deck).sound_id {
                if let Some(item) = self.config.sounds.iter_mut().find(|s| s.id == sound_id) {
                    item.save_beat_grid(grid, true);
                    config_dirty = true;
                }
                let other = deck.other();
                if self.audio.deck_snapshot(other).sound_id.as_deref() == Some(sound_id.as_str()) {
                    self.audio.deck_set_grid(other, grid);
                }
            }
        }
        if let Some((deck, slot, cue_secs)) = dj_action.set_hot_cue
            && slot < 4
            && cue_secs.is_finite()
            && let snap = self.audio.deck_snapshot(deck)
            && let Some(sound_id) = snap.sound_id
            && let Some(item) = self.config.sounds.iter_mut().find(|s| s.id == sound_id)
        {
            let max_dur = if item.duration_secs.is_finite() && item.duration_secs > 0.0 {
                Some(item.duration_secs)
            } else if snap.duration_secs.is_finite() && snap.duration_secs > 0.0 {
                Some(snap.duration_secs)
            } else {
                None
            };
            let clamped = match max_dur {
                Some(dur) => cue_secs.clamp(0.0, dur),
                None => cue_secs.max(0.0),
            };
            item.hot_cues[slot] = Some(clamped);
            config_dirty = true;
            sync_dirty = true;
        }
        if let Some((deck, slot)) = dj_action.clear_hot_cue
            && slot < 4
            && let Some(sound_id) = self.audio.deck_snapshot(deck).sound_id
            && let Some(item) = self.config.sounds.iter_mut().find(|s| s.id == sound_id)
        {
            item.hot_cues[slot] = None;
            config_dirty = true;
            sync_dirty = true;
        }

        if hovered_image_drop {
            self.last_hovered_image_pad_id = grid_action.hovered_image_pad_id.clone();
        }

        if grid_action.config_dirty {
            config_dirty = true;
            sync_dirty = true;
        }

        if !is_any_modal_open
            && !dropped_files.is_empty()
            && self.handle_dropped_files(
                ctx,
                &dropped_files,
                drop_pointer_pos,
                &grid_action.pad_rects,
            )
        {
            config_dirty = true;
            sync_dirty = true;
        }
        if !hovered_image_drop {
            self.last_hovered_image_pad_id = None;
        }

        if let Some((_, created_at)) = &self.status_toast
            && created_at.elapsed() >= Duration::from_millis(3500)
        {
            self.status_toast = None;
        }

        if !is_any_modal_open && !hovered_files.is_empty() {
            let hint = if hovered_image_drop && !hovered_audio_drop {
                if let Some(ref pad_id) = grid_action.hovered_image_pad_id
                    && let Some(pad) = self.config.sounds.iter().find(|s| s.id == *pad_id)
                {
                    format!("Release to set cover on '{}'", pad.title)
                } else {
                    "Drop image onto a sound pad (or open Edit Sound first)".to_string()
                }
            } else if hovered_audio_drop && !hovered_image_drop {
                "Drop audio or video file anywhere to add a new Sound Pad".to_string()
            } else {
                "Drop image onto a sound pad (or open Edit Sound first)".to_string()
            };
            paint_top_drop_banner(
                ctx,
                central_rect,
                &hint,
                accent,
                rgb_to_color32(self.config.theme.bg_toolbar),
                rgb_to_color32(self.config.theme.pad_text),
            );
        } else if let Some(active_video) = self.pending_video_drops.first() {
            let text = if self.pending_video_drops.len() > 1 {
                format!(
                    "{} ({} remaining)",
                    active_video.status,
                    self.pending_video_drops.len()
                )
            } else {
                active_video.status.clone()
            };
            paint_video_extract_spinner_pill(
                ctx,
                central_rect,
                &text,
                accent,
                rgb_to_color32(self.config.theme.bg_toolbar),
                rgb_to_color32(self.config.theme.pad_text),
            );
        } else if self.midi_learn_active && !is_any_modal_open {
            let banner = if let Some(target) = self.midi_learn_armed {
                format!("Waiting for MIDI input for {}... (Esc to cancel)", target.display_name())
            } else {
                "MIDI Learn Active — Left-click a control to map • Right-click to clear (Esc to exit)"
                    .to_string()
            };
            paint_top_drop_banner(
                ctx,
                central_rect,
                &banner,
                egui::Color32::from_rgb(245, 158, 11),
                rgb_to_color32(self.config.theme.bg_toolbar),
                rgb_to_color32(self.config.theme.pad_text),
            );
        } else if let Some((ref toast, _)) = self.status_toast {
            paint_floating_hint_pill(
                ctx,
                central_rect,
                toast,
                accent,
                rgb_to_color32(self.config.theme.bg_toolbar),
                rgb_to_color32(self.config.theme.pad_text),
            );
        }

        if let Some(play_id) = grid_action.play_sound_id {
            self.play_sound_by_id(&play_id);
            sync_dirty = true;
        }
        if grid_action.stop_playback {
            self.audio.stop();
            sync_dirty = true;
        }
        if let Some(edit_id) = grid_action.edit_sound_id
            && let Some(item) = self.config.sounds.iter().find(|s| s.id == edit_id)
        {
            self.active_modal = Some(ActiveModal::SoundEditor(SoundModalDraft::from_existing(item)));
        }
        if let Some(dup_id) = grid_action.duplicate_sound_id
            && duplicate_sound_in_config(&mut self.config, &dup_id)
        {
            config_dirty = true;
            sync_dirty = true;
        }
        if let Some(assign_id) = grid_action.assign_shortcut_id
            && let Some(item) = self.config.sounds.iter().find(|s| s.id == assign_id)
        {
            self.active_modal = Some(ActiveModal::SoundEditor(
                SoundModalDraft::from_existing_recording_shortcut(item),
            ));
        }
        if let Some(clear_id) = grid_action.clear_shortcut_id
            && let Some(item) = self.config.sounds.iter_mut().find(|s| s.id == clear_id)
        {
            item.shortcut = None;
            config_dirty = true;
            sync_dirty = true;
        }
        if let Some(remove_id) = grid_action.remove_sound_id {
            self.remove_sound_by_id(&remove_id);
            config_dirty = true;
            sync_dirty = true;
        }

        // Render dimmed backdrop & active modal window (or pending dropped-cover target picker)
        if self.active_modal.is_some() || self.pending_cover_drop.is_some() {
            render_modal_backdrop(ctx);
        }
        if let Some(mut modal) = self.active_modal.take() {
            if let ActiveModal::SoundEditor(ref mut draft) = modal
                && !dropped_files.is_empty()
            {
                self.handle_dropped_files_in_modal(ctx, draft, &dropped_files);
            }

            let bound_port = self.sync.bound_port();
            let connected_clients = self.sync.connected_clients();
            let mut modal_cfg = self.config.clone();
            modal_cfg.audio.sync_port = bound_port;

            let update_state = self.updater.check_state();
            let outcome = modals::render_modals(
                ctx,
                &mut modal,
                &mut modal_cfg,
                &self.audio,
                &self.cached_devices,
                &status,
                self.hotkeys.status(),
                &midi_status,
                self.midi_learn_active,
                &self.driver_setup,
                &update_state,
                &self.local_ip,
                connected_clients,
            );
            if outcome.config_dirty {
                modal_cfg.audio.sync_port = self.config.audio.sync_port;
                self.config = modal_cfg;
                config_dirty = true;
                sync_dirty = true;
            }
            if outcome.refresh_midi_ports {
                self.midi.refresh_ports();
            }
            if outcome.reconnect_midi {
                if self.release_all_midi_holds() {
                    sync_dirty = true;
                }
                self.midi.connect_device(self.config.midi_device.clone());
                self.was_midi_connected = self.midi.status().connected_device.is_some();
            }
            if outcome.clear_all_midi_mappings {
                if self.release_all_midi_holds() {
                    sync_dirty = true;
                }
                self.config.midi_mappings.clear();
                self.midi_learn_armed = None;
                config_dirty = true;
                self.status_toast = Some(("Cleared all MIDI mappings".to_string(), Instant::now()));
            }
            let mut close_modal = outcome.close_modal;
            if outcome.toggle_midi_learn {
                self.midi_learn_active = !self.midi_learn_active;
                self.midi_learn_armed = None;
                if self.midi_learn_active {
                    close_modal = true;
                }
            }
            if outcome.refresh_hotkey_permissions {
                self.hotkeys.refresh_permissions();
                self.hotkeys.sync_bindings(&self.config);
            }

            if outcome.refresh_and_apply_devices {
                self.cached_devices = self.audio.available_devices();
                if self.config.audio.virtual_mic_output_device.is_none()
                    && let Some(preferred) =
                        modals::find_preferred_virtual_mic_output(&self.cached_devices)
                {
                    self.config.audio.virtual_mic_output_device = Some(preferred);
                    config_dirty = true;
                }
                self.audio.apply_routing_config(&self.config.audio);
                sync_dirty = true;
            } else if outcome.apply_audio_config {
                self.audio.apply_routing_config(&self.config.audio);
                sync_dirty = true;
            }
            let saved_sound = outcome.save_sound.is_some();
            if let Some(draft) = outcome.save_sound {
                self.apply_saved_sound(draft);
                config_dirty = true;
                sync_dirty = true;
            }
            if outcome.open_settings {
                self.cached_devices = self.audio.available_devices();
                self.midi.refresh_ports();
                self.active_modal = Some(ActiveModal::Settings);
            } else if !close_modal {
                self.active_modal = Some(modal);
            } else {
                if !saved_sound
                    && let ActiveModal::SoundEditor(ref draft) = modal
                {
                    if let Some(ref audio_path) = draft.audio_path {
                        self.config.cleanup_managed_path(audio_path);
                    }
                    if let Some(ref image_path) = draft.image_path {
                        self.config.cleanup_managed_path(image_path);
                    }
                }
                if self.audio.active_sound_id().as_deref() == Some(PREVIEW_SOUND_ID) {
                    self.audio.stop();
                }
                ctx.request_repaint();
            }
        } else if self.pending_cover_drop.is_some()
            && self.render_pending_cover_drop_picker(ctx, &grid_action.pad_rects)
        {
            config_dirty = true;
            sync_dirty = true;
        }

        if config_dirty {
            self.window_geometry_dirty_since = None;
            self.hotkeys.sync_bindings(&self.config);
            if let Err(err) = self.config.save() {
                self.last_error = Some(format!("Failed to save config: {err:#}"));
            }
        }

        let current_playback = (self.audio.is_playing(), self.audio.active_sound_id());
        if current_playback != self.last_playback_state {
            self.last_playback_state = current_playback;
            sync_dirty = true;
        }

        if sync_dirty {
            self.sync.publish_state(&self.config, &self.audio);
        }

        self.sync_midi_leds();

        // Animate the playing pad's bottom progress bar smoothly while audio is playing,
        // keep external drag-and-drop hover highlighting responsive at ~60 Hz,
        // and refresh live callback telemetry or background setup progress.
        if config_dirty || sync_dirty {
            ctx.request_repaint();
        }
        if !hovered_files.is_empty() {
            ctx.request_repaint();
            ctx.request_repaint_after(Duration::from_millis(16));
        } else if self.audio.is_playing() || self.audio.any_deck_playing() {
            ctx.request_repaint_after(Duration::from_millis(33));
        } else if !self.pending_video_drops.is_empty() {
            ctx.request_repaint_after(Duration::from_millis(50));
        } else if !self.pending_bpm_jobs.is_empty() {
            ctx.request_repaint_after(Duration::from_millis(80));
        } else if self.midi_learn_armed.is_some() {
            ctx.request_repaint_after(Duration::from_millis(100));
        } else if self.driver_setup.is_running() {
            ctx.request_repaint_after(Duration::from_millis(120));
        } else if self.status_toast.is_some() {
            ctx.request_repaint_after(Duration::from_millis(200));
        } else if self.window_geometry_dirty_since.is_some()
            || self.midi.is_waiting_for_reconnect()
        {
            ctx.request_repaint_after(Duration::from_millis(250));
        } else if matches!(self.active_modal, Some(ActiveModal::Alerts | ActiveModal::Settings)) {
            ctx.request_repaint_after(Duration::from_millis(250));
        }
    }
}

impl WaweFxApp {
    fn release_all_midi_holds(&mut self) -> bool {
        let mut changed = false;
        self.midi_cc_button_down.clear();
        for deck in [DeckId::A, DeckId::B] {
            let idx = deck.index();
            if self.midi_nudge_held[idx].iter().any(|&b| b) {
                self.midi_nudge_held[idx] = [false; 2];
                self.audio.deck_set_nudge_multiplier(deck, 1.0);
                changed = true;
            }
            if self.midi_roll_held[idx].iter().any(|&b| b) {
                self.midi_roll_held[idx] = [false; 4];
                self.audio.deck_set_loop_roll(deck, None);
                changed = true;
            }
        }
        changed
    }

    fn release_midi_hold_for_target(&mut self, target: MidiTarget) -> bool {
        release_midi_hold_for_target_state(
            &mut self.midi_nudge_held,
            &mut self.midi_roll_held,
            &self.audio,
            target,
        )
    }

    fn apply_midi_learn_ui_action(&mut self, action: MidiLearnAction) -> (bool, bool) {
        let mut config_dirty = false;
        let mut sync_dirty = false;
        if let Some(target) = action.clear_target {
            let removed_keys: Vec<MidiBindingKey> = self
                .config
                .midi_mappings
                .iter()
                .filter_map(|(k, v)| (*v == target).then_some(*k))
                .collect();
            for k in removed_keys {
                self.midi_cc_button_down.remove(&k);
            }
            sync_dirty |= self.release_midi_hold_for_target(target);
            if self.config.clear_midi_bindings_for_target(target) {
                config_dirty = true;
                self.status_toast = Some((
                    format!("Cleared MIDI mapping for {}", target.display_name()),
                    Instant::now(),
                ));
            }
            if self.midi_learn_armed == Some(target) {
                self.midi_learn_armed = None;
            }
        }
        if let Some(target) = action.arm_target {
            self.midi_learn_armed = Some(target);
        }
        (config_dirty, sync_dirty)
    }

    fn poll_and_dispatch_midi(&mut self, ctx: &egui::Context) -> (bool, bool) {
        let events = self.midi.poll_events();
        if events.is_empty() {
            return (false, false);
        }

        let mut config_dirty = false;
        let mut sync_dirty = false;

        for ev in events {
            let key = ev.binding_key();
            if self.midi_learn_active
                && let Some(target) = self.midi_learn_armed
            {
                if ev.is_learnable_trigger() {
                    if let Some(prev_target_on_key) = self.config.midi_mappings.get(&key).copied() {
                        sync_dirty |= self.release_midi_hold_for_target(prev_target_on_key);
                    }
                    sync_dirty |= self.release_midi_hold_for_target(target);
                    self.midi_cc_button_down.remove(&key);
                    self.config.bind_midi(key, target);
                    self.midi.reset_takeover_target(target);
                    self.midi_learn_armed = None;
                    config_dirty = true;
                    self.status_toast = Some((
                        format!("Mapped {} -> {}", key.short_label(), target.display_name()),
                        Instant::now(),
                    ));
                    continue;
                }
                // Do not swallow NoteOff for currently mapped momentary controls while armed,
                // so releasing a held Nudge or Loop Roll button never leaves it stuck.
                if let Some(mapped) = self.config.midi_mappings.get(&key).copied()
                    && mapped.is_momentary()
                {
                    let (d_cfg, d_sync) = self.apply_midi_target(mapped, false, true, 0);
                    config_dirty |= d_cfg;
                    sync_dirty |= d_sync;
                }
                continue;
            }

            let Some(target) = self.config.midi_mappings.get(&key).copied() else {
                continue;
            };

            let (pressed_edge, released_edge, raw_val) = match ev {
                MidiEvent::NoteOn { .. } => (true, false, 127u8),
                MidiEvent::NoteOff { .. } => (false, true, 0u8),
                MidiEvent::ControlChange { value, .. } => {
                    if !target.is_continuous() {
                        let was_down = self.midi_cc_button_down.get(&key).copied().unwrap_or(false);
                        let now_down = value >= 64;
                        self.midi_cc_button_down.insert(key, now_down);
                        (!was_down && now_down, was_down && !now_down, value)
                    } else {
                        (false, false, value)
                    }
                }
            };

            let (d_cfg, d_sync) =
                self.apply_midi_target(target, pressed_edge, released_edge, raw_val);
            config_dirty |= d_cfg;
            sync_dirty |= d_sync;
        }

        ctx.request_repaint();
        (config_dirty, sync_dirty)
    }

    fn apply_midi_target(
        &mut self,
        target: MidiTarget,
        pressed_edge: bool,
        released_edge: bool,
        raw_val: u8,
    ) -> (bool, bool) {
        let mut config_dirty = false;
        let mut sync_dirty = false;
        let midi_norm = (raw_val as f32 / 127.0).clamp(0.0, 1.0);

        match target {
            MidiTarget::DeckPlayPause(d) if pressed_edge => {
                let deck = midi_deck_to_deck_id(d);
                self.audio.deck_cancel_delay_play(deck);
                self.audio.deck_play_pause(deck);
                sync_dirty = true;
            }
            MidiTarget::DeckDelayPlay(d) if pressed_edge => {
                let deck = midi_deck_to_deck_id(d);
                self.audio.deck_toggle_delay_play(deck);
                sync_dirty = true;
            }
            MidiTarget::DeckCue(d) if pressed_edge => {
                self.audio.deck_jump_to_cue(midi_deck_to_deck_id(d));
                sync_dirty = true;
            }
            MidiTarget::DeckSetCue(d) if pressed_edge => {
                self.audio.deck_set_cue_point(midi_deck_to_deck_id(d));
                sync_dirty = true;
            }
            MidiTarget::DeckLoop(d) if pressed_edge => {
                self.audio.deck_toggle_loop(midi_deck_to_deck_id(d));
                sync_dirty = true;
            }
            MidiTarget::DeckLoopIn(d) if pressed_edge => {
                self.audio.deck_set_loop_in(midi_deck_to_deck_id(d));
                sync_dirty = true;
            }
            MidiTarget::DeckLoopOut(d) if pressed_edge => {
                self.audio.deck_set_loop_out(midi_deck_to_deck_id(d));
                sync_dirty = true;
            }
            MidiTarget::DeckLoopHalve(d) if pressed_edge => {
                self.audio.deck_scale_loop(midi_deck_to_deck_id(d), 0.5);
                sync_dirty = true;
            }
            MidiTarget::DeckLoopDouble(d) if pressed_edge => {
                self.audio.deck_scale_loop(midi_deck_to_deck_id(d), 2.0);
                sync_dirty = true;
            }
            MidiTarget::DeckLoopClear(d) if pressed_edge => {
                self.audio.deck_clear_custom_loop(midi_deck_to_deck_id(d));
                sync_dirty = true;
            }
            MidiTarget::DeckPitchReset(d) if pressed_edge => {
                self.audio.deck_set_pitch(midi_deck_to_deck_id(d), 1.0);
                sync_dirty = true;
            }
            MidiTarget::DeckSync(d) if pressed_edge => {
                self.audio.deck_sync_to_other(midi_deck_to_deck_id(d));
                sync_dirty = true;
            }
            MidiTarget::DeckKeyLock(d) if pressed_edge => {
                self.audio.deck_toggle_key_lock(midi_deck_to_deck_id(d));
                sync_dirty = true;
            }
            MidiTarget::DeckPfl(d) if pressed_edge => {
                self.audio.deck_toggle_pfl(midi_deck_to_deck_id(d));
                sync_dirty = true;
            }
            MidiTarget::DeckEchoOut(d) if pressed_edge => {
                self.audio.deck_toggle_echo_out(midi_deck_to_deck_id(d));
                sync_dirty = true;
            }
            MidiTarget::DeckKillHigh(d) if pressed_edge => {
                self.audio
                    .deck_toggle_eq_kill(midi_deck_to_deck_id(d), EqBand::High);
                sync_dirty = true;
            }
            MidiTarget::DeckKillMid(d) if pressed_edge => {
                self.audio
                    .deck_toggle_eq_kill(midi_deck_to_deck_id(d), EqBand::Mid);
                sync_dirty = true;
            }
            MidiTarget::DeckKillLow(d) if pressed_edge => {
                self.audio
                    .deck_toggle_eq_kill(midi_deck_to_deck_id(d), EqBand::Low);
                sync_dirty = true;
            }
            MidiTarget::DeckNudgeDown(d) | MidiTarget::DeckNudgeUp(d)
                if pressed_edge || released_edge =>
            {
                let deck = midi_deck_to_deck_id(d);
                let idx = deck.index();
                let btn = usize::from(matches!(target, MidiTarget::DeckNudgeUp(_)));
                self.midi_nudge_held[idx][btn] = pressed_edge;
                let mult = match (self.midi_nudge_held[idx][0], self.midi_nudge_held[idx][1]) {
                    (true, false) => DECK_NUDGE_DOWN_MULTIPLIER,
                    (false, true) => DECK_NUDGE_UP_MULTIPLIER,
                    _ => 1.0,
                };
                self.audio.deck_set_nudge_multiplier(deck, mult);
                sync_dirty = true;
            }
            MidiTarget::DeckHotCue { deck: d, slot } if pressed_edge && (slot as usize) < 4 => {
                let deck = midi_deck_to_deck_id(d);
                let slot_idx = slot as usize;
                let snap = self.audio.deck_snapshot(deck);
                if let Some(sound_id) = snap.sound_id
                    && let Some(item) = self.config.sounds.iter_mut().find(|s| s.id == sound_id)
                {
                    if let Some(cue_secs) = item.hot_cues[slot_idx] {
                        self.audio.deck_cancel_delay_play(deck);
                        self.audio.deck_seek(deck, cue_secs);
                        self.audio.deck_play(deck);
                    } else if snap.position_secs.is_finite() {
                        let max_dur = if item.duration_secs.is_finite() && item.duration_secs > 0.0 {
                            Some(item.duration_secs)
                        } else if snap.duration_secs.is_finite() && snap.duration_secs > 0.0 {
                            Some(snap.duration_secs)
                        } else {
                            None
                        };
                        let clamped = match max_dur {
                            Some(dur) => snap.position_secs.clamp(0.0, dur),
                            None => snap.position_secs.max(0.0),
                        };
                        item.hot_cues[slot_idx] = Some(clamped);
                        config_dirty = true;
                    }
                    sync_dirty = true;
                }
            }
            MidiTarget::DeckLoopRoll { deck: d, slot }
                if (slot as usize) < 4 && (pressed_edge || released_edge) =>
            {
                const ROLL_BEATS: [f32; 4] = [0.25, 0.5, 1.0, 4.0];
                let deck = midi_deck_to_deck_id(d);
                let idx = deck.index();
                let slot_idx = slot as usize;
                self.midi_roll_held[idx][slot_idx] = pressed_edge;
                let active_beats = self.midi_roll_held[idx]
                    .iter()
                    .enumerate()
                    .rev()
                    .find_map(|(i, &down)| down.then_some(ROLL_BEATS[i]));
                self.audio.deck_set_loop_roll(deck, active_beats);
                sync_dirty = true;
            }
            MidiTarget::FxToggle(u) if pressed_edge => {
                self.audio.fx_toggle_enabled(midi_fx_unit_to_fx_unit_id(u));
                sync_dirty = true;
            }
            MidiTarget::FxCycleEffect(u) if pressed_edge => {
                let unit = midi_fx_unit_to_fx_unit_id(u);
                let next = match self.audio.fx_snapshot(unit).effect {
                    FxEffectType::Reverb => FxEffectType::Echo,
                    FxEffectType::Echo => FxEffectType::Reverb,
                };
                self.audio.fx_set_effect(unit, next);
                self.midi.reset_takeover_target(MidiTarget::FxParam2(u));
                sync_dirty = true;
            }
            MidiTarget::FxRouteA(u) if pressed_edge => {
                self.audio
                    .fx_set_route(midi_fx_unit_to_fx_unit_id(u), FxRoute::DeckA);
                sync_dirty = true;
            }
            MidiTarget::FxRouteB(u) if pressed_edge => {
                self.audio
                    .fx_set_route(midi_fx_unit_to_fx_unit_id(u), FxRoute::DeckB);
                sync_dirty = true;
            }
            MidiTarget::FxRouteMaster(u) if pressed_edge => {
                self.audio
                    .fx_set_route(midi_fx_unit_to_fx_unit_id(u), FxRoute::Master);
                sync_dirty = true;
            }
            MidiTarget::FxWet(u) => {
                let unit = midi_fx_unit_to_fx_unit_id(u);
                let cur = self.audio.fx_snapshot(unit).wet.clamp(0.0, 1.0);
                if let Some(norm) = self.midi.takeover_process(target, midi_norm, cur) {
                    self.audio.fx_set_wet(unit, norm);
                    sync_dirty = true;
                }
            }
            MidiTarget::FxParam2(u) => {
                let unit = midi_fx_unit_to_fx_unit_id(u);
                let params = self.audio.fx_snapshot(unit);
                match params.effect {
                    FxEffectType::Reverb => {
                        let span = (FX_REVERB_MAX_DECAY - FX_REVERB_MIN_DECAY).max(1e-4);
                        let sw_norm = (params.decay - FX_REVERB_MIN_DECAY) / span;
                        if let Some(norm) = self.midi.takeover_process(target, midi_norm, sw_norm) {
                            let next = (FX_REVERB_MIN_DECAY + norm * span)
                                .clamp(FX_REVERB_MIN_DECAY, FX_REVERB_MAX_DECAY);
                            self.audio.fx_set_decay(unit, next);
                            sync_dirty = true;
                        }
                    }
                    FxEffectType::Echo => {
                        let mut cur_idx = 0usize;
                        let mut best_d = f32::MAX;
                        for (i, &div) in FX_ECHO_BEAT_DIVISIONS.iter().enumerate() {
                            let d = (params.echo_beats - div).abs();
                            if d < best_d {
                                best_d = d;
                                cur_idx = i;
                            }
                        }
                        let sw_norm = cur_idx as f32 / 3.0;
                        if let Some(norm) = self.midi.takeover_process(target, midi_norm, sw_norm) {
                            let next_idx = ((norm * 3.0).round() as usize).min(3);
                            self.audio
                                .fx_set_echo_beats(unit, FX_ECHO_BEAT_DIVISIONS[next_idx]);
                            sync_dirty = true;
                        }
                    }
                }
            }
            MidiTarget::Crossfader => {
                let sw_norm = (self.audio.crossfader() + 1.0) * 0.5;
                if let Some(norm) = self.midi.takeover_process(target, midi_norm, sw_norm) {
                    let next = if (norm - 0.5).abs() <= 0.02 {
                        0.0
                    } else {
                        (norm * 2.0 - 1.0).clamp(-1.0, 1.0)
                    };
                    self.audio.set_crossfader(next);
                    sync_dirty = true;
                }
            }
            MidiTarget::DeckVolume(d) => {
                let deck = midi_deck_to_deck_id(d);
                let cur = self.audio.deck_snapshot(deck).gain;
                let span = (DECK_MAX_GAIN - DECK_MIN_GAIN).max(1e-4);
                let sw_norm = (cur - DECK_MIN_GAIN) / span;
                if let Some(norm) = self.midi.takeover_process(target, midi_norm, sw_norm) {
                    let next = (DECK_MIN_GAIN + norm * span).clamp(DECK_MIN_GAIN, DECK_MAX_GAIN);
                    self.audio.deck_set_gain(deck, next);
                    sync_dirty = true;
                }
            }
            MidiTarget::DeckPitch(d) => {
                let deck = midi_deck_to_deck_id(d);
                let cur = self.audio.deck_snapshot(deck).pitch;
                let span = (MAX_PLAYBACK_SPEED - MIN_PLAYBACK_SPEED).max(1e-4);
                let sw_norm = (cur - MIN_PLAYBACK_SPEED) / span;
                let unity_norm = (1.0 - MIN_PLAYBACK_SPEED) / span;
                if let Some(norm) = self.midi.takeover_process(target, midi_norm, sw_norm) {
                    let next = if (norm - unity_norm).abs() <= 0.015 {
                        1.0
                    } else {
                        (MIN_PLAYBACK_SPEED + norm * span)
                            .clamp(MIN_PLAYBACK_SPEED, MAX_PLAYBACK_SPEED)
                    };
                    self.audio.deck_set_pitch(deck, next);
                    sync_dirty = true;
                }
            }
            MidiTarget::DeckEqHigh(d) | MidiTarget::DeckEqMid(d) | MidiTarget::DeckEqLow(d) => {
                let deck = midi_deck_to_deck_id(d);
                let snap = self.audio.deck_snapshot(deck);
                let (band, cur) = match target {
                    MidiTarget::DeckEqHigh(_) => (EqBand::High, snap.eq_high_db),
                    MidiTarget::DeckEqMid(_) => (EqBand::Mid, snap.eq_mid_db),
                    _ => (EqBand::Low, snap.eq_low_db),
                };
                let span = (EQ_MAX_DB - EQ_MIN_DB).max(1e-4);
                let sw_norm = (cur - EQ_MIN_DB) / span;
                let zero_norm = (0.0 - EQ_MIN_DB) / span;
                if let Some(norm) = self.midi.takeover_process(target, midi_norm, sw_norm) {
                    let next = if (norm - zero_norm).abs() <= 0.02 {
                        0.0
                    } else {
                        (EQ_MIN_DB + norm * span).clamp(EQ_MIN_DB, EQ_MAX_DB)
                    };
                    self.audio.deck_set_eq(deck, band, next);
                    sync_dirty = true;
                }
            }
            MidiTarget::DeckFilter(d) => {
                let deck = midi_deck_to_deck_id(d);
                let cur = self.audio.deck_snapshot(deck).filter;
                let sw_norm = (cur + 1.0) * 0.5;
                if let Some(norm) = self.midi.takeover_process(target, midi_norm, sw_norm) {
                    let next = if (norm - 0.5).abs() <= 0.025 {
                        0.0
                    } else {
                        (norm * 2.0 - 1.0).clamp(-1.0, 1.0)
                    };
                    self.audio.deck_set_filter(deck, next);
                    sync_dirty = true;
                }
            }
            MidiTarget::MasterPitch => {
                let cur = self.config.audio.playback_speed;
                let span = (MAX_PLAYBACK_SPEED - MIN_PLAYBACK_SPEED).max(1e-4);
                let sw_norm = (cur - MIN_PLAYBACK_SPEED) / span;
                let unity_norm = (1.0 - MIN_PLAYBACK_SPEED) / span;
                if let Some(norm) = self.midi.takeover_process(target, midi_norm, sw_norm) {
                    let next = if (norm - unity_norm).abs() <= 0.015 {
                        1.0
                    } else {
                        (MIN_PLAYBACK_SPEED + norm * span)
                            .clamp(MIN_PLAYBACK_SPEED, MAX_PLAYBACK_SPEED)
                    };
                    self.set_target_pitch(next);
                    config_dirty = true;
                    sync_dirty = true;
                }
            }
            MidiTarget::StopAll if pressed_edge => {
                self.audio.stop();
                sync_dirty = true;
            }
            MidiTarget::TriggerPad(idx) if pressed_edge => {
                if let Some(sound_id) = self.config.sounds.get(idx).map(|s| s.id.clone()) {
                    self.play_sound_by_id(&sound_id);
                    self.config.selected_sound_id = Some(sound_id);
                    sync_dirty = true;
                }
            }
            _ => {}
        }

        (config_dirty, sync_dirty)
    }

    fn sync_midi_leds(&mut self) {
        let snap_a = self.audio.deck_snapshot(DeckId::A);
        let snap_b = self.audio.deck_snapshot(DeckId::B);
        let hot_cues_flags = |sound_id: Option<&str>| -> [bool; 4] {
            sound_id
                .and_then(|id| self.config.sounds.iter().find(|s| s.id == id))
                .map(|s| s.hot_cues.map(|c| c.is_some()))
                .unwrap_or([false; 4])
        };
        let fx_led = |unit: FxUnitId| -> FxLedState {
            let p = self.audio.fx_snapshot(unit);
            FxLedState {
                enabled: p.enabled,
                route_a: p.route == FxRoute::DeckA,
                route_b: p.route == FxRoute::DeckB,
                route_master: p.route == FxRoute::Master,
            }
        };
        let led_snap = MidiLedSnapshot {
            deck_a: DeckLedState {
                playing: snap_a.is_playing,
                loop_enabled: snap_a.loop_enabled,
                custom_loop_in: snap_a.loop_start_secs.is_some(),
                custom_loop_active: snap_a.loop_end_secs.is_some() && snap_a.loop_enabled,
                synced: snap_a.synced,
                key_lock: snap_a.key_lock,
                pfl: snap_a.pfl_cue,
                echo_out: snap_a.echo_out,
                kill_high: snap_a.kill_high,
                kill_mid: snap_a.kill_mid,
                kill_low: snap_a.kill_low,
                hot_cues: hot_cues_flags(snap_a.sound_id.as_deref()),
            },
            deck_b: DeckLedState {
                playing: snap_b.is_playing,
                loop_enabled: snap_b.loop_enabled,
                custom_loop_in: snap_b.loop_start_secs.is_some(),
                custom_loop_active: snap_b.loop_end_secs.is_some() && snap_b.loop_enabled,
                synced: snap_b.synced,
                key_lock: snap_b.key_lock,
                pfl: snap_b.pfl_cue,
                echo_out: snap_b.echo_out,
                kill_high: snap_b.kill_high,
                kill_mid: snap_b.kill_mid,
                kill_low: snap_b.kill_low,
                hot_cues: hot_cues_flags(snap_b.sound_id.as_deref()),
            },
            fx_1: fx_led(FxUnitId::Fx1),
            fx_2: fx_led(FxUnitId::Fx2),
        };
        self.midi.sync_leds(&self.config.midi_mappings, &led_snap);
    }
}

impl WaweFxApp {
    fn apply_cover_to_pad(
        &mut self,
        ctx: &egui::Context,
        pad_id: &str,
        managed_cover: PathBuf,
        cover: DecodedCover,
        preuploaded: Option<CachedCover>,
    ) -> bool {
        let resolved_managed = AppConfig::resolve_asset_path(&managed_cover);
        let mut pad_title = String::new();
        let mut applied = false;
        let old_img = if let Some(sound) = self.config.sounds.iter_mut().find(|s| s.id == pad_id) {
            applied = true;
            pad_title = sound.title.clone();
            let prev = sound.image_path.replace(managed_cover.clone());
            if prev.as_ref() == Some(&managed_cover) {
                None
            } else {
                prev
            }
        } else {
            None
        };
        if !applied {
            self.config.cleanup_managed_path(&managed_cover);
            return false;
        }
        if let Some(prev_path) = old_img {
            self.config.cleanup_managed_path(&prev_path);
        }
        if let Some(cached) = preuploaded {
            self.thumbnails.set_cached(pad_id, resolved_managed, cached);
        } else {
            self.thumbnails
                .set_decoded(ctx, pad_id, resolved_managed, cover);
        }
        self.sync.invalidate_thumbnail(pad_id);
        self.last_error = None;
        self.status_toast = Some((format!("Updated cover for '{}'", pad_title), Instant::now()));
        true
    }

    fn handle_dropped_files_in_modal(
        &mut self,
        ctx: &egui::Context,
        draft: &mut SoundModalDraft,
        dropped_files: &[egui::DroppedFile],
    ) {
        for dropped in dropped_files {
            if is_dropped_image(dropped) {
                if let Some(ref path) = dropped.path
                    && dropped.bytes.is_none()
                    && decode_cover_image(path).is_some()
                {
                    if let Some(prev_img) = draft.image_path.replace(path.clone())
                        && prev_img != *path
                    {
                        self.config.cleanup_managed_path(&prev_img);
                    }
                    draft.error_message = None;
                    self.status_toast =
                        Some(("Assigned dropped cover image".to_string(), Instant::now()));
                    return;
                }
                match import_and_decode_dropped_cover(dropped) {
                    Ok((managed_cover, _)) => {
                        if let Some(prev_img) = draft.image_path.replace(managed_cover) {
                            self.config.cleanup_managed_path(&prev_img);
                        }
                        draft.error_message = None;
                        self.status_toast =
                            Some(("Assigned dropped cover image".to_string(), Instant::now()));
                        return;
                    }
                    Err(err) => {
                        draft.error_message = Some(err);
                    }
                }
            } else if let Some(ref path) = dropped.path
                && !draft.youtube_downloading
                && yt_downloader::is_video_file(path)
            {
                modals::start_video_audio_extraction(ctx, draft, &self.audio, path.clone());
                return;
            } else if let Some(ref path) = dropped.path
                && !draft.youtube_downloading
                && is_audio_file(path)
            {
                match self.audio.probe_audio_with_peaks(path) {
                    Ok((secs, peaks)) => {
                        if self.audio.active_sound_id().as_deref() == Some(PREVIEW_SOUND_ID) {
                            self.audio.stop();
                        }
                        if draft.title.trim().is_empty()
                            && let Some(stem) = path.file_stem()
                        {
                            draft.title = stem.to_string_lossy().to_string();
                        }
                        if let Some(prev_audio) = draft.audio_path.take()
                            && prev_audio != *path
                        {
                            self.config.cleanup_managed_path(&prev_audio);
                        }
                        draft.duration_secs = secs;
                        draft.trim_start = 0.0;
                        draft.trim_end = 1.0;
                        draft.waveform_peaks = Some(peaks);
                        draft.waveform_loaded_for = Some(path.clone());
                        draft.audio_path = Some(path.clone());
                        draft.error_message = None;
                    }
                    Err(err) => {
                        draft.error_message = Some(format!("Could not decode audio: {err}"));
                    }
                }
                return;
            }
        }
    }

    fn render_pending_cover_drop_picker(
        &mut self,
        ctx: &egui::Context,
        pad_rects: &[(String, egui::Rect)],
    ) -> bool {
        let Some(mut pending) = self.pending_cover_drop.take() else {
            return false;
        };

        let preview_cached = pending.preview_cached.get_or_insert_with(|| {
            upload_cover_texture(ctx, "wawefx_pending_cover_drop_preview", 0, pending.cover.clone())
        });
        let tex_id = select_cover_texture(preview_cached, ctx).id();

        let suggested_pad_id =
            find_drop_target_pad(self.last_valid_pointer_pos, pad_rects, None)
                .or_else(|| self.config.selected_sound_id.clone());

        let mut chosen_pad_id: Option<String> = None;
        let mut cancel = false;
        let mut open = true;
        let theme = &self.config.theme;
        let bg_fill = rgb_to_color32(theme.bg_toolbar);
        let stroke_col = rgb_to_color32(theme.toolbar_divider);
        let accent = rgb_to_color32(theme.accent_color);

        let win_resp = egui::Window::new("Select target pad for dropped cover image")
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .frame(
                egui::Frame::window(&ctx.style())
                    .fill(bg_fill)
                    .stroke(egui::Stroke::new(1.0_f32, stroke_col))
                    .corner_radius(egui::CornerRadius::same(12))
                    .inner_margin(egui::Margin::same(16)),
            )
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .default_width(360.0)
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.add(egui::Image::new((tex_id, egui::vec2(56.0, 56.0))).corner_radius(6.0));
                    ui.vertical(|ui| {
                        ui.label(
                            egui::RichText::new("Choose which Sound Pad gets this cover image:")
                                .strong(),
                        );
                        ui.label(
                            egui::RichText::new(
                                "Tip: You can also drop directly into Edit Sound Properties.",
                            )
                            .weak()
                            .size(11.0),
                        );
                    });
                });
                ui.add_space(10.0);

                if let Some(ref sug_id) = suggested_pad_id
                    && let Some(sug_pad) = self.config.sounds.iter().find(|s| s.id == *sug_id)
                {
                    let btn_label = format!("Set on Selected/Last Pad: {}", sug_pad.title);
                    let fg = {
                        let luma = 0.299 * accent.r() as f32
                            + 0.587 * accent.g() as f32
                            + 0.114 * accent.b() as f32;
                        if luma > 175.0 {
                            egui::Color32::from_rgb(0x2B, 0x25, 0x20)
                        } else {
                            egui::Color32::WHITE
                        }
                    };
                    if ui
                        .add_sized(
                            egui::vec2(328.0, 28.0),
                            egui::Button::new(egui::RichText::new(btn_label).strong().color(fg))
                                .fill(accent),
                        )
                        .clicked()
                    {
                        chosen_pad_id = Some(sug_pad.id.clone());
                    }
                    ui.add_space(6.0);
                    ui.separator();
                    ui.add_space(4.0);
                }

                egui::ScrollArea::vertical()
                    .max_height(210.0)
                    .show(ui, |ui| {
                        for sound in &self.config.sounds {
                            if ui
                                .add_sized(egui::vec2(328.0, 26.0), egui::Button::new(&sound.title))
                                .clicked()
                            {
                                chosen_pad_id = Some(sound.id.clone());
                            }
                        }
                    });

                ui.add_space(8.0);
                ui.separator();
                ui.horizontal(|ui| {
                    if ui.button("Cancel").clicked() {
                        cancel = true;
                    }
                });
            });

        if let Some(resp) = win_resp {
            ctx.move_to_top(resp.response.layer_id);
        }

        if let Some(pad_id) = chosen_pad_id {
            return self.apply_cover_to_pad(
                ctx,
                &pad_id,
                pending.managed_cover,
                pending.cover,
                pending.preview_cached.take(),
            );
        }
        if !open || cancel {
            self.config.cleanup_managed_path(&pending.managed_cover);
            return false;
        }
        self.pending_cover_drop = Some(pending);
        false
    }

    /// Processes external audio/image files dropped onto the application window.
    fn handle_dropped_files(
        &mut self,
        ctx: &egui::Context,
        dropped_files: &[egui::DroppedFile],
        drop_pos: Option<egui::Pos2>,
        pad_rects: &[(String, egui::Rect)],
    ) -> bool {
        let mut changed = false;

        for dropped in dropped_files {
            if let Some(ref path) = dropped.path
                && is_audio_file(path)
            {
                match AudioEngine::probe_audio_duration(path) {
                    Ok(duration_secs) => {
                        let title = path
                            .file_stem()
                            .and_then(|s| s.to_str())
                            .filter(|s| !s.trim().is_empty())
                            .unwrap_or("New Sound")
                            .to_string();
                        match AppConfig::import_sound_file(path) {
                            Ok(managed_audio) => {
                                let item = SoundItem::new(title, managed_audio, None, duration_secs);
                                self.config.selected_sound_id = Some(item.id.clone());
                                self.config.sounds.push(item);
                                self.last_error = None;
                                changed = true;
                            }
                            Err(err) => {
                                self.last_error = Some(format!(
                                    "Failed to copy dropped audio '{}' into WaweFX data folder: {err:#}",
                                    path.display()
                                ));
                            }
                        }
                    }
                    Err(err) => {
                        self.last_error = Some(format!(
                            "Failed to decode dropped audio '{}': {err}",
                            path.display()
                        ));
                    }
                }
            } else if let Some(ref path) = dropped.path
                && yt_downloader::is_video_file(path)
            {
                let source_name = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("video")
                    .to_string();
                let rx = yt_downloader::spawn_video_audio_extraction(
                    path.clone(),
                    self.audio.clone(),
                    ctx.clone(),
                );
                self.pending_video_drops.push(PendingVideoDrop {
                    source_name,
                    status: "Extracting audio from video...".to_string(),
                    rx,
                });
                self.last_error = None;
            } else if is_dropped_image(dropped) {
                let (managed_cover, cover) = match import_and_decode_dropped_cover(dropped) {
                    Ok(res) => res,
                    Err(err) => {
                        self.last_error = Some(err);
                        continue;
                    }
                };

                #[cfg(target_os = "macos")]
                let resolved_drop_pos = {
                    let os_pos = macos_live_cursor_in_window(ctx);
                    let latest_pos = ctx.input(|i| i.pointer.latest_pos());
                    let inner_rect = ctx.input(|i| i.viewport().inner_rect);
                    eprintln!(
                        "[macOS D&D] os_pos={os_pos:?} latest_pos={latest_pos:?} inner_rect={inner_rect:?} pad_count={}",
                        pad_rects.len()
                    );
                    os_pos.or(drop_pos).or(latest_pos)
                };
                #[cfg(not(target_os = "macos"))]
                let resolved_drop_pos = drop_pos.or_else(|| resolve_file_drop_pointer_pos(ctx, true));
                let target_pad_id = find_drop_target_pad(
                    resolved_drop_pos,
                    pad_rects,
                    self.last_hovered_image_pad_id.as_deref(),
                )
                .or_else(|| {
                    (self.config.sounds.len() == 1).then(|| self.config.sounds[0].id.clone())
                });

                if let Some(pad_id) = target_pad_id {
                    if self.apply_cover_to_pad(ctx, &pad_id, managed_cover, cover, None) {
                        changed = true;
                    }
                } else if self.config.sounds.is_empty() {
                    self.config.cleanup_managed_path(&managed_cover);
                    self.status_toast = Some((
                        "Add a sound pad first, then drop a cover image onto it.".to_string(),
                        Instant::now(),
                    ));
                } else {
                    if let Some(prev_pending) = self.pending_cover_drop.take() {
                        self.config.cleanup_managed_path(&prev_pending.managed_cover);
                    }
                    self.last_error = None;
                    self.pending_cover_drop = Some(PendingCoverDrop {
                        managed_cover,
                        cover,
                        preview_cached: None,
                    });
                }
            } else if let Some(ref path) = dropped.path {
                self.last_error = Some(format!(
                    "Unsupported file type '{}'. Supported: mp3, wav, ogg, flac, mp4, mov, mkv, webm, avi, png, jpg, jpeg, webp, bmp, gif.",
                    path.display()
                ));
            } else {
                self.last_error =
                    Some("Dropped item is not a supported audio or image format.".to_string());
            }
        }

        changed
    }
}

fn release_midi_hold_for_target_state(
    midi_nudge_held: &mut [[bool; 2]; 2],
    midi_roll_held: &mut [[bool; 4]; 2],
    audio: &AudioEngine,
    target: MidiTarget,
) -> bool {
    const ROLL_BEATS: [f32; 4] = [0.25, 0.5, 1.0, 4.0];
    match target {
        MidiTarget::DeckNudgeDown(d) | MidiTarget::DeckNudgeUp(d) => {
            let deck = midi_deck_to_deck_id(d);
            let idx = deck.index();
            let btn = usize::from(matches!(target, MidiTarget::DeckNudgeUp(_)));
            if !midi_nudge_held[idx][btn] {
                return false;
            }
            midi_nudge_held[idx][btn] = false;
            let mult = match (midi_nudge_held[idx][0], midi_nudge_held[idx][1]) {
                (true, false) => DECK_NUDGE_DOWN_MULTIPLIER,
                (false, true) => DECK_NUDGE_UP_MULTIPLIER,
                _ => 1.0,
            };
            audio.deck_set_nudge_multiplier(deck, mult);
            true
        }
        MidiTarget::DeckLoopRoll { deck: d, slot } if (slot as usize) < 4 => {
            let deck = midi_deck_to_deck_id(d);
            let idx = deck.index();
            let slot_idx = slot as usize;
            if !midi_roll_held[idx][slot_idx] {
                return false;
            }
            midi_roll_held[idx][slot_idx] = false;
            let active_beats = midi_roll_held[idx]
                .iter()
                .enumerate()
                .rev()
                .find_map(|(i, &down)| down.then_some(ROLL_BEATS[i]));
            audio.deck_set_loop_roll(deck, active_beats);
            true
        }
        _ => false,
    }
}

fn is_dropped_image(dropped: &egui::DroppedFile) -> bool {
    dropped.path.as_deref().is_some_and(is_image_file)
        || dropped.mime.starts_with("image/")
        || dropped
            .bytes
            .as_deref()
            .is_some_and(|b| image::guess_format(b).is_ok())
}

fn import_and_decode_dropped_cover(
    dropped: &egui::DroppedFile,
) -> Result<(PathBuf, DecodedCover), String> {
    if let Some(bytes) = dropped.bytes.as_deref() {
        let cover = decode_cover_bytes(bytes)
            .ok_or_else(|| "Could not decode dropped image bytes.".to_string())?;
        let hint = dropped
            .path
            .as_deref()
            .and_then(|p| p.file_name())
            .and_then(|s| s.to_str())
            .or_else(|| (!dropped.name.trim().is_empty()).then_some(dropped.name.as_str()));
        let managed_cover = AppConfig::import_cover_bytes(bytes, hint).map_err(|err| {
            format!("Failed to save dropped cover into WaweFX data folder: {err:#}")
        })?;
        return Ok((managed_cover, cover));
    }

    if let Some(ref path) = dropped.path {
        let cover = decode_cover_image(path)
            .ok_or_else(|| format!("Could not decode dropped image '{}'.", path.display()))?;
        let managed_cover = AppConfig::import_cover_file(path).map_err(|err| {
            format!(
                "Failed to copy dropped cover '{}' into WaweFX data folder: {err:#}",
                path.display()
            )
        })?;
        return Ok((managed_cover, cover));
    }

    Err("Dropped image does not contain a file path or raw bytes.".to_string())
}

fn render_modal_backdrop(ctx: &egui::Context) {
    let screen = ctx.screen_rect();
    egui::Area::new(egui::Id::new("wawefx_modal_backdrop"))
        .order(egui::Order::Middle)
        .fixed_pos(screen.min)
        .movable(false)
        .interactable(true)
        .show(ctx, |ui| {
            ui.set_min_size(screen.size());
            ui.painter().rect_filled(
                screen,
                egui::CornerRadius::ZERO,
                egui::Color32::from_black_alpha(110),
            );
            ui.allocate_rect(screen, egui::Sense::click_and_drag());
        });
}

fn resolve_file_drop_pointer_pos(
    ctx: &egui::Context,
    active_file_drag: bool,
) -> Option<egui::Pos2> {
    if active_file_drag {
        #[cfg(target_os = "macos")]
        if let Some(mac_pos) = macos_live_cursor_in_window(ctx) {
            return Some(mac_pos);
        }

        #[cfg(target_os = "windows")]
        if let Some(win_pos) = windows_live_cursor_in_window(ctx) {
            return Some(win_pos);
        }
    }

    ctx.input(|i| {
        i.pointer
            .latest_pos()
            .or_else(|| i.pointer.interact_pos())
            .or_else(|| i.pointer.hover_pos())
    })
}

#[cfg(target_os = "macos")]
fn macos_live_cursor_in_window(ctx: &egui::Context) -> Option<egui::Pos2> {
    use std::ffi::c_void;

    #[repr(C)]
    #[derive(Copy, Clone)]
    struct CGPoint {
        x: f64,
        y: f64,
    }

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGEventCreate(source: *const c_void) -> *const c_void;
        fn CGEventGetLocation(event: *const c_void) -> CGPoint;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFRelease(cf: *const c_void);
    }

    let inner_rect = ctx.input(|i| i.viewport().inner_rect)?;
    // SAFETY: `CGEventCreate(null)` allocates an immutable snapshot event containing the live
    // hardware cursor position; when non-null we read its location immediately and release it.
    let pt = unsafe {
        let event = CGEventCreate(std::ptr::null());
        if event.is_null() {
            return None;
        }
        let loc = CGEventGetLocation(event);
        CFRelease(event);
        loc
    };
    let ppp = ctx.pixels_per_point().max(0.1);
    let native_scale = ctx
        .input(|i| i.viewport().native_pixels_per_point)
        .unwrap_or(ppp)
        .max(0.1);
    let zoom_adjust = (native_scale / ppp) as f64;
    macos_screen_to_window_local(
        (pt.x * zoom_adjust, pt.y * zoom_adjust),
        inner_rect,
        ctx.screen_rect(),
        ppp,
    )
}

#[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
fn macos_screen_to_window_local(
    cursor_screen_pts: (f64, f64),
    inner_rect: egui::Rect,
    screen_rect: egui::Rect,
    ppp: f32,
) -> Option<egui::Pos2> {
    let bounds = screen_rect.expand(6.0);
    let local_pts = egui::pos2(
        cursor_screen_pts.0 as f32 - inner_rect.min.x,
        cursor_screen_pts.1 as f32 - inner_rect.min.y,
    );
    if bounds.contains(local_pts) {
        return Some(local_pts);
    }

    let safe_ppp = ppp.max(0.1);
    if (safe_ppp - 1.0).abs() > f32::EPSILON {
        let local_phys = egui::pos2(
            cursor_screen_pts.0 as f32 / safe_ppp - inner_rect.min.x,
            cursor_screen_pts.1 as f32 / safe_ppp - inner_rect.min.y,
        );
        if bounds.contains(local_phys) {
            return Some(local_phys);
        }
    }

    None
}

#[cfg(target_os = "windows")]
fn windows_live_cursor_in_window(ctx: &egui::Context) -> Option<egui::Pos2> {
    #[repr(C)]
    struct WinPoint {
        x: i32,
        y: i32,
    }
    #[link(name = "user32")]
    unsafe extern "system" {
        fn GetCursorPos(lp_point: *mut WinPoint) -> i32;
    }

    let inner_rect = ctx.input(|i| i.viewport().inner_rect)?;
    let mut pt = WinPoint { x: 0, y: 0 };
    // SAFETY: `pt` points to valid stack-allocated WinPoint memory for GetCursorPos.
    if unsafe { GetCursorPos(&mut pt) } == 0 {
        return None;
    }
    let ppp = ctx.pixels_per_point().max(0.1);
    let local = egui::pos2(
        pt.x as f32 / ppp - inner_rect.min.x,
        pt.y as f32 / ppp - inner_rect.min.y,
    );
    ctx.screen_rect().expand(4.0).contains(local).then_some(local)
}

fn find_drop_target_pad(
    drop_pos: Option<egui::Pos2>,
    pad_rects: &[(String, egui::Rect)],
    fallback_hovered_pad_id: Option<&str>,
) -> Option<String> {
    if let Some(pos) = drop_pos {
        if let Some((id, _)) = pad_rects.iter().find(|(_, rect)| rect.contains(pos)) {
            return Some(id.clone());
        }
        return pad_rects
            .iter()
            .filter(|(_, rect)| rect.expand(6.0).contains(pos))
            .min_by(|(_, a), (_, b)| {
                a.center()
                    .distance_sq(pos)
                    .total_cmp(&b.center().distance_sq(pos))
            })
            .map(|(id, _)| id.clone());
    }

    fallback_hovered_pad_id.and_then(|hovered_id| {
        pad_rects
            .iter()
            .find(|(id, _)| id == hovered_id)
            .map(|(id, _)| id.clone())
    })
}

fn paint_top_drop_banner(
    ctx: &egui::Context,
    canvas_rect: egui::Rect,
    text: &str,
    accent: egui::Color32,
    surface: egui::Color32,
    text_color: egui::Color32,
) {
    let center_y = (canvas_rect.min.y + 22.0).min(canvas_rect.max.y - 18.0);
    paint_pill_at_y(ctx, canvas_rect, center_y, "wawefx_drop_top_banner", text, accent, surface, text_color);
}

fn paint_floating_hint_pill(
    ctx: &egui::Context,
    canvas_rect: egui::Rect,
    text: &str,
    accent: egui::Color32,
    surface: egui::Color32,
    text_color: egui::Color32,
) {
    let center_y = (canvas_rect.max.y - 24.0).max(canvas_rect.min.y + 20.0);
    paint_pill_at_y(ctx, canvas_rect, center_y, "wawefx_drop_hint_pill", text, accent, surface, text_color);
}

fn paint_video_extract_spinner_pill(
    ctx: &egui::Context,
    canvas_rect: egui::Rect,
    text: &str,
    accent: egui::Color32,
    surface: egui::Color32,
    text_color: egui::Color32,
) {
    let anchor_pos = egui::pos2(
        canvas_rect.center().x,
        (canvas_rect.max.y - 10.0).max(canvas_rect.min.y + 40.0),
    );
    let bg = egui::Color32::from_rgba_unmultiplied(surface.r(), surface.g(), surface.b(), 240);
    egui::Area::new(egui::Id::new("wawefx_video_extract_spinner_pill"))
        .order(egui::Order::Foreground)
        .pivot(egui::Align2::CENTER_BOTTOM)
        .fixed_pos(anchor_pos)
        .interactable(false)
        .show(ctx, |ui| {
            egui::Frame::NONE
                .fill(bg)
                .stroke(egui::Stroke::new(1.5_f32, accent))
                .corner_radius(egui::CornerRadius::same(15))
                .inner_margin(egui::Margin::symmetric(12, 6))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(egui::RichText::new(text).color(text_color).size(12.5));
                    });
                });
        });
}

#[allow(clippy::too_many_arguments)]
fn paint_pill_at_y(
    ctx: &egui::Context,
    canvas_rect: egui::Rect,
    center_y: f32,
    id_salt: &str,
    text: &str,
    accent: egui::Color32,
    surface: egui::Color32,
    text_color: egui::Color32,
) {
    let painter = ctx.layer_painter(egui::LayerId::new(
        egui::Order::Foreground,
        egui::Id::new(id_salt),
    ));
    let font = egui::FontId::proportional(12.5);
    let galley = painter.layout_no_wrap(text.to_string(), font, text_color);
    let max_w = (canvas_rect.width() - 32.0).max(160.0);
    let pill_w = (galley.size().x + 28.0).clamp(140.0, max_w);
    let pill_h = 30.0;
    let center = egui::pos2(canvas_rect.center().x, center_y);
    let pill_rect = egui::Rect::from_center_size(center, egui::vec2(pill_w, pill_h));
    let bg = egui::Color32::from_rgba_unmultiplied(surface.r(), surface.g(), surface.b(), 238);
    painter.rect_filled(pill_rect, egui::CornerRadius::same(15), bg);
    painter.rect_stroke(
        pill_rect,
        egui::CornerRadius::same(15),
        egui::Stroke::new(1.5_f32, accent),
        egui::StrokeKind::Inside,
    );
    let text_pos = egui::pos2(
        pill_rect.center().x - galley.size().x * 0.5,
        pill_rect.center().y - galley.size().y * 0.5,
    );
    painter.galley(text_pos, galley, text_color);
}

fn has_extension_in(path: &Path, allowed: &[&str]) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            let lower = ext.to_ascii_lowercase();
            allowed.contains(&lower.as_str())
        })
}

fn is_audio_file(path: &Path) -> bool {
    has_extension_in(path, &["mp3", "wav", "ogg", "flac"])
}

fn is_image_file(path: &Path) -> bool {
    has_extension_in(path, &["png", "jpg", "jpeg", "webp", "bmp", "gif"])
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io::Cursor;
    use std::path::Path;
    use std::time::Duration;

    use image::codecs::gif::GifEncoder;
    use image::codecs::ico::{IcoDecoder, IcoEncoder, IcoFrame};
    use image::codecs::png::PngEncoder;
    use image::imageops::FilterType;
    use image::{Delay, DynamicImage, ExtendedColorType, Frame, ImageDecoder, ImageEncoder, Rgba, RgbaImage};

    use super::{
        DecodedCover, LOGO_PNG_BYTES, active_gif_frame_at, build_window_icon, decode_cover_bytes,
        decode_cover_image, find_drop_target_pad, is_image_file, macos_screen_to_window_local,
    };

    #[test]
    fn image_file_detection_is_case_insensitive_including_bmp_and_gif() {
        for ext in ["png", "PNG", "jpg", "JPEG", "webp", "WebP", "bmp", "BMP", "gif", "GIF"] {
            assert!(is_image_file(Path::new(&format!("cover.{ext}"))));
        }
        assert!(!is_image_file(Path::new("sound.wav")));
        assert!(!is_image_file(Path::new("no_ext")));
    }

    #[test]
    fn decodes_bmp_thumbnail_image() {
        let temp_bmp =
            std::env::temp_dir().join(format!("wawefx_test_cover_{}.bmp", uuid::Uuid::new_v4()));
        let img = RgbaImage::from_pixel(512, 512, Rgba([64, 180, 240, 255]));
        img.save(&temp_bmp).expect("save temp bmp");
        let decoded = decode_cover_image(&temp_bmp);
        let _ = fs::remove_file(&temp_bmp);
        let DecodedCover::Static(color_img) = decoded.expect("bmp image should decode") else {
            panic!("bmp should decode as static cover");
        };
        assert_eq!(color_img.size, [256, 256]);
        assert_eq!(
            color_img.pixels[0],
            eframe::egui::Color32::from_rgba_unmultiplied(64, 180, 240, 255)
        );
    }

    #[test]
    fn decodes_thumbnail_from_raw_image_bytes() {
        let img = RgbaImage::from_pixel(512, 512, Rgba([220, 90, 40, 255]));
        let mut png_bytes = Vec::new();
        PngEncoder::new(&mut png_bytes)
            .write_image(img.as_raw(), 512, 512, ExtendedColorType::Rgba8)
            .expect("encode png bytes");
        let DecodedCover::Static(decoded) =
            decode_cover_bytes(&png_bytes).expect("bytes should decode")
        else {
            panic!("png should decode as static cover");
        };
        assert_eq!(decoded.size, [256, 256]);
        assert_eq!(
            decoded.pixels[0],
            eframe::egui::Color32::from_rgba_unmultiplied(220, 90, 40, 255)
        );
        assert!(decode_cover_bytes(b"invalid image data").is_none());
    }

    #[test]
    fn decodes_animated_gif_frames_downscales_clamps_delays_and_computes_loop_index() {
        let mut gif_bytes = Vec::new();
        {
            let mut encoder = GifEncoder::new(&mut gif_bytes);
            let f1 = Frame::from_parts(
                RgbaImage::from_pixel(400, 300, Rgba([255, 0, 0, 255])),
                0,
                0,
                Delay::from_numer_denom_ms(0, 1),
            );
            let f2 = Frame::from_parts(
                RgbaImage::from_pixel(400, 300, Rgba([0, 255, 0, 255])),
                0,
                0,
                Delay::from_numer_denom_ms(10, 1),
            );
            let f3 = Frame::from_parts(
                RgbaImage::from_pixel(400, 300, Rgba([0, 0, 255, 255])),
                0,
                0,
                Delay::from_numer_denom_ms(90, 1),
            );
            encoder.encode_frames([f1, f2, f3]).expect("encode 3-frame gif");
        }

        let DecodedCover::Animated {
            frames,
            total_duration,
        } = decode_cover_bytes(&gif_bytes).expect("gif should decode")
        else {
            panic!("multi-frame gif must decode as animated");
        };

        assert_eq!(frames.len(), 3);
        assert_eq!(frames[0].image.size, [256, 192]);
        assert_eq!(frames[1].image.size, [256, 192]);
        assert_eq!(frames[2].image.size, [256, 192]);
        assert_eq!(frames[0].delay, Duration::from_millis(50));
        assert_eq!(frames[1].delay, Duration::from_millis(50));
        assert_eq!(frames[2].delay, Duration::from_millis(90));
        assert_eq!(total_duration, Duration::from_millis(190));

        assert_eq!(
            active_gif_frame_at(&frames, |f| f.delay, total_duration, 0.010),
            (0, Duration::from_millis(40))
        );
        assert_eq!(
            active_gif_frame_at(&frames, |f| f.delay, total_duration, 0.060),
            (1, Duration::from_millis(40))
        );
        assert_eq!(
            active_gif_frame_at(&frames, |f| f.delay, total_duration, 0.120),
            (2, Duration::from_millis(70))
        );
        // Loop wraps cleanly past total_duration (0.200 % 0.190 == 0.010)
        let (wrapped_idx, wrapped_rem) =
            active_gif_frame_at(&frames, |f| f.delay, total_duration, 0.200);
        assert_eq!(wrapped_idx, 0);
        assert!((wrapped_rem.as_secs_f64() - 0.040).abs() < 0.002);
    }

    #[test]
    fn find_drop_target_pad_handles_exact_tolerance_outside_and_fallback() {
        let rects = vec![
            (
                "pad-1".to_string(),
                eframe::egui::Rect::from_min_max(
                    eframe::egui::pos2(10.0, 10.0),
                    eframe::egui::pos2(110.0, 140.0),
                ),
            ),
            (
                "pad-2".to_string(),
                eframe::egui::Rect::from_min_max(
                    eframe::egui::pos2(124.0, 10.0),
                    eframe::egui::pos2(224.0, 140.0),
                ),
            ),
        ];

        assert_eq!(
            find_drop_target_pad(Some(eframe::egui::pos2(50.0, 50.0)), &rects, None).as_deref(),
            Some("pad-1")
        );
        // 5 px outside pad-2's left edge matches via 6 px tolerance
        assert_eq!(
            find_drop_target_pad(Some(eframe::egui::pos2(119.0, 50.0)), &rects, None).as_deref(),
            Some("pad-2")
        );
        // Far outside any card returns None rather than falling back wrongly
        assert_eq!(
            find_drop_target_pad(
                Some(eframe::egui::pos2(400.0, 400.0)),
                &rects,
                Some("pad-1")
            ),
            None
        );
        // When OS gives no pointer coordinates on drop, uses the last hovered visible pad
        assert_eq!(
            find_drop_target_pad(None, &rects, Some("pad-2")).as_deref(),
            Some("pad-2")
        );
        assert_eq!(
            find_drop_target_pad(None, &rects, Some("scrolled-off-pad")),
            None
        );
    }

    #[test]
    fn macos_screen_to_window_local_handles_logical_retina_and_out_of_bounds() {
        let inner_rect = eframe::egui::Rect::from_min_size(
            eframe::egui::pos2(200.0, 120.0),
            eframe::egui::vec2(800.0, 600.0),
        );
        let screen_rect = eframe::egui::Rect::from_min_size(
            eframe::egui::pos2(0.0, 0.0),
            eframe::egui::vec2(800.0, 600.0),
        );
        let pad_rect = eframe::egui::Rect::from_min_max(
            eframe::egui::pos2(124.0, 100.0),
            eframe::egui::pos2(224.0, 230.0),
        );
        let rects = vec![("pad-2".to_string(), pad_rect)];

        // Standard CoreGraphics Quartz global points -> exact window-local coordinate hitting pad-2
        let local = macos_screen_to_window_local((360.0, 270.0), inner_rect, screen_rect, 2.0)
            .expect("logical cursor should map inside window");
        assert_eq!(local, eframe::egui::pos2(160.0, 150.0));
        assert_eq!(
            find_drop_target_pad(Some(local), &rects, None).as_deref(),
            Some("pad-2")
        );

        // Edge within 6 px tolerance inside window bounds
        assert_eq!(
            macos_screen_to_window_local((196.0, 120.0), inner_rect, screen_rect, 1.0),
            Some(eframe::egui::pos2(-4.0, 0.0))
        );

        // Physical pixel fallback when a Retina physical cursor exceeds logical bounds
        let phys_local =
            macos_screen_to_window_local((1120.0, 1080.0), inner_rect, screen_rect, 2.0)
                .expect("retina physical cursor should fall back to window-local");
        assert_eq!(phys_local, eframe::egui::pos2(360.0, 420.0));

        // Cursor far outside the window rejects instead of returning a bogus coordinate
        assert_eq!(
            macos_screen_to_window_local((2500.0, 1600.0), inner_rect, screen_rect, 2.0),
            None
        );
    }

    fn rounded_rect_coverage(px: u32, py: u32, size: u32, radius: f32) -> f32 {
        let half = size as f32 * 0.5;
        let dx = (px as f32 + 0.5 - half).abs() - (half - radius);
        let dy = (py as f32 + 0.5 - half).abs() - (half - radius);
        let dist = dx.max(0.0).hypot(dy.max(0.0)) + dx.max(dy).min(0.0) - radius;
        (0.5 - dist / 1.2).clamp(0.0, 1.0)
    }

    fn write_rgba8_png(path: &Path, rgba: &RgbaImage) {
        let mut out = Vec::new();
        PngEncoder::new(&mut out)
            .write_image(rgba.as_raw(), rgba.width(), rgba.height(), ExtendedColorType::Rgba8)
            .expect("encode Rgba8 PNG");
        fs::write(path, &out).expect("write PNG file");
    }

    #[test]
    fn decodes_embedded_logo_and_platform_icon_assets_exist() {
        let icon = build_window_icon();
        assert_eq!(icon.width, 256);
        assert_eq!(icon.height, 256);
        assert_eq!(icon.rgba.len(), 256 * 256 * 4);
        assert_eq!(&icon.rgba[0..4], &[0, 0, 0, 0]);
        let center_off = (128 * 256 + 128) * 4;
        assert_eq!(icon.rgba[center_off + 3], 255);
        assert!(LOGO_PNG_BYTES.starts_with(b"\x89PNG\r\n\x1a\n"));

        let logo_img = image::load_from_memory(LOGO_PNG_BYTES).expect("decode logo.png");
        assert_eq!(logo_img.color(), image::ColorType::Rgba8);
        let logo_rgba = logo_img.to_rgba8();
        assert_eq!(logo_rgba.get_pixel(0, 0).0[3], 0);
        assert_eq!(
            logo_rgba
                .get_pixel(logo_rgba.width() / 2, logo_rgba.height() / 2)
                .0[3],
            255
        );

        assert!(Path::new("assets/icon.ico").is_file());
        assert!(Path::new("assets/icon.icns").is_file());

        let ico_bytes = fs::read("assets/icon.ico").expect("read assets/icon.ico");
        let ico_dec = IcoDecoder::new(Cursor::new(&ico_bytes)).expect("decode assets/icon.ico");
        let (iw, ih) = ico_dec.dimensions();
        let mut ico_buf = vec![0u8; ico_dec.total_bytes() as usize];
        let color_type = ico_dec.color_type();
        ico_dec.read_image(&mut ico_buf).expect("read ICO pixels");
        assert_eq!(color_type, image::ColorType::Rgba8);
        assert_eq!(ico_buf[3], 0, "ICO top-left corner must be transparent");
        let ico_center = (((ih / 2) * iw + (iw / 2)) * 4) as usize;
        assert_eq!(ico_buf[ico_center + 3], 255);
    }

    #[test]
    #[ignore]
    fn regenerate_rounded_icons_and_assets() {
        let raw = fs::read("assets/logo.png").expect("read assets/logo.png");
        let orig = image::load_from_memory(&raw).expect("decode assets/logo.png").to_rgba8();

        // Crop existing transparent outer padding idempotently so re-running never shrinks further
        let (mut min_x, mut min_y, mut max_x, mut max_y) = (orig.width(), orig.height(), 0u32, 0u32);
        for (x, y, p) in orig.enumerate_pixels() {
            if p.0[3] > 8 {
                min_x = min_x.min(x);
                min_y = min_y.min(y);
                max_x = max_x.max(x);
                max_y = max_y.max(y);
            }
        }
        let crop_w = (max_x - min_x + 1).max(1);
        let crop_h = (max_y - min_y + 1).max(1);
        let cropped = image::imageops::crop_imm(&orig, min_x, min_y, crop_w, crop_h).to_image();

        let canvas_size: u32 = 1024;
        let pad: u32 = 82; // ~8% transparent outer padding for macOS Dock & Windows 11 proportions
        let inner_size = canvas_size - pad * 2; // 860x860 rounded square
        let radius = inner_size as f32 * 0.22;

        let inner_rgba = DynamicImage::ImageRgba8(cropped)
            .resize_exact(inner_size, inner_size, FilterType::Lanczos3)
            .to_rgba8();

        let mut canvas = RgbaImage::from_pixel(canvas_size, canvas_size, Rgba([0, 0, 0, 0]));
        for y in 0..inner_size {
            for x in 0..inner_size {
                let cov = rounded_rect_coverage(x, y, inner_size, radius);
                if cov <= 0.0 {
                    continue;
                }
                let src = inner_rgba.get_pixel(x, y).0;
                let alpha = ((src[3] as f32) * cov).round().clamp(0.0, 255.0) as u8;
                if alpha > 0 {
                    canvas.put_pixel(pad + x, pad + y, Rgba([src[0], src[1], src[2], alpha]));
                }
            }
        }

        write_rgba8_png(Path::new("assets/logo.png"), &canvas);

        // Regenerate multi-resolution 32-bit RGBA assets/icon.ico via image's IcoEncoder
        let rounded_dyn = DynamicImage::ImageRgba8(canvas);
        let ico_sizes: &[u32] = &[16, 24, 32, 48, 64, 128, 256];
        let mut frames: Vec<IcoFrame<'static>> = Vec::with_capacity(ico_sizes.len());
        for &size in ico_sizes {
            let resized = rounded_dyn
                .resize_exact(size, size, FilterType::Lanczos3)
                .to_rgba8();
            let frame = IcoFrame::as_png(resized.as_raw(), size, size, ExtendedColorType::Rgba8)
                .expect("encode RGBA ICO frame");
            frames.push(frame);
        }
        let mut ico_bytes = Vec::new();
        IcoEncoder::new(&mut ico_bytes)
            .encode_images(&frames)
            .expect("encode multi-size ICO");
        fs::write("assets/icon.ico", &ico_bytes).expect("write assets/icon.ico");

        // Regenerate Apple assets/icon.icns with full 32-bit RGBA PNG chunks
        let icns_specs: &[(&[u8; 4], u32)] = &[
            (b"icp4", 16),
            (b"icp5", 32),
            (b"icp6", 64),
            (b"ic07", 128),
            (b"ic08", 256),
            (b"ic09", 512),
            (b"ic10", 1024),
        ];
        let mut chunks: Vec<(&[u8; 4], Vec<u8>)> = Vec::with_capacity(icns_specs.len());
        let mut total_len: u32 = 8;
        for &(tag, size) in icns_specs {
            let resized = rounded_dyn
                .resize_exact(size, size, FilterType::Lanczos3)
                .to_rgba8();
            let mut png_buf = Vec::new();
            PngEncoder::new(&mut png_buf)
                .write_image(resized.as_raw(), size, size, ExtendedColorType::Rgba8)
                .expect("encode RGBA ICNS chunk");
            total_len += 8 + png_buf.len() as u32;
            chunks.push((tag, png_buf));
        }
        let mut icns = Vec::with_capacity(total_len as usize);
        icns.extend_from_slice(b"icns");
        icns.extend_from_slice(&total_len.to_be_bytes());
        for (tag, png_buf) in chunks {
            icns.extend_from_slice(tag);
            icns.extend_from_slice(&((8 + png_buf.len()) as u32).to_be_bytes());
            icns.extend_from_slice(&png_buf);
        }
        fs::write("assets/icon.icns", &icns).expect("write assets/icon.icns");
    }

    #[test]
    #[ignore]
    fn generate_macos_iconset_files() {
        let img = image::load_from_memory(LOGO_PNG_BYTES).expect("decode embedded logo.png");
        let iconset_dir = Path::new("AppIcon.iconset");
        let _ = fs::remove_dir_all(iconset_dir);
        fs::create_dir_all(iconset_dir).expect("create AppIcon.iconset");

        let specs: &[(&str, u32)] = &[
            ("icon_16x16.png", 16),
            ("icon_16x16@2x.png", 32),
            ("icon_32x32.png", 32),
            ("icon_32x32@2x.png", 64),
            ("icon_128x128.png", 128),
            ("icon_128x128@2x.png", 256),
            ("icon_256x256.png", 256),
            ("icon_256x256@2x.png", 512),
            ("icon_512x512.png", 512),
            ("icon_512x512@2x.png", 1024),
        ];

        for &(filename, size) in specs {
            let resized = img.resize_exact(size, size, FilterType::Lanczos3).to_rgba8();
            write_rgba8_png(&iconset_dir.join(filename), &resized);
        }
    }

    #[test]
    fn duplicate_sound_clones_after_original_without_shortcut() {
        use std::path::PathBuf;

        use super::duplicate_sound_in_config;
        use crate::config::{AppConfig, SoundItem};

        let mut cfg = AppConfig::default();
        cfg.sounds = vec![
            SoundItem {
                id: "orig-1".to_string(),
                title: "Airhorn".to_string(),
                audio_path: PathBuf::from("sounds/airhorn.mp3"),
                image_path: Some(PathBuf::from("covers/airhorn.gif")),
                duration_secs: 2.5,
                volume_trim: 1.25,
                trim_start: 0.1,
                trim_end: 0.85,
                shortcut: Some("Ctrl+F1".to_string()),
                bpm: Some(124.0),
                beat_offset_secs: Some(0.13),
                grid_source: Default::default(),
                hot_cues: [None; 4],
            },
            SoundItem {
                id: "other-2".to_string(),
                title: "Drum".to_string(),
                audio_path: PathBuf::from("sounds/drum.wav"),
                image_path: None,
                duration_secs: 1.0,
                volume_trim: 1.0,
                trim_start: 0.0,
                trim_end: 1.0,
                shortcut: None,
                bpm: None,
                beat_offset_secs: None,
                grid_source: Default::default(),
                hot_cues: [None; 4],
            },
        ];

        assert!(duplicate_sound_in_config(&mut cfg, "orig-1"));
        assert!(!duplicate_sound_in_config(&mut cfg, "missing-id"));
        assert_eq!(cfg.sounds.len(), 3);

        let dup = &cfg.sounds[1];
        assert_ne!(dup.id, "orig-1");
        assert_eq!(dup.title, "Airhorn (Copy)");
        assert_eq!(dup.shortcut, None);
        assert_eq!(dup.audio_path, PathBuf::from("sounds/airhorn.mp3"));
        assert_eq!(dup.image_path, Some(PathBuf::from("covers/airhorn.gif")));
        assert_eq!(dup.duration_secs, 2.5);
        assert_eq!(dup.volume_trim, 1.25);
        assert_eq!(dup.trim_start, 0.1);
        assert_eq!(dup.trim_end, 0.85);
        assert_eq!(cfg.selected_sound_id.as_deref(), Some(dup.id.as_str()));
        assert_eq!(cfg.sounds[2].id, "other-2");
    }

    fn bpm_test_track() -> crate::config::SoundItem {
        let dir = std::env::temp_dir().join(format!("wawefx_bpm_race_{}", uuid::Uuid::new_v4()));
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
        crate::config::SoundItem::new("Track", wav_path, None, 1.0)
    }

    #[test]
    fn legacy_bpm_gains_a_grid_and_explicit_reanalysis_updates_both_decks() {
        use super::{BpmAnalysisResult, apply_bpm_analysis_result_to_state};
        use crate::audio::{AudioEngine, DeckId, bpm::BeatGrid};
        use crate::config::AppConfig;

        let mut cfg = AppConfig::default();
        let mut item = bpm_test_track();
        item.bpm = Some(90.0);
        cfg.sounds.push(item.clone());
        let audio = AudioEngine::new(&cfg.audio);
        let (a, b) = (DeckId::A, DeckId::B);
        for id in [a, b] {
            audio.load_deck_track(id, &item).unwrap();
            assert!(audio.deck_snapshot(id).bpm_analyzing);
        }
        let detected = BeatGrid::new(179.873, 0.125).unwrap();
        for force in [false, true] {
            audio.deck_set_bpm_analyzing(a, true);
            let result = BpmAnalysisResult {
                deck: a,
                sound_id: item.id.clone(),
                path: item.audio_path.clone(),
                previous: (cfg.sounds[0].bpm, cfg.sounds[0].beat_offset_secs),
                grid: Some(detected),
                force,
            };
            assert_eq!(
                apply_bpm_analysis_result_to_state(&mut cfg, &audio, result),
                (true, true)
            );
            let expected = if force { detected.bpm } else { 90.0 };
            assert_eq!(cfg.sounds[0].bpm, Some(expected));
            for id in [a, b] {
                let snap = audio.deck_snapshot(id);
                assert_eq!(snap.base_bpm, Some(expected));
                assert_eq!(snap.beat_offset_secs, detected.offset_secs);
                assert!(!snap.bpm_analyzing);
            }
        }
        audio.load_deck_track(b, &cfg.sounds[0]).unwrap();
        assert_eq!(audio.deck_snapshot(b).grid(), Some(detected));
        assert!(!audio.deck_snapshot(b).bpm_analyzing);
        let _ = std::fs::remove_dir_all(item.audio_path.parent().unwrap());
    }

    #[test]
    fn old_half_time_grid_is_corrected_once_and_manual_edits_are_kept() {
        use super::{BpmAnalysisResult, apply_bpm_analysis_result_to_state};
        use crate::audio::{AudioEngine, DeckId, bpm::BeatGrid};
        use crate::config::AppConfig;

        let mut cfg = AppConfig::default();
        let mut item = bpm_test_track();
        item.bpm = Some(86.1);
        item.beat_offset_secs = Some(0.367);
        cfg.sounds.push(item.clone());
        let audio = AudioEngine::new(&cfg.audio);
        let deck = DeckId::A;
        audio.load_deck_track(deck, &item).unwrap();
        assert!(audio.deck_snapshot(deck).bpm_analyzing);
        let grid = BeatGrid::new(174.25, 0.175).unwrap().with_downbeat(Some(2));
        let result = BpmAnalysisResult {
            deck,
            sound_id: item.id.clone(),
            path: item.audio_path.clone(),
            previous: (item.bpm, item.beat_offset_secs),
            grid: Some(grid),
            force: false,
        };
        assert_eq!(
            apply_bpm_analysis_result_to_state(&mut cfg, &audio, result),
            (true, true)
        );
        assert_eq!(audio.deck_snapshot(deck).grid(), Some(grid));
        audio.load_deck_track(deck, &cfg.sounds[0]).unwrap();
        assert_eq!(audio.deck_snapshot(deck).grid(), Some(grid));
        assert!(!audio.deck_snapshot(deck).bpm_analyzing);
        let half = grid.retime(grid.bpm * 0.5, 1.0).unwrap();
        cfg.sounds[0].save_beat_grid(half, true);
        audio.load_deck_track(deck, &cfg.sounds[0]).unwrap();
        assert_eq!(audio.deck_snapshot(deck).base_bpm, Some(half.bpm));
        assert!(!audio.deck_snapshot(deck).bpm_analyzing);
        let _ = std::fs::remove_dir_all(item.audio_path.parent().unwrap());
    }

    #[test]
    fn manual_bpm_is_not_overwritten_by_late_auto_analysis() {
        use super::{BpmAnalysisResult, apply_bpm_analysis_result_to_state};
        use crate::audio::{AudioEngine, DeckId};
        use crate::config::AppConfig;

        let mut cfg = AppConfig::default();
        let item = bpm_test_track();
        let id = item.id.clone();
        let dir = item.audio_path.parent().unwrap();
        cfg.sounds.push(item.clone());
        let audio = AudioEngine::new(&cfg.audio);
        audio.load_deck_track(DeckId::A, &item).unwrap();
        assert!(audio.deck_snapshot(DeckId::A).bpm_analyzing);

        // User manually taps 135.0 BPM while background analysis is still running.
        audio.deck_set_base_bpm(DeckId::A, Some(135.0));
        cfg.sounds[0].bpm = Some(135.0);

        // Late auto-analysis finishes with 92.4 BPM -> must NOT overwrite 135.0.
        let (cfg_dirty, sync_dirty) = apply_bpm_analysis_result_to_state(
            &mut cfg,
            &audio,
            BpmAnalysisResult {
                deck: DeckId::A,
                sound_id: id,
                path: item.audio_path.clone(),
                previous: (None, None),
                grid: crate::audio::bpm::BeatGrid::new(92.4, 0.0),
                force: false,
            },
        );
        assert!(!cfg_dirty);
        assert!(sync_dirty);
        assert_eq!(cfg.sounds[0].bpm, Some(135.0));
        let snap = audio.deck_snapshot(DeckId::A);
        assert_eq!(snap.base_bpm, Some(135.0));
        assert!(!snap.bpm_analyzing);

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn failed_cover_import_preserves_existing_image_without_cleanup() {
        use std::path::PathBuf;

        use super::resolve_edited_image_path;

        let existing = Some(PathBuf::from("covers/old.png"));

        // Import failed -> preserve existing cover and do not remove it.
        let (next, removed) = resolve_edited_image_path(&existing, None);
        assert_eq!(next, existing);
        assert_eq!(removed, None);

        // User explicitly cleared cover -> clear image and clean up old file.
        let (next, removed) = resolve_edited_image_path(&existing, Some(None));
        assert_eq!(next, None);
        assert_eq!(removed, existing);

        // New cover imported -> replace image and clean up old file.
        let new_img = Some(PathBuf::from("covers/new.png"));
        let (next, removed) = resolve_edited_image_path(&existing, Some(new_img.clone()));
        assert_eq!(next, new_img);
        assert_eq!(removed, existing);
    }

    #[test]
    fn thumbnail_loader_records_failed_decode_and_drops_stale_invalidated_results() {
        use std::path::PathBuf;
        use std::sync::mpsc;

        use super::{DecodedCover, DecodedThumbnail, ThumbnailLoader};
        use eframe::egui;

        let ctx = egui::Context::default();
        let (req_tx, _req_rx) = mpsc::channel();
        let (res_tx, res_rx) = mpsc::channel();
        let mut loader = ThumbnailLoader {
            req_tx,
            res_rx,
            textures: std::collections::HashMap::new(),
            pending: std::collections::HashSet::new(),
            failed: std::collections::HashSet::new(),
            generation: 0,
        };

        // 1. Failed decode moves key from `pending` to `failed` instead of leaking in `pending`.
        let bad_path = PathBuf::from("covers/corrupt.png");
        loader.pending.insert(("pad-bad".to_string(), bad_path.clone()));
        res_tx
            .send(DecodedThumbnail {
                sound_id: "pad-bad".to_string(),
                path: bad_path.clone(),
                cover: None,
            })
            .unwrap();
        loader.poll(&ctx);
        assert!(!loader.pending.contains(&("pad-bad".to_string(), bad_path.clone())));
        assert!(loader.failed.contains(&("pad-bad".to_string(), bad_path)));
        assert!(!loader.textures.contains_key("pad-bad"));

        // 2. Stale result for an invalidated sound is ignored without uploading textures.
        let stale_path = PathBuf::from("covers/old.png");
        loader
            .pending
            .insert(("pad-stale".to_string(), stale_path.clone()));
        loader.invalidate("pad-stale");
        res_tx
            .send(DecodedThumbnail {
                sound_id: "pad-stale".to_string(),
                path: stale_path,
                cover: Some(DecodedCover::Static(egui::ColorImage::new(
                    [4, 4],
                    egui::Color32::RED,
                ))),
            })
            .unwrap();
        loader.poll(&ctx);
        assert!(!loader.textures.contains_key("pad-stale"));
        assert_eq!(loader.generation, 0);
    }

    #[test]
    fn release_midi_hold_for_target_clears_stuck_nudge_and_loop_roll_cleanly() {
        use super::release_midi_hold_for_target_state;
        use crate::audio::{
            AudioEngine, DECK_NUDGE_DOWN_MULTIPLIER, DECK_NUDGE_UP_MULTIPLIER, DeckId,
        };
        use crate::config::{AppConfig, MidiDeck, MidiTarget};

        let cfg = AppConfig::default();
        let audio = AudioEngine::new(&cfg.audio);
        let item = bpm_test_track();
        let dir = item.audio_path.parent().unwrap().to_path_buf();
        audio.load_deck_track(DeckId::A, &item).unwrap();

        let mut nudge_held = [[false; 2]; 2];
        let mut roll_held = [[false; 4]; 2];

        // Hold Nudge+ and verify releasing its target restores 1.0x.
        nudge_held[0][1] = true;
        audio.deck_set_nudge_multiplier(DeckId::A, DECK_NUDGE_UP_MULTIPLIER);
        assert!(release_midi_hold_for_target_state(
            &mut nudge_held,
            &mut roll_held,
            &audio,
            MidiTarget::DeckNudgeUp(MidiDeck::A),
        ));
        assert!(!nudge_held[0][1]);
        assert!((audio.deck_snapshot(DeckId::A).nudge_multiplier - 1.0).abs() < 1e-4);

        // If both Nudge- and Nudge+ are held, releasing Nudge+ falls back cleanly to Nudge-.
        nudge_held[0] = [true, true];
        assert!(release_midi_hold_for_target_state(
            &mut nudge_held,
            &mut roll_held,
            &audio,
            MidiTarget::DeckNudgeUp(MidiDeck::A),
        ));
        assert!(
            (audio.deck_snapshot(DeckId::A).nudge_multiplier - DECK_NUDGE_DOWN_MULTIPLIER).abs()
                < 1e-4
        );
        assert!(release_midi_hold_for_target_state(
            &mut nudge_held,
            &mut roll_held,
            &audio,
            MidiTarget::DeckNudgeDown(MidiDeck::A),
        ));
        assert!((audio.deck_snapshot(DeckId::A).nudge_multiplier - 1.0).abs() < 1e-4);

        // Hold two Loop Roll slots (0 = 1/4, 2 = 1); releasing slot 2 falls back to slot 0 (0.25),
        // then releasing slot 0 exits Loop Roll cleanly.
        roll_held[0][0] = true;
        roll_held[0][2] = true;
        audio.deck_set_loop_roll(DeckId::A, Some(1.0));
        assert!(release_midi_hold_for_target_state(
            &mut nudge_held,
            &mut roll_held,
            &audio,
            MidiTarget::DeckLoopRoll {
                deck: MidiDeck::A,
                slot: 2,
            },
        ));
        assert_eq!(audio.deck_snapshot(DeckId::A).loop_roll_beats, Some(0.25));
        assert!(release_midi_hold_for_target_state(
            &mut nudge_held,
            &mut roll_held,
            &audio,
            MidiTarget::DeckLoopRoll {
                deck: MidiDeck::A,
                slot: 0,
            },
        ));
        assert_eq!(audio.deck_snapshot(DeckId::A).loop_roll_beats, None);
        assert!(!release_midi_hold_for_target_state(
            &mut nudge_held,
            &mut roll_held,
            &audio,
            MidiTarget::DeckLoopRoll {
                deck: MidiDeck::A,
                slot: 0,
            },
        ));

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn bpm_analysis_missing_item_clears_analyzing_flag() {
        use super::{BpmAnalysisResult, apply_bpm_analysis_result_to_state};
        use crate::audio::{AudioEngine, DeckId};
        use crate::config::AppConfig;

        let mut cfg = AppConfig::default();
        let item = bpm_test_track();
        let dir = item.audio_path.parent().unwrap().to_path_buf();
        let audio = AudioEngine::new(&cfg.audio);
        audio.load_deck_track(DeckId::A, &item).unwrap();
        assert!(audio.deck_snapshot(DeckId::A).bpm_analyzing);

        // Track is no longer in config.sounds when analysis returns -> must clear bpm_analyzing.
        let (cfg_dirty, sync_dirty) = apply_bpm_analysis_result_to_state(
            &mut cfg,
            &audio,
            BpmAnalysisResult {
                deck: DeckId::A,
                sound_id: item.id.clone(),
                path: item.audio_path.clone(),
                previous: (None, None),
                grid: crate::audio::bpm::BeatGrid::new(128.0, 0.0),
                force: false,
            },
        );
        assert!(!cfg_dirty);
        assert!(sync_dirty);
        assert!(!audio.deck_snapshot(DeckId::A).bpm_analyzing);

        let _ = std::fs::remove_dir_all(dir);
    }
}
