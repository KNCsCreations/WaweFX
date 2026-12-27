use std::fs::File;
use std::io::BufReader;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, RwLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::Context;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, Sample, SampleFormat, SizedSample, Stream, StreamConfig};
use rodio::Source;

use crate::audio::dsp::{
    DeckDspChain, DeckDspParams, ECHO_DEFAULT_SECS, ECHO_MAX_SECS, EQ_MAX_DB, EQ_MIN_DB,
    FX_REVERB_MAX_DECAY, FX_REVERB_MIN_DECAY, FxEffectType, FxRoute, FxUnitId, FxUnitParams,
    StereoFxUnit, snap_echo_beats,
};
use crate::audio::bpm::BeatGrid;
use crate::audio::timestretch::SolaTimeStretcher;
use crate::audio::{
    ActiveSound, AudioBackend, AudioDeviceList, AudioEngineStatus, DECK_MAX_GAIN, DECK_MIN_GAIN,
    DECK_NUDGE_MAX_MULTIPLIER, DECK_NUDGE_MIN_MULTIPLIER, DeckId, DeckSnapshot, DecodedSoundBuffer,
    EqBand, crossfader_gains,
};
use crate::config::{
    AudioRoutingConfig, MAX_BPM_VALUE, MAX_PLAYBACK_SPEED, MAX_STREAM_VOLUME, MIN_BPM_VALUE,
    MIN_PLAYBACK_SPEED, MIN_STREAM_VOLUME, TARGET_CHANNELS, TARGET_SAMPLE_RATE,
};

/// Power-of-two capacity (stereo frames) for the lock-free physical microphone ring buffer.
const MIC_RING_CAPACITY_FRAMES: usize = 16_384;
const MIC_RING_MASK: usize = MIC_RING_CAPACITY_FRAMES - 1;

const MIC_PREBUFFER_MS: usize = 25;
const MIC_MAX_LATENCY_MS: usize = 80;
const MIC_TARGET_LATENCY_MS: usize = 25;

const LEADER_FALLBACK: u8 = 0;
const LEADER_HEADPHONES: u8 = 1;
const LEADER_VIRTUAL_MIC: u8 = 2;

/// Pre-allocated, lock-free single-producer single-consumer (SPSC) stereo ring buffer.
///
/// Stores stereo `(L, R)` `f32` samples bit-cast into `AtomicU32` slots so neither the
/// physical microphone input callback nor the virtual microphone output callback ever blocks
/// or allocates on the heap.
pub struct LockFreeStereoRingBuffer {
    slots: Box<[AtomicU32]>,
    write_idx: AtomicUsize,
    read_idx: AtomicUsize,
}

impl LockFreeStereoRingBuffer {
    pub fn new() -> Self {
        let total_floats = MIC_RING_CAPACITY_FRAMES * TARGET_CHANNELS as usize;
        let slots = (0..total_floats)
            .map(|_| AtomicU32::new(0.0f32.to_bits()))
            .collect::<Vec<_>>()
            .into_boxed_slice();
        Self {
            slots,
            write_idx: AtomicUsize::new(0),
            read_idx: AtomicUsize::new(0),
        }
    }

    /// Clears buffered samples from the control thread when reconfiguring audio streams.
    pub fn clear(&self) {
        let w = self.write_idx.load(Ordering::Acquire);
        self.read_idx.store(w, Ordering::Release);
    }

    /// Returns the number of stereo frames currently available to read.
    #[inline]
    pub fn len_frames(&self) -> usize {
        let w = self.write_idx.load(Ordering::Acquire);
        let r = self.read_idx.load(Ordering::Acquire);
        w.wrapping_sub(r)
    }

    /// Pushes one stereo frame into the ring buffer, overwriting nothing if full.
    #[inline]
    pub fn push_frame(&self, left: f32, right: f32) -> bool {
        let w = self.write_idx.load(Ordering::Relaxed);
        let r = self.read_idx.load(Ordering::Acquire);
        if w.wrapping_sub(r) >= MIC_RING_CAPACITY_FRAMES {
            return false;
        }
        let base = (w & MIC_RING_MASK) * 2;
        self.slots[base].store(left.to_bits(), Ordering::Relaxed);
        self.slots[base + 1].store(right.to_bits(), Ordering::Relaxed);
        self.write_idx.store(w.wrapping_add(1), Ordering::Release);
        true
    }

    /// Pops one stereo frame from the ring buffer, returning `None` when empty.
    #[inline]
    pub fn pop_frame(&self) -> Option<(f32, f32)> {
        let r = self.read_idx.load(Ordering::Relaxed);
        let w = self.write_idx.load(Ordering::Acquire);
        if r == w {
            return None;
        }
        let base = (r & MIC_RING_MASK) * 2;
        let left = f32::from_bits(self.slots[base].load(Ordering::Relaxed));
        let right = f32::from_bits(self.slots[base + 1].load(Ordering::Relaxed));
        self.read_idx.store(r.wrapping_add(1), Ordering::Release);
        Some((left, right))
    }

    /// Trims excess buffered frames on the consumer side to bound real-time mic passthrough latency.
    #[inline]
    pub fn trim_excess_latency(&self, mic_sample_rate: u32) {
        let rate = mic_sample_rate.max(8_000) as usize;
        let max_frames = ((rate * MIC_MAX_LATENCY_MS) / 1_000).min(MIC_RING_CAPACITY_FRAMES - 64);
        let target_frames = (rate * MIC_TARGET_LATENCY_MS) / 1_000;
        let r = self.read_idx.load(Ordering::Relaxed);
        let w = self.write_idx.load(Ordering::Acquire);
        let available = w.wrapping_sub(r);
        if available > max_frames {
            let skip = available - target_frames;
            self.read_idx.store(r.wrapping_add(skip), Ordering::Release);
        }
    }
}

impl Default for LockFreeStereoRingBuffer {
    fn default() -> Self {
        Self::new()
    }
}

/// Pushes native microphone input samples as exact stereo `(L, R)` frames into `ring`.
///
/// Mono inputs (`in_channels == 1`) duplicate each sample into both Left and Right channels
/// so one input sample produces exactly one stereo frame without halving playback speed.
#[inline]
pub fn push_mic_samples<T>(ring: &LockFreeStereoRingBuffer, data: &[T], in_channels: usize)
where
    T: SizedSample,
    f32: FromSample<T>,
{
    let ch = in_channels.max(1);
    for frame in data.chunks_exact(ch) {
        let (l, r) = if ch == 1 {
            let s = f32::from_sample(frame[0]);
            (s, s)
        } else {
            (f32::from_sample(frame[0]), f32::from_sample(frame[1]))
        };
        ring.push_frame(l, r);
    }
}

/// Lock-free fractional linear resampler for physical microphone passthrough (`1.0x` pitch).
///
/// Consumes stereo frames at the physical mic's native sample rate (`mic_rate`) and produces
/// stereo frames at the virtual mic output device's sample rate (`out_rate`), strictly isolated
/// from the soundboard Pitch/Speed slider.
pub struct MicPassthroughResampler {
    prev: (f32, f32),
    cur: (f32, f32),
    frac: f64,
    primed: bool,
}

impl Default for MicPassthroughResampler {
    fn default() -> Self {
        Self::new()
    }
}

impl MicPassthroughResampler {
    pub fn new() -> Self {
        Self {
            prev: (0.0, 0.0),
            cur: (0.0, 0.0),
            frac: 0.0,
            primed: false,
        }
    }

    pub fn reset(&mut self) {
        self.prev = (0.0, 0.0);
        self.cur = (0.0, 0.0);
        self.frac = 0.0;
        self.primed = false;
    }

    /// Prepares the resampler once per output callback buffer with initial pre-buffering.
    #[inline]
    pub fn begin_buffer(&mut self, ring: &LockFreeStereoRingBuffer, mic_rate: u32) {
        ring.trim_excess_latency(mic_rate);
        if !self.primed {
            let min_buffer = ((mic_rate.max(8_000) as usize * MIC_PREBUFFER_MS) / 1_000).max(2);
            if ring.len_frames() >= min_buffer
                && let Some(f0) = ring.pop_frame()
            {
                self.prev = f0;
                self.cur = f0;
                self.frac = 0.0;
                self.primed = true;
            }
        }
    }

    /// Produces one stereo `(L, R)` frame at `out_rate` from `ring` running at `mic_rate`.
    #[inline]
    pub fn next_stereo_frame(
        &mut self,
        ring: &LockFreeStereoRingBuffer,
        mic_rate: u32,
        out_rate: f64,
    ) -> (f32, f32) {
        if !self.primed {
            return (0.0, 0.0);
        }

        while self.frac >= 1.0 {
            if let Some(next_frame) = ring.pop_frame() {
                self.prev = self.cur;
                self.cur = next_frame;
                self.frac -= 1.0;
            } else {
                // Momentary underrun: hold/decay smoothly without dropping `primed`,
                // avoiding a repeated pre-buffer silence cycle across WASAPI packet boundaries.
                self.prev = (self.cur.0 * 0.95, self.cur.1 * 0.95);
                self.cur = self.prev;
                self.frac = 0.0;
                break;
            }
        }

        let t = self.frac as f32;
        let out_l = self.prev.0 + t * (self.cur.0 - self.prev.0);
        let out_r = self.prev.1 + t * (self.cur.1 - self.prev.1);

        let step = mic_rate.max(1) as f64 / out_rate.max(1.0);
        self.frac += step;
        (out_l, out_r)
    }
}

/// Decodes an audio file offline using `rodio::Decoder` and normalizes it to 48 kHz stereo `f32`.
pub fn decode_audio_file(path: &Path) -> anyhow::Result<DecodedSoundBuffer> {
    let file = File::open(path)
        .with_context(|| format!("failed to open audio file {}", path.display()))?;
    let mut src = rodio::Decoder::new(BufReader::new(file))
        .with_context(|| format!("failed to decode audio file {}", path.display()))?;
    let mut current_ch = src.channels().get() as usize;
    let mut current_sr = src.sample_rate().get();
    let mut segment: Vec<f32> = Vec::new();
    let mut remaining = src.current_span_len();
    let mut normalized_stereo_48k: Vec<f32> = Vec::new();

    while let Some(sample) = src.next() {
        segment.push(sample);
        if let Some(ref mut rem) = remaining {
            *rem = rem.saturating_sub(1);
            if *rem == 0 {
                let next_ch = src.channels().get() as usize;
                let next_sr = src.sample_rate().get();
                if next_ch != current_ch || next_sr != current_sr {
                    normalize_to_stereo_48k_into(
                        &segment,
                        current_ch,
                        current_sr,
                        &mut normalized_stereo_48k,
                    );
                    segment.clear();
                    current_ch = next_ch;
                    current_sr = next_sr;
                }
                remaining = src.current_span_len();
            }
        }
    }

    if !segment.is_empty() {
        normalize_to_stereo_48k_into(
            &segment,
            current_ch,
            current_sr,
            &mut normalized_stereo_48k,
        );
    }

    let frame_count = normalized_stereo_48k.len() / TARGET_CHANNELS as usize;
    let duration_secs = frame_count as f32 / TARGET_SAMPLE_RATE as f32;

    Ok(DecodedSoundBuffer {
        samples: Arc::new(normalized_stereo_48k),
        frame_count,
        duration_secs,
    })
}

/// Normalizes interleaved PCM samples from arbitrary channels/sample rate into 48 kHz stereo.
pub fn normalize_to_stereo_48k(
    raw_samples: &[f32],
    src_channels: usize,
    src_sample_rate: u32,
) -> Vec<f32> {
    let mut out = Vec::new();
    normalize_to_stereo_48k_into(raw_samples, src_channels, src_sample_rate, &mut out);
    out
}

fn normalize_to_stereo_48k_into(
    raw_samples: &[f32],
    src_channels: usize,
    src_sample_rate: u32,
    out: &mut Vec<f32>,
) {
    let channels = src_channels.max(1);
    let src_frames = raw_samples.len() / channels;
    if src_frames == 0 {
        return;
    }

    let sr = src_sample_rate.max(1);
    let mut stereo_src = Vec::with_capacity(src_frames * 2);
    for frame in raw_samples.chunks_exact(channels) {
        let (l, r) = match channels {
            1 => (frame[0], frame[0]),
            2 => (frame[0], frame[1]),
            n => {
                // Fold multi-channel layouts into balanced stereo without clipping.
                let mut left_acc = 0.0f32;
                let mut right_acc = 0.0f32;
                let mut left_n = 0usize;
                let mut right_n = 0usize;
                for (idx, &sample) in frame.iter().enumerate().take(n) {
                    if idx % 2 == 0 {
                        left_acc += sample;
                        left_n += 1;
                    } else {
                        right_acc += sample;
                        right_n += 1;
                    }
                }
                let l = if left_n > 0 {
                    left_acc / left_n as f32
                } else {
                    0.0
                };
                let r = if right_n > 0 {
                    right_acc / right_n as f32
                } else {
                    l
                };
                (l, r)
            }
        };
        stereo_src.push(l);
        stereo_src.push(r);
    }

    if sr == TARGET_SAMPLE_RATE {
        out.extend_from_slice(&stereo_src);
        return;
    }

    let ratio = sr as f64 / TARGET_SAMPLE_RATE as f64;
    let dst_frames = ((src_frames as f64 * TARGET_SAMPLE_RATE as f64) / sr as f64)
        .ceil()
        .max(1.0) as usize;
    out.reserve(dst_frames * 2);

    for i in 0..dst_frames {
        let pos = i as f64 * ratio;
        if let Some((l, r)) = sample_stereo_linear(&stereo_src, pos) {
            out.push(l);
            out.push(r);
        } else {
            break;
        }
    }
}

/// Default number of amplitude bars computed for the modal waveform trim visualizer.
pub const WAVEFORM_BAR_COUNT: usize = 120;

/// Downsamples interleaved stereo PCM (`L, R`) into `num_bars` normalized `0.0..=1.0` peak amplitudes.
pub fn compute_waveform_peaks(samples: &[f32], num_bars: usize) -> Vec<f32> {
    if num_bars == 0 {
        return Vec::new();
    }
    let total_frames = samples.len() / 2;
    if total_frames == 0 {
        return vec![0.0; num_bars];
    }

    let mut peaks = Vec::with_capacity(num_bars);
    let mut global_max = 0.0f32;

    for bar in 0..num_bars {
        let start_frame = (bar * total_frames) / num_bars;
        let mut end_frame = ((bar + 1) * total_frames) / num_bars;
        if end_frame <= start_frame {
            end_frame = (start_frame + 1).min(total_frames);
        }

        let mut bucket_peak = 0.0f32;
        for frame in start_frame..end_frame {
            let base = frame * 2;
            let amp = samples[base].abs().max(samples[base + 1].abs());
            if amp > bucket_peak {
                bucket_peak = amp;
            }
        }
        if bucket_peak > global_max {
            global_max = bucket_peak;
        }
        peaks.push(bucket_peak);
    }

    if global_max > 1e-6 {
        for peak in &mut peaks {
            *peak = (*peak / global_max).clamp(0.0, 1.0);
        }
    }
    peaks
}

/// Samples a normalized stereo `f32` buffer at fractional frame `frame_pos` clamped to `[0, end_frame)`.
#[inline]
pub fn sample_stereo_linear_bounded(
    samples: &[f32],
    frame_pos: f64,
    end_frame: usize,
) -> Option<(f32, f32)> {
    let clamped_end = end_frame.min(samples.len() / 2);
    if clamped_end == 0 || frame_pos < 0.0 || frame_pos >= clamped_end as f64 {
        return None;
    }

    let idx0 = frame_pos.floor() as usize;
    if idx0 >= clamped_end {
        return None;
    }
    let idx1 = (idx0 + 1).min(clamped_end - 1);
    let frac = (frame_pos - idx0 as f64) as f32;

    let base0 = idx0 * 2;
    let base1 = idx1 * 2;
    let l = samples[base0] + frac * (samples[base1] - samples[base0]);
    let r = samples[base0 + 1] + frac * (samples[base1 + 1] - samples[base0 + 1]);
    Some((l, r))
}

/// Samples a normalized stereo `f32` buffer at fractional frame `frame_pos` using linear interpolation.
#[inline]
pub fn sample_stereo_linear(samples: &[f32], frame_pos: f64) -> Option<(f32, f32)> {
    sample_stereo_linear_bounded(samples, frame_pos, samples.len() / 2)
}

#[inline]
fn soft_clip(x: f32) -> f32 {
    if x.abs() <= 0.9 {
        x
    } else {
        let sign = x.signum();
        let excess = x.abs() - 0.9;
        sign * (0.9 + 0.1 * (excess / 0.1).tanh())
    }
}

/// Duration (milliseconds) over which active audio playback pitch glides smoothly to a new target.
pub const PITCH_RAMP_MS: f64 = 50.0;
/// Duration (milliseconds) of the overlap crossfade on playback position jumps (~384 frames at 48 kHz).
pub const JUMP_XFADE_MS: f64 = 8.0;
/// Duration (milliseconds) of the linear gain ramp on Play / Pause / Stop (~240 frames at 48 kHz).
pub const TRANSPORT_RAMP_MS: f64 = 5.0;

#[derive(Debug, Clone, Copy)]
struct JumpCrossfade {
    active: bool,
    pos: usize,
    len: usize,
    old_cursor: f64,
    old_last_sample: (f32, f32),
    old_was_sola: bool,
}

impl JumpCrossfade {
    fn new(out_rate: f64) -> Self {
        let len = ((out_rate.max(1.0) * JUMP_XFADE_MS) / 1000.0)
            .round()
            .max(1.0) as usize;
        Self {
            active: false,
            pos: 0,
            len,
            old_cursor: 0.0,
            old_last_sample: (0.0, 0.0),
            old_was_sola: false,
        }
    }

    #[inline]
    fn reset(&mut self) {
        self.active = false;
        self.pos = 0;
        self.old_cursor = 0.0;
        self.old_last_sample = (0.0, 0.0);
        self.old_was_sola = false;
    }

    #[inline]
    fn arm(&mut self, from_cursor: f64, last_sample: (f32, f32), was_sola: bool) {
        self.active = true;
        self.pos = 0;
        self.old_cursor = from_cursor.max(0.0);
        self.old_last_sample = last_sample;
        self.old_was_sola = was_sola;
    }

    #[inline]
    fn blend(
        &mut self,
        samples: &[f32],
        total_frames: usize,
        old_step: f64,
        new_sample: (f32, f32),
    ) -> (f32, f32) {
        if !self.active {
            return new_sample;
        }
        // A stretched grain can be out of phase with PCM at the logical cursor.
        let old_sample = if self.old_was_sola {
            self.old_last_sample
        } else if let Some(s) = sample_stereo_linear_bounded(samples, self.old_cursor, total_frames)
        {
            self.old_last_sample = s;
            s
        } else {
            self.old_last_sample
        };
        self.old_cursor += old_step;

        let alpha = (self.pos as f32 / self.len.max(1) as f32).clamp(0.0, 1.0);
        let inv = 1.0 - alpha;
        let out = (
            old_sample.0 * inv + new_sample.0 * alpha,
            old_sample.1 * inv + new_sample.1 * alpha,
        );

        self.pos += 1;
        if self.pos >= self.len {
            self.active = false;
        }
        out
    }
}

/// Per-frame linear pitch/speed smoother to avoid instantaneous clicks or zipper noise
/// when playback speed changes rapidly via sliders or global pitch hotkeys.
#[derive(Debug, Clone)]
pub struct PitchSmoother {
    current: f64,
    target: f64,
    step_per_frame: f64,
    frames_remaining: usize,
    ramp_frames: usize,
}

impl PitchSmoother {
    pub fn new(initial_speed: f64, out_sample_rate: f64) -> Self {
        let clamped = initial_speed.clamp(MIN_PLAYBACK_SPEED as f64, MAX_PLAYBACK_SPEED as f64);
        let ramp_frames = ((out_sample_rate.max(1.0) * PITCH_RAMP_MS) / 1000.0)
            .round()
            .max(1.0) as usize;
        Self {
            current: clamped,
            target: clamped,
            step_per_frame: 0.0,
            frames_remaining: 0,
            ramp_frames,
        }
    }

    pub fn set_target(&mut self, next_target: f64) {
        let clamped = next_target.clamp(MIN_PLAYBACK_SPEED as f64, MAX_PLAYBACK_SPEED as f64);
        if (clamped - self.target).abs() <= 1e-6 {
            return;
        }
        self.target = clamped;
        if (clamped - self.current).abs() <= 1e-6 {
            self.current = clamped;
            self.step_per_frame = 0.0;
            self.frames_remaining = 0;
        } else {
            self.frames_remaining = self.ramp_frames;
            self.step_per_frame = (clamped - self.current) / self.ramp_frames as f64;
        }
    }

    pub fn snap_to(&mut self, speed: f64) {
        let clamped = speed.clamp(MIN_PLAYBACK_SPEED as f64, MAX_PLAYBACK_SPEED as f64);
        self.current = clamped;
        self.target = clamped;
        self.step_per_frame = 0.0;
        self.frames_remaining = 0;
    }

    #[inline]
    pub fn next_speed(&mut self) -> f64 {
        if self.frames_remaining > 0 {
            self.frames_remaining -= 1;
            if self.frames_remaining == 0 {
                self.current = self.target;
                self.step_per_frame = 0.0;
            } else {
                self.current += self.step_per_frame;
            }
        }
        self.current
    }

    #[inline]
    pub fn current(&self) -> f64 {
        self.current
    }
}

const SYNC_OFF: u8 = 2;

struct SharedMixerState {
    // At most one follower. The other deck is the tempo and phase master.
    sync_follower: AtomicU8,
    speed_bits: AtomicU32,
    mic_volume_bits: AtomicU32,
    headphones_volume_bits: AtomicU32,
    mic_enabled: AtomicBool,
    headphones_enabled: AtomicBool,
    mic_passthrough_enabled: AtomicBool,
    mic_sample_rate: AtomicU32,
    mic_in_frames_total: AtomicU64,
    vmic_out_frames_total: AtomicU64,
    measured_mic_in_fps: AtomicU32,
    measured_vmic_out_fps: AtomicU32,
    is_playing: AtomicBool,
    allow_overlap: AtomicBool,
    scrub_paused: AtomicBool,
    progress_bits: AtomicU32,
    active_frame_count: AtomicUsize,
    playback_pos_frames_bits: AtomicU64,
    next_instance_id: AtomicU64,
    stop_epoch: AtomicU64,
    play_epoch: AtomicU64,
    seek_epoch: AtomicU64,
    seek_target_frames_bits: AtomicU64,
    leader_stream: AtomicU8,
    stream_rebuild_count: AtomicU64,
    pending_tracks: Mutex<Vec<QueuedTrack>>,
    active_sound_id: RwLock<Option<String>>,
    crossfader_bits: AtomicU32,
    fx_units: [SharedFxUnitState; 2],
    decks: [SharedDeckState; 2],
    mic_ring: LockFreeStereoRingBuffer,
    status: RwLock<AudioEngineStatus>,
}

struct SharedFxUnitState {
    enabled: AtomicBool,
    effect: AtomicU8,
    route: AtomicU8,
    wet_bits: AtomicU32,
    decay_bits: AtomicU32,
    echo_beats_bits: AtomicU32,
}

impl SharedFxUnitState {
    fn new(unit: FxUnitId) -> Self {
        let def = FxUnitParams::default_for(unit);
        Self {
            enabled: AtomicBool::new(def.enabled),
            effect: AtomicU8::new(def.effect as u8),
            route: AtomicU8::new(def.route as u8),
            wet_bits: AtomicU32::new(def.wet.to_bits()),
            decay_bits: AtomicU32::new(def.decay.to_bits()),
            echo_beats_bits: AtomicU32::new(def.echo_beats.to_bits()),
        }
    }

    fn snapshot(&self) -> FxUnitParams {
        FxUnitParams {
            enabled: self.enabled.load(Ordering::Acquire),
            effect: FxEffectType::from_u8(self.effect.load(Ordering::Acquire)),
            route: FxRoute::from_u8(self.route.load(Ordering::Acquire)),
            wet: f32::from_bits(self.wet_bits.load(Ordering::Relaxed)).clamp(0.0, 1.0),
            decay: f32::from_bits(self.decay_bits.load(Ordering::Relaxed))
                .clamp(FX_REVERB_MIN_DECAY, FX_REVERB_MAX_DECAY),
            echo_beats: snap_echo_beats(f32::from_bits(
                self.echo_beats_bits.load(Ordering::Relaxed),
            )),
        }
    }
}

struct SharedDeckState {
    loaded_sound: RwLock<Option<ActiveSound>>,
    load_epoch: AtomicU64,
    load_seek_epoch: AtomicU64,
    seek_epoch: AtomicU64,
    seek_target_frame_bits: AtomicU64,
    pos_frames_bits: AtomicU64,
    cue_frame_bits: AtomicU64,
    total_frames: AtomicUsize,
    trim_start_frame: AtomicUsize,
    trim_end_frame: AtomicUsize,
    loop_start_frame: AtomicUsize,
    loop_end_frame: AtomicUsize,
    custom_loop_active: AtomicBool,
    loop_in_frame_bits: AtomicU64,
    custom_loop_beats_bits: AtomicU32,
    loop_epoch: AtomicU64,
    is_playing: AtomicBool,
    loop_enabled: AtomicBool,
    pitch_bits: AtomicU32,
    gain_bits: AtomicU32,
    peak_level_bits: AtomicU32,
    // Publish tempo and phase as one coherent update to both output streams.
    grid_bits: AtomicU64,
    bpm_analyzing: AtomicBool,
    nudge_multiplier_bits: AtomicU32,
    eq_high_bits: AtomicU32,
    eq_mid_bits: AtomicU32,
    eq_low_bits: AtomicU32,
    kill_high: AtomicBool,
    kill_mid: AtomicBool,
    kill_low: AtomicBool,
    filter_bits: AtomicU32,
    echo_out: AtomicBool,
    key_lock: AtomicBool,
    pfl_cue: AtomicBool,
    roll_beats_bits: AtomicU32,
    roll_anchor_frame_bits: AtomicU64,
    roll_epoch: AtomicU64,
}

impl SharedDeckState {
    fn new() -> Self {
        Self {
            loaded_sound: RwLock::new(None),
            load_epoch: AtomicU64::new(0),
            load_seek_epoch: AtomicU64::new(0),
            seek_epoch: AtomicU64::new(0),
            seek_target_frame_bits: AtomicU64::new(0.0f64.to_bits()),
            pos_frames_bits: AtomicU64::new(0.0f64.to_bits()),
            cue_frame_bits: AtomicU64::new(0.0f64.to_bits()),
            total_frames: AtomicUsize::new(0),
            trim_start_frame: AtomicUsize::new(0),
            trim_end_frame: AtomicUsize::new(0),
            loop_start_frame: AtomicUsize::new(0),
            loop_end_frame: AtomicUsize::new(0),
            custom_loop_active: AtomicBool::new(false),
            loop_in_frame_bits: AtomicU64::new(f64::NAN.to_bits()),
            custom_loop_beats_bits: AtomicU32::new(0.0f32.to_bits()),
            loop_epoch: AtomicU64::new(0),
            is_playing: AtomicBool::new(false),
            loop_enabled: AtomicBool::new(false),
            pitch_bits: AtomicU32::new(1.0f32.to_bits()),
            gain_bits: AtomicU32::new(1.0f32.to_bits()),
            peak_level_bits: AtomicU32::new(0.0f32.to_bits()),
            grid_bits: AtomicU64::new(0),
            bpm_analyzing: AtomicBool::new(false),
            nudge_multiplier_bits: AtomicU32::new(1.0f32.to_bits()),
            eq_high_bits: AtomicU32::new(0.0f32.to_bits()),
            eq_mid_bits: AtomicU32::new(0.0f32.to_bits()),
            eq_low_bits: AtomicU32::new(0.0f32.to_bits()),
            kill_high: AtomicBool::new(false),
            kill_mid: AtomicBool::new(false),
            kill_low: AtomicBool::new(false),
            filter_bits: AtomicU32::new(0.0f32.to_bits()),
            echo_out: AtomicBool::new(false),
            key_lock: AtomicBool::new(false),
            pfl_cue: AtomicBool::new(false),
            roll_beats_bits: AtomicU32::new(0.0f32.to_bits()),
            roll_anchor_frame_bits: AtomicU64::new(0.0f64.to_bits()),
            roll_epoch: AtomicU64::new(0),
        }
    }

    #[inline]
    fn pitch(&self) -> f32 {
        f32::from_bits(self.pitch_bits.load(Ordering::Relaxed))
            .clamp(MIN_PLAYBACK_SPEED, MAX_PLAYBACK_SPEED)
    }

    #[inline]
    fn gain(&self) -> f32 {
        f32::from_bits(self.gain_bits.load(Ordering::Relaxed))
            .clamp(DECK_MIN_GAIN, DECK_MAX_GAIN)
    }

    #[inline]
    fn base_bpm(&self) -> Option<f32> {
        self.grid().map(|g| g.bpm)
    }

    // Low 32 bits hold the exact f32 tempo. A phase is at most 2 s, so
    // 29 bits at 10 ns resolution leave 3 bits for an optional bar index.
    const PHASE_TICKS: f64 = 100_000_000.0;

    fn grid(&self) -> Option<BeatGrid> {
        let bits = self.grid_bits.load(Ordering::Acquire);
        let bpm = f32::from_bits(bits as u32);
        (MIN_BPM_VALUE..=MAX_BPM_VALUE)
            .contains(&bpm)
            .then_some(BeatGrid {
                bpm,
                offset_secs: ((bits >> 35) as f64 / Self::PHASE_TICKS) as f32,
                downbeat: (((bits >> 32) & 7) as u8).checked_sub(1),
            })
    }

    fn set_grid(&self, grid: Option<BeatGrid>) {
        let bits = grid.map_or(0, |g| {
            let ticks = (g.offset_secs as f64 * Self::PHASE_TICKS).round() as u64;
            let bar = g.downbeat.map_or(0, |i| u64::from(i) + 1);
            (ticks << 35) | (bar << 32) | u64::from(g.bpm.to_bits())
        });
        self.grid_bits.store(bits, Ordering::Release);
    }

    #[inline]
    fn nudge_multiplier(&self) -> f32 {
        let m = f32::from_bits(self.nudge_multiplier_bits.load(Ordering::Relaxed));
        if m.is_finite() && m > 0.0 {
            m.clamp(DECK_NUDGE_MIN_MULTIPLIER, DECK_NUDGE_MAX_MULTIPLIER)
        } else {
            1.0
        }
    }

    #[inline]
    fn effective_pitch(&self) -> f32 {
        self.pitch() * self.nudge_multiplier()
    }

    #[inline]
    fn loop_roll_beats(&self) -> Option<f32> {
        let b = f32::from_bits(self.roll_beats_bits.load(Ordering::Acquire));
        (b.is_finite() && b > 0.0).then_some(b)
    }

    #[inline]
    fn dsp_params(&self) -> DeckDspParams {
        let effective_bpm = self.base_bpm().map(|b| b * self.pitch());
        let echo_delay_secs = effective_bpm
            .map(|b| (0.75 * 60.0 / b).clamp(0.05, ECHO_MAX_SECS - 0.05))
            .unwrap_or(ECHO_DEFAULT_SECS);
        DeckDspParams {
            eq_high_db: f32::from_bits(self.eq_high_bits.load(Ordering::Relaxed))
                .clamp(EQ_MIN_DB, EQ_MAX_DB),
            eq_mid_db: f32::from_bits(self.eq_mid_bits.load(Ordering::Relaxed))
                .clamp(EQ_MIN_DB, EQ_MAX_DB),
            eq_low_db: f32::from_bits(self.eq_low_bits.load(Ordering::Relaxed))
                .clamp(EQ_MIN_DB, EQ_MAX_DB),
            kill_high: self.kill_high.load(Ordering::Relaxed),
            kill_mid: self.kill_mid.load(Ordering::Relaxed),
            kill_low: self.kill_low.load(Ordering::Relaxed),
            filter: f32::from_bits(self.filter_bits.load(Ordering::Relaxed)).clamp(-1.0, 1.0),
            echo_out: self.echo_out.load(Ordering::Acquire),
            echo_delay_secs,
        }
    }
}

struct StreamDeckState {
    local_load_epoch: u64,
    local_seek_epoch: u64,
    local_roll_epoch: u64,
    local_loop_epoch: u64,
    launch_wait_frames: f64,
    sound: Option<ActiveSound>,
    pos_frames: f64,
    slip_pos_frames: f64,
    roll_active: bool,
    roll_start_frame: usize,
    roll_end_frame: usize,
    roll_play_pos: f64,
    total_frames: usize,
    loop_start_frame: usize,
    loop_end_frame: usize,
    pitch_smoother: PitchSmoother,
    nudge_mult_current: f64,
    nudge_mult_target: f64,
    nudge_ramp_step: f64,
    dsp: DeckDspChain,
    sola: SolaTimeStretcher,
    was_sola: bool,
    reached_end: bool,
    xfade: JumpCrossfade,
    transport_gain: f32,
    transport_ramp_step: f32,
    was_playing: bool,
    fade_out_cursor: f64,
    fade_out_was_sola: bool,
    last_raw_sample: (f32, f32),
}

const MUSICAL_LOOP_BEATS: [f32; 9] = [0.25, 0.5, 1.0, 2.0, 4.0, 8.0, 16.0, 32.0, 64.0];
const MIN_UNQUANTIZED_LOOP_FRAMES: usize = (TARGET_SAMPLE_RATE as usize) / 20;

fn frames_per_beat(grid: BeatGrid) -> f64 {
    60.0 * TARGET_SAMPLE_RATE as f64 / grid.bpm as f64
}

fn snap_frame_to_beat(raw_frame: f64, grid: BeatGrid, total_frames: usize) -> f64 {
    if total_frames == 0 {
        return 0.0;
    }
    let fpb = frames_per_beat(grid);
    let offset = grid.offset_secs as f64 * TARGET_SAMPLE_RATE as f64;
    let max_frame = total_frames.saturating_sub(1) as f64;
    let k = ((raw_frame - offset) / fpb).round();
    let snapped = offset + k * fpb;
    if snapped < 0.0 {
        let mut s = snapped;
        while s < 0.0 && s + fpb <= max_frame {
            s += fpb;
        }
        s.clamp(0.0, max_frame)
    } else if snapped > max_frame {
        let mut s = snapped;
        while s > max_frame && s - fpb >= 0.0 {
            s -= fpb;
        }
        s.clamp(0.0, max_frame)
    } else {
        snapped
    }
}

fn nearest_musical_beats(raw_beats: f64) -> f32 {
    let clamped = raw_beats.clamp(0.25, 64.0);
    let log_raw = clamped.log2();
    *MUSICAL_LOOP_BEATS
        .iter()
        .min_by(|a, b| {
            let da = ((**a as f64).log2() - log_raw).abs();
            let db = ((**b as f64).log2() - log_raw).abs();
            da.total_cmp(&db)
        })
        .unwrap_or(&4.0)
}

fn quantize_loop_range(
    raw_start_frame: f64,
    raw_end_frame: f64,
    grid: Option<BeatGrid>,
    total_frames: usize,
) -> Option<(usize, usize, Option<f32>)> {
    if total_frames < 2 {
        return None;
    }
    let (a, b) = if raw_start_frame <= raw_end_frame {
        (raw_start_frame, raw_end_frame)
    } else {
        (raw_end_frame, raw_start_frame)
    };
    let max_frame = total_frames.saturating_sub(1) as f64;
    let a = a.clamp(0.0, max_frame);
    let b = b.clamp(0.0, total_frames as f64);

    if let Some(g) = grid {
        let fpb = frames_per_beat(g);
        let start_f = snap_frame_to_beat(a, g, total_frames);
        let raw_beats = (b - start_f).max(0.0) / fpb;
        let preferred = nearest_musical_beats(raw_beats);
        let start = (start_f.round() as usize).min(total_frames.saturating_sub(2));
        let remaining = total_frames - start;

        let chosen_beats = if ((preferred as f64) * fpb).round() as usize <= remaining {
            preferred
        } else {
            MUSICAL_LOOP_BEATS
                .iter()
                .rev()
                .copied()
                .find(|&cand| ((cand as f64) * fpb).round() as usize <= remaining)
                .unwrap_or(0.25)
        };
        let len = ((chosen_beats as f64) * fpb).round().max(1.0) as usize;
        if start + len <= total_frames {
            return Some((start, start + len, Some(chosen_beats)));
        }
        let end = total_frames.max(start + 1);
        return Some((start, end, None));
    }

    let min_len = MIN_UNQUANTIZED_LOOP_FRAMES.min(total_frames);
    let start = (a.round() as usize).min(total_frames.saturating_sub(min_len));
    let end = (b.round() as usize)
        .max(start + min_len)
        .min(total_frames);
    (end > start).then_some((start, end, None))
}

/// Beat-quantizes a custom loop range in seconds using the same rules as the audio engine.
pub(crate) fn quantize_loop_range_secs(
    start_secs: f32,
    end_secs: f32,
    grid: Option<BeatGrid>,
    duration_secs: f32,
) -> Option<(f32, f32, Option<f32>)> {
    if !start_secs.is_finite() || !end_secs.is_finite() || !duration_secs.is_finite() || duration_secs <= 0.0 {
        return None;
    }
    let sr = TARGET_SAMPLE_RATE as f64;
    let total = (duration_secs as f64 * sr).round() as usize;
    let (s, e, beats) = quantize_loop_range(start_secs as f64 * sr, end_secs as f64 * sr, grid, total)?;
    Some(((s as f64 / sr) as f32, (e as f64 / sr) as f32, beats))
}

fn beat_phase(grid: BeatGrid, cursor: f64) -> f64 {
    (cursor - grid.offset_secs as f64 * TARGET_SAMPLE_RATE as f64) / frames_per_beat(grid)
}

// Match the position in the bar only if both grids identified a reliable
// downbeat. For unknown meters and short loops stay on the nearest beat.
fn sync_phase(
    reference: BeatGrid,
    master_pos: f64,
    grid: BeatGrid,
    pos: f64,
    span: usize,
) -> (f64, f64) {
    let beats = beat_phase(reference, master_pos) - beat_phase(grid, pos);
    let period = frames_per_beat(grid);
    if let (Some(a), Some(b)) = (reference.downbeat, grid.downbeat)
        && span as f64 >= 4.0 * period
    {
        return ((beats - a as f64 + b as f64) * 0.25, 4.0 * period);
    }
    (beats, period)
}

/// Choose the closest in-range beat with the master's phase. Do not wrap a
/// non-integral trim loop to a different phase or seek outside a short sample.
fn aligned_frame(pos: f64, phase_delta: f64, period: f64, start: usize, end: usize) -> Option<f64> {
    let candidate = pos + (phase_delta - phase_delta.round()) * period;
    [candidate, candidate + period, candidate - period]
        .into_iter()
        .find(|&p| p >= start as f64 && p < end as f64)
}

/// Run against the two cursors from the SAME output callback. The UI, network
/// and other sound card all have different scheduling latencies.
fn sync_deck_pair(
    decks: &mut [StreamDeckState; 2],
    shared: &SharedMixerState,
    playing: [bool; 2],
    loops: [bool; 2],
    base_rate_step: f64,
) {
    for deck in decks.iter_mut() {
        deck.launch_wait_frames = 0.0;
    }
    let i = shared.sync_follower.load(Ordering::Acquire) as usize;
    if i >= 2 || !playing[0] || !playing[1] {
        return;
    }
    let (Some(grid), Some(reference)) = (shared.decks[i].grid(), shared.decks[1 - i].grid()) else {
        return;
    };
    let [a, b] = decks;
    let (follower, master) = if i == 0 { (a, b) } else { (b, a) };
    if follower.sound.is_none()
        || master.sound.is_none()
        || follower.reached_end
        || master.reached_end
    {
        return;
    }

    // Follow the exact same speed ramp (including a master nudge), avoiding
    // phase drift even while the operator moves the master's tempo fader.
    let ratio = reference.bpm as f64 / grid.bpm as f64;
    let mut ramp = master.pitch_smoother.clone();
    ramp.current *= ratio;
    ramp.target *= ratio;
    ramp.step_per_frame *= ratio;
    follower.pitch_smoother = ramp;
    if (shared.decks[i].nudge_multiplier() - 1.0).abs() > 1e-5 {
        // An intentional bend temporarily overrides the lock.
        return;
    }
    follower.nudge_mult_current = master.nudge_mult_current;
    follower.nudge_mult_target = master.nudge_mult_target;
    if follower.roll_active {
        return;
    }
    let master_pos = if master.roll_active {
        master.slip_pos_frames
    } else {
        master.pos_frames
    };
    let (start, end) = if loops[i] {
        (follower.loop_start_frame, follower.loop_end_frame)
    } else {
        (0, follower.total_frames)
    };
    if loops[i] && (end.saturating_sub(start) as f64) < frames_per_beat(grid) * 0.95 {
        // Sub-beat custom loops (1/4, 1/2 beat) keep tempo synced without phase-jumping out of the slice.
        return;
    }
    let (delta, period) = sync_phase(
        reference,
        master_pos,
        grid,
        follower.pos_frames,
        end.saturating_sub(start),
    );
    let error = (delta - delta.round()) * period;
    if error.abs() < 1.5 * base_rate_step {
        return;
    }

    if !follower.was_playing && follower.transport_gain == 0.0 {
        // Quantized launch. Wait for the matching master phase without eating
        // the first kick or changing a paused cue. Count down in source frames
        // so the launch can track a tempo bend even inside this callback.
        follower.launch_wait_frames = (-delta).rem_euclid(1.0) * period;
        return;
    }

    if let Some(target) = aligned_frame(follower.pos_frames, delta, period, start, end) {
        follower.trigger_jump_xfade(follower.pos_frames);
        follower.pos_frames = target;
        follower.slip_pos_frames = target;
        follower.sola.reset();
    }
}

fn sync_fallback_pair(shared: &SharedMixerState) {
    let i = shared.sync_follower.load(Ordering::Acquire) as usize;
    if i >= 2
        || !shared
            .decks
            .iter()
            .all(|d| d.is_playing.load(Ordering::Acquire))
    {
        return;
    }
    let (follower, master) = (&shared.decks[i], &shared.decks[1 - i]);
    let (Some(grid), Some(reference)) = (follower.grid(), master.grid()) else {
        return;
    };
    let pos = f64::from_bits(follower.pos_frames_bits.load(Ordering::Acquire));
    let master_pos = f64::from_bits(master.pos_frames_bits.load(Ordering::Acquire));
    let loop_on = follower.loop_enabled.load(Ordering::Acquire);
    let (start, end) = if loop_on {
        (
            follower.loop_start_frame.load(Ordering::Acquire),
            follower.loop_end_frame.load(Ordering::Acquire),
        )
    } else {
        (0, follower.total_frames.load(Ordering::Acquire))
    };
    if loop_on && (end.saturating_sub(start) as f64) < frames_per_beat(grid) * 0.95 {
        return;
    }
    let (delta, period) = sync_phase(reference, master_pos, grid, pos, end.saturating_sub(start));
    if let Some(target) = aligned_frame(pos, delta, period, start, end) {
        follower
            .pos_frames_bits
            .store(target.to_bits(), Ordering::Release);
    }
}

impl StreamDeckState {
    fn new(out_rate: f64) -> Self {
        let rate = out_rate.max(1.0);
        let nudge_frames = ((rate * JUMP_XFADE_MS) / 1000.0).round().max(1.0);
        let transport_frames = ((rate * TRANSPORT_RAMP_MS) / 1000.0).round().max(1.0);
        Self {
            local_load_epoch: 0,
            local_seek_epoch: 0,
            local_roll_epoch: 0,
            local_loop_epoch: 0,
            launch_wait_frames: 0.0,
            sound: None,
            pos_frames: 0.0,
            slip_pos_frames: 0.0,
            roll_active: false,
            roll_start_frame: 0,
            roll_end_frame: 0,
            roll_play_pos: 0.0,
            total_frames: 0,
            loop_start_frame: 0,
            loop_end_frame: 0,
            pitch_smoother: PitchSmoother::new(1.0, out_rate),
            nudge_mult_current: 1.0,
            nudge_mult_target: 1.0,
            nudge_ramp_step: 1.0 / nudge_frames,
            dsp: DeckDspChain::new(out_rate),
            sola: SolaTimeStretcher::new(),
            was_sola: false,
            reached_end: false,
            xfade: JumpCrossfade::new(out_rate),
            transport_gain: 0.0,
            transport_ramp_step: (1.0 / transport_frames) as f32,
            was_playing: false,
            fade_out_cursor: 0.0,
            fade_out_was_sola: false,
            last_raw_sample: (0.0, 0.0),
        }
    }

    #[inline]
    fn set_nudge_multiplier_target(&mut self, next: f64) {
        self.nudge_mult_target =
            next.clamp(DECK_NUDGE_MIN_MULTIPLIER as f64, DECK_NUDGE_MAX_MULTIPLIER as f64);
    }

    #[inline]
    fn snap_nudge_multiplier(&mut self, mult: f64) {
        let clamped =
            mult.clamp(DECK_NUDGE_MIN_MULTIPLIER as f64, DECK_NUDGE_MAX_MULTIPLIER as f64);
        self.nudge_mult_current = clamped;
        self.nudge_mult_target = clamped;
    }

    #[inline]
    fn next_nudge_multiplier(&mut self) -> f64 {
        let diff = self.nudge_mult_target - self.nudge_mult_current;
        if diff.abs() <= self.nudge_ramp_step {
            self.nudge_mult_current = self.nudge_mult_target;
        } else {
            self.nudge_mult_current += diff.signum() * self.nudge_ramp_step;
        }
        self.nudge_mult_current
    }

    #[inline]
    fn active_audible_cursor(&self) -> f64 {
        if self.roll_active {
            self.roll_play_pos
        } else {
            self.pos_frames
        }
    }

    #[inline]
    fn trigger_jump_xfade(&mut self, from_cursor: f64) {
        if self.sound.is_some() && self.transport_gain > 1e-5 {
            self.xfade
                .arm(from_cursor, self.last_raw_sample, self.was_sola);
        }
    }

    fn update_speed(&mut self, shared: &SharedDeckState, playing: bool) {
        let pitch = shared.pitch() as f64;
        let nudge = shared.nudge_multiplier() as f64;
        if (!playing && self.transport_gain == 0.0) || self.sound.is_none() {
            self.pitch_smoother.snap_to(pitch);
            self.snap_nudge_multiplier(nudge);
        } else {
            self.pitch_smoother.set_target(pitch);
            self.set_nudge_multiplier_target(nudge);
        }
    }

    fn sync_from_shared(&mut self, shared_deck: &SharedDeckState) {
        self.sola.set_beat_grid(shared_deck.grid().map(|grid| {
            (
                grid.offset_secs as f64 * TARGET_SAMPLE_RATE as f64,
                // Two-step patterns have a second kick between beats.
                frames_per_beat(grid) * if grid.downbeat.is_some() { 0.5 } else { 1.0 },
            )
        }));
        let le = shared_deck.load_epoch.load(Ordering::Acquire);
        if le != self.local_load_epoch
            && let Ok(guard) = shared_deck.loaded_sound.try_read()
        {
            self.sound = guard.clone();
            if let Some(ref sound) = self.sound {
                let (trim_s, trim_e) = sound.effective_frame_bounds();
                self.total_frames = sound.frame_count.min(sound.samples.len() / 2);
                self.loop_start_frame = trim_s;
                self.loop_end_frame = trim_e;
                self.pos_frames = f64::from_bits(shared_deck.pos_frames_bits.load(Ordering::Acquire))
                    .clamp(0.0, self.total_frames as f64);
                self.slip_pos_frames = self.pos_frames;
                self.reached_end = false;
            } else {
                self.total_frames = 0;
                self.loop_start_frame = 0;
                self.loop_end_frame = 0;
                self.pos_frames = 0.0;
                self.slip_pos_frames = 0.0;
                self.reached_end = false;
            }
            self.roll_active = false;
            self.dsp.reset();
            self.sola.reset();
            self.was_sola = false;
            self.xfade.reset();
            self.transport_gain = 0.0;
            self.was_playing = false;
            self.fade_out_cursor = 0.0;
            self.fade_out_was_sola = false;
            self.last_raw_sample = (0.0, 0.0);
            self.local_load_epoch = le;
            self.local_seek_epoch = shared_deck.load_seek_epoch.load(Ordering::Acquire);
            self.local_roll_epoch = shared_deck.roll_epoch.load(Ordering::Acquire);
            self.local_loop_epoch = shared_deck.loop_epoch.load(Ordering::Acquire);
        }

        let lpe = shared_deck.loop_epoch.load(Ordering::Acquire);
        if lpe != self.local_loop_epoch {
            self.loop_start_frame = shared_deck.loop_start_frame.load(Ordering::Acquire);
            self.loop_end_frame = shared_deck.loop_end_frame.load(Ordering::Acquire);
            if shared_deck.loop_enabled.load(Ordering::Acquire)
                && !self.roll_active
                && self.loop_end_frame > self.loop_start_frame
            {
                let start = self.loop_start_frame as f64;
                let end = self.loop_end_frame as f64;
                if self.pos_frames < start || self.pos_frames >= end {
                    let old_cursor = self.active_audible_cursor();
                    let span = (end - start).max(1.0);
                    let wrapped = start + (self.pos_frames - start).rem_euclid(span);
                    self.pos_frames = wrapped;
                    self.slip_pos_frames = wrapped;
                    self.trigger_jump_xfade(old_cursor);
                    self.sola.reset();
                }
            }
            self.local_loop_epoch = lpe;
        }

        let se = shared_deck.seek_epoch.load(Ordering::Acquire);
        if se != self.local_seek_epoch {
            let max_frame = self.total_frames.saturating_sub(1) as f64;
            let raw_target =
                f64::from_bits(shared_deck.seek_target_frame_bits.load(Ordering::Acquire));
            let target = raw_target.clamp(0.0, max_frame);
            let old_cursor = self.active_audible_cursor();
            let is_playing_now = shared_deck.is_playing.load(Ordering::Acquire);

            if is_playing_now && self.transport_gain > 1e-5 && (target - old_cursor).abs() > 1.0 {
                self.trigger_jump_xfade(old_cursor);
            } else if !is_playing_now && self.transport_gain > 1e-5 && self.was_playing {
                self.fade_out_cursor = old_cursor;
                self.fade_out_was_sola = self.was_sola;
                self.was_playing = false;
            }

            self.pos_frames = target;
            self.slip_pos_frames = self.pos_frames;
            if self.roll_active && self.roll_end_frame > self.roll_start_frame {
                let slice_len = (self.roll_end_frame - self.roll_start_frame).max(1);
                let new_start =
                    (self.pos_frames.floor() as usize).min(self.total_frames.saturating_sub(1));
                self.roll_start_frame = new_start;
                self.roll_end_frame = (new_start + slice_len)
                    .min(self.total_frames)
                    .max(new_start + 1);
                self.roll_play_pos = new_start as f64;
            }
            self.sola.reset();
            self.reached_end = false;
            self.local_seek_epoch = se;
        }

        let re = shared_deck.roll_epoch.load(Ordering::Acquire);
        if re != self.local_roll_epoch {
            let beats = f32::from_bits(shared_deck.roll_beats_bits.load(Ordering::Acquire));
            let old_cursor = self.active_audible_cursor();
            if beats > 0.0 && self.total_frames > 0 {
                let bpm = shared_deck.base_bpm().unwrap_or(120.0);
                let slice_frames = ((beats as f64 * (60.0 / bpm as f64)) * TARGET_SAMPLE_RATE as f64)
                    .round()
                    .max(64.0) as usize;
                if !self.roll_active {
                    let anchor = f64::from_bits(
                        shared_deck.roll_anchor_frame_bits.load(Ordering::Acquire),
                    );
                    let start = (anchor.floor() as usize).min(self.total_frames.saturating_sub(1));
                    self.roll_start_frame = start;
                    self.roll_play_pos = start as f64;
                    self.slip_pos_frames = self.pos_frames;
                    self.roll_active = true;
                }
                self.roll_end_frame = (self.roll_start_frame + slice_frames)
                    .min(self.total_frames)
                    .max(self.roll_start_frame + 1);
                let span = (self.roll_end_frame - self.roll_start_frame) as f64;
                let s = self.roll_start_frame as f64;
                self.roll_play_pos = s + (self.roll_play_pos - s).rem_euclid(span);
                if (self.roll_play_pos - old_cursor).abs() > 1.0 {
                    self.trigger_jump_xfade(old_cursor);
                }
                self.sola.reset();
            } else if self.roll_active {
                let target = self.slip_pos_frames.clamp(0.0, self.total_frames as f64);
                self.pos_frames = target;
                self.roll_active = false;
                if (target - old_cursor).abs() > 1.0 {
                    self.trigger_jump_xfade(old_cursor);
                }
                self.sola.reset();
            }
            self.local_roll_epoch = re;
        }
    }

    #[inline]
    fn sample_raw_range(
        samples: &[f32],
        cursor: &mut f64,
        range_start: usize,
        range_end: usize,
        wrap_loop: bool,
        use_sola: bool,
        sola: &mut SolaTimeStretcher,
        speed: f64,
        base_rate_step: f64,
    ) -> Option<((f32, f32), Option<f64>)> {
        if range_end <= range_start {
            return None;
        }
        if wrap_loop {
            let start = range_start as f64;
            let end = range_end as f64;
            let span = (end - start).max(1.0);
            if *cursor < start || *cursor >= end {
                *cursor = start + (*cursor - start).rem_euclid(span);
            }
        }
        if use_sola {
            sola.next_frame(
                samples,
                cursor,
                range_start,
                range_end,
                wrap_loop,
                speed,
                base_rate_step,
            )
            .map(|s| (s, None))
        } else {
            let out = sample_stereo_linear_bounded(samples, *cursor, range_end)?;
            *cursor += speed * base_rate_step;
            let mut wrapped_from = None;
            if wrap_loop {
                let start = range_start as f64;
                let end = range_end as f64;
                if *cursor >= end {
                    wrapped_from = Some(*cursor);
                    let span = (end - start).max(1.0);
                    *cursor = start + (*cursor - start).rem_euclid(span);
                }
            }
            Some((out, wrapped_from))
        }
    }

    /// Processes one stereo frame for this deck: resampling/SOLA -> EQ + Filter (`pre`) -> Gain/Crossfade/Echo Out (`master`).
    #[inline]
    #[allow(clippy::too_many_arguments)]
    fn process_frame(
        &mut self,
        base_rate_step: f64,
        is_playing: bool,
        loop_enabled: bool,
        key_lock: bool,
        master_gain: f32,
        deck_gain: f32,
        dsp_params: &DeckDspParams,
    ) -> ((f32, f32), (f32, f32), f32) {
        let echo_active = dsp_params.echo_out || self.dsp.has_audible_echo_tail();
        if self.sound.is_none() {
            self.transport_gain = 0.0;
            self.was_playing = false;
            self.xfade.reset();
            if echo_active {
                let master = self.dsp.process_post_fader(
                    0.0,
                    0.0,
                    dsp_params.echo_out,
                    dsp_params.echo_delay_secs,
                );
                return ((0.0, 0.0), master, 0.0);
            }
            return ((0.0, 0.0), (0.0, 0.0), 0.0);
        }

        if !is_playing || self.reached_end || self.total_frames == 0 {
            if self.was_playing {
                self.fade_out_cursor = self.active_audible_cursor();
                self.fade_out_was_sola = self.was_sola;
                self.was_playing = false;
            }
            self.was_sola = false;
            self.xfade.reset();

            if self.transport_gain > 0.0 && self.total_frames > 0 {
                let effective_rate = (self.pitch_smoother.current() * self.nudge_mult_current).max(0.1);
                let fade_step = if self.fade_out_was_sola {
                    base_rate_step
                } else {
                    effective_rate * base_rate_step
                };
                let sound = self.sound.as_ref().expect("checked loaded sound");
                let vol_trim = sound.volume_trim;
                if !self.fade_out_was_sola
                    && let Some(s) = sample_stereo_linear_bounded(
                        &sound.samples,
                        self.fade_out_cursor,
                        self.total_frames,
                    )
                {
                    self.last_raw_sample = s;
                }
                let fade_sample = self.last_raw_sample;
                self.fade_out_cursor += fade_step;
                self.transport_gain = (self.transport_gain - self.transport_ramp_step).max(0.0);
                let g = vol_trim * self.transport_gain;
                let (pre_l, pre_r) =
                    self.dsp
                        .process_pre_fader(fade_sample.0 * g, fade_sample.1 * g);
                let master = self.dsp.process_post_fader(
                    pre_l * master_gain,
                    pre_r * master_gain,
                    dsp_params.echo_out,
                    dsp_params.echo_delay_secs,
                );
                let meter = pre_l.abs().max(pre_r.abs()) * deck_gain;
                return ((pre_l, pre_r), master, meter);
            }

            if echo_active {
                let master = self.dsp.process_post_fader(
                    0.0,
                    0.0,
                    dsp_params.echo_out,
                    dsp_params.echo_delay_secs,
                );
                return ((0.0, 0.0), master, 0.0);
            }
            return ((0.0, 0.0), (0.0, 0.0), 0.0);
        }

        let base_pitch = self.pitch_smoother.next_speed();
        let nudge_mult = self.next_nudge_multiplier();
        let effective_rate = (base_pitch * nudge_mult).max(0.1);
        let slip_step = effective_rate * base_rate_step;
        if self.launch_wait_frames > slip_step * 0.5 {
            self.launch_wait_frames -= slip_step;
            if echo_active {
                let master = self.dsp.process_post_fader(
                    0.0,
                    0.0,
                    dsp_params.echo_out,
                    dsp_params.echo_delay_secs,
                );
                return ((0.0, 0.0), master, 0.0);
            }
            return ((0.0, 0.0), (0.0, 0.0), 0.0);
        }
        self.launch_wait_frames = 0.0;

        if !self.was_playing {
            if self.transport_gain > 1e-5 {
                self.trigger_jump_xfade(self.fade_out_cursor);
            }
            self.was_playing = true;
        }

        let use_sola = key_lock;
        if use_sola != self.was_sola {
            if self.transport_gain > 1e-5 {
                self.trigger_jump_xfade(self.active_audible_cursor());
            }
            self.sola.reset();
            self.was_sola = use_sola;
        }

        let sampled = if self.roll_active && self.roll_end_frame > self.roll_start_frame {
            // Advance background slip playhead in sync with normal track/loop timeline.
            self.slip_pos_frames += slip_step;
            if loop_enabled && self.loop_end_frame > self.loop_start_frame {
                let start = self.loop_start_frame as f64;
                let end = self.loop_end_frame as f64;
                let span = (end - start).max(1.0);
                if self.slip_pos_frames < start || self.slip_pos_frames >= end {
                    self.slip_pos_frames = start + (self.slip_pos_frames - start).rem_euclid(span);
                }
            } else {
                self.slip_pos_frames = self
                    .slip_pos_frames
                    .clamp(0.0, self.total_frames.saturating_sub(1) as f64);
            }

            let samples = &self.sound.as_ref().expect("checked loaded sound").samples;
            Self::sample_raw_range(
                samples,
                &mut self.roll_play_pos,
                self.roll_start_frame,
                self.roll_end_frame,
                true,
                use_sola,
                &mut self.sola,
                effective_rate,
                base_rate_step,
            )
        } else if loop_enabled && self.loop_end_frame > self.loop_start_frame {
            let out = {
                let samples = &self.sound.as_ref().expect("checked loaded sound").samples;
                Self::sample_raw_range(
                    samples,
                    &mut self.pos_frames,
                    self.loop_start_frame,
                    self.loop_end_frame,
                    true,
                    use_sola,
                    &mut self.sola,
                    effective_rate,
                    base_rate_step,
                )
            };
            self.slip_pos_frames = self.pos_frames;
            out
        } else {
            let out = {
                let samples = &self.sound.as_ref().expect("checked loaded sound").samples;
                Self::sample_raw_range(
                    samples,
                    &mut self.pos_frames,
                    0,
                    self.total_frames,
                    false,
                    use_sola,
                    &mut self.sola,
                    effective_rate,
                    base_rate_step,
                )
            };
            if out.is_none() || self.pos_frames >= self.total_frames as f64 {
                self.reached_end = true;
            }
            self.slip_pos_frames = self.pos_frames;
            out
        };

        let (raw_l, raw_r) = match sampled {
            Some(((l, r), wrapped_from)) => {
                let old_step = if self.xfade.old_was_sola {
                    base_rate_step
                } else {
                    effective_rate * base_rate_step
                };
                let (blended, vol_trim) = {
                    let sound = self.sound.as_ref().expect("checked loaded sound");
                    let b = self
                        .xfade
                        .blend(&sound.samples, self.total_frames, old_step, (l, r));
                    (b, sound.volume_trim)
                };
                self.last_raw_sample = blended;
                if let Some(old_cont) = wrapped_from {
                    self.trigger_jump_xfade(old_cont);
                }
                self.transport_gain = (self.transport_gain + self.transport_ramp_step).min(1.0);
                let g = vol_trim * self.transport_gain;
                (blended.0 * g, blended.1 * g)
            }
            None => {
                if !self.roll_active {
                    self.reached_end = true;
                }
                self.transport_gain = 0.0;
                (0.0, 0.0)
            }
        };

        let (pre_l, pre_r) = self.dsp.process_pre_fader(raw_l, raw_r);
        let master = self.dsp.process_post_fader(
            pre_l * master_gain,
            pre_r * master_gain,
            dsp_params.echo_out,
            dsp_params.echo_delay_secs,
        );
        let meter = pre_l.abs().max(pre_r.abs()) * deck_gain;
        ((pre_l, pre_r), master, meter)
    }

    fn publish_leader_state(
        &self,
        shared_deck: &SharedDeckState,
        buffer_peak: f32,
        is_playing: bool,
    ) {
        let prev_peak = f32::from_bits(shared_deck.peak_level_bits.load(Ordering::Relaxed));
        let next_peak = if !is_playing || self.sound.is_none() {
            let decayed = prev_peak * 0.72;
            if decayed < 1e-4 { 0.0 } else { decayed }
        } else if buffer_peak >= prev_peak {
            buffer_peak.clamp(0.0, DECK_MAX_GAIN)
        } else {
            (prev_peak * 0.85).max(buffer_peak).clamp(0.0, DECK_MAX_GAIN)
        };
        shared_deck
            .peak_level_bits
            .store(next_peak.to_bits(), Ordering::Relaxed);

        let same_epoch = shared_deck.load_epoch.load(Ordering::Acquire) == self.local_load_epoch
            && shared_deck.seek_epoch.load(Ordering::Acquire) == self.local_seek_epoch;
        if !same_epoch || !is_playing {
            return;
        }

        if self.reached_end && !self.roll_active {
            shared_deck.is_playing.store(false, Ordering::Release);
            shared_deck
                .pos_frames_bits
                .store((self.total_frames as f64).to_bits(), Ordering::Release);
        } else {
            let reported_pos = if self.roll_active {
                self.roll_play_pos
            } else {
                self.pos_frames
            };
            shared_deck.pos_frames_bits.store(
                reported_pos.clamp(0.0, self.total_frames as f64).to_bits(),
                Ordering::Release,
            );
        }
    }
}

#[derive(Clone)]
struct QueuedTrack {
    instance_id: u64,
    seek_epoch_at_play: u64,
    sound: ActiveSound,
}

#[derive(Clone)]
struct LocalMixerTrack {
    instance_id: u64,
    sound: ActiveSound,
    start_frame: usize,
    end_frame: usize,
    pos_frames: f64,
    finished: bool,
    env_gain: f32,
    last_sample: (f32, f32),
    xfade: JumpCrossfade,
}

struct StreamTrackState {
    local_stop_epoch: u64,
    local_play_epoch: u64,
    local_seek_epoch: u64,
    local_last_instance_id: u64,
    xfade_len: usize,
    ramp_step: f32,
    scrub_gate_gain: f32,
    local_tracks: Vec<LocalMixerTrack>,
    fading_out_tracks: Vec<LocalMixerTrack>,
}

impl Default for StreamTrackState {
    fn default() -> Self {
        Self::new(TARGET_SAMPLE_RATE as f64)
    }
}

impl StreamTrackState {
    const MAX_ACTIVE_TRACKS: usize = 16;

    fn new(out_rate: f64) -> Self {
        let rate = out_rate.max(1.0);
        let xfade_len = ((rate * JUMP_XFADE_MS) / 1000.0).round().max(1.0) as usize;
        let ramp_frames = ((rate * TRANSPORT_RAMP_MS) / 1000.0).round().max(1.0) as f32;
        Self {
            local_stop_epoch: 0,
            local_play_epoch: 0,
            local_seek_epoch: 0,
            local_last_instance_id: 0,
            xfade_len,
            ramp_step: 1.0 / ramp_frames,
            scrub_gate_gain: 1.0,
            local_tracks: Vec::with_capacity(Self::MAX_ACTIVE_TRACKS),
            fading_out_tracks: Vec::with_capacity(Self::MAX_ACTIVE_TRACKS),
        }
    }

    fn new_synced(out_rate: f64, shared: &SharedMixerState) -> Self {
        let mut state = Self::new(out_rate);
        state.local_stop_epoch = shared.stop_epoch.load(Ordering::Acquire);
        state.local_play_epoch = shared.play_epoch.load(Ordering::Acquire);
        state.local_seek_epoch = shared.seek_epoch.load(Ordering::Acquire);
        state.local_last_instance_id = shared
            .next_instance_id
            .load(Ordering::Acquire)
            .saturating_sub(1);
        state
    }

    fn push_fade_out(&mut self, mut track: LocalMixerTrack) {
        if track.finished || track.env_gain <= 1e-5 {
            return;
        }
        track.xfade.reset();
        if self.fading_out_tracks.len() >= Self::MAX_ACTIVE_TRACKS {
            self.fading_out_tracks.remove(0);
        }
        self.fading_out_tracks.push(track);
    }

    fn sync_from_shared(&mut self, shared: &SharedMixerState) {
        let se_stop = shared.stop_epoch.load(Ordering::Acquire);
        if se_stop != self.local_stop_epoch {
            while let Some(track) = self.local_tracks.pop() {
                self.push_fade_out(track);
            }
            self.local_stop_epoch = se_stop;
        }

        let pe = shared.play_epoch.load(Ordering::Acquire);
        if pe != self.local_play_epoch
            && let Ok(guard) = shared.pending_tracks.try_lock()
        {
            let mut last_play_seek_epoch: Option<u64> = None;
            for entry in guard.iter() {
                if entry.instance_id > self.local_last_instance_id {
                    let (start_frame, end_frame) = entry.sound.effective_frame_bounds();
                    let mut i = 0;
                    while i < self.local_tracks.len() {
                        if self.local_tracks[i].sound.id == entry.sound.id {
                            let displaced = self.local_tracks.remove(i);
                            self.push_fade_out(displaced);
                        } else {
                            i += 1;
                        }
                    }
                    if self.local_tracks.len() >= Self::MAX_ACTIVE_TRACKS {
                        let evicted = self.local_tracks.remove(0);
                        self.push_fade_out(evicted);
                    }
                    let mut xfade = JumpCrossfade::new(TARGET_SAMPLE_RATE as f64);
                    xfade.len = self.xfade_len;
                    self.local_tracks.push(LocalMixerTrack {
                        instance_id: entry.instance_id,
                        sound: Arc::clone(&entry.sound),
                        start_frame,
                        end_frame,
                        pos_frames: start_frame as f64,
                        finished: start_frame >= end_frame,
                        env_gain: 0.0,
                        last_sample: (0.0, 0.0),
                        xfade,
                    });
                    self.local_last_instance_id = entry.instance_id;
                    last_play_seek_epoch = Some(entry.seek_epoch_at_play);
                }
            }
            self.local_play_epoch = pe;
            self.local_seek_epoch =
                last_play_seek_epoch.unwrap_or_else(|| shared.seek_epoch.load(Ordering::Acquire));
        }

        let se = shared.seek_epoch.load(Ordering::Acquire);
        if se != self.local_seek_epoch {
            let rel_target = f64::from_bits(shared.seek_target_frames_bits.load(Ordering::Acquire));
            if let Some(primary) = self.local_tracks.last_mut() {
                let max_pos = primary.end_frame.saturating_sub(1).max(primary.start_frame) as f64;
                let new_pos =
                    (primary.start_frame as f64 + rel_target).clamp(primary.start_frame as f64, max_pos);
                let old_pos = primary.pos_frames;
                if primary.env_gain > 1e-5 && (new_pos - old_pos).abs() > 1.0 {
                    primary.xfade.arm(old_pos, primary.last_sample, false);
                }
                primary.pos_frames = new_pos;
            }
            self.local_seek_epoch = se;
        }
    }

    fn mix_next_frame(
        &mut self,
        frame_step: f64,
        gain_scale: f32,
        playing_active: bool,
    ) -> (f32, f32) {
        if playing_active {
            self.scrub_gate_gain = (self.scrub_gate_gain + self.ramp_step).min(1.0);
        } else {
            self.scrub_gate_gain = (self.scrub_gate_gain - self.ramp_step).max(0.0);
        }

        let mut mix_l = 0.0f32;
        let mut mix_r = 0.0f32;

        for track in &mut self.local_tracks {
            let raw = sample_stereo_linear_bounded(
                &track.sound.samples,
                track.pos_frames,
                track.end_frame,
            );
            if let Some((l, r)) = raw {
                if playing_active {
                    track.env_gain = (track.env_gain + self.ramp_step).min(1.0);
                    let blended = track.xfade.blend(
                        &track.sound.samples,
                        track.end_frame,
                        frame_step,
                        (l, r),
                    );
                    track.last_sample = blended;
                    track.pos_frames += frame_step;
                    let gain =
                        gain_scale * track.sound.volume_trim * track.env_gain * self.scrub_gate_gain;
                    mix_l += blended.0 * gain;
                    mix_r += blended.1 * gain;
                } else if self.scrub_gate_gain > 1e-5 {
                    let gain =
                        gain_scale * track.sound.volume_trim * track.env_gain * self.scrub_gate_gain;
                    mix_l += l * gain;
                    mix_r += r * gain;
                }
            } else {
                track.finished = true;
            }
        }

        for track in &mut self.fading_out_tracks {
            track.env_gain = (track.env_gain - self.ramp_step).max(0.0);
            if track.env_gain <= 1e-5 {
                continue;
            }
            let sample = if let Some(s) = sample_stereo_linear_bounded(
                &track.sound.samples,
                track.pos_frames,
                track.end_frame,
            ) {
                track.last_sample = s;
                s
            } else {
                track.last_sample
            };
            track.pos_frames += frame_step;
            let gain = gain_scale * track.sound.volume_trim * track.env_gain;
            mix_l += sample.0 * gain;
            mix_r += sample.1 * gain;
        }

        (mix_l, mix_r)
    }

    fn cleanup_finished_and_update_leader(
        &mut self,
        shared: &SharedMixerState,
        is_leader: bool,
        had_tracks_before_buffer: bool,
        before_primary_id: Option<u64>,
    ) {
        self.local_tracks.retain(|t| !t.finished);
        self.fading_out_tracks.retain(|t| t.env_gain > 1e-5);
        if !is_leader || !shared.is_playing.load(Ordering::Acquire) {
            return;
        }
        if let Some(primary) = self.local_tracks.last() {
            let trimmed_frames = primary.end_frame.saturating_sub(primary.start_frame).max(1);
            if before_primary_id != Some(primary.instance_id) {
                shared
                    .active_frame_count
                    .store(trimmed_frames, Ordering::Release);
                if let Ok(mut id_guard) = shared.active_sound_id.try_write() {
                    *id_guard = Some(primary.sound.id.clone());
                }
            }
            let rel_pos = (primary.pos_frames - primary.start_frame as f64)
                .clamp(0.0, trimmed_frames as f64);
            let progress = (rel_pos as f32 / trimmed_frames as f32).clamp(0.0, 1.0);
            shared
                .playback_pos_frames_bits
                .store(rel_pos.to_bits(), Ordering::Release);
            shared
                .progress_bits
                .store(progress.to_bits(), Ordering::Release);
        } else if had_tracks_before_buffer
            && shared.play_epoch.load(Ordering::Acquire) == self.local_play_epoch
        {
            shared.is_playing.store(false, Ordering::Release);
            shared.active_frame_count.store(0, Ordering::Release);
            if let Ok(mut id_guard) = shared.active_sound_id.try_write() {
                *id_guard = None;
            }
            shared
                .playback_pos_frames_bits
                .store(0.0f64.to_bits(), Ordering::Release);
            shared
                .progress_bits
                .store(0.0f32.to_bits(), Ordering::Release);
        }
    }
}

impl SharedMixerState {
    fn new(config: &AudioRoutingConfig) -> Self {
        let speed = config
            .playback_speed
            .clamp(MIN_PLAYBACK_SPEED, MAX_PLAYBACK_SPEED);
        let mic_vol = config
            .mic_volume
            .clamp(MIN_STREAM_VOLUME, MAX_STREAM_VOLUME);
        let hp_vol = config
            .headphones_volume
            .clamp(MIN_STREAM_VOLUME, MAX_STREAM_VOLUME);

        Self {
            speed_bits: AtomicU32::new(speed.to_bits()),
            mic_volume_bits: AtomicU32::new(mic_vol.to_bits()),
            headphones_volume_bits: AtomicU32::new(hp_vol.to_bits()),
            mic_enabled: AtomicBool::new(config.mic_stream_enabled),
            headphones_enabled: AtomicBool::new(config.headphones_stream_enabled),
            mic_passthrough_enabled: AtomicBool::new(config.mic_passthrough_enabled),
            mic_sample_rate: AtomicU32::new(TARGET_SAMPLE_RATE),
            mic_in_frames_total: AtomicU64::new(0),
            vmic_out_frames_total: AtomicU64::new(0),
            measured_mic_in_fps: AtomicU32::new(0),
            measured_vmic_out_fps: AtomicU32::new(0),
            is_playing: AtomicBool::new(false),
            allow_overlap: AtomicBool::new(true),
            scrub_paused: AtomicBool::new(false),
            progress_bits: AtomicU32::new(0.0f32.to_bits()),
            active_frame_count: AtomicUsize::new(0),
            playback_pos_frames_bits: AtomicU64::new(0.0f64.to_bits()),
            next_instance_id: AtomicU64::new(1),
            stop_epoch: AtomicU64::new(0),
            play_epoch: AtomicU64::new(0),
            seek_epoch: AtomicU64::new(0),
            seek_target_frames_bits: AtomicU64::new(0.0f64.to_bits()),
            leader_stream: AtomicU8::new(LEADER_FALLBACK),
            stream_rebuild_count: AtomicU64::new(0),
            pending_tracks: Mutex::new(Vec::new()),
            active_sound_id: RwLock::new(None),
            crossfader_bits: AtomicU32::new(0.0f32.to_bits()),
            fx_units: [
                SharedFxUnitState::new(FxUnitId::Fx1),
                SharedFxUnitState::new(FxUnitId::Fx2),
            ],
            sync_follower: AtomicU8::new(SYNC_OFF),
            decks: [SharedDeckState::new(), SharedDeckState::new()],
            mic_ring: LockFreeStereoRingBuffer::new(),
            status: RwLock::new(AudioEngineStatus {
                backend_name: "Software Mixer + Loopback",
                has_warning: false,
                summary: "Initializing audio streams...".to_string(),
                warnings: Vec::new(),
                active_mic_input: None,
                active_virtual_mic_output: None,
                active_headphones_output: None,
                mic_ring_fill_ms: 0.0,
                measured_mic_in_fps: 0,
                measured_vmic_out_fps: 0,
            }),
        }
    }

    #[inline]
    fn speed(&self) -> f32 {
        f32::from_bits(self.speed_bits.load(Ordering::Relaxed))
    }

    #[inline]
    fn mic_volume(&self) -> f32 {
        f32::from_bits(self.mic_volume_bits.load(Ordering::Relaxed))
    }

    #[inline]
    fn headphones_volume(&self) -> f32 {
        f32::from_bits(self.headphones_volume_bits.load(Ordering::Relaxed))
    }

    #[inline]
    fn crossfader(&self) -> f32 {
        f32::from_bits(self.crossfader_bits.load(Ordering::Relaxed)).clamp(-1.0, 1.0)
    }

    #[inline]
    fn matched_pitch(&self, follower: usize) -> Option<f32> {
        let master = &self.decks[1 - follower];
        let pitch = master.base_bpm()? * master.pitch() / self.decks[follower].base_bpm()?;
        (MIN_PLAYBACK_SPEED..=MAX_PLAYBACK_SPEED)
            .contains(&pitch)
            .then_some(pitch)
    }

    fn refresh_sync_pitch(&self) {
        let follower = self.sync_follower.load(Ordering::Acquire);
        if follower == SYNC_OFF {
            return;
        }
        let i = follower as usize;
        if let Some(pitch) = self.matched_pitch(i) {
            self.decks[i]
                .pitch_bits
                .store(pitch.to_bits(), Ordering::Release);
        } else {
            // Do not indicate a lock outside the pitch fader range.
            let _ = self.sync_follower.compare_exchange(
                follower,
                SYNC_OFF,
                Ordering::AcqRel,
                Ordering::Acquire,
            );
        }
    }

    fn any_deck_playing(&self) -> bool {
        self.decks[0].is_playing.load(Ordering::Acquire)
            || self.decks[1].is_playing.load(Ordering::Acquire)
    }
}

enum MixerCommand {
    ApplyConfig(AudioRoutingConfig),
    Shutdown,
}

/// Real-time lock-free dual-stream software mixer implementing [`AudioBackend`].
pub struct SoftwareMixerBackend {
    shared: Arc<SharedMixerState>,
    tx: Sender<MixerCommand>,
    manager_thread: Option<JoinHandle<()>>,
}

impl SoftwareMixerBackend {
    pub fn new(initial_config: &AudioRoutingConfig) -> Self {
        let shared = Arc::new(SharedMixerState::new(initial_config));
        let (tx, rx) = mpsc::channel::<MixerCommand>();
        let thread_shared = Arc::clone(&shared);
        let initial_cfg = initial_config.clone();

        let handle = thread::Builder::new()
            .name("wawefx-audio-manager".to_string())
            .spawn(move || {
                audio_manager_loop(thread_shared, rx, initial_cfg);
            })
            .expect("failed to spawn audio manager thread");

        Self {
            shared,
            tx,
            manager_thread: Some(handle),
        }
    }

    /// Constructs a headless backend without spawning CPAL/audio-manager threads for deterministic tests.
    #[cfg(test)]
    fn new_headless(initial_config: &AudioRoutingConfig) -> Self {
        let shared = Arc::new(SharedMixerState::new(initial_config));
        let (tx, _rx) = mpsc::channel::<MixerCommand>();
        Self {
            shared,
            tx,
            manager_thread: None,
        }
    }

    /// Reads the shared state synchronously for fallback-mode unit testing or diagnostics.
    #[cfg(test)]
    fn shared_state(&self) -> &SharedMixerState {
        &self.shared
    }
}

impl Drop for SoftwareMixerBackend {
    fn drop(&mut self) {
        let _ = self.tx.send(MixerCommand::Shutdown);
        if let Some(handle) = self.manager_thread.take() {
            let _ = handle.join();
        }
    }
}

impl AudioBackend for SoftwareMixerBackend {
    fn backend_name(&self) -> &'static str {
        "Software Mixer + Loopback"
    }

    fn apply_routing_config(&self, config: &AudioRoutingConfig) {
        self.set_speed(config.playback_speed);
        self.set_mic_volume(config.mic_volume);
        self.set_headphones_volume(config.headphones_volume);
        self.set_mic_enabled(config.mic_stream_enabled);
        self.set_headphones_enabled(config.headphones_stream_enabled);
        self.shared
            .mic_passthrough_enabled
            .store(config.mic_passthrough_enabled, Ordering::Release);
        let _ = self.tx.send(MixerCommand::ApplyConfig(config.clone()));
    }

    fn play_sound(&self, sound: ActiveSound) {
        let sound_id = sound.id.clone();
        let frame_count = sound.trimmed_frame_count();
        let allow_overlap = self.shared.allow_overlap.load(Ordering::Acquire);
        let was_idle = !self.shared.is_playing.load(Ordering::Acquire);
        let seek_epoch_at_play = self.shared.seek_epoch.load(Ordering::Acquire);
        if let Ok(mut guard) = self.shared.pending_tracks.lock() {
            if !allow_overlap || was_idle {
                guard.clear();
                self.shared.stop_epoch.fetch_add(1, Ordering::AcqRel);
            } else {
                guard.retain(|q| q.sound.id != sound_id);
                if guard.len() >= 32 {
                    let excess = guard.len() - 31;
                    guard.drain(..excess);
                }
            }
            let instance_id = self.shared.next_instance_id.fetch_add(1, Ordering::AcqRel);
            guard.push(QueuedTrack {
                instance_id,
                seek_epoch_at_play,
                sound,
            });
        }
        if let Ok(mut id_guard) = self.shared.active_sound_id.write() {
            *id_guard = Some(sound_id);
        }
        self.shared
            .active_frame_count
            .store(frame_count, Ordering::Release);
        self.shared
            .seek_target_frames_bits
            .store(0.0f64.to_bits(), Ordering::Release);
        self.shared
            .playback_pos_frames_bits
            .store(0.0f64.to_bits(), Ordering::Release);
        self.shared
            .progress_bits
            .store(0.0f32.to_bits(), Ordering::Release);
        self.shared.scrub_paused.store(false, Ordering::Release);
        self.shared.is_playing.store(true, Ordering::Release);
        self.shared.play_epoch.fetch_add(1, Ordering::AcqRel);
    }

    fn stop(&self) {
        self.shared.is_playing.store(false, Ordering::Release);
        self.shared.scrub_paused.store(false, Ordering::Release);
        self.shared.active_frame_count.store(0, Ordering::Release);
        if let Ok(mut guard) = self.shared.pending_tracks.lock() {
            guard.clear();
        }
        if let Ok(mut id_guard) = self.shared.active_sound_id.write() {
            *id_guard = None;
        }
        self.shared
            .seek_target_frames_bits
            .store(0.0f64.to_bits(), Ordering::Release);
        self.shared
            .playback_pos_frames_bits
            .store(0.0f64.to_bits(), Ordering::Release);
        self.shared
            .progress_bits
            .store(0.0f32.to_bits(), Ordering::Release);
        self.shared.stop_epoch.fetch_add(1, Ordering::AcqRel);
        self.shared.play_epoch.fetch_add(1, Ordering::AcqRel);
    }

    fn seek_relative_secs(&self, delta_secs: f32) {
        if !delta_secs.is_finite() {
            return;
        }
        let frame_count = self.shared.active_frame_count.load(Ordering::Acquire);
        if frame_count == 0 || !self.shared.is_playing.load(Ordering::Acquire) {
            return;
        }

        let cur_frames = f64::from_bits(self.shared.playback_pos_frames_bits.load(Ordering::Acquire));
        let delta_frames = delta_secs as f64 * TARGET_SAMPLE_RATE as f64;
        let max_frame = frame_count.saturating_sub(1) as f64;
        let target = (cur_frames + delta_frames).clamp(0.0, max_frame);
        let progress = (target as f32 / frame_count as f32).clamp(0.0, 1.0);

        self.shared
            .seek_target_frames_bits
            .store(target.to_bits(), Ordering::Release);
        self.shared
            .playback_pos_frames_bits
            .store(target.to_bits(), Ordering::Release);
        self.shared
            .progress_bits
            .store(progress.to_bits(), Ordering::Release);
        self.shared.seek_epoch.fetch_add(1, Ordering::AcqRel);
    }

    fn seek_to_progress(&self, progress: f32) {
        if !progress.is_finite() {
            return;
        }
        let frame_count = self.shared.active_frame_count.load(Ordering::Acquire);
        if frame_count == 0 || !self.shared.is_playing.load(Ordering::Acquire) {
            return;
        }

        let clamped_progress = progress.clamp(0.0, 1.0);
        let max_frame = frame_count.saturating_sub(1) as f64;
        let target = (clamped_progress as f64 * max_frame).clamp(0.0, max_frame);

        self.shared
            .seek_target_frames_bits
            .store(target.to_bits(), Ordering::Release);
        self.shared
            .playback_pos_frames_bits
            .store(target.to_bits(), Ordering::Release);
        self.shared
            .progress_bits
            .store(clamped_progress.to_bits(), Ordering::Release);
        self.shared.seek_epoch.fetch_add(1, Ordering::AcqRel);
    }

    fn set_scrub_paused(&self, paused: bool) {
        self.shared.scrub_paused.store(paused, Ordering::Release);
    }

    fn set_speed(&self, speed: f32) {
        if !speed.is_finite() {
            return;
        }
        let clamped = speed.clamp(MIN_PLAYBACK_SPEED, MAX_PLAYBACK_SPEED);
        self.shared
            .speed_bits
            .store(clamped.to_bits(), Ordering::Relaxed);
    }

    fn speed(&self) -> f32 {
        self.shared.speed()
    }

    fn set_mic_volume(&self, volume: f32) {
        if !volume.is_finite() {
            return;
        }
        let clamped = volume.clamp(MIN_STREAM_VOLUME, MAX_STREAM_VOLUME);
        self.shared
            .mic_volume_bits
            .store(clamped.to_bits(), Ordering::Relaxed);
    }

    fn mic_volume(&self) -> f32 {
        self.shared.mic_volume()
    }

    fn set_headphones_volume(&self, volume: f32) {
        if !volume.is_finite() {
            return;
        }
        let clamped = volume.clamp(MIN_STREAM_VOLUME, MAX_STREAM_VOLUME);
        self.shared
            .headphones_volume_bits
            .store(clamped.to_bits(), Ordering::Relaxed);
    }

    fn headphones_volume(&self) -> f32 {
        self.shared.headphones_volume()
    }

    fn set_mic_enabled(&self, enabled: bool) {
        self.shared.mic_enabled.store(enabled, Ordering::Release);
    }

    fn mic_enabled(&self) -> bool {
        self.shared.mic_enabled.load(Ordering::Acquire)
    }

    fn set_headphones_enabled(&self, enabled: bool) {
        self.shared
            .headphones_enabled
            .store(enabled, Ordering::Release);
    }

    fn headphones_enabled(&self) -> bool {
        self.shared.headphones_enabled.load(Ordering::Acquire)
    }

    fn set_allow_overlap(&self, allow: bool) {
        self.shared.allow_overlap.store(allow, Ordering::Release);
    }

    fn allow_overlap(&self) -> bool {
        self.shared.allow_overlap.load(Ordering::Acquire)
    }

    fn is_playing(&self) -> bool {
        self.shared.is_playing.load(Ordering::Acquire)
    }

    fn playback_progress(&self) -> f32 {
        f32::from_bits(self.shared.progress_bits.load(Ordering::Acquire))
    }

    fn active_sound_duration_secs(&self) -> f32 {
        if !self.is_playing() {
            return 0.0;
        }
        let frames = self.shared.active_frame_count.load(Ordering::Acquire);
        frames as f32 / TARGET_SAMPLE_RATE as f32
    }

    fn active_sound_id(&self) -> Option<String> {
        if !self.is_playing() {
            return None;
        }
        self.shared
            .active_sound_id
            .read()
            .ok()
            .and_then(|g| g.clone())
    }

    fn status_snapshot(&self) -> AudioEngineStatus {
        let mut status = self
            .shared
            .status
            .read()
            .map(|g| g.clone())
            .unwrap_or_default();
        let mic_rate = self.shared.mic_sample_rate.load(Ordering::Acquire).max(1) as f32;
        status.mic_ring_fill_ms = (self.shared.mic_ring.len_frames() as f32 / mic_rate) * 1000.0;
        status.measured_mic_in_fps = self.shared.measured_mic_in_fps.load(Ordering::Relaxed);
        status.measured_vmic_out_fps = self.shared.measured_vmic_out_fps.load(Ordering::Relaxed);
        status
    }

    fn available_devices(&self) -> AudioDeviceList {
        enumerate_cpal_devices()
    }

    fn deck_load(&self, deck: DeckId, sound: ActiveSound) {
        self.shared.sync_follower.store(SYNC_OFF, Ordering::Release);
        let state = &self.shared.decks[deck.index()];
        let (trim_s, trim_e) = sound.effective_frame_bounds();
        let total = sound.frame_count.min(sound.samples.len() / 2);

        state.is_playing.store(false, Ordering::Release);
        state.total_frames.store(total, Ordering::Release);
        state.trim_start_frame.store(trim_s, Ordering::Release);
        state.trim_end_frame.store(trim_e, Ordering::Release);
        state.loop_start_frame.store(trim_s, Ordering::Release);
        state.loop_end_frame.store(trim_e, Ordering::Release);
        state.custom_loop_active.store(false, Ordering::Release);
        state
            .loop_in_frame_bits
            .store(f64::NAN.to_bits(), Ordering::Release);
        state
            .custom_loop_beats_bits
            .store(0.0f32.to_bits(), Ordering::Release);
        state.loop_epoch.fetch_add(1, Ordering::AcqRel);
        let init_frame = trim_s as f64;
        state
            .pos_frames_bits
            .store(init_frame.to_bits(), Ordering::Release);
        state
            .cue_frame_bits
            .store(init_frame.to_bits(), Ordering::Release);
        state
            .seek_target_frame_bits
            .store(init_frame.to_bits(), Ordering::Release);
        state
            .peak_level_bits
            .store(0.0f32.to_bits(), Ordering::Release);
        state.set_grid(None);
        state.bpm_analyzing.store(false, Ordering::Release);
        state
            .nudge_multiplier_bits
            .store(1.0f32.to_bits(), Ordering::Release);
        state.echo_out.store(false, Ordering::Release);
        state
            .roll_beats_bits
            .store(0.0f32.to_bits(), Ordering::Release);
        state.roll_epoch.fetch_add(1, Ordering::AcqRel);

        if let Ok(mut guard) = state.loaded_sound.write() {
            *guard = Some(sound);
        }
        state
            .load_seek_epoch
            .store(state.seek_epoch.load(Ordering::Acquire), Ordering::Release);
        state.load_epoch.fetch_add(1, Ordering::AcqRel);
    }

    fn deck_unload(&self, deck: DeckId) {
        self.shared.sync_follower.store(SYNC_OFF, Ordering::Release);
        let state = &self.shared.decks[deck.index()];
        state.is_playing.store(false, Ordering::Release);
        state.loop_enabled.store(false, Ordering::Release);
        state.total_frames.store(0, Ordering::Release);
        state.trim_start_frame.store(0, Ordering::Release);
        state.trim_end_frame.store(0, Ordering::Release);
        state.loop_start_frame.store(0, Ordering::Release);
        state.loop_end_frame.store(0, Ordering::Release);
        state.custom_loop_active.store(false, Ordering::Release);
        state
            .loop_in_frame_bits
            .store(f64::NAN.to_bits(), Ordering::Release);
        state
            .custom_loop_beats_bits
            .store(0.0f32.to_bits(), Ordering::Release);
        state.loop_epoch.fetch_add(1, Ordering::AcqRel);
        state
            .pos_frames_bits
            .store(0.0f64.to_bits(), Ordering::Release);
        state
            .cue_frame_bits
            .store(0.0f64.to_bits(), Ordering::Release);
        state
            .seek_target_frame_bits
            .store(0.0f64.to_bits(), Ordering::Release);
        state
            .peak_level_bits
            .store(0.0f32.to_bits(), Ordering::Release);
        state.set_grid(None);
        state.bpm_analyzing.store(false, Ordering::Release);
        state
            .nudge_multiplier_bits
            .store(1.0f32.to_bits(), Ordering::Release);
        state.echo_out.store(false, Ordering::Release);
        state
            .roll_beats_bits
            .store(0.0f32.to_bits(), Ordering::Release);
        state.roll_epoch.fetch_add(1, Ordering::AcqRel);
        if let Ok(mut guard) = state.loaded_sound.write() {
            *guard = None;
        }
        state
            .load_seek_epoch
            .store(state.seek_epoch.load(Ordering::Acquire), Ordering::Release);
        state.load_epoch.fetch_add(1, Ordering::AcqRel);
    }

    fn deck_play(&self, deck: DeckId) {
        let state = &self.shared.decks[deck.index()];
        let total = state.total_frames.load(Ordering::Acquire);
        if total == 0 {
            return;
        }
        let cur = f64::from_bits(state.pos_frames_bits.load(Ordering::Acquire));
        if cur >= (total.saturating_sub(1)) as f64 {
            let restart_frame = if state.loop_enabled.load(Ordering::Acquire) {
                state.loop_start_frame.load(Ordering::Acquire) as f64
            } else {
                0.0
            };
            state
                .seek_target_frame_bits
                .store(restart_frame.to_bits(), Ordering::Release);
            state
                .pos_frames_bits
                .store(restart_frame.to_bits(), Ordering::Release);
            state.seek_epoch.fetch_add(1, Ordering::AcqRel);
        }
        state.is_playing.store(true, Ordering::Release);
    }

    fn deck_play_pause(&self, deck: DeckId) {
        let state = &self.shared.decks[deck.index()];
        let total = state.total_frames.load(Ordering::Acquire);
        if total == 0 {
            return;
        }
        let currently_playing = state.is_playing.load(Ordering::Acquire);
        if currently_playing {
            state.is_playing.store(false, Ordering::Release);
            return;
        }

        let cur = f64::from_bits(state.pos_frames_bits.load(Ordering::Acquire));
        if cur >= (total.saturating_sub(1)) as f64 {
            let restart_frame = if state.loop_enabled.load(Ordering::Acquire) {
                state.loop_start_frame.load(Ordering::Acquire) as f64
            } else {
                0.0
            };
            state
                .seek_target_frame_bits
                .store(restart_frame.to_bits(), Ordering::Release);
            state
                .pos_frames_bits
                .store(restart_frame.to_bits(), Ordering::Release);
            state.seek_epoch.fetch_add(1, Ordering::AcqRel);
        }
        state.is_playing.store(true, Ordering::Release);
    }

    fn deck_stop(&self, deck: DeckId) {
        let state = &self.shared.decks[deck.index()];
        state.is_playing.store(false, Ordering::Release);
        let cue = f64::from_bits(state.cue_frame_bits.load(Ordering::Acquire));
        let total = state.total_frames.load(Ordering::Acquire);
        let clamped = cue.clamp(0.0, total.saturating_sub(1) as f64);
        state
            .seek_target_frame_bits
            .store(clamped.to_bits(), Ordering::Release);
        state
            .pos_frames_bits
            .store(clamped.to_bits(), Ordering::Release);
        state
            .peak_level_bits
            .store(0.0f32.to_bits(), Ordering::Release);
        state.seek_epoch.fetch_add(1, Ordering::AcqRel);
    }

    fn deck_seek(&self, deck: DeckId, seconds: f32) {
        if !seconds.is_finite() {
            return;
        }
        let state = &self.shared.decks[deck.index()];
        let total = state.total_frames.load(Ordering::Acquire);
        if total == 0 {
            return;
        }
        let max_frame = total.saturating_sub(1) as f64;
        let target = (seconds.max(0.0) as f64 * TARGET_SAMPLE_RATE as f64).clamp(0.0, max_frame);
        state
            .seek_target_frame_bits
            .store(target.to_bits(), Ordering::Release);
        state
            .pos_frames_bits
            .store(target.to_bits(), Ordering::Release);
        state.seek_epoch.fetch_add(1, Ordering::AcqRel);
    }

    fn deck_set_cue_point(&self, deck: DeckId) {
        let state = &self.shared.decks[deck.index()];
        let total = state.total_frames.load(Ordering::Acquire);
        if total == 0 {
            return;
        }
        let cur = f64::from_bits(state.pos_frames_bits.load(Ordering::Acquire))
            .clamp(0.0, total.saturating_sub(1) as f64);
        state
            .cue_frame_bits
            .store(cur.to_bits(), Ordering::Release);
    }

    fn deck_jump_to_cue(&self, deck: DeckId) {
        let state = &self.shared.decks[deck.index()];
        let total = state.total_frames.load(Ordering::Acquire);
        if total == 0 {
            return;
        }
        let cue = f64::from_bits(state.cue_frame_bits.load(Ordering::Acquire))
            .clamp(0.0, total.saturating_sub(1) as f64);
        state
            .seek_target_frame_bits
            .store(cue.to_bits(), Ordering::Release);
        state
            .pos_frames_bits
            .store(cue.to_bits(), Ordering::Release);
        state.seek_epoch.fetch_add(1, Ordering::AcqRel);
    }

    fn deck_toggle_loop(&self, deck: DeckId) {
        let state = &self.shared.decks[deck.index()];
        let prev = state.loop_enabled.load(Ordering::Acquire);
        let next = !prev;
        state.loop_enabled.store(next, Ordering::Release);
        if next {
            let ls = state.loop_start_frame.load(Ordering::Acquire) as f64;
            let le = state.loop_end_frame.load(Ordering::Acquire) as f64;
            let cur = f64::from_bits(state.pos_frames_bits.load(Ordering::Acquire));
            if le > ls && (cur < ls || cur >= le) {
                state
                    .seek_target_frame_bits
                    .store(ls.to_bits(), Ordering::Release);
                state
                    .pos_frames_bits
                    .store(ls.to_bits(), Ordering::Release);
                state.seek_epoch.fetch_add(1, Ordering::AcqRel);
            }
        }
    }

    fn deck_set_loop_in(&self, deck: DeckId) {
        let state = &self.shared.decks[deck.index()];
        let total = state.total_frames.load(Ordering::Acquire);
        if total < 2 {
            return;
        }
        let pos = f64::from_bits(state.pos_frames_bits.load(Ordering::Acquire))
            .clamp(0.0, total.saturating_sub(1) as f64);
        let snapped = state
            .grid()
            .map(|g| snap_frame_to_beat(pos, g, total))
            .unwrap_or(pos);
        state
            .loop_in_frame_bits
            .store(snapped.to_bits(), Ordering::Release);
        if state.custom_loop_active.swap(false, Ordering::AcqRel) {
            state.loop_enabled.store(false, Ordering::Release);
            let ts = state.trim_start_frame.load(Ordering::Acquire);
            let te = state.trim_end_frame.load(Ordering::Acquire);
            state.loop_start_frame.store(ts, Ordering::Release);
            state.loop_end_frame.store(te, Ordering::Release);
            state
                .custom_loop_beats_bits
                .store(0.0f32.to_bits(), Ordering::Release);
            state.loop_epoch.fetch_add(1, Ordering::AcqRel);
        }
    }

    fn deck_set_loop_out(&self, deck: DeckId) {
        let state = &self.shared.decks[deck.index()];
        let total = state.total_frames.load(Ordering::Acquire);
        if total < 2 {
            return;
        }
        let grid = state.grid();
        let pos = f64::from_bits(state.pos_frames_bits.load(Ordering::Acquire))
            .clamp(0.0, total.saturating_sub(1) as f64);
        let armed_in = f64::from_bits(state.loop_in_frame_bits.load(Ordering::Acquire));
        let half_beat_or_small = grid
            .map(|g| frames_per_beat(g) * 0.5)
            .unwrap_or(MIN_UNQUANTIZED_LOOP_FRAMES as f64 * 0.5);

        let (raw_s, raw_e) = if armed_in.is_finite() && pos >= armed_in - half_beat_or_small {
            (armed_in, pos.max(armed_in + 1.0))
        } else if let Some(g) = grid {
            let start = snap_frame_to_beat(pos, g, total);
            (start, start + 4.0 * frames_per_beat(g))
        } else {
            (pos, pos + 2.0 * TARGET_SAMPLE_RATE as f64)
        };

        let Some((ls, le, beats)) = quantize_loop_range(raw_s, raw_e, grid, total) else {
            return;
        };
        state
            .loop_in_frame_bits
            .store((ls as f64).to_bits(), Ordering::Release);
        state.loop_start_frame.store(ls, Ordering::Release);
        state.loop_end_frame.store(le, Ordering::Release);
        state
            .custom_loop_beats_bits
            .store(beats.unwrap_or(0.0).to_bits(), Ordering::Release);
        state.custom_loop_active.store(true, Ordering::Release);
        state.loop_enabled.store(true, Ordering::Release);
        if le > ls && (pos < ls as f64 || pos >= le as f64) {
            let wrapped = ls as f64 + (pos - ls as f64).rem_euclid((le - ls) as f64);
            state
                .pos_frames_bits
                .store(wrapped.to_bits(), Ordering::Release);
        }
        state.loop_epoch.fetch_add(1, Ordering::AcqRel);
    }

    fn deck_set_custom_loop_range(&self, deck: DeckId, start_secs: f32, end_secs: f32) {
        let state = &self.shared.decks[deck.index()];
        let total = state.total_frames.load(Ordering::Acquire);
        if total < 2 || !start_secs.is_finite() || !end_secs.is_finite() {
            return;
        }
        let sr = TARGET_SAMPLE_RATE as f64;
        let Some((ls, le, beats)) =
            quantize_loop_range(start_secs as f64 * sr, end_secs as f64 * sr, state.grid(), total)
        else {
            return;
        };
        state
            .loop_in_frame_bits
            .store((ls as f64).to_bits(), Ordering::Release);
        state.loop_start_frame.store(ls, Ordering::Release);
        state.loop_end_frame.store(le, Ordering::Release);
        state
            .custom_loop_beats_bits
            .store(beats.unwrap_or(0.0).to_bits(), Ordering::Release);
        state.custom_loop_active.store(true, Ordering::Release);
        state.loop_enabled.store(true, Ordering::Release);
        let pos = f64::from_bits(state.pos_frames_bits.load(Ordering::Acquire));
        if le > ls && (pos < ls as f64 || pos >= le as f64) {
            let wrapped = ls as f64 + (pos - ls as f64).rem_euclid((le - ls) as f64);
            state
                .pos_frames_bits
                .store(wrapped.to_bits(), Ordering::Release);
        }
        state.loop_epoch.fetch_add(1, Ordering::AcqRel);
    }

    fn deck_scale_loop(&self, deck: DeckId, factor: f32) {
        if !factor.is_finite() || factor <= 0.0 {
            return;
        }
        let state = &self.shared.decks[deck.index()];
        let total = state.total_frames.load(Ordering::Acquire);
        if total < 2 {
            return;
        }
        let grid = state.grid();
        let pos = f64::from_bits(state.pos_frames_bits.load(Ordering::Acquire))
            .clamp(0.0, total.saturating_sub(1) as f64);

        if !state.custom_loop_active.load(Ordering::Acquire) {
            let (raw_s, raw_e) = if let Some(g) = grid {
                let start = snap_frame_to_beat(pos, g, total);
                let default_beats = if factor < 1.0 { 2.0 } else { 4.0 };
                (start, start + default_beats * frames_per_beat(g))
            } else {
                let default_secs = if factor < 1.0 { 1.0 } else { 2.0 };
                (pos, pos + default_secs * TARGET_SAMPLE_RATE as f64)
            };
            let Some((ls, le, beats)) = quantize_loop_range(raw_s, raw_e, grid, total) else {
                return;
            };
            state
                .loop_in_frame_bits
                .store((ls as f64).to_bits(), Ordering::Release);
            state.loop_start_frame.store(ls, Ordering::Release);
            state.loop_end_frame.store(le, Ordering::Release);
            state
                .custom_loop_beats_bits
                .store(beats.unwrap_or(0.0).to_bits(), Ordering::Release);
            state.custom_loop_active.store(true, Ordering::Release);
            state.loop_enabled.store(true, Ordering::Release);
            state.loop_epoch.fetch_add(1, Ordering::AcqRel);
            return;
        }

        let ls = state.loop_start_frame.load(Ordering::Acquire);
        let le = state.loop_end_frame.load(Ordering::Acquire);
        let cur_beats = f32::from_bits(state.custom_loop_beats_bits.load(Ordering::Acquire));

        let (new_le, new_beats) = if let Some(g) = grid && cur_beats > 0.0 {
            let target_beats = nearest_musical_beats(cur_beats as f64 * factor as f64);
            let fpb = frames_per_beat(g);
            let remaining = total.saturating_sub(ls);
            let chosen = if ((target_beats as f64) * fpb).round() as usize <= remaining {
                target_beats
            } else {
                MUSICAL_LOOP_BEATS
                    .iter()
                    .rev()
                    .copied()
                    .find(|&cand| ((cand as f64) * fpb).round() as usize <= remaining)
                    .unwrap_or(cur_beats)
            };
            let len = ((chosen as f64) * fpb).round().max(1.0) as usize;
            ((ls + len).min(total), chosen)
        } else {
            let cur_len = le.saturating_sub(ls).max(1) as f64;
            let min_len = MIN_UNQUANTIZED_LOOP_FRAMES.min(total);
            let scaled = (cur_len * factor as f64).round().max(min_len as f64) as usize;
            ((ls + scaled).min(total), 0.0)
        };

        if new_le <= ls {
            return;
        }
        state.loop_end_frame.store(new_le, Ordering::Release);
        state
            .custom_loop_beats_bits
            .store(new_beats.to_bits(), Ordering::Release);
        state.loop_enabled.store(true, Ordering::Release);
        if pos < ls as f64 || pos >= new_le as f64 {
            let wrapped = ls as f64 + (pos - ls as f64).rem_euclid((new_le - ls) as f64);
            state
                .pos_frames_bits
                .store(wrapped.to_bits(), Ordering::Release);
        }
        state.loop_epoch.fetch_add(1, Ordering::AcqRel);
    }

    fn deck_clear_custom_loop(&self, deck: DeckId) {
        let state = &self.shared.decks[deck.index()];
        let ts = state.trim_start_frame.load(Ordering::Acquire);
        let te = state.trim_end_frame.load(Ordering::Acquire);
        state.loop_enabled.store(false, Ordering::Release);
        state.custom_loop_active.store(false, Ordering::Release);
        state
            .loop_in_frame_bits
            .store(f64::NAN.to_bits(), Ordering::Release);
        state
            .custom_loop_beats_bits
            .store(0.0f32.to_bits(), Ordering::Release);
        state.loop_start_frame.store(ts, Ordering::Release);
        state.loop_end_frame.store(te, Ordering::Release);
        state.loop_epoch.fetch_add(1, Ordering::AcqRel);
    }

    fn deck_set_pitch(&self, deck: DeckId, pitch: f32) {
        if !pitch.is_finite() {
            return;
        }
        // Moving the follower's own fader intentionally takes back manual control.
        let _ = self.shared.sync_follower.compare_exchange(
            deck as u8,
            SYNC_OFF,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
        let clamped = pitch.clamp(MIN_PLAYBACK_SPEED, MAX_PLAYBACK_SPEED);
        self.shared.decks[deck.index()]
            .pitch_bits
            .store(clamped.to_bits(), Ordering::Release);
        self.shared.refresh_sync_pitch();
    }

    fn deck_set_gain(&self, deck: DeckId, gain: f32) {
        if !gain.is_finite() {
            return;
        }
        let clamped = gain.clamp(DECK_MIN_GAIN, DECK_MAX_GAIN);
        self.shared.decks[deck.index()]
            .gain_bits
            .store(clamped.to_bits(), Ordering::Relaxed);
    }

    fn deck_set_base_bpm(&self, deck: DeckId, bpm: Option<f32>) {
        let state = &self.shared.decks[deck.index()];
        let offset = state.grid().map_or(0.0, |g| g.offset_secs as f64);
        state.set_grid(bpm.and_then(|b| BeatGrid::new(b, offset)));
        self.shared.refresh_sync_pitch();
    }

    fn deck_set_grid(&self, deck: DeckId, grid: BeatGrid) {
        let state = &self.shared.decks[deck.index()];
        state.set_grid(
            BeatGrid::new(grid.bpm, grid.offset_secs as f64)
                .map(|g| g.with_downbeat(grid.downbeat)),
        );
        state.bpm_analyzing.store(false, Ordering::Release);
        self.shared.refresh_sync_pitch();
    }

    fn deck_set_bpm_analyzing(&self, deck: DeckId, analyzing: bool) {
        self.shared.decks[deck.index()]
            .bpm_analyzing
            .store(analyzing, Ordering::Release);
    }

    fn deck_set_nudge_multiplier(&self, deck: DeckId, multiplier: f32) {
        let clamped = if multiplier.is_finite() && multiplier > 0.0 {
            multiplier.clamp(DECK_NUDGE_MIN_MULTIPLIER, DECK_NUDGE_MAX_MULTIPLIER)
        } else {
            1.0
        };
        self.shared.decks[deck.index()]
            .nudge_multiplier_bits
            .store(clamped.to_bits(), Ordering::Relaxed);
    }

    fn deck_sync_to_other(&self, deck: DeckId) -> bool {
        if self
            .shared
            .sync_follower
            .compare_exchange(deck as u8, SYNC_OFF, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            return true;
        }
        let i = deck.index();
        if self.shared.decks.iter().any(|d| {
            d.total_frames.load(Ordering::Acquire) == 0 || d.bpm_analyzing.load(Ordering::Acquire)
        }) || self.shared.matched_pitch(i).is_none()
        {
            return false;
        }
        self.shared
            .sync_follower
            .store(deck as u8, Ordering::Release);
        self.shared.refresh_sync_pitch();
        true
    }

    fn deck_set_eq(&self, deck: DeckId, band: EqBand, db: f32) {
        if !db.is_finite() {
            return;
        }
        let clamped = db.clamp(EQ_MIN_DB, EQ_MAX_DB);
        let state = &self.shared.decks[deck.index()];
        match band {
            EqBand::High => state.eq_high_bits.store(clamped.to_bits(), Ordering::Relaxed),
            EqBand::Mid => state.eq_mid_bits.store(clamped.to_bits(), Ordering::Relaxed),
            EqBand::Low => state.eq_low_bits.store(clamped.to_bits(), Ordering::Relaxed),
        }
    }

    fn deck_toggle_eq_kill(&self, deck: DeckId, band: EqBand) {
        let state = &self.shared.decks[deck.index()];
        let flag = match band {
            EqBand::High => &state.kill_high,
            EqBand::Mid => &state.kill_mid,
            EqBand::Low => &state.kill_low,
        };
        let prev = flag.load(Ordering::Relaxed);
        flag.store(!prev, Ordering::Relaxed);
    }

    fn deck_set_filter(&self, deck: DeckId, value: f32) {
        if !value.is_finite() {
            return;
        }
        let clamped = value.clamp(-1.0, 1.0);
        self.shared.decks[deck.index()]
            .filter_bits
            .store(clamped.to_bits(), Ordering::Relaxed);
    }

    fn deck_toggle_echo_out(&self, deck: DeckId) {
        let flag = &self.shared.decks[deck.index()].echo_out;
        let prev = flag.load(Ordering::Acquire);
        flag.store(!prev, Ordering::Release);
    }

    fn deck_toggle_key_lock(&self, deck: DeckId) {
        let flag = &self.shared.decks[deck.index()].key_lock;
        let prev = flag.load(Ordering::Acquire);
        flag.store(!prev, Ordering::Release);
    }

    fn deck_toggle_pfl(&self, deck: DeckId) {
        self.shared.decks[deck.index()]
            .pfl_cue
            .fetch_xor(true, Ordering::AcqRel);
    }

    fn deck_set_loop_roll(&self, deck: DeckId, beats: Option<f32>) {
        let state = &self.shared.decks[deck.index()];
        let prev_beats = f32::from_bits(state.roll_beats_bits.load(Ordering::Acquire));
        if let Some(b) = beats.filter(|b| b.is_finite() && *b > 0.0) {
            let clamped = b.clamp(0.0625, 16.0);
            if prev_beats <= 0.0 {
                let anchor = f64::from_bits(state.pos_frames_bits.load(Ordering::Acquire));
                state
                    .roll_anchor_frame_bits
                    .store(anchor.to_bits(), Ordering::Release);
            }
            state
                .roll_beats_bits
                .store(clamped.to_bits(), Ordering::Release);
            state.roll_epoch.fetch_add(1, Ordering::AcqRel);
        } else if prev_beats > 0.0 {
            state
                .roll_beats_bits
                .store(0.0f32.to_bits(), Ordering::Release);
            state.roll_epoch.fetch_add(1, Ordering::AcqRel);
        }
    }

    fn deck_snapshot(&self, deck: DeckId) -> DeckSnapshot {
        let state = &self.shared.decks[deck.index()];
        let sr = TARGET_SAMPLE_RATE as f64;
        let (sound_id, title) = state
            .loaded_sound
            .read()
            .ok()
            .and_then(|g| g.as_ref().map(|s| (Some(s.id.clone()), Some(s.title.clone()))))
            .unwrap_or((None, None));
        let total = state.total_frames.load(Ordering::Acquire);
        let ts = state.trim_start_frame.load(Ordering::Acquire);
        let te = state.trim_end_frame.load(Ordering::Acquire);
        let ls = state.loop_start_frame.load(Ordering::Acquire);
        let le = state.loop_end_frame.load(Ordering::Acquire);
        let custom_loop = state.custom_loop_active.load(Ordering::Acquire);
        let armed_in = f64::from_bits(state.loop_in_frame_bits.load(Ordering::Acquire));
        let loop_beats_raw = f32::from_bits(state.custom_loop_beats_bits.load(Ordering::Acquire));
        let loop_start_secs = if custom_loop {
            Some((ls as f64 / sr) as f32)
        } else if armed_in.is_finite() {
            Some((armed_in / sr) as f32)
        } else {
            None
        };
        let loop_end_secs = custom_loop.then_some((le as f64 / sr) as f32);
        let loop_beats = (custom_loop && loop_beats_raw > 0.0).then_some(loop_beats_raw);
        let pos_frames = f64::from_bits(state.pos_frames_bits.load(Ordering::Acquire));
        let cue_frames = f64::from_bits(state.cue_frame_bits.load(Ordering::Acquire));
        let pitch = state.pitch();
        let nudge_multiplier = state.nudge_multiplier();
        let synced = self.shared.sync_follower.load(Ordering::Acquire) == deck as u8;
        let master = &self.shared.decks[deck.other().index()];
        let effective_pitch = if synced
            && nudge_multiplier == 1.0
            && state.is_playing.load(Ordering::Acquire)
            && master.is_playing.load(Ordering::Acquire)
        {
            pitch * master.nudge_multiplier()
        } else {
            pitch * nudge_multiplier
        };
        let grid = state.grid();
        let base_bpm = grid.map(|g| g.bpm);
        let dsp = state.dsp_params();

        DeckSnapshot {
            sound_id,
            title,
            duration_secs: (total as f64 / sr) as f32,
            position_secs: (pos_frames / sr) as f32,
            cue_secs: (cue_frames / sr) as f32,
            trim_start_secs: (ts as f64 / sr) as f32,
            trim_end_secs: (te as f64 / sr) as f32,
            is_playing: state.is_playing.load(Ordering::Acquire),
            loop_enabled: state.loop_enabled.load(Ordering::Acquire),
            loop_start_secs,
            loop_end_secs,
            loop_beats,
            pitch,
            gain: state.gain(),
            peak_level: f32::from_bits(state.peak_level_bits.load(Ordering::Relaxed)),
            base_bpm,
            beat_offset_secs: grid.map_or(0.0, |grid| grid.offset_secs),
            downbeat: grid.and_then(|grid| grid.downbeat),
            synced,
            effective_bpm: base_bpm.map(|b| b * effective_pitch),
            bpm_analyzing: state.bpm_analyzing.load(Ordering::Acquire),
            nudge_multiplier,
            eq_high_db: dsp.eq_high_db,
            eq_mid_db: dsp.eq_mid_db,
            eq_low_db: dsp.eq_low_db,
            kill_high: dsp.kill_high,
            kill_mid: dsp.kill_mid,
            kill_low: dsp.kill_low,
            filter: dsp.filter,
            echo_out: dsp.echo_out,
            key_lock: state.key_lock.load(Ordering::Acquire),
            pfl_cue: state.pfl_cue.load(Ordering::Acquire),
            loop_roll_beats: state.loop_roll_beats(),
        }
    }

    fn set_crossfader(&self, value: f32) {
        if !value.is_finite() {
            return;
        }
        let clamped = value.clamp(-1.0, 1.0);
        self.shared
            .crossfader_bits
            .store(clamped.to_bits(), Ordering::Relaxed);
    }

    fn crossfader(&self) -> f32 {
        self.shared.crossfader()
    }

    fn any_deck_playing(&self) -> bool {
        self.shared.any_deck_playing()
    }

    fn fx_snapshot(&self, unit: FxUnitId) -> FxUnitParams {
        self.shared.fx_units[unit.index()].snapshot()
    }

    fn fx_set_enabled(&self, unit: FxUnitId, enabled: bool) {
        self.shared.fx_units[unit.index()]
            .enabled
            .store(enabled, Ordering::Release);
    }

    fn fx_toggle_enabled(&self, unit: FxUnitId) {
        let state = &self.shared.fx_units[unit.index()];
        let prev = state.enabled.load(Ordering::Acquire);
        state.enabled.store(!prev, Ordering::Release);
    }

    fn fx_set_effect(&self, unit: FxUnitId, effect: FxEffectType) {
        self.shared.fx_units[unit.index()]
            .effect
            .store(effect as u8, Ordering::Release);
    }

    fn fx_set_route(&self, unit: FxUnitId, route: FxRoute) {
        self.shared.fx_units[unit.index()]
            .route
            .store(route as u8, Ordering::Release);
    }

    fn fx_set_wet(&self, unit: FxUnitId, wet: f32) {
        let clamped = if wet.is_finite() {
            wet.clamp(0.0, 1.0)
        } else {
            0.0
        };
        self.shared.fx_units[unit.index()]
            .wet_bits
            .store(clamped.to_bits(), Ordering::Relaxed);
    }

    fn fx_set_decay(&self, unit: FxUnitId, decay: f32) {
        let clamped = if decay.is_finite() {
            decay.clamp(FX_REVERB_MIN_DECAY, FX_REVERB_MAX_DECAY)
        } else {
            0.65
        };
        self.shared.fx_units[unit.index()]
            .decay_bits
            .store(clamped.to_bits(), Ordering::Relaxed);
    }

    fn fx_set_echo_beats(&self, unit: FxUnitId, beats: f32) {
        let snapped = snap_echo_beats(beats);
        self.shared.fx_units[unit.index()]
            .echo_beats_bits
            .store(snapped.to_bits(), Ordering::Relaxed);
    }
}

fn device_display_name(dev: &cpal::Device) -> Option<String> {
    dev.description().ok().map(|d| d.name().to_string())
}

/// Enumerates system audio input/output devices cleanly without panicking.
pub fn enumerate_cpal_devices() -> AudioDeviceList {
    let host = cpal::default_host();
    let mut input_devices = Vec::new();
    let mut output_devices = Vec::new();

    if let Ok(devs) = host.input_devices() {
        for dev in devs {
            if let Some(name) = device_display_name(&dev) {
                input_devices.push(name);
            }
        }
    }
    if let Ok(devs) = host.output_devices() {
        for dev in devs {
            if let Some(name) = device_display_name(&dev) {
                output_devices.push(name);
            }
        }
    }
    AudioDeviceList {
        input_devices,
        output_devices,
    }
}

struct ActiveStreams {
    _mic_input: Option<Stream>,
    _virtual_mic_output: Option<Stream>,
    _headphones_output: Option<Stream>,
}

fn audio_manager_loop(
    shared: Arc<SharedMixerState>,
    rx: mpsc::Receiver<MixerCommand>,
    initial_cfg: AudioRoutingConfig,
) {
    let mut current_cfg = initial_cfg;
    let mut streams = rebuild_streams(&shared, &current_cfg);
    let mut last_tick = Instant::now();
    let mut last_fps_tick = Instant::now();
    let mut prev_in_frames = shared.mic_in_frames_total.load(Ordering::Relaxed);
    let mut prev_out_frames = shared.vmic_out_frames_total.load(Ordering::Relaxed);

    loop {
        let timeout = if shared.leader_stream.load(Ordering::Acquire) == LEADER_FALLBACK
            && (shared.is_playing.load(Ordering::Acquire) || shared.any_deck_playing())
        {
            Duration::from_millis(16)
        } else {
            Duration::from_millis(250)
        };

        match rx.recv_timeout(timeout) {
            Ok(MixerCommand::ApplyConfig(next_cfg)) => {
                current_cfg = next_cfg;
                // Always rebuild streams on explicit ApplyConfig so "Apply & Restart Streams"
                // recovers dead/stale streams even when device names are unchanged.
                // Drop old streams before opening replacements so WASAPI releases handles.
                drop(streams);
                streams = rebuild_streams(&shared, &current_cfg);
                prev_in_frames = shared.mic_in_frames_total.load(Ordering::Relaxed);
                prev_out_frames = shared.vmic_out_frames_total.load(Ordering::Relaxed);
                last_fps_tick = Instant::now();
            }
            Ok(MixerCommand::Shutdown) | Err(RecvTimeoutError::Disconnected) => {
                drop(streams);
                break;
            }
            Err(RecvTimeoutError::Timeout) => {}
        }

        let now = Instant::now();
        let dt = now.saturating_duration_since(last_tick).as_secs_f64();
        last_tick = now;

        let fps_elapsed = now.saturating_duration_since(last_fps_tick).as_secs_f64();
        if fps_elapsed >= 0.5 {
            let cur_in = shared.mic_in_frames_total.load(Ordering::Relaxed);
            let cur_out = shared.vmic_out_frames_total.load(Ordering::Relaxed);
            let in_fps = (cur_in.saturating_sub(prev_in_frames) as f64 / fps_elapsed).round() as u32;
            let out_fps =
                (cur_out.saturating_sub(prev_out_frames) as f64 / fps_elapsed).round() as u32;
            shared.measured_mic_in_fps.store(in_fps, Ordering::Relaxed);
            shared.measured_vmic_out_fps.store(out_fps, Ordering::Relaxed);
            prev_in_frames = cur_in;
            prev_out_frames = cur_out;
            last_fps_tick = now;
        }

        if shared.leader_stream.load(Ordering::Acquire) == LEADER_FALLBACK {
            if shared.is_playing.load(Ordering::Acquire)
                && !shared.scrub_paused.load(Ordering::Acquire)
            {
                advance_fallback_clock(&shared, dt);
            }
            for deck in &shared.decks {
                if deck.is_playing.load(Ordering::Acquire) {
                    advance_deck_fallback_clock(deck, dt);
                }
            }
            sync_fallback_pair(&shared);
        }
    }
}

fn advance_deck_fallback_clock(deck: &SharedDeckState, dt_secs: f64) {
    let total = deck.total_frames.load(Ordering::Acquire);
    if total == 0 {
        deck.is_playing.store(false, Ordering::Release);
        return;
    }

    let speed = deck.effective_pitch() as f64;
    let cur = f64::from_bits(deck.pos_frames_bits.load(Ordering::Acquire));
    let next = cur + dt_secs * TARGET_SAMPLE_RATE as f64 * speed;
    let loop_enabled = deck.loop_enabled.load(Ordering::Acquire);
    if loop_enabled {
        let ls = deck.loop_start_frame.load(Ordering::Acquire) as f64;
        let le = deck.loop_end_frame.load(Ordering::Acquire) as f64;
        if le > ls {
            let wrapped = ls + (next - ls).rem_euclid(le - ls);
            deck.pos_frames_bits
                .store(wrapped.to_bits(), Ordering::Release);
            return;
        }
    }

    if next >= total as f64 {
        deck.is_playing.store(false, Ordering::Release);
        deck.pos_frames_bits
            .store((total as f64).to_bits(), Ordering::Release);
    } else {
        deck.pos_frames_bits
            .store(next.to_bits(), Ordering::Release);
    }
}

fn advance_fallback_clock(shared: &SharedMixerState, dt_secs: f64) {
    let frame_count = shared.active_frame_count.load(Ordering::Acquire);
    if frame_count == 0 {
        shared.is_playing.store(false, Ordering::Release);
        return;
    }

    let speed = shared.speed() as f64;
    let cur = f64::from_bits(shared.playback_pos_frames_bits.load(Ordering::Acquire));
    let next = cur + dt_secs * TARGET_SAMPLE_RATE as f64 * speed;
    if next >= frame_count as f64 {
        shared.is_playing.store(false, Ordering::Release);
        shared.active_frame_count.store(0, Ordering::Release);
        if let Ok(mut id_guard) = shared.active_sound_id.try_write() {
            *id_guard = None;
        }
        shared
            .playback_pos_frames_bits
            .store(0.0f64.to_bits(), Ordering::Release);
        shared
            .progress_bits
            .store(0.0f32.to_bits(), Ordering::Release);
    } else {
        let progress = (next as f32 / frame_count as f32).clamp(0.0, 1.0);
        shared
            .playback_pos_frames_bits
            .store(next.to_bits(), Ordering::Release);
        shared
            .progress_bits
            .store(progress.to_bits(), Ordering::Release);
    }
}

fn find_input_device(
    host: &cpal::Host,
    requested_name: Option<&str>,
    allow_default: bool,
) -> (Option<cpal::Device>, Option<String>, Option<String>) {
    match requested_name {
        Some(name) => {
            if let Ok(mut devs) = host.input_devices()
                && let Some(dev) =
                    devs.find(|d| device_display_name(d).as_deref() == Some(name))
            {
                return (Some(dev), Some(name.to_string()), None);
            }
            (
                None,
                None,
                Some(format!("Physical Mic '{name}' was not found or is disconnected.")),
            )
        }
        None if allow_default => match host.default_input_device() {
            Some(dev) => {
                let dev_name =
                    device_display_name(&dev).unwrap_or_else(|| "Default Input".to_string());
                (Some(dev), Some(format!("{dev_name} (Default)")), None)
            }
            None => (
                None,
                None,
                Some("No default physical microphone input device detected.".to_string()),
            ),
        },
        None => (None, None, None),
    }
}

fn find_output_device(
    host: &cpal::Host,
    requested_name: Option<&str>,
    allow_default: bool,
    role_label: &str,
) -> (Option<cpal::Device>, Option<String>, Option<String>) {
    match requested_name {
        Some(name) => {
            if let Ok(mut devs) = host.output_devices()
                && let Some(dev) =
                    devs.find(|d| device_display_name(d).as_deref() == Some(name))
            {
                return (Some(dev), Some(name.to_string()), None);
            }
            (
                None,
                None,
                Some(format!("{role_label} '{name}' was not found or is disconnected.")),
            )
        }
        None if allow_default => match host.default_output_device() {
            Some(dev) => {
                let dev_name =
                    device_display_name(&dev).unwrap_or_else(|| "Default Output".to_string());
                (Some(dev), Some(format!("{dev_name} (Default)")), None)
            }
            None => (
                None,
                None,
                Some(format!("No default {role_label} device detected.")),
            ),
        },
        None => (
            None,
            None,
            Some(format!(
                "{role_label} is not selected. Open Settings (Gear icon) to choose one."
            )),
        ),
    }
}

fn rebuild_streams(shared: &Arc<SharedMixerState>, cfg: &AudioRoutingConfig) -> ActiveStreams {
    shared.stream_rebuild_count.fetch_add(1, Ordering::AcqRel);
    shared.mic_ring.clear();
    shared.mic_in_frames_total.store(0, Ordering::Relaxed);
    shared.vmic_out_frames_total.store(0, Ordering::Relaxed);
    shared.measured_mic_in_fps.store(0, Ordering::Relaxed);
    shared.measured_vmic_out_fps.store(0, Ordering::Relaxed);
    let host = cpal::default_host();
    let mut warnings: Vec<String> = Vec::new();

    // 1. Headphones / Local Monitoring Output (falls back to system default output if unset).
    let (hp_dev, mut hp_label, hp_warn) = find_output_device(
        &host,
        cfg.headphones_output_device.as_deref(),
        true,
        "Headphones output",
    );
    if let Some(w) = hp_warn {
        warnings.push(w);
    }

    // 2. Virtual Mic / Voice Injection Output (must be selected explicitly so we don't hijack speakers).
    let (vmic_dev, mut vmic_label, vmic_warn) = find_output_device(
        &host,
        cfg.virtual_mic_output_device.as_deref(),
        false,
        "Virtual Mic output",
    );
    if let Some(w) = vmic_warn {
        warnings.push(w);
    }

    // 3. Physical Mic Input (opened whenever Virtual Mic output & passthrough are active).
    let need_mic_input = vmic_dev.is_some() && cfg.mic_passthrough_enabled;
    let (mic_dev, mut mic_label, mic_warn) = find_input_device(
        &host,
        cfg.physical_mic_device.as_deref(),
        need_mic_input,
    );
    if let Some(w) = mic_warn {
        warnings.push(w);
    }

    // Check before opening output streams so we never open two competing streams on the same device.
    let shares_cable = hp_dev.as_ref().zip(vmic_dev.as_ref()).is_some_and(|(hp, cable)| {
        match (hp.id(), cable.id()) {
            (Ok(a), Ok(b)) => a == b,
            _ => device_display_name(hp) == device_display_name(cable),
        }
    });
    if shares_cable {
        warnings.push(
            "Both outputs share one device: using a single combined stream to avoid choppy/doubled audio. PFL is disabled; select a separate Headphones Output in Settings.".into(),
        );
    }

    // Open Physical Mic input BEFORE Virtual Mic output so `shared.mic_sample_rate` is set first.
    let mic_input_stream = if need_mic_input {
        mic_dev.and_then(|dev| match open_mic_input_stream(&dev, Arc::clone(shared)) {
            Ok((stream, rate, ch, fmt)) => {
                if let Some(ref mut label) = mic_label {
                    *label = format!("{label} ({rate} Hz, {ch} ch, {fmt})");
                }
                Some(stream)
            }
            Err(err) => {
                warnings.push(format!("Failed to open Physical Mic input: {err}"));
                mic_label = None;
                None
            }
        })
    } else {
        mic_label = None;
        None
    };

    let virtual_mic_stream = vmic_dev.and_then(|dev| {
        match open_output_stream(&dev, Arc::clone(shared), OutputRole::VirtualMic, shares_cable) {
            Ok((stream, rate, ch, fmt)) => {
                if let Some(ref mut label) = vmic_label {
                    *label = format!("{label} ({rate} Hz, {ch} ch, {fmt})");
                }
                Some(stream)
            }
            Err(err) => {
                warnings.push(format!("Failed to open Virtual Mic output: {err}"));
                vmic_label = None;
                None
            }
        }
    });

    let headphones_stream = if shares_cable && virtual_mic_stream.is_some() {
        hp_label = vmic_label.as_ref().map(|l| format!("{l} (Combined)"));
        None
    } else {
        hp_dev.and_then(|dev| {
            let role = OutputRole::Headphones { shares_cable };
            match open_output_stream(&dev, Arc::clone(shared), role, false) {
                Ok((stream, rate, ch, fmt)) => {
                    if let Some(ref mut label) = hp_label {
                        *label = format!("{label} ({rate} Hz, {ch} ch, {fmt})");
                    }
                    Some(stream)
                }
                Err(err) => {
                    warnings.push(format!("Failed to open Headphones output: {err}"));
                    hp_label = None;
                    None
                }
            }
        })
    };

    let leader = if headphones_stream.is_some() {
        LEADER_HEADPHONES
    } else if virtual_mic_stream.is_some() {
        LEADER_VIRTUAL_MIC
    } else {
        LEADER_FALLBACK
    };
    shared.leader_stream.store(leader, Ordering::Release);

    let has_warning = !warnings.is_empty();
    let summary = if has_warning {
        warnings[0].clone()
    } else {
        "Audio engine active (dual routing ready).".to_string()
    };

    if let Ok(mut status_guard) = shared.status.write() {
        *status_guard = AudioEngineStatus {
            backend_name: "Software Mixer + Loopback",
            has_warning,
            summary,
            warnings,
            active_mic_input: mic_label,
            active_virtual_mic_output: vmic_label,
            active_headphones_output: hp_label,
            mic_ring_fill_ms: 0.0,
            measured_mic_in_fps: 0,
            measured_vmic_out_fps: 0,
        };
    }

    ActiveStreams {
        _mic_input: mic_input_stream,
        _virtual_mic_output: virtual_mic_stream,
        _headphones_output: headphones_stream,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum OutputRole {
    Headphones { shares_cable: bool },
    VirtualMic,
}

impl OutputRole {
    #[inline]
    fn leader_id(self) -> u8 {
        match self {
            OutputRole::Headphones { .. } => LEADER_HEADPHONES,
            OutputRole::VirtualMic => LEADER_VIRTUAL_MIC,
        }
    }
}

fn open_mic_input_stream(
    device: &cpal::Device,
    shared: Arc<SharedMixerState>,
) -> anyhow::Result<(Stream, u32, u16, SampleFormat)> {
    let supported = device
        .default_input_config()
        .context("failed to query default input format")?;
    let sample_format = supported.sample_format();
    let stream_cfg: StreamConfig = supported.into();
    let rate = stream_cfg.sample_rate.max(1);
    let ch = stream_cfg.channels.max(1);
    shared.mic_sample_rate.store(rate, Ordering::Release);

    let stream = match sample_format {
        SampleFormat::F32 => build_mic_input_typed::<f32>(device, &stream_cfg, shared)?,
        SampleFormat::I16 => build_mic_input_typed::<i16>(device, &stream_cfg, shared)?,
        SampleFormat::U16 => build_mic_input_typed::<u16>(device, &stream_cfg, shared)?,
        SampleFormat::I24 => build_mic_input_typed::<cpal::I24>(device, &stream_cfg, shared)?,
        SampleFormat::U24 => build_mic_input_typed::<cpal::U24>(device, &stream_cfg, shared)?,
        SampleFormat::I32 => build_mic_input_typed::<i32>(device, &stream_cfg, shared)?,
        SampleFormat::U32 => build_mic_input_typed::<u32>(device, &stream_cfg, shared)?,
        SampleFormat::F64 => build_mic_input_typed::<f64>(device, &stream_cfg, shared)?,
        SampleFormat::I8 => build_mic_input_typed::<i8>(device, &stream_cfg, shared)?,
        SampleFormat::U8 => build_mic_input_typed::<u8>(device, &stream_cfg, shared)?,
        other => anyhow::bail!("unsupported input sample format: {other:?}"),
    };
    stream.play().context("failed to start mic input stream")?;
    Ok((stream, rate, ch, sample_format))
}

fn build_mic_input_typed<T>(
    device: &cpal::Device,
    config: &StreamConfig,
    shared: Arc<SharedMixerState>,
) -> anyhow::Result<Stream>
where
    T: SizedSample,
    f32: FromSample<T>,
{
    let in_channels = config.channels.max(1) as usize;

    let stream = device
        .build_input_stream(
            *config,
            move |data: &[T], _| {
                let frame_count = data.len() / in_channels;
                shared
                    .mic_in_frames_total
                    .fetch_add(frame_count as u64, Ordering::Relaxed);
                if !shared.mic_passthrough_enabled.load(Ordering::Relaxed) {
                    return;
                }
                push_mic_samples(&shared.mic_ring, data, in_channels);
            },
            |err| {
                tracing::warn!("Mic input stream error: {err}");
            },
            None,
        )
        .context("failed to build mic input stream")?;

    Ok(stream)
}

/// Selects a stable ~21 ms output buffer size clamped to driver bounds (`None` when fixed sizes aren't supported).
fn preferred_output_buffer_frames_from_range(sample_rate: u32, min: u32, max: u32) -> u32 {
    let target = if sample_rate >= 88_200 { 2048 } else { 1024 };
    target.clamp(min.min(max), max)
}

fn preferred_output_buffer_frames(supported: &cpal::SupportedStreamConfig) -> Option<u32> {
    match supported.buffer_size() {
        cpal::SupportedBufferSize::Range { min, max } => Some(
            preferred_output_buffer_frames_from_range(supported.sample_rate(), *min, *max),
        ),
        cpal::SupportedBufferSize::Unknown => None,
    }
}

/// Combines Virtual Mic and Headphones volume on a single shared endpoint without doubling gain.
#[inline]
fn combined_stream_gain(mic_on: bool, mic_vol: f32, hp_on: bool, hp_vol: f32) -> (bool, f32) {
    match (mic_on, hp_on) {
        (true, true) => (true, mic_vol.max(hp_vol)),
        (true, false) => (true, mic_vol),
        (false, true) => (true, hp_vol),
        (false, false) => (false, 0.0),
    }
}

fn open_output_stream_with_cfg(
    device: &cpal::Device,
    stream_cfg: &StreamConfig,
    sample_format: SampleFormat,
    shared: Arc<SharedMixerState>,
    role: OutputRole,
    combine_hp_gain: bool,
) -> anyhow::Result<Stream> {
    match sample_format {
        SampleFormat::F32 => {
            build_output_typed::<f32>(device, stream_cfg, shared, role, combine_hp_gain)
        }
        SampleFormat::I16 => {
            build_output_typed::<i16>(device, stream_cfg, shared, role, combine_hp_gain)
        }
        SampleFormat::U16 => {
            build_output_typed::<u16>(device, stream_cfg, shared, role, combine_hp_gain)
        }
        SampleFormat::I24 => {
            build_output_typed::<cpal::I24>(device, stream_cfg, shared, role, combine_hp_gain)
        }
        SampleFormat::U24 => {
            build_output_typed::<cpal::U24>(device, stream_cfg, shared, role, combine_hp_gain)
        }
        SampleFormat::I32 => {
            build_output_typed::<i32>(device, stream_cfg, shared, role, combine_hp_gain)
        }
        SampleFormat::U32 => {
            build_output_typed::<u32>(device, stream_cfg, shared, role, combine_hp_gain)
        }
        SampleFormat::F64 => {
            build_output_typed::<f64>(device, stream_cfg, shared, role, combine_hp_gain)
        }
        SampleFormat::I8 => {
            build_output_typed::<i8>(device, stream_cfg, shared, role, combine_hp_gain)
        }
        SampleFormat::U8 => {
            build_output_typed::<u8>(device, stream_cfg, shared, role, combine_hp_gain)
        }
        other => anyhow::bail!("unsupported output sample format: {other:?}"),
    }
}

fn open_output_stream(
    device: &cpal::Device,
    shared: Arc<SharedMixerState>,
    role: OutputRole,
    combine_hp_gain: bool,
) -> anyhow::Result<(Stream, u32, u16, SampleFormat)> {
    let supported = device
        .default_output_config()
        .context("failed to query default output format")?;
    let sample_format = supported.sample_format();
    let preferred_buf = preferred_output_buffer_frames(&supported);
    let mut stream_cfg: StreamConfig = supported.into();
    let rate = stream_cfg.sample_rate.max(1);
    let ch = stream_cfg.channels.max(1);

    let stream = if let Some(frames) = preferred_buf {
        stream_cfg.buffer_size = cpal::BufferSize::Fixed(frames);
        match open_output_stream_with_cfg(
            device,
            &stream_cfg,
            sample_format,
            Arc::clone(&shared),
            role,
            combine_hp_gain,
        ) {
            Ok(s) => s,
            Err(err) => {
                tracing::debug!(
                    "Driver rejected fixed output buffer ({frames} frames): {err}; falling back to default"
                );
                stream_cfg.buffer_size = cpal::BufferSize::Default;
                open_output_stream_with_cfg(
                    device,
                    &stream_cfg,
                    sample_format,
                    shared,
                    role,
                    combine_hp_gain,
                )?
            }
        }
    } else {
        open_output_stream_with_cfg(
            device,
            &stream_cfg,
            sample_format,
            shared,
            role,
            combine_hp_gain,
        )?
    };
    stream.play().context("failed to start output stream")?;
    Ok((stream, rate, ch, sample_format))
}

/// Selected once per deck and output buffer. PFL replaces the master send
/// for this deck only. The transport must keep running on both outputs.
#[derive(Clone, Copy)]
enum DeckRoute {
    Master(f32),
    Cue(f32),
    Muted,
}

impl DeckRoute {
    fn new(role: OutputRole, pfl: bool, deck_gain: f32, xfade_gain: f32) -> Self {
        match (pfl, role) {
            (false, _) => Self::Master(deck_gain * xfade_gain),
            (
                true,
                OutputRole::Headphones {
                    shares_cable: false,
                },
            ) => Self::Cue(deck_gain),
            (true, _) => Self::Muted,
        }
    }

    // Keep preview audio out of the post-fader echo buffer as well.
    fn master_gain(self) -> f32 {
        match self {
            Self::Master(gain) => gain,
            Self::Cue(_) | Self::Muted => 0.0,
        }
    }

    #[cfg(test)]
    #[inline]
    fn mix(self, pre: (f32, f32), master: (f32, f32), volume: f32) -> (f32, f32) {
        let (l, r) = match self {
            Self::Master(_) => master,
            Self::Cue(cue_gain) => (pre.0 * cue_gain, pre.1 * cue_gain),
            // Even a zero master gain can still leave an audible echo tail.
            Self::Muted => return (0.0, 0.0),
        };
        (l * volume, r * volume)
    }
}

#[inline]
fn resolve_fx_bpm(route: FxRoute, deck_eff_bpm: [Option<f32>; 2], deck_playing: [bool; 2]) -> f32 {
    match route {
        FxRoute::DeckA => deck_eff_bpm[0].unwrap_or(120.0),
        FxRoute::DeckB => deck_eff_bpm[1].unwrap_or(120.0),
        FxRoute::Master => {
            if deck_playing[0]
                && let Some(b) = deck_eff_bpm[0]
            {
                b
            } else if deck_playing[1]
                && let Some(b) = deck_eff_bpm[1]
            {
                b
            } else {
                deck_eff_bpm[0].or(deck_eff_bpm[1]).unwrap_or(120.0)
            }
        }
    }
}

#[inline]
fn apply_fx_units_to_buses(
    fx_units: &mut [StereoFxUnit; 2],
    fx_params: &[FxUnitParams; 2],
    fx_bpms: &[f32; 2],
    bus_a: (f32, f32),
    bus_b: (f32, f32),
) -> (f32, f32) {
    let mut a = bus_a;
    let mut b = bus_b;
    for i in 0..2 {
        if fx_params[i].route == FxRoute::DeckA {
            a = fx_units[i].process(a.0, a.1, &fx_params[i], fx_bpms[i]);
        }
    }
    for i in 0..2 {
        if fx_params[i].route == FxRoute::DeckB {
            b = fx_units[i].process(b.0, b.1, &fx_params[i], fx_bpms[i]);
        }
    }
    let mut master = (a.0 + b.0, a.1 + b.1);
    for i in 0..2 {
        if fx_params[i].route == FxRoute::Master {
            master = fx_units[i].process(master.0, master.1, &fx_params[i], fx_bpms[i]);
        }
    }
    master
}

fn build_output_typed<T>(
    device: &cpal::Device,
    config: &StreamConfig,
    shared: Arc<SharedMixerState>,
    role: OutputRole,
    combine_hp_gain: bool,
) -> anyhow::Result<Stream>
where
    T: SizedSample + FromSample<f32>,
{
    let out_channels = config.channels.max(1) as usize;
    let out_rate = config.sample_rate.max(1) as f64;
    let base_rate_step = TARGET_SAMPLE_RATE as f64 / out_rate;
    let role_leader_id = role.leader_id();

    let mut track_state = StreamTrackState::new_synced(out_rate, &shared);
    let mut deck_states = [
        StreamDeckState::new(out_rate),
        StreamDeckState::new(out_rate),
    ];
    let mut fx_units = [
        StereoFxUnit::new(out_rate),
        StereoFxUnit::new(out_rate),
    ];

    let mut mic_resampler = MicPassthroughResampler::new();
    let mut pitch_smoother = PitchSmoother::new(shared.speed() as f64, out_rate);

    let stream = device
        .build_output_stream(
            *config,
            move |output: &mut [T], _| {
                // 1. Synchronize active soundboard voices & dual DJ decks.
                track_state.sync_from_shared(&shared);
                let had_tracks_before_buffer = !track_state.local_tracks.is_empty();
                let before_primary_id = track_state.local_tracks.last().map(|t| t.instance_id);

                let mut deck_playing = [false; 2];
                let mut deck_loop = [false; 2];
                let mut deck_key_lock = [false; 2];
                let mut deck_pfl = [false; 2];
                let mut deck_gain = [1.0f32; 2];
                let mut deck_dsp_params = [DeckDspParams::default(); 2];
                for i in 0..2 {
                    deck_states[i].sync_from_shared(&shared.decks[i]);
                    deck_playing[i] = shared.decks[i].is_playing.load(Ordering::Acquire);
                    deck_loop[i] = shared.decks[i].loop_enabled.load(Ordering::Acquire);
                    deck_key_lock[i] = shared.decks[i].key_lock.load(Ordering::Acquire);
                    deck_pfl[i] = shared.decks[i].pfl_cue.load(Ordering::Acquire);
                    deck_gain[i] = shared.decks[i].gain();
                    deck_dsp_params[i] = shared.decks[i].dsp_params();
                    deck_states[i].dsp.update_targets(&deck_dsp_params[i]);
                    deck_states[i].update_speed(&shared.decks[i], deck_playing[i]);
                }
                sync_deck_pair(
                    &mut deck_states,
                    &shared,
                    deck_playing,
                    deck_loop,
                    base_rate_step,
                );
                let (xfade_a, xfade_b) = crossfader_gains(shared.crossfader());
                let route_a = DeckRoute::new(role, deck_pfl[0], deck_gain[0], xfade_a);
                let route_b = DeckRoute::new(role, deck_pfl[1], deck_gain[1], xfade_b);
                let fx_params = [
                    shared.fx_units[0].snapshot(),
                    shared.fx_units[1].snapshot(),
                ];
                let deck_eff_bpm = [
                    shared.decks[0]
                        .base_bpm()
                        .map(|b| b * shared.decks[0].pitch()),
                    shared.decks[1]
                        .base_bpm()
                        .map(|b| b * shared.decks[1].pitch()),
                ];
                let fx_bpms = [
                    resolve_fx_bpm(fx_params[0].route, deck_eff_bpm, deck_playing),
                    resolve_fx_bpm(fx_params[1].route, deck_eff_bpm, deck_playing),
                ];

                let playing_flag = shared.is_playing.load(Ordering::Acquire)
                    && !shared.scrub_paused.load(Ordering::Acquire);
                let target_speed = shared
                    .speed()
                    .clamp(MIN_PLAYBACK_SPEED, MAX_PLAYBACK_SPEED) as f64;
                if !playing_flag || track_state.local_tracks.is_empty() {
                    pitch_smoother.snap_to(target_speed);
                } else {
                    pitch_smoother.set_target(target_speed);
                }
                let is_leader = shared.leader_stream.load(Ordering::Acquire) == role_leader_id;

                let (stream_enabled, stream_vol) = match role {
                    OutputRole::Headphones { .. } => (
                        shared.headphones_enabled.load(Ordering::Relaxed),
                        shared.headphones_volume(),
                    ),
                    OutputRole::VirtualMic if combine_hp_gain => combined_stream_gain(
                        shared.mic_enabled.load(Ordering::Relaxed),
                        shared.mic_volume(),
                        shared.headphones_enabled.load(Ordering::Relaxed),
                        shared.headphones_volume(),
                    ),
                    OutputRole::VirtualMic => (
                        shared.mic_enabled.load(Ordering::Relaxed),
                        shared.mic_volume(),
                    ),
                };

                let passthrough_active = role == OutputRole::VirtualMic
                    && shared.mic_passthrough_enabled.load(Ordering::Relaxed);
                if role == OutputRole::VirtualMic {
                    let out_frame_count = output.len() / out_channels;
                    shared
                        .vmic_out_frames_total
                        .fetch_add(out_frame_count as u64, Ordering::Relaxed);
                }
                let mic_rate = shared.mic_sample_rate.load(Ordering::Acquire).max(1);
                if passthrough_active {
                    mic_resampler.begin_buffer(&shared.mic_ring, mic_rate);
                } else if role == OutputRole::VirtualMic {
                    mic_resampler.reset();
                    shared.mic_ring.clear();
                }

                let gain_scale = if stream_enabled { stream_vol } else { 0.0 };
                let mut deck_buf_peaks = [0.0f32; 2];

                for out_frame in output.chunks_exact_mut(out_channels) {
                    let (sound_l, sound_r) = if !track_state.local_tracks.is_empty()
                        || !track_state.fading_out_tracks.is_empty()
                    {
                        let frame_step = pitch_smoother.next_speed() * base_rate_step;
                        track_state.mix_next_frame(frame_step, gain_scale, playing_flag)
                    } else {
                        track_state.scrub_gate_gain = if playing_flag { 1.0 } else { 0.0 };
                        (0.0, 0.0)
                    };

                    let (pre_a, master_a, peak_a) = deck_states[0].process_frame(
                        base_rate_step,
                        deck_playing[0],
                        deck_loop[0],
                        deck_key_lock[0],
                        route_a.master_gain(),
                        deck_gain[0],
                        &deck_dsp_params[0],
                    );
                    let (pre_b, master_b, peak_b) = deck_states[1].process_frame(
                        base_rate_step,
                        deck_playing[1],
                        deck_loop[1],
                        deck_key_lock[1],
                        route_b.master_gain(),
                        deck_gain[1],
                        &deck_dsp_params[1],
                    );
                    if peak_a > deck_buf_peaks[0] {
                        deck_buf_peaks[0] = peak_a;
                    }
                    if peak_b > deck_buf_peaks[1] {
                        deck_buf_peaks[1] = peak_b;
                    }

                    let bus_a = if matches!(route_a, DeckRoute::Master(_)) {
                        master_a
                    } else {
                        (0.0, 0.0)
                    };
                    let bus_b = if matches!(route_b, DeckRoute::Master(_)) {
                        master_b
                    } else {
                        (0.0, 0.0)
                    };
                    let (mst_l, mst_r) =
                        apply_fx_units_to_buses(&mut fx_units, &fx_params, &fx_bpms, bus_a, bus_b);
                    let (cue_a_l, cue_a_r) = match route_a {
                        DeckRoute::Cue(g) => (pre_a.0 * g, pre_a.1 * g),
                        _ => (0.0, 0.0),
                    };
                    let (cue_b_l, cue_b_r) = match route_b {
                        DeckRoute::Cue(g) => (pre_b.0 * g, pre_b.1 * g),
                        _ => (0.0, 0.0),
                    };
                    let da_db_l = (mst_l + cue_a_l + cue_b_l) * gain_scale;
                    let da_db_r = (mst_r + cue_a_r + cue_b_r) * gain_scale;

                    // Physical mic passthrough runs strictly at 1.0x (`mic_rate / out_rate`),
                    // completely isolated from soundboard/deck pitch controls.
                    let (mic_l, mic_r) = if passthrough_active {
                        mic_resampler.next_stereo_frame(&shared.mic_ring, mic_rate, out_rate)
                    } else {
                        (0.0, 0.0)
                    };

                    let mix_l = soft_clip(mic_l + sound_l + da_db_l);
                    let mix_r = soft_clip(mic_r + sound_r + da_db_r);

                    if out_channels == 1 {
                        let mono = 0.5 * (mix_l + mix_r);
                        out_frame[0] = T::from_sample(mono);
                    } else {
                        out_frame[0] = T::from_sample(mix_l);
                        out_frame[1] = T::from_sample(mix_r);
                        for ch in out_frame.iter_mut().skip(2) {
                            *ch = T::from_sample(0.0f32);
                        }
                    }
                }

                track_state.cleanup_finished_and_update_leader(
                    &shared,
                    is_leader,
                    had_tracks_before_buffer,
                    before_primary_id,
                );
                if is_leader {
                    for i in 0..2 {
                        deck_states[i].publish_leader_state(
                            &shared.decks[i],
                            deck_buf_peaks[i],
                            deck_playing[i],
                        );
                    }
                }
            },
            |err| {
                tracing::warn!("Audio output stream error: {err}");
            },
            None,
        )
        .context("failed to build audio output stream")?;

    Ok(stream)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::{ActiveSoundData, DECK_NUDGE_DOWN_MULTIPLIER, DECK_NUDGE_UP_MULTIPLIER};

    #[test]
    fn lock_free_ring_buffer_wraps_and_preserves_order() {
        let ring = LockFreeStereoRingBuffer::new();
        assert_eq!(ring.pop_frame(), None);

        for i in 0..200 {
            let v = i as f32 * 0.001;
            assert!(ring.push_frame(v, -v));
        }
        assert_eq!(ring.len_frames(), 200);

        for i in 0..200 {
            let v = i as f32 * 0.001;
            let (l, r) = ring.pop_frame().expect("frame available");
            assert!((l - v).abs() < 1e-6);
            assert!((r + v).abs() < 1e-6);
        }
        assert_eq!(ring.pop_frame(), None);

        // Fill to exact capacity and verify non-blocking rejection when full.
        for i in 0..MIC_RING_CAPACITY_FRAMES {
            assert!(ring.push_frame(i as f32, 0.0));
        }
        assert!(!ring.push_frame(999.0, 999.0));
    }

    #[test]
    fn normalizes_mono_24khz_to_stereo_48khz() {
        let mono_24k = vec![0.0f32, 0.5, 1.0, 0.5];
        let stereo_48k = normalize_to_stereo_48k(&mono_24k, 1, 24_000);
        // 4 frames at 24 kHz -> 8 frames at 48 kHz -> 16 stereo interleaved samples.
        assert_eq!(stereo_48k.len(), 16);
        assert!((stereo_48k[0] - 0.0).abs() < 1e-6);
        assert!((stereo_48k[1] - 0.0).abs() < 1e-6);
        // Frame 1 (pos = 0.5) interpolates between 0.0 and 0.5 -> 0.25.
        assert!((stereo_48k[2] - 0.25).abs() < 1e-6);
        assert!((stereo_48k[3] - 0.25).abs() < 1e-6);
    }

    #[test]
    fn linear_interpolation_supports_fractional_speed_indices() {
        let stereo = vec![0.0, 1.0, 1.0, 0.0];
        let mid = sample_stereo_linear(&stereo, 0.25).expect("sample in bounds");
        assert!((mid.0 - 0.25).abs() < 1e-6);
        assert!((mid.1 - 0.75).abs() < 1e-6);
        assert!(sample_stereo_linear(&stereo, 2.0).is_none());
    }

    #[test]
    fn backend_transport_seek_and_progress_are_atomic_and_clamped() {
        let cfg = AudioRoutingConfig::default();
        let backend = SoftwareMixerBackend::new(&cfg);

        // Create a 10-second 48 kHz silent buffer.
        let frames = TARGET_SAMPLE_RATE as usize * 10;
        let sound = Arc::new(ActiveSoundData {
            id: "test-1".to_string(),
            title: "Test Tone".to_string(),
            samples: Arc::new(vec![0.1f32; frames * 2]),
            frame_count: frames,
            trim_start_frame: 0,
            trim_end_frame: frames,
            volume_trim: 1.0,
        });

        backend.play_sound(sound);
        assert!(backend.is_playing());
        assert_eq!(backend.active_sound_id().as_deref(), Some("test-1"));
        assert!((backend.active_sound_duration_secs() - 10.0).abs() < 0.01);

        backend.seek_to_progress(0.75);
        let prog_abs = backend.playback_progress();
        assert!((prog_abs - 0.75).abs() < 0.02, "expected ~0.75 progress, got {prog_abs}");

        backend.seek_relative_secs(-2.5);
        let prog = backend.playback_progress();
        assert!((prog - 0.5).abs() < 0.02, "expected ~0.5 progress, got {prog}");

        backend.seek_relative_secs(-10.0);
        assert!(backend.playback_progress() <= 0.02);

        // Scrub pause keeps playback armed while holding position until seek commit + unpause
        backend.set_scrub_paused(true);
        assert!(backend.is_playing());
        assert!(backend.shared_state().scrub_paused.load(Ordering::Acquire));
        backend.seek_to_progress(0.4);
        assert!((backend.playback_progress() - 0.4).abs() < 0.02);
        backend.set_scrub_paused(false);
        assert!(!backend.shared_state().scrub_paused.load(Ordering::Acquire));

        backend.set_speed(3.0);
        assert_eq!(backend.speed(), MAX_PLAYBACK_SPEED);
        backend.set_speed(0.1);
        assert_eq!(backend.speed(), MIN_PLAYBACK_SPEED);

        backend.set_mic_enabled(false);
        assert!(!backend.mic_enabled());
        backend.set_headphones_enabled(true);
        assert!(backend.headphones_enabled());

        backend.stop();
        assert!(!backend.is_playing());
        assert!(backend.active_sound_id().is_none());
        assert_eq!(backend.shared_state().playback_progress_check(), 0.0);
    }

    fn measure_sine_hz(samples: &[f32], sample_rate: f64) -> f64 {
        let mut rising_crossings = Vec::new();
        for i in 1..samples.len() {
            if samples[i - 1] <= 0.0 && samples[i] > 0.0 {
                let frac = (-samples[i - 1] / (samples[i] - samples[i - 1])) as f64;
                rising_crossings.push((i - 1) as f64 + frac);
            }
        }
        assert!(rising_crossings.len() >= 5, "not enough cycles measured");
        let first = rising_crossings[1];
        let last = *rising_crossings.last().unwrap();
        let cycles = (rising_crossings.len() - 2) as f64;
        let avg_period_samples = (last - first) / cycles;
        sample_rate / avg_period_samples
    }

    #[test]
    fn mic_passthrough_preserves_pitch_across_mono_stereo_and_sample_rates() {
        for &(in_rate, in_channels) in &[(16_000u32, 1usize), (44_100u32, 1usize), (48_000u32, 2usize)]
        {
            let ring = LockFreeStereoRingBuffer::new();
            let mut resampler = MicPassthroughResampler::new();
            let out_rate = 48_000u32;
            let tone_hz = 440.0f64;

            // Generate 120 ms of 440 Hz sine input in small 10 ms chunks to mimic real callbacks.
            let chunk_in_frames = (in_rate as usize) / 100;
            let total_chunks = 12usize;
            let mut sample_cursor = 0usize;
            let mut out_left = Vec::new();
            let mut out_right = Vec::new();
            let chunk_out_frames = (out_rate as usize) / 100;

            for _ in 0..total_chunks {
                let mut input = Vec::with_capacity(chunk_in_frames * in_channels);
                for _ in 0..chunk_in_frames {
                    let s = (2.0 * std::f64::consts::PI * tone_hz * sample_cursor as f64
                        / in_rate as f64)
                        .sin() as f32;
                    sample_cursor += 1;
                    for _ in 0..in_channels {
                        input.push(s);
                    }
                }
                push_mic_samples(&ring, &input, in_channels);

                resampler.begin_buffer(&ring, in_rate);
                for _ in 0..chunk_out_frames {
                    let (l, r) = resampler.next_stereo_frame(&ring, in_rate, out_rate as f64);
                    out_left.push(l);
                    out_right.push(r);
                }
            }

            // Skip initial 35 ms pre-buffer silence before measuring pitch.
            let skip = (out_rate as usize * 35) / 1000;
            let hz_l = measure_sine_hz(&out_left[skip..], out_rate as f64);
            let hz_r = measure_sine_hz(&out_right[skip..], out_rate as f64);

            assert!(
                (hz_l - tone_hz).abs() < 4.0,
                "rate={in_rate} ch={in_channels}: expected ~{tone_hz} Hz on L, got {hz_l:.2} Hz"
            );
            assert!(
                (hz_r - tone_hz).abs() < 4.0,
                "rate={in_rate} ch={in_channels}: expected ~{tone_hz} Hz on R, got {hz_r:.2} Hz"
            );
        }
    }

    #[test]
    fn wasapi_packet_boundaries_never_trigger_silence_chopper_or_pitch_drop() {
        let ring = LockFreeStereoRingBuffer::new();
        let mut resampler = MicPassthroughResampler::new();
        let rate = 48_000u32;
        let tone_hz = 440.0f64;
        let packet_frames = 480usize; // 10 ms WASAPI packet
        let mut cursor = 0usize;
        let mut out_left = Vec::new();

        // Simulate 200 ms: feed 3 packets (30 ms), then alternate 20 ms drain & 10 ms capture jitter.
        for step in 0..20 {
            let mut input = Vec::with_capacity(packet_frames);
            for _ in 0..packet_frames {
                let s = (2.0 * std::f64::consts::PI * tone_hz * cursor as f64 / rate as f64).sin()
                    as f32;
                cursor += 1;
                input.push(s);
            }
            push_mic_samples(&ring, &input, 1);

            if step >= 2 {
                // Force a momentary underrun on step 4 by draining an extra 480 frames, then resume 480/step.
                let drain = if step == 4 { 1440 } else { 480 };
                resampler.begin_buffer(&ring, rate);
                for _ in 0..drain {
                    let (l, _) = resampler.next_stereo_frame(&ring, rate, rate as f64);
                    out_left.push(l);
                }
            }
        }

        let tail = &out_left[out_left.len() - 2400..];
        let measured = measure_sine_hz(tail, rate as f64);
        assert!(
            (measured - tone_hz).abs() < 4.0,
            "expected continuous ~{tone_hz} Hz after packet boundary underrun, got {measured:.2} Hz"
        );
    }

    #[test]
    fn pitch_smoother_ramps_smoothly_over_50ms_without_jumps() {
        let out_rate = 48_000.0;
        let expected_ramp_frames = 2_400usize; // 50 ms at 48 kHz
        let mut smoother = PitchSmoother::new(1.0, out_rate);
        assert_eq!(smoother.current(), 1.0);

        smoother.set_target(1.25);
        let mut prev = smoother.current();
        let mut max_delta = 0.0f64;

        for frame in 1..=expected_ramp_frames {
            let next = smoother.next_speed();
            assert!(
                next >= prev - 1e-12 && next <= 1.25 + 1e-12,
                "ramp must stay monotonic"
            );
            max_delta = max_delta.max((next - prev).abs());
            if frame == expected_ramp_frames / 2 {
                assert!(
                    (next - 1.125).abs() < 1e-3,
                    "expected ~1.125 at midpoint, got {next}"
                );
            }
            prev = next;
        }
        assert!(
            (smoother.current() - 1.25).abs() < 1e-9,
            "expected exact target after 50 ms"
        );
        assert!(max_delta < 0.001, "per-frame step too large: {max_delta}");

        // Retargeting mid-ramp remains continuous without instantaneous jumps.
        smoother.set_target(1.75);
        for _ in 0..1000 {
            smoother.next_speed();
        }
        let before_retarget = smoother.current();
        smoother.set_target(0.75);
        let first_after = smoother.next_speed();
        assert!(
            (first_after - before_retarget).abs() < 0.002,
            "mid-ramp retarget jumped from {before_retarget} to {first_after}"
        );

        // Out-of-range targets clamp to [MIN_PLAYBACK_SPEED, MAX_PLAYBACK_SPEED].
        smoother.set_target(9.0);
        for _ in 0..expected_ramp_frames {
            smoother.next_speed();
        }
        assert_eq!(smoother.current(), MAX_PLAYBACK_SPEED as f64);

        smoother.snap_to(0.1);
        assert_eq!(smoother.current(), MIN_PLAYBACK_SPEED as f64);
    }

    #[test]
    fn overlap_mode_layers_tracks_and_single_mode_replaces_without_affecting_mic() {
        let cfg = AudioRoutingConfig::default();
        let backend = SoftwareMixerBackend::new_headless(&cfg);
        let shared = backend.shared_state();
        assert!(backend.allow_overlap());

        // Populate mic ring to ensure soundboard track resets never clear mic passthrough.
        push_mic_samples(&shared.mic_ring, &[0.25f32; 64], 2);

        let sound_a = Arc::new(ActiveSoundData {
            id: "a".to_string(),
            title: "Sound A".to_string(),
            samples: Arc::new(vec![0.2f32; 1_600]),
            frame_count: 800,
            trim_start_frame: 0,
            trim_end_frame: 800,
            volume_trim: 1.0,
        });
        let sound_b = Arc::new(ActiveSoundData {
            id: "b".to_string(),
            title: "Sound B".to_string(),
            samples: Arc::new(vec![0.3f32; 1_600]),
            frame_count: 800,
            trim_start_frame: 0,
            trim_end_frame: 800,
            volume_trim: 1.0,
        });

        let mut stream_state = StreamTrackState::default();

        // Overlap ON: playing A then B layers both simultaneously after the 5 ms ramp.
        backend.set_allow_overlap(true);
        backend.play_sound(Arc::clone(&sound_a));
        backend.play_sound(Arc::clone(&sound_b));
        stream_state.sync_from_shared(shared);
        assert_eq!(stream_state.local_tracks.len(), 2);

        let mut mix_l = 0.0f32;
        let mut mix_r = 0.0f32;
        for _ in 0..300 {
            let (l, r) = stream_state.mix_next_frame(1.0, 1.0, true);
            mix_l = l;
            mix_r = r;
        }
        assert!((mix_l - 0.5).abs() < 1e-4, "expected 0.2 + 0.3 = 0.5, got {mix_l}");
        assert!((mix_r - 0.5).abs() < 1e-4, "expected 0.2 + 0.3 = 0.5, got {mix_r}");
        assert_eq!(shared.mic_ring.len_frames(), 32);

        // Re-triggering the same sound (with trim_start_frame = 2) in Overlap ON restarts it
        // cleanly (cross-fading displaced voice out) while keeping other active sounds playing.
        let sound_a_trimmed = Arc::new(ActiveSoundData {
            id: "a".to_string(),
            title: "Sound A".to_string(),
            samples: Arc::new(vec![0.2f32; 1_600]),
            frame_count: 800,
            trim_start_frame: 2,
            trim_end_frame: 800,
            volume_trim: 1.0,
        });
        backend.play_sound(sound_a_trimmed);
        stream_state.sync_from_shared(shared);
        assert_eq!(
            stream_state.local_tracks.len(),
            2,
            "re-triggering Sound A should replace its active voice rather than stacking"
        );
        assert_eq!(stream_state.local_tracks[0].sound.id, "b");
        assert!((stream_state.local_tracks[0].pos_frames - 300.0).abs() < 1e-5);
        assert_eq!(stream_state.local_tracks[1].sound.id, "a");
        assert!((stream_state.local_tracks[1].pos_frames - 2.0).abs() < 1e-5);

        // Overlap OFF: playing A again fades previously active tracks out so only A plays.
        backend.set_allow_overlap(false);
        backend.play_sound(Arc::clone(&sound_a));
        stream_state.sync_from_shared(shared);
        assert_eq!(stream_state.local_tracks.len(), 1);
        assert_eq!(stream_state.local_tracks[0].sound.id, "a");

        let mut single_l = 0.0f32;
        let mut single_r = 0.0f32;
        for _ in 0..300 {
            let (l, r) = stream_state.mix_next_frame(1.0, 1.0, true);
            single_l = l;
            single_r = r;
        }
        assert!((single_l - 0.2).abs() < 1e-4, "expected 0.2 after fade-out, got {single_l}");
        assert!((single_r - 0.2).abs() < 1e-4, "expected 0.2 after fade-out, got {single_r}");
        assert_eq!(shared.mic_ring.len_frames(), 32);
        assert!(shared.mic_passthrough_enabled.load(Ordering::Acquire));
    }

    #[test]
    fn compute_waveform_peaks_downsamples_and_normalizes() {
        // 8 stereo frames: 4 low-amplitude frames (0.25) followed by 4 loud frames (0.50).
        let mut samples = Vec::new();
        for _ in 0..4 {
            samples.push(0.25);
            samples.push(-0.10);
        }
        for _ in 0..4 {
            samples.push(0.10);
            samples.push(-0.50);
        }
        let peaks = compute_waveform_peaks(&samples, 2);
        assert_eq!(peaks.len(), 2);
        assert!((peaks[0] - 0.5).abs() < 1e-5, "expected 0.5 normalized peak, got {}", peaks[0]);
        assert!((peaks[1] - 1.0).abs() < 1e-5, "expected 1.0 normalized peak, got {}", peaks[1]);
        assert_eq!(compute_waveform_peaks(&[], 4), vec![0.0; 4]);
    }

    #[test]
    fn trimmed_playback_starts_at_trim_start_stops_at_trim_end_and_seeks_within_range() {
        let cfg = AudioRoutingConfig::default();
        let backend = SoftwareMixerBackend::new_headless(&cfg);
        let shared = backend.shared_state();

        // 2,000 stereo frames with unique left-channel index values 0.0..0.8
        let mut samples = Vec::with_capacity(4_000);
        for i in 0..2_000 {
            let v = i as f32 * 0.0004;
            samples.push(v);
            samples.push(v);
        }

        // Trim slice: frames [400, 1400) => length 1,000 frames
        let sound = Arc::new(ActiveSoundData {
            id: "trim-test".to_string(),
            title: "Trimmed".to_string(),
            samples: Arc::new(samples),
            frame_count: 2_000,
            trim_start_frame: 400,
            trim_end_frame: 1_400,
            volume_trim: 1.0,
        });

        let mut stream_state = StreamTrackState::default();
        backend.play_sound(sound);
        stream_state.sync_from_shared(shared);
        assert_eq!(stream_state.local_tracks.len(), 1);

        // Plays frames 400..1400 and finishes cleanly at trim_end_frame.
        let mut played = Vec::new();
        for _ in 0..1_010 {
            let had_tracks = !stream_state.local_tracks.is_empty();
            let before_primary = stream_state.local_tracks.last().map(|t| t.instance_id);
            let (l, _) = stream_state.mix_next_frame(1.0, 1.0, true);
            if !stream_state.local_tracks[0].finished {
                played.push(l);
            }
            stream_state.cleanup_finished_and_update_leader(shared, true, had_tracks, before_primary);
            if stream_state.local_tracks.is_empty() {
                break;
            }
        }
        assert_eq!(played.len(), 1_000);
        // Frame 0 fades in smoothly from near 0, frame 500 matches index 900 * 0.0004 = 0.36.
        assert!(played[0] < 0.01);
        assert!((played[500] - 0.36).abs() < 1e-4);
        assert!((played[999] - 1_399.0 * 0.0004).abs() < 1e-4);
        assert!(!backend.is_playing(), "track should stop upon reaching trim_end_frame");

        // Verify seek within trimmed slice moves relative to trim_start_frame and crossfades cleanly.
        let sound2 = Arc::new(ActiveSoundData {
            id: "trim-test-2".to_string(),
            title: "Trimmed 2".to_string(),
            samples: Arc::new((0..4_000).map(|i| (i / 2) as f32 * 0.0004).collect()),
            frame_count: 2_000,
            trim_start_frame: 400,
            trim_end_frame: 1_400,
            volume_trim: 1.0,
        });
        backend.play_sound(sound2);
        stream_state.sync_from_shared(shared);
        for _ in 0..300 {
            let _ = stream_state.mix_next_frame(1.0, 1.0, true);
        }
        backend.seek_to_progress(0.5);
        stream_state.sync_from_shared(shared);
        // Trimmed range [400, 1400) has max_frame = 999 -> seek jumps to 400 + 499.5 = 899.5.
        let mut seeked_l = 0.0f32;
        for _ in 0..420 {
            let (l, _) = stream_state.mix_next_frame(1.0, 1.0, true);
            seeked_l = l;
        }
        // After 420 frames (past 384-frame xfade): frame is 899.5 + 419 = 1318.5 -> value ~0.5274.
        assert!(
            (seeked_l - 1318.5 * 0.0004).abs() < 0.005,
            "expected post-xfade seek playback inside [400,1400), got {seeked_l}"
        );
    }

    #[test]
    fn equal_power_crossfader_curve_preserves_center_loudness() {
        let (a_left, b_left) = crossfader_gains(-1.0);
        assert!((a_left - 1.0).abs() < 1e-5);
        assert!(b_left.abs() < 1e-5);

        let (a_mid, b_mid) = crossfader_gains(0.0);
        let expected_mid = std::f32::consts::FRAC_1_SQRT_2;
        assert!((a_mid - expected_mid).abs() < 1e-5);
        assert!((b_mid - expected_mid).abs() < 1e-5);
        // Constant power: a^2 + b^2 == 1.0 (never dips 3 dB like linear fade)
        assert!((a_mid * a_mid + b_mid * b_mid - 1.0).abs() < 1e-5);

        let (a_right, b_right) = crossfader_gains(1.0);
        assert!(a_right.abs() < 1e-5);
        assert!((b_right - 1.0).abs() < 1e-5);
    }

    #[test]
    fn dual_decks_mix_independently_with_loop_cue_pitch_and_crossfader() {
        let backend = SoftwareMixerBackend::new_headless(&AudioRoutingConfig::default());
        let shared = backend.shared_state();

        let make_const_sound = |id: &str, val: f32, frames: usize, trim_s: usize, trim_e: usize| {
            let samples = vec![val; frames * 2];
            Arc::new(ActiveSoundData {
                id: id.to_string(),
                title: id.to_string(),
                samples: Arc::new(samples),
                frame_count: frames,
                trim_start_frame: trim_s,
                trim_end_frame: trim_e,
                volume_trim: 1.0,
            })
        };

        // Deck A loops [2, 5) at 0.4; Deck B has 600 frames at 0.2.
        backend.deck_load(DeckId::A, make_const_sound("a", 0.4, 8, 2, 5));
        backend.deck_load(DeckId::B, make_const_sound("b", 0.2, 600, 0, 600));

        backend.deck_set_gain(DeckId::A, 1.0);
        backend.deck_set_gain(DeckId::B, 0.5);
        backend.deck_set_pitch(DeckId::A, 1.0);
        backend.deck_set_pitch(DeckId::B, 1.5);
        backend.deck_toggle_loop(DeckId::A);
        backend.deck_play_pause(DeckId::A);
        backend.deck_play_pause(DeckId::B);

        let mut deck_a = StreamDeckState::new(TARGET_SAMPLE_RATE as f64);
        let mut deck_b = StreamDeckState::new(TARGET_SAMPLE_RATE as f64);
        deck_a.sync_from_shared(&shared.decks[DeckId::A.index()]);
        deck_b.sync_from_shared(&shared.decks[DeckId::B.index()]);
        deck_a.pitch_smoother.snap_to(1.0);
        deck_b.pitch_smoother.snap_to(1.5);

        // Full left crossfader: only Deck A sounds in master after 5 ms fade-in ramp.
        backend.set_crossfader(-1.0);
        let (xa, xb) = crossfader_gains(backend.crossfader());
        let dsp_flat = DeckDspParams::default();
        let mut la = 0.0f32;
        let mut lb = 0.0f32;
        let mut peak_a = 0.0f32;
        for _ in 0..250 {
            let (_, (a_l, _), pa) =
                deck_a.process_frame(1.0, true, true, false, 1.0 * xa, 1.0, &dsp_flat);
            let (_, (b_l, _), _) =
                deck_b.process_frame(1.0, true, false, false, 0.5 * xb, 0.5, &dsp_flat);
            la = a_l;
            lb = b_l;
            peak_a = pa;
        }
        assert!((la + lb - 0.4).abs() < 1e-4);
        assert!((peak_a - 0.4).abs() < 1e-4);

        // Verify Deck A stays inside loop [2, 5).
        assert!(!deck_a.reached_end);
        assert!(deck_a.pos_frames >= 2.0 && deck_a.pos_frames < 5.0);

        // Cue point seek & stop behavior.
        backend.deck_seek(DeckId::A, 3.0 / TARGET_SAMPLE_RATE as f32);
        backend.deck_set_cue_point(DeckId::A);
        backend.deck_seek(DeckId::A, 6.0 / TARGET_SAMPLE_RATE as f32);
        backend.deck_jump_to_cue(DeckId::A);
        deck_a.sync_from_shared(&shared.decks[DeckId::A.index()]);
        assert!((deck_a.pos_frames - 3.0).abs() < 0.01);

        backend.deck_stop(DeckId::A);
        assert!(!backend.deck_snapshot(DeckId::A).is_playing);
    }

    fn rhythm_track(id: &str, tempo: f64, intro: f64) -> ActiveSound {
        let n = 48_000 * 14;
        let mut pcm = vec![0.0; 2 * n];
        for i in 0..50 {
            let frame = ((intro + i as f64 * 60.0 / tempo) * 48_000.0).round() as usize;
            if frame + 4800 >= n {
                break;
            }
            for k in 0..4800 {
                let t = k as f32 / 48000.0;
                let x = (t * 400.0).sin() * (-t * 40.0).exp() * 0.8;
                pcm[(frame + k) * 2] = x;
                pcm[(frame + k) * 2 + 1] = x;
            }
        }
        Arc::new(ActiveSoundData {
            id: id.into(),
            title: id.into(),
            samples: Arc::new(pcm),
            frame_count: n,
            trim_start_frame: 0,
            trim_end_frame: n,
            volume_trim: 1.0,
        })
    }

    #[test]
    fn key_lock_keeps_all_kicks_in_dense_music_at_half_and_double_speed() {
        let mut track = rhythm_track("dense", 126.73, 0.183);
        let samples = Arc::make_mut(&mut Arc::make_mut(&mut track).samples);
        let mut kicks = Vec::new();
        for (i, pair) in samples.as_chunks_mut::<2>().0.iter_mut().enumerate() {
            let t = i as f64 / 48000.0;
            let bed = |hz: f64| (std::f64::consts::TAU * hz * t).sin() as f32;
            let synth = 0.16 * bed(82.41) + 0.09 * bed(329.63) + 0.065 * bed(440.0);
            let fresh = pair[0] > 0.001 && kicks.last().is_none_or(|&prev| i - prev > 12000);
            if fresh {
                kicks.push(i);
            }
            // The very short stereo attack lets us identify the rendered kick
            // independently of the continuous mono synth at the output.
            let marker = if kicks.last().is_some_and(|&prev| i - prev < 12) {
                0.12
            } else {
                0.0
            };
            pair[0] += synth + marker;
            pair[1] += synth - marker;
        }
        let grid = crate::audio::bpm::analyze_beats(samples, 48000).unwrap();
        assert!((grid.bpm - 126.73).abs() < 0.03);
        for speed in [0.5, 1.08, 2.0] {
            let mut stretch = SolaTimeStretcher::new();
            stretch.set_beat_grid(Some((
                grid.offset_secs as f64 * 48000.0,
                frames_per_beat(grid),
            )));
            let mut pos = 0.0;
            let mut markers = Vec::new();
            let mut i = 0usize;
            while let Some((l, r)) =
                stretch.next_frame(samples, &mut pos, 0, samples.len() / 2, false, speed, 1.0)
            {
                if (l - r).abs() > 0.10 && markers.last().is_none_or(|&prev| i - prev > 128) {
                    markers.push(i);
                }
                i += 1;
            }
            assert_eq!(markers.len(), kicks.len(), "{speed}x");
            for (hit, expected) in markers.iter().zip(&kicks) {
                let error = (*hit as f64 - *expected as f64 / speed).abs() / 48.0;
                assert!(error < 3.0, "{speed}x: kick off by {error:.3}ms");
            }
        }
    }

    #[test]
    fn beat_sync_aligns_rendered_kicks_during_launch_seek_and_tempo_change() {
        for (rate, lock, launch) in [
            (44100, true, true),
            (48000, false, false),
            (48000, true, false),
        ] {
            let backend = SoftwareMixerBackend::new_headless(&AudioRoutingConfig::default());
            let shared = backend.shared_state();
            let step = 48000.0 / rate as f64;
            let mut states = [
                StreamDeckState::new(rate as f64),
                StreamDeckState::new(rate as f64),
            ];
            for (id, tempo, intro) in [(DeckId::A, 120.0, 0.137), (DeckId::B, 133.37, 0.2945)] {
                let track = rhythm_track(id.label(), tempo, intro);
                let grid = crate::audio::bpm::analyze_beats(&track.samples, 48000).unwrap();
                backend.deck_load(id, track);
                backend.deck_set_grid(id, grid);
                if lock {
                    backend.deck_toggle_key_lock(id);
                }
            }
            backend.deck_play(DeckId::A);
            if !launch {
                backend.deck_play(DeckId::B);
            }
            let mut hits = [Vec::<usize>::new(), Vec::new()];
            let mut active = false;
            let mut changed = false;
            let mut sought = false;
            for k in (0..rate * 9).step_by(257) {
                if k > rate && !active {
                    assert!(backend.deck_sync_to_other(DeckId::B));
                    if launch {
                        backend.deck_play(DeckId::B);
                    }
                    active = true;
                }
                if k > 3 * rate && !changed {
                    backend.deck_set_pitch(DeckId::A, 1.083);
                    changed = true;
                }
                if k > 5 * rate && !sought {
                    backend.deck_seek(DeckId::B, 3.456);
                    sought = true;
                }
                let playing =
                    std::array::from_fn(|i| shared.decks[i].is_playing.load(Ordering::Acquire));
                for (i, d) in states.iter_mut().enumerate() {
                    d.sync_from_shared(&shared.decks[i]);
                    d.update_speed(&shared.decks[i], playing[i]);
                }
                sync_deck_pair(&mut states, shared, playing, [false, false], step);
                for frame in k..k + 257 {
                    for i in 0..2 {
                        let (_, (l, _), _) = states[i].process_frame(
                            step,
                            playing[i],
                            false,
                            lock,
                            1.0,
                            1.0,
                            &DeckDspParams::default(),
                        );
                        if l.abs() > 0.15
                            && hits[i].last().is_none_or(|&prev| frame - prev > rate / 5)
                        {
                            hits[i].push(frame);
                        }
                    }
                }
                for i in 0..2 {
                    states[i].publish_leader_state(&shared.decks[i], 0.0, playing[i]);
                }
            }
            let measured: Vec<_> = hits[0]
                .iter()
                .filter(|&&t| {
                    t > rate * 2 && t < rate * 9 - rate / 10 && t.abs_diff(5 * rate) > rate / 20
                })
                .map(|&t| hits[1].iter().map(|&u| u.abs_diff(t)).min().unwrap())
                .collect();
            let worst = *measured.iter().max().unwrap() as f64 * 1000.0 / rate as f64;
            eprintln!(
                "beat sync {rate}Hz key_lock={lock} launch={launch}, {} beats, max error {worst:.3}ms",
                measured.len()
            );
            assert!(measured.len() >= 12 && worst < 3.0, "{hits:?}");
            assert!(backend.deck_snapshot(DeckId::B).synced);
            assert!(!backend.deck_snapshot(DeckId::A).synced);
            assert!(backend.deck_sync_to_other(DeckId::B));
            assert!(!backend.deck_snapshot(DeckId::B).synced);
        }
    }

    #[test]
    fn beat_sync_distinguishes_kicks_from_snares_when_bar_positions_are_known() {
        let a = BeatGrid::new(171.5, 0.172).unwrap().with_downbeat(Some(1));
        let b = BeatGrid::new(175.0, 0.098).unwrap().with_downbeat(Some(3));
        let a_start = a.offset_secs as f64 * 48000.0 + 5.0 * frames_per_beat(a);
        let b_snare = b.offset_secs as f64 * 48000.0 + 8.0 * frames_per_beat(b);
        let n = 48000 * 20;
        let (delta, period) = sync_phase(a, a_start, b, b_snare, n);
        let corrected = aligned_frame(b_snare, delta, period, 0, n).unwrap();
        assert!((corrected - (b_snare - frames_per_beat(b))).abs() < 1e-6);
        for (follower, span) in [(b.with_downbeat(None), n), (b, 24000)] {
            let (delta, period) = sync_phase(a, a_start, follower, b_snare, span);
            assert!((delta - delta.round()).abs() < 1e-6);
            assert_eq!(period, frames_per_beat(b));
        }
    }

    #[test]
    fn beat_sync_launch_tracks_a_speed_ramp_within_one_buffer() {
        let backend = SoftwareMixerBackend::new_headless(&AudioRoutingConfig::default());
        let shared = backend.shared_state();
        let mut states = [StreamDeckState::new(48000.0), StreamDeckState::new(48000.0)];
        for id in [DeckId::A, DeckId::B] {
            backend.deck_load(id, rhythm_track(id.label(), 120.0, 0.0));
            backend.deck_set_base_bpm(id, Some(120.0));
            backend.deck_play(id);
            states[id.index()].sync_from_shared(&shared.decks[id.index()]);
        }
        // At the old speed the next beat would be 1,130 output frames away.
        // During the ramp it falls inside this 1,024-frame callback.
        states[0].pos_frames = 24000.0 - 1130.0;
        states[0].was_playing = true;
        backend.deck_set_pitch(DeckId::A, 2.0);
        assert!(backend.deck_sync_to_other(DeckId::B));
        for (i, d) in states.iter_mut().enumerate() {
            d.update_speed(&shared.decks[i], true);
        }
        sync_deck_pair(&mut states, shared, [true; 2], [false; 2], 1.0);
        for _ in 0..1024 {
            for d in &mut states {
                d.process_frame(1.0, true, false, true, 1.0, 1.0, &DeckDspParams::default());
            }
        }
        assert!(states[1].was_playing);
        let error = states[0].pos_frames - 24000.0 - states[1].pos_frames;
        assert!(error.abs() <= 1.0, "missed by {error} frames");
    }

    #[test]
    fn beat_sync_never_claims_an_impossible_lock_and_follows_only_one_master() {
        let backend = SoftwareMixerBackend::new_headless(&AudioRoutingConfig::default());
        let (a, b) = (DeckId::A, DeckId::B);
        assert!(!backend.deck_sync_to_other(a));
        backend.deck_load(a, rhythm_track("a", 120.0, 0.0));
        backend.deck_load(b, rhythm_track("b", 120.0, 0.0));
        backend.deck_set_base_bpm(a, Some(120.0));
        assert!(!backend.deck_sync_to_other(a));
        backend.deck_set_base_bpm(b, Some(120.0));
        assert!(!backend.deck_snapshot(a).synced && !backend.deck_snapshot(b).synced);
        assert!(backend.deck_sync_to_other(a));
        backend.deck_set_grid(b, BeatGrid::new(126.0, 0.25).unwrap());
        assert!((backend.deck_snapshot(a).pitch - 1.05).abs() < 0.0001);
        assert!(backend.deck_sync_to_other(b));
        assert!(!backend.deck_snapshot(a).synced && backend.deck_snapshot(b).synced);
        backend.deck_set_pitch(b, 0.95);
        assert!(!backend.deck_snapshot(b).synced);
        backend.deck_set_base_bpm(b, Some(35.0));
        assert!(!backend.deck_sync_to_other(b));
        backend.deck_set_base_bpm(b, Some(130.0));
        assert!(backend.deck_sync_to_other(b));
        backend.deck_unload(a);
        assert!(!backend.deck_snapshot(b).synced);
    }

    #[test]
    fn deck_sync_matches_other_deck_effective_bpm_and_nudge_bends_pitch() {
        let backend = SoftwareMixerBackend::new_headless(&AudioRoutingConfig::default());
        let shared = backend.shared_state();

        let make_track = |id: &str| {
            Arc::new(ActiveSoundData {
                id: id.to_string(),
                title: id.to_string(),
                samples: Arc::new(vec![0.1; 16]),
                frame_count: 8,
                trim_start_frame: 0,
                trim_end_frame: 8,
                volume_trim: 1.0,
            })
        };

        backend.deck_load(DeckId::A, make_track("track-a"));
        backend.deck_load(DeckId::B, make_track("track-b"));
        backend.deck_set_base_bpm(DeckId::A, Some(120.0));
        backend.deck_set_base_bpm(DeckId::B, Some(128.0));
        backend.deck_set_pitch(DeckId::B, 1.05); // 134.4 effective BPM

        assert!(backend.deck_sync_to_other(DeckId::A));
        let snap_a = backend.deck_snapshot(DeckId::A);
        let snap_b = backend.deck_snapshot(DeckId::B);
        assert!((snap_a.pitch - 1.12).abs() < 1e-4);
        assert!(
            (snap_a.effective_bpm.unwrap() - snap_b.effective_bpm.unwrap()).abs() < 0.05
        );

        // Nudge bends effective resampling pitch by -6% / +6% without overwriting stored slider pitch.
        backend.deck_set_nudge_multiplier(DeckId::A, DECK_NUDGE_UP_MULTIPLIER);
        assert!((shared.decks[DeckId::A.index()].effective_pitch() - 1.12 * 1.06).abs() < 1e-4);
        assert!((backend.deck_snapshot(DeckId::A).pitch - 1.12).abs() < 1e-4);

        backend.deck_set_nudge_multiplier(DeckId::A, DECK_NUDGE_DOWN_MULTIPLIER);
        assert!((shared.decks[DeckId::A.index()].effective_pitch() - 1.12 * 0.94).abs() < 1e-4);
        assert!((backend.deck_snapshot(DeckId::A).pitch - 1.12).abs() < 1e-4);

        backend.deck_set_nudge_multiplier(DeckId::A, 1.0);
        assert!((shared.decks[DeckId::A.index()].effective_pitch() - 1.12).abs() < 1e-4);
    }

    #[test]
    fn deck_jump_crossfade_eliminates_discontinuity_on_seek_loop_and_roll() {
        let backend = SoftwareMixerBackend::new_headless(&AudioRoutingConfig::default());
        let shared = backend.shared_state();
        let frames = 96_000usize;
        // First half = +0.8 DC, second half = -0.8 DC: any un-crossfaded jump creates a 1.6 step!
        let mut samples = Vec::with_capacity(frames * 2);
        for i in 0..frames {
            let v = if i < frames / 2 { 0.8 } else { -0.8 };
            samples.push(v);
            samples.push(v);
        }
        let sound = Arc::new(ActiveSoundData {
            id: "step-track".to_string(),
            title: "Step Track".to_string(),
            samples: Arc::new(samples),
            frame_count: frames,
            trim_start_frame: 0,
            trim_end_frame: frames,
            volume_trim: 1.0,
        });
        backend.deck_load(DeckId::A, sound);
        backend.deck_set_base_bpm(DeckId::A, Some(120.0));
        backend.deck_play(DeckId::A);

        let mut deck_a = StreamDeckState::new(TARGET_SAMPLE_RATE as f64);
        deck_a.sync_from_shared(&shared.decks[DeckId::A.index()]);
        let dsp_flat = DeckDspParams::default();

        // Warm up past 5 ms ramp inside +0.8 region.
        let mut prev = 0.0f32;
        for _ in 0..400 {
            let ((l, _), _, _) = deck_a.process_frame(1.0, true, false, false, 1.0, 1.0, &dsp_flat);
            prev = l;
        }
        assert!((prev - 0.8).abs() < 1e-4);

        // Seek across the +0.8 -> -0.8 boundary: max sample step must stay smooth (< 0.05).
        backend.deck_seek(DeckId::A, 1.5);
        deck_a.sync_from_shared(&shared.decks[DeckId::A.index()]);
        let mut max_step = 0.0f32;
        for _ in 0..500 {
            let ((l, _), _, _) = deck_a.process_frame(1.0, true, false, false, 1.0, 1.0, &dsp_flat);
            max_step = max_step.max((l - prev).abs());
            prev = l;
        }
        assert!(max_step < 0.05, "seek produced audible pop step={max_step}");
        assert!((prev - (-0.8)).abs() < 1e-3);

        // Loop wrap across the +0.8 / -0.8 discontinuity: jump near end (95_990) and wrap into 0.
        backend.deck_toggle_loop(DeckId::A);
        backend.deck_seek(DeckId::A, 95_990.0 / TARGET_SAMPLE_RATE as f32);
        deck_a.sync_from_shared(&shared.decks[DeckId::A.index()]);
        for _ in 0..450 {
            let ((l, _), _, _) = deck_a.process_frame(1.0, true, true, false, 1.0, 1.0, &dsp_flat);
            prev = l;
        }
        max_step = 0.0;
        for _ in 0..500 {
            let ((l, _), _, _) = deck_a.process_frame(1.0, true, true, false, 1.0, 1.0, &dsp_flat);
            max_step = max_step.max((l - prev).abs());
            prev = l;
        }
        assert!(max_step < 0.05, "loop wrap produced audible pop step={max_step}");

        // Loop Roll press + release while crossing the discontinuity.
        deck_a.publish_leader_state(&shared.decks[DeckId::A.index()], 0.0, true);
        backend.deck_set_loop_roll(DeckId::A, Some(0.25));
        deck_a.sync_from_shared(&shared.decks[DeckId::A.index()]);
        max_step = 0.0;
        for _ in 0..500 {
            let ((l, _), _, _) = deck_a.process_frame(1.0, true, true, false, 1.0, 1.0, &dsp_flat);
            max_step = max_step.max((l - prev).abs());
            prev = l;
        }
        backend.deck_set_loop_roll(DeckId::A, None);
        deck_a.sync_from_shared(&shared.decks[DeckId::A.index()]);
        for _ in 0..500 {
            let ((l, _), _, _) = deck_a.process_frame(1.0, true, true, false, 1.0, 1.0, &dsp_flat);
            max_step = max_step.max((l - prev).abs());
            prev = l;
        }
        assert!(max_step < 0.05, "loop roll press/release produced pop step={max_step}");
    }

    #[test]
    fn deck_transport_play_pause_stop_ramps_smoothly_without_clicks() {
        let backend = SoftwareMixerBackend::new_headless(&AudioRoutingConfig::default());
        let shared = backend.shared_state();
        let frames = 48_000usize;
        let sound = Arc::new(ActiveSoundData {
            id: "dc-track".to_string(),
            title: "DC Track".to_string(),
            samples: Arc::new(vec![0.8f32; frames * 2]),
            frame_count: frames,
            trim_start_frame: 0,
            trim_end_frame: frames,
            volume_trim: 1.0,
        });
        backend.deck_load(DeckId::A, sound);
        backend.deck_play(DeckId::A);

        let mut deck_a = StreamDeckState::new(TARGET_SAMPLE_RATE as f64);
        deck_a.sync_from_shared(&shared.decks[DeckId::A.index()]);
        let dsp_flat = DeckDspParams::default();

        // Play fade-in: starts near 0 and reaches 0.8 over ~240 frames without large steps.
        let mut prev = 0.0f32;
        let mut max_step = 0.0f32;
        for _ in 0..300 {
            let ((l, _), _, _) = deck_a.process_frame(1.0, true, false, false, 1.0, 1.0, &dsp_flat);
            max_step = max_step.max((l - prev).abs());
            prev = l;
        }
        assert!(max_step < 0.02, "play fade-in step too large: {max_step}");
        assert!((prev - 0.8).abs() < 1e-4);

        // Pause fade-out: ramps smoothly down to 0 while holding paused pos_frames constant.
        let paused_at = deck_a.pos_frames;
        backend.deck_play_pause(DeckId::A);
        max_step = 0.0;
        for _ in 0..300 {
            let ((l, _), _, _) =
                deck_a.process_frame(1.0, false, false, false, 1.0, 1.0, &dsp_flat);
            max_step = max_step.max((l - prev).abs());
            prev = l;
        }
        assert!(max_step < 0.02, "pause fade-out step too large: {max_step}");
        assert!(prev.abs() < 1e-5);
        assert!((deck_a.pos_frames - paused_at).abs() < 1e-6);

        // Resume + Stop (which seeks back to cue=0 while fading out cleanly).
        backend.deck_play(DeckId::A);
        for _ in 0..300 {
            let ((l, _), _, _) = deck_a.process_frame(1.0, true, false, false, 1.0, 1.0, &dsp_flat);
            prev = l;
        }
        backend.deck_stop(DeckId::A);
        deck_a.sync_from_shared(&shared.decks[DeckId::A.index()]);
        max_step = 0.0;
        for _ in 0..300 {
            let ((l, _), _, _) =
                deck_a.process_frame(1.0, false, false, false, 1.0, 1.0, &dsp_flat);
            max_step = max_step.max((l - prev).abs());
            prev = l;
        }
        assert!(max_step < 0.02, "stop fade-out step too large: {max_step}");
        assert!(prev.abs() < 1e-5);
        assert!(deck_a.pos_frames.abs() < 1e-6);
    }

    #[test]
    fn deck_nudge_multiplier_bends_rate_in_normal_and_key_lock_modes() {
        let backend = SoftwareMixerBackend::new_headless(&AudioRoutingConfig::default());
        let shared = backend.shared_state();
        let sr = TARGET_SAMPLE_RATE as usize;
        let frames = sr * 4;
        let samples: Vec<f32> = (0..frames)
            .flat_map(|i| {
                let s = (2.0 * std::f32::consts::PI * 220.0 * (i as f32 / sr as f32)).sin() * 0.5;
                [s, s]
            })
            .collect();
        let sound = Arc::new(ActiveSoundData {
            id: "nudge-test".to_string(),
            title: "Nudge".to_string(),
            samples: Arc::new(samples),
            frame_count: frames,
            trim_start_frame: 0,
            trim_end_frame: frames,
            volume_trim: 1.0,
        });
        backend.deck_load(DeckId::A, sound);
        backend.deck_play(DeckId::A);

        let mut deck_a = StreamDeckState::new(sr as f64);
        deck_a.sync_from_shared(&shared.decks[DeckId::A.index()]);
        let dsp_flat = DeckDspParams::default();

        for &key_lock in &[false, true] {
            backend.deck_set_pitch(DeckId::A, 1.0);
            deck_a.pitch_smoother.snap_to(1.0);

            // Warm up past initial SOLA grain lookahead buffer so rate measurement reflects steady speed.
            backend.deck_set_nudge_multiplier(DeckId::A, DECK_NUDGE_UP_MULTIPLIER);
            deck_a.snap_nudge_multiplier(DECK_NUDGE_UP_MULTIPLIER as f64);
            for _ in 0..2_400 {
                let _ = deck_a.process_frame(1.0, true, false, key_lock, 1.0, 1.0, &dsp_flat);
            }
            let up_start = deck_a.pos_frames;
            for _ in 0..24_000 {
                let _ = deck_a.process_frame(1.0, true, false, key_lock, 1.0, 1.0, &dsp_flat);
            }
            let up_advanced = deck_a.pos_frames - up_start;
            assert!(
                (up_advanced - 24_000.0 * 1.06).abs() < 1_200.0,
                "key_lock={key_lock}: expected ~25440 frames advanced at +6% nudge, got {up_advanced}"
            );

            backend.deck_set_nudge_multiplier(DeckId::A, DECK_NUDGE_DOWN_MULTIPLIER);
            deck_a.snap_nudge_multiplier(DECK_NUDGE_DOWN_MULTIPLIER as f64);
            for _ in 0..2_400 {
                let _ = deck_a.process_frame(1.0, true, false, key_lock, 1.0, 1.0, &dsp_flat);
            }
            let down_start = deck_a.pos_frames;
            for _ in 0..24_000 {
                let _ = deck_a.process_frame(1.0, true, false, key_lock, 1.0, 1.0, &dsp_flat);
            }
            let down_advanced = deck_a.pos_frames - down_start;
            assert!(
                (down_advanced - 24_000.0 * 0.94).abs() < 1_200.0,
                "key_lock={key_lock}: expected ~22560 frames advanced at -6% nudge, got {down_advanced}"
            );
            assert!(up_advanced > down_advanced);
            assert!((backend.deck_snapshot(DeckId::A).pitch - 1.0).abs() < 1e-6);
        }
    }

    #[test]
    fn soundboard_seek_crossfade_and_stop_ramp_are_click_free() {
        let backend = SoftwareMixerBackend::new_headless(&AudioRoutingConfig::default());
        let shared = backend.shared_state();
        let frames = 48_000usize;
        let mut samples = Vec::with_capacity(frames * 2);
        for i in 0..frames {
            let v = if i < frames / 2 { 0.8 } else { -0.8 };
            samples.push(v);
            samples.push(v);
        }
        let sound = Arc::new(ActiveSoundData {
            id: "sb-xfade".to_string(),
            title: "SB".to_string(),
            samples: Arc::new(samples),
            frame_count: frames,
            trim_start_frame: 0,
            trim_end_frame: frames,
            volume_trim: 1.0,
        });

        let mut stream_state = StreamTrackState::default();
        backend.play_sound(sound);
        stream_state.sync_from_shared(shared);

        let mut prev = 0.0f32;
        for _ in 0..300 {
            let (l, _) = stream_state.mix_next_frame(1.0, 1.0, true);
            prev = l;
        }
        assert!((prev - 0.8).abs() < 1e-4);

        // Seek into -0.8 half: 8 ms crossfade eliminates 1.6 DC jump.
        backend.seek_to_progress(0.75);
        stream_state.sync_from_shared(shared);
        let mut max_step = 0.0f32;
        for _ in 0..450 {
            let (l, _) = stream_state.mix_next_frame(1.0, 1.0, true);
            max_step = max_step.max((l - prev).abs());
            prev = l;
        }
        assert!(max_step < 0.05, "soundboard seek popped: {max_step}");
        assert!((prev - (-0.8)).abs() < 1e-4);

        // Stop fades out cleanly over ~5 ms.
        backend.stop();
        stream_state.sync_from_shared(shared);
        max_step = 0.0;
        for _ in 0..300 {
            let (l, _) = stream_state.mix_next_frame(1.0, 1.0, false);
            max_step = max_step.max((l - prev).abs());
            prev = l;
        }
        assert!(max_step < 0.02, "soundboard stop popped: {max_step}");
        assert!(prev.abs() < 1e-5);
    }

    #[test]
    fn pfl_uses_pre_fader_audio_only_on_a_separate_headphone_output() {
        let headphones = OutputRole::Headphones {
            shares_cable: false,
        };
        let shared_output = OutputRole::Headphones { shares_cable: true };
        let pre = (0.5, -0.25);
        // Model a nonzero echo return even when the channel fader is closed.
        let master = (-0.25, 0.75);
        for deck_gain in [0.0, 0.5, 1.0, 1.5] {
            for xfade_gain in [0.0, 0.5, 1.0] {
                let cue = DeckRoute::new(headphones, true, deck_gain, xfade_gain);
                assert_eq!(cue.master_gain(), 0.0);
                assert_eq!(
                    cue.mix(pre, master, 0.5),
                    (pre.0 * deck_gain * 0.5, pre.1 * deck_gain * 0.5)
                );
                assert_eq!(cue.mix(pre, master, 0.0), (0.0, 0.0));
                for role in [OutputRole::VirtualMic, shared_output] {
                    let muted = DeckRoute::new(role, true, deck_gain, xfade_gain);
                    assert_eq!(muted.master_gain(), 0.0);
                    assert_eq!(muted.mix(pre, master, 1.0), (0.0, 0.0));
                }
                for role in [headphones, OutputRole::VirtualMic, shared_output] {
                    let normal = DeckRoute::new(role, false, deck_gain, xfade_gain);
                    assert_eq!(normal.master_gain(), deck_gain * xfade_gain);
                    assert_eq!(normal.mix(pre, master, 0.5), (-0.125, 0.375));
                }
            }
        }
    }

    #[test]
    fn pfl_isolates_each_playing_deck_and_restores_it_without_stopping() {
        let backend = SoftwareMixerBackend::new_headless(&AudioRoutingConfig::default());
        let shared = backend.shared_state();
        let mut states = [StreamDeckState::new(48000.0), StreamDeckState::new(48000.0)];
        for deck in [DeckId::A, DeckId::B] {
            // Different stereo channels identify each deck in the combined output.
            let stereo = if deck == DeckId::A {
                [0.4, 0.0]
            } else {
                [0.0, 0.2]
            };
            backend.deck_load(
                deck,
                Arc::new(ActiveSoundData {
                    id: deck.label().into(),
                    title: deck.label().into(),
                    samples: Arc::new(stereo.repeat(4096)),
                    frame_count: 4096,
                    trim_start_frame: 0,
                    trim_end_frame: 4096,
                    volume_trim: 1.0,
                }),
            );
            backend.deck_play(deck);
            states[deck.index()].sync_from_shared(&shared.decks[deck.index()]);
        }
        let (a, b) = crossfader_gains(0.0);
        let headphones = OutputRole::Headphones {
            shares_cable: false,
        };
        for (toggle, expected_hp, expected_cable) in [
            (DeckId::A, (0.4, 0.2 * b), (0.0, 0.2 * b)),
            (DeckId::B, (0.4, 0.2), (0.0, 0.0)),
            (DeckId::A, (0.4 * a, 0.2), (0.4 * a, 0.0)),
            (DeckId::B, (0.4 * a, 0.2 * b), (0.4 * a, 0.2 * b)),
        ] {
            backend.deck_toggle_pfl(toggle);
            let mut hp = (0.0, 0.0);
            let mut cable = (0.0, 0.0);
            for (i, d) in states.iter_mut().enumerate() {
                let pfl = shared.decks[i].pfl_cue.load(Ordering::Acquire);
                let monitor = DeckRoute::new(headphones, pfl, 1.0, [a, b][i]);
                let send = DeckRoute::new(OutputRole::VirtualMic, pfl, 1.0, [a, b][i]);
                let start = d.pos_frames;
                let mut frame = ((0.0, 0.0), (0.0, 0.0), 0.0);
                for _ in 0..512 {
                    frame = d.process_frame(
                        1.0,
                        true,
                        false,
                        false,
                        send.master_gain(),
                        1.0,
                        &DeckDspParams::default(),
                    );
                }
                assert_eq!(d.pos_frames, start + 512.0);
                let (l, r) = monitor.mix(frame.0, frame.1, 1.0);
                hp.0 += l;
                hp.1 += r;
                let (l, r) = send.mix(frame.0, frame.1, 1.0);
                cable.0 += l;
                cable.1 += r;
            }
            assert_eq!(hp, expected_hp);
            assert_eq!(cable, expected_cable);
        }
    }

    #[test]
    fn pfl_preview_cannot_return_through_echo_after_release() {
        let mut dsp = DeckDspChain::new(48000.0);
        let preview = DeckRoute::new(OutputRole::VirtualMic, true, 1.0, 1.0);
        for _ in 0..4800 {
            let send = preview.master_gain() * 0.75;
            dsp.process_post_fader(send, -send, false, 0.05);
        }
        for _ in 0..4800 {
            assert_eq!(dsp.process_post_fader(0.0, 0.0, true, 0.05), (0.0, 0.0));
        }
    }

    #[test]
    fn loop_roll_loops_beat_slice_and_resumes_at_slip_position() {
        let backend = SoftwareMixerBackend::new_headless(&AudioRoutingConfig::default());
        let shared = backend.shared_state();
        let total_frames = 48_000usize;
        let samples: Vec<f32> = (0..total_frames).flat_map(|i| [i as f32 * 1e-5; 2]).collect();
        let sound = Arc::new(ActiveSoundData {
            id: "roll-track".to_string(),
            title: "Roll Track".to_string(),
            samples: Arc::new(samples),
            frame_count: total_frames,
            trim_start_frame: 0,
            trim_end_frame: total_frames,
            volume_trim: 1.0,
        });

        backend.deck_load(DeckId::A, sound);
        backend.deck_set_base_bpm(DeckId::A, Some(120.0)); // 1 beat = 0.5s = 24,000 frames; 1/4 beat = 6,000 frames
        backend.deck_play(DeckId::A);

        let mut deck_a = StreamDeckState::new(TARGET_SAMPLE_RATE as f64);
        deck_a.sync_from_shared(&shared.decks[DeckId::A.index()]);
        let dsp_flat = DeckDspParams::default();

        // Advance to frame 1,000 and activate 1/4 beat loop roll.
        for _ in 0..1_000 {
            let _ = deck_a.process_frame(1.0, true, false, false, 1.0, 1.0, &dsp_flat);
        }
        deck_a.publish_leader_state(&shared.decks[DeckId::A.index()], 0.0, true);
        backend.deck_set_loop_roll(DeckId::A, Some(0.25));
        deck_a.sync_from_shared(&shared.decks[DeckId::A.index()]);
        assert!(deck_a.roll_active);
        assert_eq!(deck_a.roll_start_frame, 1_000);
        assert_eq!(deck_a.roll_end_frame, 7_000);

        // Run 10,000 frames: audible playhead stays looped inside [1_000, 7_000), slip reaches 11_000.
        for _ in 0..10_000 {
            let _ = deck_a.process_frame(1.0, true, false, false, 1.0, 1.0, &dsp_flat);
        }
        assert!(deck_a.roll_play_pos >= 1_000.0 && deck_a.roll_play_pos < 7_000.0);
        assert!((deck_a.slip_pos_frames - 11_000.0).abs() < 1.0);

        // Release loop roll: pos_frames resumes seamlessly at slip_pos_frames (11_000).
        backend.deck_set_loop_roll(DeckId::A, None);
        deck_a.sync_from_shared(&shared.decks[DeckId::A.index()]);
        assert!(!deck_a.roll_active);
        assert!((deck_a.pos_frames - 11_000.0).abs() < 1.0);
    }

    #[test]
    fn stream_rebuild_with_overlap_does_not_replay_finished_tracks() {
        let backend = SoftwareMixerBackend::new_headless(&AudioRoutingConfig::default());
        backend.set_allow_overlap(true);
        let shared = &backend.shared;

        let make_sound = |id: &str, frames: usize, amp: f32| -> ActiveSound {
            Arc::new(ActiveSoundData {
                id: id.to_string(),
                title: id.to_string(),
                samples: Arc::new(vec![amp; frames * 2]),
                frame_count: frames,
                trim_start_frame: 0,
                trim_end_frame: frames,
                volume_trim: 1.0,
            })
        };

        // Play sound 1 and let stream 1 finish it.
        backend.play_sound(make_sound("old", 1_000, 0.5));
        let mut s1 = StreamTrackState::new_synced(TARGET_SAMPLE_RATE as f64, shared);
        // Simulate stream created before play so it consumes "old" and finishes it.
        s1.local_play_epoch = 0;
        s1.local_last_instance_id = 0;
        s1.sync_from_shared(shared);
        assert_eq!(s1.local_tracks.len(), 1);
        for _ in 0..1_200 {
            let _ = s1.mix_next_frame(1.0, 1.0, true);
        }
        s1.cleanup_finished_and_update_leader(shared, true, true, Some(1));
        assert!(!backend.is_playing());

        // Rebuild output stream (device change). It must NOT replay "old".
        let mut s2 = StreamTrackState::new_synced(TARGET_SAMPLE_RATE as f64, shared);
        s2.sync_from_shared(shared);
        assert!(s2.local_tracks.is_empty());

        // Now play "new" with overlap enabled; stale "old" must not reappear.
        backend.play_sound(make_sound("new", 2_000, 0.4));
        s2.sync_from_shared(shared);
        assert_eq!(s2.local_tracks.len(), 1);
        assert_eq!(s2.local_tracks[0].sound.id, "new");
    }

    #[test]
    fn seeking_during_active_loop_roll_preserves_slice_length_and_looping() {
        let backend = SoftwareMixerBackend::new_headless(&AudioRoutingConfig::default());
        let shared = &backend.shared;
        let total_frames = TARGET_SAMPLE_RATE as usize * 10;
        let sound = Arc::new(ActiveSoundData {
            id: "roll_seek".to_string(),
            title: "Roll Seek".to_string(),
            samples: Arc::new(vec![0.5; total_frames * 2]),
            frame_count: total_frames,
            trim_start_frame: 0,
            trim_end_frame: total_frames,
            volume_trim: 1.0,
        });

        backend.deck_load(DeckId::A, sound);
        backend.deck_set_base_bpm(DeckId::A, Some(120.0));
        backend.deck_play(DeckId::A);

        let mut deck_a = StreamDeckState::new(TARGET_SAMPLE_RATE as f64);
        deck_a.sync_from_shared(&shared.decks[DeckId::A.index()]);
        let dsp_flat = DeckDspParams::default();

        // Start a 1/4-beat loop roll at frame 1,000 (slice_len = 6,000 frames).
        for _ in 0..1_000 {
            let _ = deck_a.process_frame(1.0, true, false, false, 1.0, 1.0, &dsp_flat);
        }
        deck_a.publish_leader_state(&shared.decks[DeckId::A.index()], 0.0, true);
        backend.deck_set_loop_roll(DeckId::A, Some(0.25));
        deck_a.sync_from_shared(&shared.decks[DeckId::A.index()]);
        assert_eq!(deck_a.roll_end_frame - deck_a.roll_start_frame, 6_000);

        // Seek far past the original roll_end_frame (to 2.0s = frame 96,000) while roll is held.
        backend.deck_seek(DeckId::A, 2.0);
        deck_a.sync_from_shared(&shared.decks[DeckId::A.index()]);
        assert!(deck_a.roll_active);
        assert_eq!(deck_a.roll_start_frame, 96_000);
        assert_eq!(deck_a.roll_end_frame, 102_000);
        assert_eq!(deck_a.roll_play_pos, 96_000.0);

        // Verify playback continues looping inside the shifted slice.
        for _ in 0..8_000 {
            let _ = deck_a.process_frame(1.0, true, false, false, 1.0, 1.0, &dsp_flat);
        }
        assert!(deck_a.roll_play_pos >= 96_000.0 && deck_a.roll_play_pos < 102_000.0);
    }

    #[test]
    fn immediate_seek_after_play_starts_at_seek_position() {
        let backend = SoftwareMixerBackend::new_headless(&AudioRoutingConfig::default());
        let shared = &backend.shared;
        let frames = 20_000usize;
        let sound = Arc::new(ActiveSoundData {
            id: "seek_imm".to_string(),
            title: "Seek Immediately".to_string(),
            samples: Arc::new(vec![0.5; frames * 2]),
            frame_count: frames,
            trim_start_frame: 0,
            trim_end_frame: frames,
            volume_trim: 1.0,
        });

        let mut stream = StreamTrackState::new_synced(TARGET_SAMPLE_RATE as f64, shared);
        // Play followed immediately by seek BEFORE the audio thread calls sync_from_shared().
        backend.play_sound(sound);
        backend.seek_to_progress(0.5);

        stream.sync_from_shared(shared);
        assert_eq!(stream.local_tracks.len(), 1);
        let expected_mid = (frames - 1) as f64 * 0.5;
        assert!(
            (stream.local_tracks[0].pos_frames - expected_mid).abs() < 2.0,
            "expected pos near {expected_mid}, got {}",
            stream.local_tracks[0].pos_frames
        );

        // Same check for DJ deck: load followed immediately by seek BEFORE sync_from_shared().
        let deck_sound = Arc::new(ActiveSoundData {
            id: "deck_seek_imm".to_string(),
            title: "Deck Seek".to_string(),
            samples: Arc::new(vec![0.5; TARGET_SAMPLE_RATE as usize * 4 * 2]),
            frame_count: TARGET_SAMPLE_RATE as usize * 4,
            trim_start_frame: 0,
            trim_end_frame: TARGET_SAMPLE_RATE as usize * 4,
            volume_trim: 1.0,
        });
        let mut deck_a = StreamDeckState::new(TARGET_SAMPLE_RATE as f64);
        backend.deck_load(DeckId::A, deck_sound);
        backend.deck_seek(DeckId::A, 2.0);
        deck_a.sync_from_shared(&shared.decks[DeckId::A.index()]);
        assert!(
            (deck_a.pos_frames - (TARGET_SAMPLE_RATE as f64 * 2.0)).abs() < 2.0,
            "expected deck pos near 2.0s, got {}",
            deck_a.pos_frames
        );
    }

    #[test]
    fn apply_config_restarts_streams_even_when_devices_are_unchanged() {
        let cfg = AudioRoutingConfig {
            physical_mic_device: Some("__wawefx_nonexistent_mic__".to_string()),
            virtual_mic_output_device: Some("__wawefx_nonexistent_vmic__".to_string()),
            headphones_output_device: Some("__wawefx_nonexistent_hp__".to_string()),
            mic_passthrough_enabled: false,
            ..AudioRoutingConfig::default()
        };
        let backend = SoftwareMixerBackend::new(&cfg);
        let wait_for_rebuilds = |target: u64| {
            let start = Instant::now();
            while backend.shared.stream_rebuild_count.load(Ordering::Acquire) < target
                && start.elapsed() < Duration::from_secs(2)
            {
                thread::sleep(Duration::from_millis(10));
            }
            backend.shared.stream_rebuild_count.load(Ordering::Acquire)
        };

        assert!(wait_for_rebuilds(1) >= 1, "initial stream build should run");
        let before = backend.shared.stream_rebuild_count.load(Ordering::Acquire);
        backend.apply_routing_config(&cfg);
        let after = wait_for_rebuilds(before + 1);
        assert!(
            after > before,
            "ApplyConfig must rebuild streams even when device names are unchanged"
        );
    }

    #[test]
    fn beat_quantized_custom_loop_snaps_in_out_and_preserves_phase_on_late_out() {
        let cfg = AudioRoutingConfig::default();
        let backend = SoftwareMixerBackend::new(&cfg);
        let sr = TARGET_SAMPLE_RATE as usize;
        let frames = sr * 12; // 12s at 120 BPM = 24 beats
        let sound = Arc::new(ActiveSoundData {
            id: "loop-track".to_string(),
            title: "Loop Track".to_string(),
            samples: Arc::new(vec![0.25; frames * 2]),
            frame_count: frames,
            trim_start_frame: 0,
            trim_end_frame: frames,
            volume_trim: 1.0,
        });
        let grid = BeatGrid::new(120.0, 0.0).unwrap().with_downbeat(Some(0));
        backend.deck_load(DeckId::A, sound);
        backend.deck_set_grid(DeckId::A, grid);
        backend.deck_play(DeckId::A);

        let mut deck_a = StreamDeckState::new(TARGET_SAMPLE_RATE as f64);
        let dsp = backend.shared.decks[0].dsp_params();

        // Hit IN slightly off-beat at 1.08s -> snaps to beat 2 (1.0s).
        backend.deck_seek(DeckId::A, 1.08);
        deck_a.sync_from_shared(&backend.shared.decks[0]);
        backend.deck_set_loop_in(DeckId::A);
        let snap = backend.deck_snapshot(DeckId::A);
        assert!((snap.loop_start_secs.unwrap() - 1.0).abs() < 0.005);
        assert_eq!(snap.loop_end_secs, None);

        // Hit OUT slightly late at 3.12s (4.24 beats past 1.0s) -> snaps to exact 4-beat loop [1.0, 3.0).
        backend.deck_seek(DeckId::A, 3.12);
        deck_a.sync_from_shared(&backend.shared.decks[0]);
        backend.deck_set_loop_out(DeckId::A);
        deck_a.sync_from_shared(&backend.shared.decks[0]);
        let snap = backend.deck_snapshot(DeckId::A);
        assert!(snap.loop_enabled);
        assert_eq!(snap.loop_beats, Some(4.0));
        assert!((snap.loop_start_secs.unwrap() - 1.0).abs() < 0.005);
        assert!((snap.loop_end_secs.unwrap() - 3.0).abs() < 0.005);
        // Late OUT wraps playhead seamlessly in-phase to ~1.12s inside [1.0, 3.0).
        assert!(
            (deck_a.pos_frames - 1.12 * sr as f64).abs() < 4.0,
            "expected in-phase wrap near 1.12s, got {}s",
            deck_a.pos_frames / sr as f64
        );

        // Halve loop to 2 beats [1.0, 2.0) -> still stays inside and processes cleanly.
        backend.deck_scale_loop(DeckId::A, 0.5);
        deck_a.sync_from_shared(&backend.shared.decks[0]);
        let snap = backend.deck_snapshot(DeckId::A);
        assert_eq!(snap.loop_beats, Some(2.0));
        assert!((snap.loop_end_secs.unwrap() - 2.0).abs() < 0.005);
        for _ in 0..256 {
            let _ = deck_a.process_frame(1.0, true, true, false, 1.0, 1.0, &dsp);
        }
        assert!(deck_a.pos_frames >= sr as f64 && deck_a.pos_frames < 2.0 * sr as f64);

        // Clear restores full trim bounds and preserves trim_start/end.
        backend.deck_clear_custom_loop(DeckId::A);
        deck_a.sync_from_shared(&backend.shared.decks[0]);
        let snap = backend.deck_snapshot(DeckId::A);
        assert!(!snap.loop_enabled);
        assert_eq!(snap.loop_start_secs, None);
        assert_eq!(snap.loop_end_secs, None);
        assert_eq!(snap.loop_beats, None);
        assert!((snap.trim_start_secs - 0.0).abs() < 1e-4);
        assert!((snap.trim_end_secs - 12.0).abs() < 1e-3);
    }

    #[test]
    fn custom_loop_with_beat_sync_keeps_master_and_follower_in_phase() {
        let cfg = AudioRoutingConfig::default();
        let backend = SoftwareMixerBackend::new(&cfg);
        let sr = TARGET_SAMPLE_RATE as usize;
        let frames = sr * 12;
        let make_sound = |id: &str| {
            Arc::new(ActiveSoundData {
                id: id.to_string(),
                title: id.to_string(),
                samples: Arc::new(vec![0.2; frames * 2]),
                frame_count: frames,
                trim_start_frame: 0,
                trim_end_frame: frames,
                volume_trim: 1.0,
            })
        };
        let grid = BeatGrid::new(120.0, 0.0).unwrap().with_downbeat(Some(0));
        backend.deck_load(DeckId::A, make_sound("a"));
        backend.deck_load(DeckId::B, make_sound("b"));
        backend.deck_set_grid(DeckId::A, grid);
        backend.deck_set_grid(DeckId::B, grid);

        // Deck A loops a 4-beat bar [2.0s, 4.0s).
        backend.deck_set_custom_loop_range(DeckId::A, 2.05, 3.92);
        backend.deck_seek(DeckId::A, 2.25);
        backend.deck_seek(DeckId::B, 4.25);
        assert!(backend.deck_sync_to_other(DeckId::B));
        backend.deck_play(DeckId::A);
        backend.deck_play(DeckId::B);

        let mut decks = [
            StreamDeckState::new(TARGET_SAMPLE_RATE as f64),
            StreamDeckState::new(TARGET_SAMPLE_RATE as f64),
        ];
        decks[0].sync_from_shared(&backend.shared.decks[0]);
        decks[1].sync_from_shared(&backend.shared.decks[1]);
        decks[0].was_playing = true;
        decks[1].was_playing = true;
        decks[0].transport_gain = 1.0;
        decks[1].transport_gain = 1.0;
        sync_deck_pair(&mut decks, &backend.shared, [true, true], [true, false], 1.0);

        let pa = beat_phase(grid, decks[0].pos_frames);
        let pb = beat_phase(grid, decks[1].pos_frames);
        let diff = (pa - pb) - (pa - pb).round();
        assert!(diff.abs() < 1e-3, "master/follower beat phase drifted: {diff}");

        // Sub-beat loop (0.5 beat) on follower stays inside its slice without phase-jumping out.
        backend.deck_clear_custom_loop(DeckId::A);
        backend.deck_set_custom_loop_range(DeckId::B, 2.0, 2.25);
        backend.deck_seek(DeckId::A, 0.37);
        decks[0].sync_from_shared(&backend.shared.decks[0]);
        decks[1].sync_from_shared(&backend.shared.decks[1]);
        let before_b = decks[1].pos_frames;
        sync_deck_pair(&mut decks, &backend.shared, [false, true], [false, true], 1.0);
        assert!((decks[1].pos_frames - before_b).abs() < 1e-3);
    }

    #[test]
    fn preferred_buffer_and_combined_endpoint_gain_stay_safe() {
        assert_eq!(preferred_output_buffer_frames_from_range(44_100, 64, 4096), 1024);
        assert_eq!(preferred_output_buffer_frames_from_range(48_000, 128, 2048), 1024);
        assert_eq!(preferred_output_buffer_frames_from_range(96_000, 256, 4096), 2048);
        assert_eq!(preferred_output_buffer_frames_from_range(48_000, 128, 512), 512);
        assert_eq!(preferred_output_buffer_frames_from_range(48_000, 2048, 4096), 2048);

        assert_eq!(combined_stream_gain(true, 0.8, true, 1.1), (true, 1.1));
        assert_eq!(combined_stream_gain(true, 0.9, false, 1.5), (true, 0.9));
        assert_eq!(combined_stream_gain(false, 0.9, true, 0.7), (true, 0.7));
        assert_eq!(combined_stream_gain(false, 0.9, false, 0.7), (false, 0.0));
    }

    #[test]
    fn fx_units_route_post_fader_strictly_to_selected_bus() {
        let mut fx_units = [StereoFxUnit::new(48_000.0), StereoFxUnit::new(48_000.0)];
        let mut fx1 = FxUnitParams::default_for(FxUnitId::Fx1);
        fx1.enabled = true;
        fx1.effect = FxEffectType::Reverb;
        fx1.route = FxRoute::DeckA;
        fx1.wet = 0.8;
        fx1.decay = 0.8;

        let mut fx2 = FxUnitParams::default_for(FxUnitId::Fx2);
        fx2.enabled = false;
        fx2.effect = FxEffectType::Echo;
        fx2.route = FxRoute::DeckB;

        // Prime FX 1 on Deck A and confirm Deck A rings after input stops
        // (shortest Freeverb comb at 48 kHz is ~1215 frames).
        let params = [fx1, fx2];
        let bpms = [120.0, 128.0];
        let mut tail_peak = 0.0f32;
        for i in 0..5_000 {
            let a = if (900..960).contains(&i) { (0.9, 0.9) } else { (0.0, 0.0) };
            let (out_l, _) = apply_fx_units_to_buses(&mut fx_units, &params, &bpms, a, (0.0, 0.0));
            if i > 2_000 {
                tail_peak = tail_peak.max(out_l.abs());
            }
        }
        assert!(tail_peak > 1e-3, "FX 1 reverb tail should persist on Deck A bus, got {tail_peak}");

        // Confirm FX 1 routed to Deck A does not alter a Deck B dry impulse on a fresh instance.
        let mut fx_units_iso = [StereoFxUnit::new(48_000.0), StereoFxUnit::new(48_000.0)];
        let (iso_l, iso_r) =
            apply_fx_units_to_buses(&mut fx_units_iso, &params, &bpms, (0.0, 0.0), (0.37, -0.41));
        assert_eq!((iso_l, iso_r), (0.37, -0.41));

        // Switch FX 2 to Master Echo and verify it echoes combined A+B.
        let mut fx_units2 = [StereoFxUnit::new(48_000.0), StereoFxUnit::new(48_000.0)];
        let mut fx1_off = FxUnitParams::default_for(FxUnitId::Fx1);
        fx1_off.enabled = false;
        let mut fx2_mst = FxUnitParams::default_for(FxUnitId::Fx2);
        fx2_mst.enabled = true;
        fx2_mst.effect = FxEffectType::Echo;
        fx2_mst.route = FxRoute::Master;
        fx2_mst.wet = 0.7;
        fx2_mst.echo_beats = 0.5;
        let p_mst = [fx1_off, fx2_mst];
        let bpm_mst = [120.0, 120.0];
        for _ in 0..1_000 {
            let _ = apply_fx_units_to_buses(&mut fx_units2, &p_mst, &bpm_mst, (0.0, 0.0), (0.0, 0.0));
        }
        let mut echo_peak = 0.0f32;
        for i in 0..16_000 {
            let b = if i < 120 { (0.6, 0.6) } else { (0.0, 0.0) };
            let (l, _) = apply_fx_units_to_buses(&mut fx_units2, &p_mst, &bpm_mst, (0.0, 0.0), b);
            if i > 2_000 {
                echo_peak = echo_peak.max(l.abs());
            }
        }
        assert!(echo_peak > 0.1, "Master echo should repeat summed Deck A+B audio, got {echo_peak}");

        // BPM helper prefers playing deck when routed to Master.
        assert_eq!(resolve_fx_bpm(FxRoute::DeckA, [Some(140.0), Some(128.0)], [false, true]), 140.0);
        assert_eq!(resolve_fx_bpm(FxRoute::DeckB, [Some(140.0), Some(128.0)], [true, false]), 128.0);
        assert_eq!(resolve_fx_bpm(FxRoute::Master, [Some(140.0), Some(128.0)], [false, true]), 128.0);
        assert_eq!(resolve_fx_bpm(FxRoute::Master, [None, None], [false, false]), 120.0);
    }

    #[test]
    fn non_finite_mixer_setters_are_ignored_and_unload_resets_loop() {
        let backend = SoftwareMixerBackend::new(&AudioRoutingConfig::default());
        backend.set_speed(1.25);
        backend.set_mic_volume(0.8);
        backend.set_headphones_volume(0.9);
        backend.set_crossfader(-0.5);
        backend.deck_set_gain(DeckId::A, 0.7);
        backend.deck_set_eq(DeckId::A, EqBand::High, -6.0);
        backend.deck_set_filter(DeckId::A, 0.35);

        for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            backend.set_speed(bad);
            backend.set_mic_volume(bad);
            backend.set_headphones_volume(bad);
            backend.set_crossfader(bad);
            backend.deck_set_gain(DeckId::A, bad);
            backend.deck_set_eq(DeckId::A, EqBand::High, bad);
            backend.deck_set_filter(DeckId::A, bad);
            backend.deck_seek(DeckId::A, bad);
            backend.seek_relative_secs(bad);
            backend.seek_to_progress(bad);
        }

        assert_eq!(backend.speed(), 1.25);
        assert_eq!(backend.mic_volume(), 0.8);
        assert_eq!(backend.headphones_volume(), 0.9);
        assert_eq!(backend.crossfader(), -0.5);
        let snap = backend.deck_snapshot(DeckId::A);
        assert_eq!(snap.gain, 0.7);
        assert_eq!(snap.eq_high_db, -6.0);
        assert_eq!(snap.filter, 0.35);

        let sound = Arc::new(ActiveSoundData {
            id: "u1".to_string(),
            title: "Unload".to_string(),
            samples: Arc::new(vec![0.1; 4_800]),
            frame_count: 2_400,
            trim_start_frame: 0,
            trim_end_frame: 2_400,
            volume_trim: 1.0,
        });
        backend.deck_load(DeckId::A, sound);
        backend.deck_toggle_loop(DeckId::A);
        assert!(backend.deck_snapshot(DeckId::A).loop_enabled);
        backend.deck_unload(DeckId::A);
        assert!(!backend.deck_snapshot(DeckId::A).loop_enabled);
    }
}

#[cfg(test)]
impl SharedMixerState {
    fn playback_progress_check(&self) -> f32 {
        f32::from_bits(self.progress_bits.load(Ordering::Acquire))
    }
}
