use std::f64::consts::{PI, SQRT_2};

/// DJ 3-band EQ range (`-24 dB` cut to `+6 dB` boost) and `-60 dB` full kill attenuation.
pub const EQ_MIN_DB: f32 = -24.0;
pub const EQ_MAX_DB: f32 = 6.0;
pub const EQ_KILL_DB: f32 = -60.0;

/// Maximum Echo Out delay line duration (seconds) and feedback / fallback timing constants.
pub const ECHO_MAX_SECS: f32 = 2.5;
pub const ECHO_FEEDBACK: f32 = 0.55;
pub const ECHO_DEFAULT_SECS: f32 = 0.42;

/// Selectable BPM-synced beat divisions for FX Unit Echo mode.
pub const FX_ECHO_BEAT_DIVISIONS: [f32; 4] = [0.25, 0.5, 0.75, 1.0];
/// Allowed Reverb decay range (mapped safely below self-oscillation).
pub const FX_REVERB_MIN_DECAY: f32 = 0.10;
pub const FX_REVERB_MAX_DECAY: f32 = 0.95;

/// Identifies one of the two assignable stereo FX Units (`FX 1` or `FX 2`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FxUnitId {
    Fx1 = 0,
    Fx2 = 1,
}

impl FxUnitId {
    pub const fn index(self) -> usize {
        self as usize
    }

    pub const fn label(self) -> &'static str {
        match self {
            FxUnitId::Fx1 => "FX 1",
            FxUnitId::Fx2 => "FX 2",
        }
    }
}

/// Selectable DSP algorithm for a stereo FX Unit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FxEffectType {
    Reverb = 0,
    Echo = 1,
}

impl FxEffectType {
    pub const fn from_u8(v: u8) -> Self {
        match v {
            1 => FxEffectType::Echo,
            _ => FxEffectType::Reverb,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            FxEffectType::Reverb => "REVERB",
            FxEffectType::Echo => "ECHO",
        }
    }
}

/// Post-fader routing destination for a stereo FX Unit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FxRoute {
    DeckA = 0,
    DeckB = 1,
    Master = 2,
}

impl FxRoute {
    pub const fn from_u8(v: u8) -> Self {
        match v {
            1 => FxRoute::DeckB,
            2 => FxRoute::Master,
            _ => FxRoute::DeckA,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            FxRoute::DeckA => "A",
            FxRoute::DeckB => "B",
            FxRoute::Master => "MST",
        }
    }
}

/// Snaps a beat division value to the nearest supported FX Echo division (`1/4`, `1/2`, `3/4`, `1/1`).
pub fn snap_echo_beats(beats: f32) -> f32 {
    if !beats.is_finite() {
        return 0.5;
    }
    let mut best = FX_ECHO_BEAT_DIVISIONS[0];
    let mut best_dist = (beats - best).abs();
    for &div in &FX_ECHO_BEAT_DIVISIONS[1..] {
        let d = (beats - div).abs();
        if d < best_dist {
            best = div;
            best_dist = d;
        }
    }
    best
}

/// Snapshot of one stereo FX Unit's parameters copied atomically per audio buffer.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FxUnitParams {
    pub enabled: bool,
    pub effect: FxEffectType,
    pub route: FxRoute,
    pub wet: f32,
    pub decay: f32,
    pub echo_beats: f32,
}

impl FxUnitParams {
    pub const fn default_for(unit: FxUnitId) -> Self {
        match unit {
            FxUnitId::Fx1 => Self {
                enabled: false,
                effect: FxEffectType::Reverb,
                route: FxRoute::DeckA,
                wet: 0.35,
                decay: 0.65,
                echo_beats: 0.5,
            },
            FxUnitId::Fx2 => Self {
                enabled: false,
                effect: FxEffectType::Echo,
                route: FxRoute::DeckB,
                wet: 0.35,
                decay: 0.55,
                echo_beats: 0.5,
            },
        }
    }
}

const EQ_LOW_FREQ_HZ: f64 = 200.0;
const EQ_MID_FREQ_HZ: f64 = 1_000.0;
const EQ_MID_Q: f64 = 0.85;
const EQ_HIGH_FREQ_HZ: f64 = 4_500.0;
const FILTER_Q: f64 = 1.1;

/// Snapshot of DJ deck DSP parameters copied atomically per buffer (zero locks/allocations).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DeckDspParams {
    pub eq_high_db: f32,
    pub eq_mid_db: f32,
    pub eq_low_db: f32,
    pub kill_high: bool,
    pub kill_mid: bool,
    pub kill_low: bool,
    pub filter: f32,
    pub echo_out: bool,
    pub echo_delay_secs: f32,
}

impl Default for DeckDspParams {
    fn default() -> Self {
        Self {
            eq_high_db: 0.0,
            eq_mid_db: 0.0,
            eq_low_db: 0.0,
            kill_high: false,
            kill_mid: false,
            kill_low: false,
            filter: 0.0,
            echo_out: false,
            echo_delay_secs: ECHO_DEFAULT_SECS,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct BiquadCoeffs {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
}

impl BiquadCoeffs {
    const fn identity() -> Self {
        Self {
            b0: 1.0,
            b1: 0.0,
            b2: 0.0,
            a1: 0.0,
            a2: 0.0,
        }
    }

    #[inline]
    fn is_identity(&self) -> bool {
        (self.b0 - 1.0).abs() < 1e-9
            && self.b1.abs() < 1e-9
            && self.b2.abs() < 1e-9
            && self.a1.abs() < 1e-9
            && self.a2.abs() < 1e-9
    }

    fn low_shelf(sr: f64, freq_hz: f64, db_gain: f64) -> Self {
        if db_gain.abs() < 0.01 {
            return Self::identity();
        }
        let a = 10.0f64.powf(db_gain / 40.0);
        let w0 = (2.0 * PI * freq_hz.clamp(20.0, sr * 0.45)) / sr;
        let cos_w0 = w0.cos();
        let sin_w0 = w0.sin();
        let alpha = (sin_w0 / 2.0) * ((a + 1.0 / a) * (SQRT_2 - 1.0) + 2.0).max(0.01).sqrt();
        let two_sqrt_a_alpha = 2.0 * a.sqrt() * alpha;

        let a0 = (a + 1.0) + (a - 1.0) * cos_w0 + two_sqrt_a_alpha;
        let b0 = a * ((a + 1.0) - (a - 1.0) * cos_w0 + two_sqrt_a_alpha);
        let b1 = 2.0 * a * ((a - 1.0) - (a + 1.0) * cos_w0);
        let b2 = a * ((a + 1.0) - (a - 1.0) * cos_w0 - two_sqrt_a_alpha);
        let a1 = -2.0 * ((a - 1.0) + (a + 1.0) * cos_w0);
        let a2 = (a + 1.0) + (a - 1.0) * cos_w0 - two_sqrt_a_alpha;

        Self {
            b0: b0 / a0,
            b1: b1 / a0,
            b2: b2 / a0,
            a1: a1 / a0,
            a2: a2 / a0,
        }
    }

    fn high_shelf(sr: f64, freq_hz: f64, db_gain: f64) -> Self {
        if db_gain.abs() < 0.01 {
            return Self::identity();
        }
        let a = 10.0f64.powf(db_gain / 40.0);
        let w0 = (2.0 * PI * freq_hz.clamp(20.0, sr * 0.45)) / sr;
        let cos_w0 = w0.cos();
        let sin_w0 = w0.sin();
        let alpha = (sin_w0 / 2.0) * ((a + 1.0 / a) * (SQRT_2 - 1.0) + 2.0).max(0.01).sqrt();
        let two_sqrt_a_alpha = 2.0 * a.sqrt() * alpha;

        let a0 = (a + 1.0) - (a - 1.0) * cos_w0 + two_sqrt_a_alpha;
        let b0 = a * ((a + 1.0) + (a - 1.0) * cos_w0 + two_sqrt_a_alpha);
        let b1 = -2.0 * a * ((a - 1.0) + (a + 1.0) * cos_w0);
        let b2 = a * ((a + 1.0) + (a - 1.0) * cos_w0 - two_sqrt_a_alpha);
        let a1 = 2.0 * ((a - 1.0) - (a + 1.0) * cos_w0);
        let a2 = (a + 1.0) - (a - 1.0) * cos_w0 - two_sqrt_a_alpha;

        Self {
            b0: b0 / a0,
            b1: b1 / a0,
            b2: b2 / a0,
            a1: a1 / a0,
            a2: a2 / a0,
        }
    }

    fn peaking(sr: f64, freq_hz: f64, q: f64, db_gain: f64) -> Self {
        if db_gain.abs() < 0.01 {
            return Self::identity();
        }
        let a = 10.0f64.powf(db_gain / 40.0);
        let w0 = (2.0 * PI * freq_hz.clamp(20.0, sr * 0.45)) / sr;
        let cos_w0 = w0.cos();
        let alpha = w0.sin() / (2.0 * q.max(0.1));

        let a0 = 1.0 + alpha / a;
        let b0 = 1.0 + alpha * a;
        let b1 = -2.0 * cos_w0;
        let b2 = 1.0 - alpha * a;
        let a1 = -2.0 * cos_w0;
        let a2 = 1.0 - alpha / a;

        Self {
            b0: b0 / a0,
            b1: b1 / a0,
            b2: b2 / a0,
            a1: a1 / a0,
            a2: a2 / a0,
        }
    }

    fn low_pass(sr: f64, freq_hz: f64, q: f64) -> Self {
        let w0 = (2.0 * PI * freq_hz.clamp(20.0, sr * 0.48)) / sr;
        let cos_w0 = w0.cos();
        let alpha = w0.sin() / (2.0 * q.max(0.2));

        let a0 = 1.0 + alpha;
        let b1 = 1.0 - cos_w0;
        let b0 = b1 * 0.5;
        let b2 = b0;
        let a1 = -2.0 * cos_w0;
        let a2 = 1.0 - alpha;

        Self {
            b0: b0 / a0,
            b1: b1 / a0,
            b2: b2 / a0,
            a1: a1 / a0,
            a2: a2 / a0,
        }
    }

    fn high_pass(sr: f64, freq_hz: f64, q: f64) -> Self {
        let w0 = (2.0 * PI * freq_hz.clamp(20.0, sr * 0.48)) / sr;
        let cos_w0 = w0.cos();
        let alpha = w0.sin() / (2.0 * q.max(0.2));

        let a0 = 1.0 + alpha;
        let b1 = -(1.0 + cos_w0);
        let b0 = (1.0 + cos_w0) * 0.5;
        let b2 = b0;
        let a1 = -2.0 * cos_w0;
        let a2 = 1.0 - alpha;

        Self {
            b0: b0 / a0,
            b1: b1 / a0,
            b2: b2 / a0,
            a1: a1 / a0,
            a2: a2 / a0,
        }
    }
}

/// Stereo Direct Form I biquad with per-sample smooth coefficient interpolation,
/// denormal flushing, and automatic flat-state bypass.
struct StereoBiquad {
    cur: BiquadCoeffs,
    target: BiquadCoeffs,
    smooth_coeff: f64,
    bypass: bool,
    x1_l: f64,
    x2_l: f64,
    y1_l: f64,
    y2_l: f64,
    x1_r: f64,
    x2_r: f64,
    y1_r: f64,
    y2_r: f64,
}

impl StereoBiquad {
    fn new(sample_rate: f64) -> Self {
        let ramp_samples = (sample_rate.max(8_000.0) * 0.008).max(1.0);
        Self {
            cur: BiquadCoeffs::identity(),
            target: BiquadCoeffs::identity(),
            smooth_coeff: 1.0 / ramp_samples,
            bypass: true,
            x1_l: 0.0,
            x2_l: 0.0,
            y1_l: 0.0,
            y2_l: 0.0,
            x1_r: 0.0,
            x2_r: 0.0,
            y1_r: 0.0,
            y2_r: 0.0,
        }
    }

    fn reset(&mut self) {
        self.cur = self.target;
        self.bypass = self.target.is_identity();
        self.x1_l = 0.0;
        self.x2_l = 0.0;
        self.y1_l = 0.0;
        self.y2_l = 0.0;
        self.x1_r = 0.0;
        self.x2_r = 0.0;
        self.y1_r = 0.0;
        self.y2_r = 0.0;
    }

    #[inline]
    fn set_target(&mut self, next: BiquadCoeffs) {
        self.target = next;
        if !next.is_identity() {
            self.bypass = false;
        }
    }

    #[inline]
    fn flush_denormal(x: f64) -> f64 {
        if !x.is_finite() || x.abs() < 1e-18 {
            0.0
        } else {
            x
        }
    }

    #[inline]
    fn process(&mut self, l: f64, r: f64) -> (f64, f64) {
        if self.bypass {
            return (l, r);
        }
        let s = self.smooth_coeff;
        self.cur.b0 += s * (self.target.b0 - self.cur.b0);
        self.cur.b1 += s * (self.target.b1 - self.cur.b1);
        self.cur.b2 += s * (self.target.b2 - self.cur.b2);
        self.cur.a1 += s * (self.target.a1 - self.cur.a1);
        self.cur.a2 += s * (self.target.a2 - self.cur.a2);

        if (self.target.b0 - self.cur.b0).abs() < 1e-9
            && (self.target.b1 - self.cur.b1).abs() < 1e-9
            && (self.target.b2 - self.cur.b2).abs() < 1e-9
            && (self.target.a1 - self.cur.a1).abs() < 1e-9
            && (self.target.a2 - self.cur.a2).abs() < 1e-9
        {
            self.cur = self.target;
            if self.cur.is_identity() {
                self.x1_l = 0.0;
                self.x2_l = 0.0;
                self.y1_l = 0.0;
                self.y2_l = 0.0;
                self.x1_r = 0.0;
                self.x2_r = 0.0;
                self.y1_r = 0.0;
                self.y2_r = 0.0;
                self.bypass = true;
                return (l, r);
            }
        }

        let out_l = Self::flush_denormal(
            self.cur.b0 * l + self.cur.b1 * self.x1_l + self.cur.b2 * self.x2_l
                - self.cur.a1 * self.y1_l
                - self.cur.a2 * self.y2_l,
        );
        self.x2_l = self.x1_l;
        self.x1_l = l;
        self.y2_l = self.y1_l;
        self.y1_l = out_l;

        let out_r = Self::flush_denormal(
            self.cur.b0 * r + self.cur.b1 * self.x1_r + self.cur.b2 * self.x2_r
                - self.cur.a1 * self.y1_r
                - self.cur.a2 * self.y2_r,
        );
        self.x2_r = self.x1_r;
        self.x1_r = r;
        self.y2_r = self.y1_r;
        self.y1_r = out_r;

        (out_l, out_r)
    }
}

#[inline]
fn flush_f32(x: f32) -> f32 {
    if !x.is_finite() || x.abs() < 1e-15 {
        0.0
    } else {
        x
    }
}

/// Pre-allocated stereo circular delay implementing post-fader Echo Out.
struct StereoEchoOut {
    buffer: Box<[f32]>,
    capacity_frames: usize,
    write_idx: usize,
    sample_rate: f64,
    dry_gain: f32,
    wet_gain: f32,
    smooth_step: f32,
    damp_l: f32,
    damp_r: f32,
    damp_alpha: f32,
    tail_peak: f32,
}

impl StereoEchoOut {
    fn new(sample_rate: f64) -> Self {
        let sr = sample_rate.max(8_000.0);
        let cap_frames = ((sr * ECHO_MAX_SECS as f64).ceil() as usize).max(1024);
        let buf = vec![0.0f32; cap_frames * 2].into_boxed_slice();
        let mute_samples = (sr * 0.030).max(1.0) as f32;
        let damp_rc = 1.0 / (2.0 * PI * 3_200.0);
        let dt = 1.0 / sr;
        let damp_alpha = (dt / (damp_rc + dt)) as f32;

        Self {
            buffer: buf,
            capacity_frames: cap_frames,
            write_idx: 0,
            sample_rate: sr,
            dry_gain: 1.0,
            wet_gain: 0.0,
            smooth_step: 1.0 / mute_samples,
            damp_l: 0.0,
            damp_r: 0.0,
            damp_alpha,
            tail_peak: 0.0,
        }
    }

    fn reset(&mut self) {
        self.buffer.fill(0.0);
        self.write_idx = 0;
        self.dry_gain = 1.0;
        self.wet_gain = 0.0;
        self.damp_l = 0.0;
        self.damp_r = 0.0;
        self.tail_peak = 0.0;
    }

    #[inline]
    fn has_audible_tail(&self) -> bool {
        self.wet_gain > 0.005 && self.tail_peak > 1e-4
    }

    #[inline]
    fn read_interpolated(&self, delay_frames: f64) -> (f32, f32) {
        let clamped_delay = delay_frames.clamp(1.0, (self.capacity_frames - 2) as f64);
        let read_pos = (self.write_idx as f64 - clamped_delay).rem_euclid(self.capacity_frames as f64);
        let i0 = read_pos.floor() as usize % self.capacity_frames;
        let i1 = (i0 + 1) % self.capacity_frames;
        let frac = (read_pos - read_pos.floor()) as f32;

        let b0 = i0 * 2;
        let b1 = i1 * 2;
        let dl = self.buffer[b0] + frac * (self.buffer[b1] - self.buffer[b0]);
        let dr = self.buffer[b0 + 1] + frac * (self.buffer[b1 + 1] - self.buffer[b0 + 1]);
        (dl, dr)
    }

    #[inline]
    fn process(&mut self, in_l: f32, in_r: f32, echo_out: bool, delay_secs: f32) -> (f32, f32) {
        let in_l = if in_l.is_finite() { in_l } else { 0.0 };
        let in_r = if in_r.is_finite() { in_r } else { 0.0 };
        // Fast pass-through while inactive, keeping the circular buffer primed for Echo Out.
        if !echo_out && self.wet_gain <= 1e-5 && (self.dry_gain - 1.0).abs() <= 1e-5 {
            self.dry_gain = 1.0;
            self.wet_gain = 0.0;
            self.damp_l = 0.0;
            self.damp_r = 0.0;
            self.tail_peak = 0.0;
            let wbase = self.write_idx * 2;
            self.buffer[wbase] = in_l;
            self.buffer[wbase + 1] = in_r;
            self.write_idx = (self.write_idx + 1) % self.capacity_frames;
            return (in_l, in_r);
        }

        let target_dry = if echo_out { 0.0f32 } else { 1.0f32 };
        let target_wet = if echo_out { 0.80f32 } else { 0.0f32 };
        self.dry_gain += (target_dry - self.dry_gain).clamp(-self.smooth_step, self.smooth_step);
        self.wet_gain += (target_wet - self.wet_gain).clamp(-self.smooth_step, self.smooth_step);

        let delay_secs = if delay_secs.is_finite() {
            delay_secs
        } else {
            ECHO_DEFAULT_SECS
        };
        let delay_frames = (delay_secs.clamp(0.05, ECHO_MAX_SECS - 0.05) as f64) * self.sample_rate;
        let (dl, dr) = self.read_interpolated(delay_frames);
        let dl = flush_f32(dl);
        let dr = flush_f32(dr);

        self.damp_l = flush_f32(self.damp_l + self.damp_alpha * (dl - self.damp_l));
        self.damp_r = flush_f32(self.damp_r + self.damp_alpha * (dr - self.damp_r));

        // When Echo Out is active, mute incoming dry send into the delay buffer while recirculating tail.
        let dry_feed_l = in_l * self.dry_gain;
        let dry_feed_r = in_r * self.dry_gain;
        let fb_l = flush_f32((dry_feed_l + self.damp_l * ECHO_FEEDBACK).clamp(-2.0, 2.0));
        let fb_r = flush_f32((dry_feed_r + self.damp_r * ECHO_FEEDBACK).clamp(-2.0, 2.0));

        let wbase = self.write_idx * 2;
        self.buffer[wbase] = fb_l;
        self.buffer[wbase + 1] = fb_r;
        self.write_idx = (self.write_idx + 1) % self.capacity_frames;

        let wet_l = dl * self.wet_gain;
        let wet_r = dr * self.wet_gain;
        let peak = wet_l.abs().max(wet_r.abs());
        self.tail_peak = flush_f32(if peak >= self.tail_peak {
            peak
        } else {
            self.tail_peak * 0.999 + peak * 0.001
        });

        (in_l * self.dry_gain + wet_l, in_r * self.dry_gain + wet_r)
    }
}

/// Complete per-deck zero-allocation stereo DSP chain (3-Band EQ + Kills, Filter, Echo Out).
pub struct DeckDspChain {
    sample_rate: f64,
    eq_low: StereoBiquad,
    eq_mid: StereoBiquad,
    eq_high: StereoBiquad,
    lpf: StereoBiquad,
    hpf: StereoBiquad,
    filter_val: f32,
    echo: StereoEchoOut,
    last_eq_high: f32,
    last_eq_mid: f32,
    last_eq_low: f32,
    last_filter: f32,
}

impl DeckDspChain {
    /// Allocates all filters and the 2.5s stereo Echo Out buffer once for `sample_rate`.
    pub fn new(sample_rate: f64) -> Self {
        let sr = sample_rate.max(8_000.0);
        Self {
            sample_rate: sr,
            eq_low: StereoBiquad::new(sr),
            eq_mid: StereoBiquad::new(sr),
            eq_high: StereoBiquad::new(sr),
            lpf: StereoBiquad::new(sr),
            hpf: StereoBiquad::new(sr),
            filter_val: 0.0,
            echo: StereoEchoOut::new(sr),
            last_eq_high: 0.0,
            last_eq_mid: 0.0,
            last_eq_low: 0.0,
            last_filter: 0.0,
        }
    }

    pub fn reset(&mut self) {
        self.eq_low.reset();
        self.eq_mid.reset();
        self.eq_high.reset();
        self.lpf.reset();
        self.hpf.reset();
        self.echo.reset();
    }

    #[inline]
    pub fn has_audible_echo_tail(&self) -> bool {
        self.echo.has_audible_tail()
    }

    /// Updates biquad target coefficients only when EQ or Filter parameters change.
    pub fn update_targets(&mut self, params: &DeckDspParams) {
        let safe_db = |db: f32| if db.is_finite() { db.clamp(EQ_MIN_DB, EQ_MAX_DB) } else { 0.0 };
        let eff_high = if params.kill_high {
            EQ_KILL_DB
        } else {
            safe_db(params.eq_high_db)
        };
        let eff_mid = if params.kill_mid {
            EQ_KILL_DB
        } else {
            safe_db(params.eq_mid_db)
        };
        let eff_low = if params.kill_low {
            EQ_KILL_DB
        } else {
            safe_db(params.eq_low_db)
        };

        if (eff_low - self.last_eq_low).abs() > 0.01 {
            self.last_eq_low = eff_low;
            self.eq_low
                .set_target(BiquadCoeffs::low_shelf(self.sample_rate, EQ_LOW_FREQ_HZ, eff_low as f64));
        }
        if (eff_mid - self.last_eq_mid).abs() > 0.01 {
            self.last_eq_mid = eff_mid;
            self.eq_mid.set_target(BiquadCoeffs::peaking(
                self.sample_rate,
                EQ_MID_FREQ_HZ,
                EQ_MID_Q,
                eff_mid as f64,
            ));
        }
        if (eff_high - self.last_eq_high).abs() > 0.01 {
            self.last_eq_high = eff_high;
            self.eq_high.set_target(BiquadCoeffs::high_shelf(
                self.sample_rate,
                EQ_HIGH_FREQ_HZ,
                eff_high as f64,
            ));
        }

        let f = if params.filter.is_finite() {
            params.filter.clamp(-1.0, 1.0)
        } else {
            0.0
        };
        self.filter_val = f;
        if (f - self.last_filter).abs() > 0.002 {
            self.last_filter = f;
            if f < -0.005 {
                // Sweep logarithmically from 20 kHz down to 120 Hz as f goes 0.0 -> -1.0.
                let amount = (-f) as f64;
                let cutoff = 20_000.0 * (120.0f64 / 20_000.0).powf(amount);
                self.lpf
                    .set_target(BiquadCoeffs::low_pass(self.sample_rate, cutoff, FILTER_Q));
                self.hpf.set_target(BiquadCoeffs::identity());
            } else if f > 0.005 {
                // Sweep logarithmically from 20 Hz up to 8 kHz as f goes 0.0 -> +1.0.
                let amount = f as f64;
                let cutoff = 20.0 * (8_000.0f64 / 20.0).powf(amount);
                self.hpf
                    .set_target(BiquadCoeffs::high_pass(self.sample_rate, cutoff, FILTER_Q));
                self.lpf.set_target(BiquadCoeffs::identity());
            } else {
                self.lpf.set_target(BiquadCoeffs::identity());
                self.hpf.set_target(BiquadCoeffs::identity());
            }
        }
    }

    /// Runs the pre-fader 3-band EQ + bi-directional LPF/HPF filter.
    #[inline]
    pub fn process_pre_fader(&mut self, l: f32, r: f32) -> (f32, f32) {
        let l = if l.is_finite() { l } else { 0.0 };
        let r = if r.is_finite() { r } else { 0.0 };
        let (mut xl, mut xr) = self.eq_low.process(l as f64, r as f64);
        (xl, xr) = self.eq_mid.process(xl, xr);
        (xl, xr) = self.eq_high.process(xl, xr);

        let f = self.filter_val;
        if f < -0.005 {
            let (fl, fr) = self.lpf.process(xl, xr);
            let wet = ((-f) / 0.03).clamp(0.0, 1.0) as f64;
            xl += wet * (fl - xl);
            xr += wet * (fr - xr);
        } else if f > 0.005 {
            let (fl, fr) = self.hpf.process(xl, xr);
            let wet = (f / 0.03).clamp(0.0, 1.0) as f64;
            xl += wet * (fl - xl);
            xr += wet * (fr - xr);
        }

        (xl as f32, xr as f32)
    }

    /// Runs the post-fader Echo Out circular stereo delay line.
    #[inline]
    pub fn process_post_fader(
        &mut self,
        in_l: f32,
        in_r: f32,
        echo_out: bool,
        delay_secs: f32,
    ) -> (f32, f32) {
        self.echo.process(in_l, in_r, echo_out, delay_secs)
    }
}

/// Single pre-allocated comb filter with 1-pole low-pass damping for Schroeder/Freeverb reverb.
struct CombFilter {
    buffer: Box<[f32]>,
    idx: usize,
    filter_store: f32,
}

impl CombFilter {
    fn new(len: usize) -> Self {
        Self {
            buffer: vec![0.0f32; len.max(16)].into_boxed_slice(),
            idx: 0,
            filter_store: 0.0,
        }
    }

    fn reset(&mut self) {
        self.buffer.fill(0.0);
        self.idx = 0;
        self.filter_store = 0.0;
    }

    #[inline]
    fn process(&mut self, input: f32, feedback: f32, damp: f32) -> f32 {
        let input = if input.is_finite() { input } else { 0.0 };
        let out = flush_f32(self.buffer[self.idx]);
        self.filter_store = flush_f32(out * (1.0 - damp) + self.filter_store * damp);
        let next = flush_f32((input + self.filter_store * feedback).clamp(-4.0, 4.0));
        self.buffer[self.idx] = next;
        self.idx += 1;
        if self.idx >= self.buffer.len() {
            self.idx = 0;
        }
        out
    }
}

/// Single pre-allocated allpass diffuser for Schroeder/Freeverb reverb.
struct AllpassFilter {
    buffer: Box<[f32]>,
    idx: usize,
}

impl AllpassFilter {
    fn new(len: usize) -> Self {
        Self {
            buffer: vec![0.0f32; len.max(8)].into_boxed_slice(),
            idx: 0,
        }
    }

    fn reset(&mut self) {
        self.buffer.fill(0.0);
        self.idx = 0;
    }

    #[inline]
    fn process(&mut self, input: f32) -> f32 {
        const ALLPASS_FEEDBACK: f32 = 0.5;
        let input = if input.is_finite() { input } else { 0.0 };
        let buf_out = flush_f32(self.buffer[self.idx]);
        let out = -input + buf_out;
        let next = flush_f32((input + buf_out * ALLPASS_FEEDBACK).clamp(-4.0, 4.0));
        self.buffer[self.idx] = next;
        self.idx += 1;
        if self.idx >= self.buffer.len() {
            self.idx = 0;
        }
        out
    }
}

/// Pre-allocated pure-Rust Freeverb/Schroeder stereo reverb (zero callback allocations).
pub struct StereoReverb {
    combs_l: [CombFilter; 4],
    combs_r: [CombFilter; 4],
    allpass_l: [AllpassFilter; 2],
    allpass_r: [AllpassFilter; 2],
}

impl StereoReverb {
    pub fn new(sample_rate: f64) -> Self {
        let scale = sample_rate.max(8_000.0) / 44_100.0;
        let scaled = |base: usize| ((base as f64 * scale).round() as usize).max(16);
        const COMB_TUNINGS: [usize; 4] = [1116, 1188, 1277, 1356];
        const ALLPASS_TUNINGS: [usize; 2] = [556, 441];
        const STEREO_SPREAD: usize = 23;

        Self {
            combs_l: [
                CombFilter::new(scaled(COMB_TUNINGS[0])),
                CombFilter::new(scaled(COMB_TUNINGS[1])),
                CombFilter::new(scaled(COMB_TUNINGS[2])),
                CombFilter::new(scaled(COMB_TUNINGS[3])),
            ],
            combs_r: [
                CombFilter::new(scaled(COMB_TUNINGS[0] + STEREO_SPREAD)),
                CombFilter::new(scaled(COMB_TUNINGS[1] + STEREO_SPREAD)),
                CombFilter::new(scaled(COMB_TUNINGS[2] + STEREO_SPREAD)),
                CombFilter::new(scaled(COMB_TUNINGS[3] + STEREO_SPREAD)),
            ],
            allpass_l: [
                AllpassFilter::new(scaled(ALLPASS_TUNINGS[0])),
                AllpassFilter::new(scaled(ALLPASS_TUNINGS[1])),
            ],
            allpass_r: [
                AllpassFilter::new(scaled(ALLPASS_TUNINGS[0] + STEREO_SPREAD)),
                AllpassFilter::new(scaled(ALLPASS_TUNINGS[1] + STEREO_SPREAD)),
            ],
        }
    }

    pub fn reset(&mut self) {
        for c in &mut self.combs_l {
            c.reset();
        }
        for c in &mut self.combs_r {
            c.reset();
        }
        for a in &mut self.allpass_l {
            a.reset();
        }
        for a in &mut self.allpass_r {
            a.reset();
        }
    }

    /// Processes one stereo frame and returns the wet-only reverb signal.
    #[inline]
    pub fn process_sample(&mut self, in_l: f32, in_r: f32, decay: f32) -> (f32, f32) {
        // Clamp feedback strictly below 0.92 (zero self-oscillation risk).
        let clamped_decay = decay.clamp(FX_REVERB_MIN_DECAY, FX_REVERB_MAX_DECAY);
        let feedback = 0.50 + clamped_decay * 0.44;
        const DAMP: f32 = 0.25;
        const INPUT_GAIN: f32 = 0.18;

        let mono = 0.5 * (in_l + in_r);
        let send_l = (0.75 * in_l + 0.25 * mono) * INPUT_GAIN;
        let send_r = (0.75 * in_r + 0.25 * mono) * INPUT_GAIN;

        let mut out_l = 0.0f32;
        let mut out_r = 0.0f32;
        for c in &mut self.combs_l {
            out_l += c.process(send_l, feedback, DAMP);
        }
        for c in &mut self.combs_r {
            out_r += c.process(send_r, feedback, DAMP);
        }

        for a in &mut self.allpass_l {
            out_l = a.process(out_l);
        }
        for a in &mut self.allpass_r {
            out_r = a.process(out_r);
        }

        (out_l.clamp(-2.0, 2.0), out_r.clamp(-2.0, 2.0))
    }
}

/// Pre-allocated BPM-synced stereo echo delay line with high-cut repeat damping.
pub struct StereoBeatEcho {
    buffer: Box<[f32]>,
    capacity_frames: usize,
    write_idx: usize,
    sample_rate: f64,
    current_delay_frames: f64,
    delay_initialized: bool,
    damp_l: f32,
    damp_r: f32,
    damp_alpha: f32,
}

impl StereoBeatEcho {
    pub fn new(sample_rate: f64) -> Self {
        let sr = sample_rate.max(8_000.0);
        let cap_frames = ((sr * ECHO_MAX_SECS as f64).ceil() as usize).max(1024);
        let damp_rc = 1.0 / (2.0 * PI * 3_200.0);
        let dt = 1.0 / sr;
        let damp_alpha = (dt / (damp_rc + dt)) as f32;

        Self {
            buffer: vec![0.0f32; cap_frames * 2].into_boxed_slice(),
            capacity_frames: cap_frames,
            write_idx: 0,
            sample_rate: sr,
            current_delay_frames: (sr * 0.25).clamp(16.0, (cap_frames - 2) as f64),
            delay_initialized: false,
            damp_l: 0.0,
            damp_r: 0.0,
            damp_alpha,
        }
    }

    pub fn reset(&mut self) {
        self.buffer.fill(0.0);
        self.write_idx = 0;
        self.delay_initialized = false;
        self.damp_l = 0.0;
        self.damp_r = 0.0;
    }

    /// Processes one stereo frame synced to `delay_secs`, returning the wet-only echo signal.
    #[inline]
    pub fn process_sample(&mut self, in_l: f32, in_r: f32, delay_secs: f32) -> (f32, f32) {
        let in_l = if in_l.is_finite() { in_l } else { 0.0 };
        let in_r = if in_r.is_finite() { in_r } else { 0.0 };
        let min_frames = (self.sample_rate * 0.04).max(1.0);
        let max_frames = (self.capacity_frames - 2) as f64;
        let target_frames = (delay_secs as f64 * self.sample_rate).clamp(min_frames, max_frames);
        if !self.delay_initialized {
            self.current_delay_frames = target_frames;
            self.delay_initialized = true;
        } else {
            // Smooth delay-time changes gently so switching beat divisions never pops.
            let diff = target_frames - self.current_delay_frames;
            let step = (diff * 0.004).clamp(-4.0, 4.0);
            if diff.abs() < 0.5 {
                self.current_delay_frames = target_frames;
            } else {
                self.current_delay_frames += step;
            }
        }

        let read_pos = (self.write_idx as f64 - self.current_delay_frames)
            .rem_euclid(self.capacity_frames as f64);
        let i0 = read_pos.floor() as usize % self.capacity_frames;
        let i1 = (i0 + 1) % self.capacity_frames;
        let frac = (read_pos - read_pos.floor()) as f32;

        let b0 = i0 * 2;
        let b1 = i1 * 2;
        let dl = flush_f32(self.buffer[b0] + frac * (self.buffer[b1] - self.buffer[b0]));
        let dr = flush_f32(self.buffer[b0 + 1] + frac * (self.buffer[b1 + 1] - self.buffer[b0 + 1]));

        self.damp_l = flush_f32(self.damp_l + self.damp_alpha * (dl - self.damp_l));
        self.damp_r = flush_f32(self.damp_r + self.damp_alpha * (dr - self.damp_r));

        let fb_l = flush_f32((in_l + self.damp_l * ECHO_FEEDBACK).clamp(-2.0, 2.0));
        let fb_r = flush_f32((in_r + self.damp_r * ECHO_FEEDBACK).clamp(-2.0, 2.0));
        let wbase = self.write_idx * 2;
        self.buffer[wbase] = fb_l;
        self.buffer[wbase + 1] = fb_r;
        self.write_idx += 1;
        if self.write_idx >= self.capacity_frames {
            self.write_idx = 0;
        }

        (dl, dr)
    }
}

/// Pre-allocated assignable stereo FX Unit (`FX 1` or `FX 2`) switching between Reverb and Echo.
/// Smoothly ramps `ON`/`OFF` engage (~15 ms) and lets active tails ring out naturally when disabled.
pub struct StereoFxUnit {
    reverb: StereoReverb,
    echo: StereoBeatEcho,
    last_effect: FxEffectType,
    engage_gain: f32,
    engage_step: f32,
    wet_smooth: f32,
    wet_step: f32,
    tail_peak: f32,
    sample_rate: f64,
}

impl StereoFxUnit {
    pub fn new(sample_rate: f64) -> Self {
        let sr = sample_rate.max(8_000.0);
        let engage_samples = (sr * 0.015).max(1.0) as f32;
        let wet_samples = (sr * 0.010).max(1.0) as f32;
        Self {
            reverb: StereoReverb::new(sr),
            echo: StereoBeatEcho::new(sr),
            last_effect: FxEffectType::Reverb,
            engage_gain: 0.0,
            engage_step: 1.0 / engage_samples,
            wet_smooth: 0.35,
            wet_step: 1.0 / wet_samples,
            tail_peak: 0.0,
            sample_rate: sr,
        }
    }

    pub fn reset(&mut self) {
        self.reverb.reset();
        self.echo.reset();
        self.engage_gain = 0.0;
        self.tail_peak = 0.0;
    }

    #[inline]
    pub fn sample_rate(&self) -> f64 {
        self.sample_rate
    }

    /// Computes echo delay time (seconds) from effective BPM and beat division.
    #[inline]
    pub fn echo_delay_secs(bpm: f32, echo_beats: f32) -> f32 {
        let safe_bpm = if bpm.is_finite() {
            bpm.clamp(40.0, 240.0)
        } else {
            120.0
        };
        let beats = snap_echo_beats(echo_beats);
        ((60.0 / safe_bpm) * beats).clamp(0.04, ECHO_MAX_SECS - 0.05)
    }

    /// Processes one stereo frame with zero heap allocations.
    #[inline]
    pub fn process(&mut self, in_l: f32, in_r: f32, params: &FxUnitParams, bpm: f32) -> (f32, f32) {
        let in_l = if in_l.is_finite() { in_l } else { 0.0 };
        let in_r = if in_r.is_finite() { in_r } else { 0.0 };
        if params.effect != self.last_effect {
            self.reverb.reset();
            self.echo.reset();
            self.tail_peak = 0.0;
            self.last_effect = params.effect;
        }

        let target_wet = if params.wet.is_finite() {
            params.wet.clamp(0.0, 1.0)
        } else {
            0.0
        };
        if !params.enabled && self.engage_gain <= 1e-5 && self.tail_peak <= 1e-4 {
            self.engage_gain = 0.0;
            self.tail_peak = 0.0;
            self.wet_smooth = target_wet;
            return (in_l, in_r);
        }

        let target_engage = if params.enabled { 1.0f32 } else { 0.0f32 };
        self.engage_gain += (target_engage - self.engage_gain)
            .clamp(-self.engage_step, self.engage_step);
        self.wet_smooth += (target_wet - self.wet_smooth).clamp(-self.wet_step, self.wet_step);

        // Gate input send by engage ramp so toggling OFF smoothly stops feeding new audio
        // while existing reverb/echo tail continues decaying naturally.
        let send_l = in_l * self.engage_gain;
        let send_r = in_r * self.engage_gain;

        let (wet_l, wet_r) = match params.effect {
            FxEffectType::Reverb => {
                let safe_decay = if params.decay.is_finite() {
                    params.decay
                } else {
                    0.5
                };
                self.reverb.process_sample(send_l, send_r, safe_decay)
            }
            FxEffectType::Echo => {
                let delay_secs = Self::echo_delay_secs(bpm, params.echo_beats);
                self.echo.process_sample(send_l, send_r, delay_secs)
            }
        };

        let peak = wet_l.abs().max(wet_r.abs());
        self.tail_peak = flush_f32(if peak >= self.tail_peak {
            peak
        } else {
            self.tail_peak * 0.999 + peak * 0.001
        });

        let w = self.wet_smooth;
        let dry_scale = 1.0 - 0.35 * w * self.engage_gain;
        (in_l * dry_scale + wet_l * w, in_r * dry_scale + wet_r * w)
    }
}

#[cfg(test)]
mod tests {
    use std::f32::consts::PI;

    use super::{DeckDspChain, DeckDspParams, FxEffectType, FxUnitId, FxUnitParams, StereoFxUnit};

    fn sine_rms(dsp: &mut DeckDspChain, freq_hz: f32, sr: f32, frames: usize) -> f32 {
        let mut sum_sq = 0.0f64;
        let warm = frames / 2;
        for i in 0..frames {
            let s = (2.0 * PI * freq_hz * (i as f32 / sr)).sin() * 0.5;
            let (l, _) = dsp.process_pre_fader(s, s);
            if i >= warm {
                sum_sq += (l as f64) * (l as f64);
            }
        }
        (sum_sq / (frames - warm) as f64).sqrt() as f32
    }

    #[test]
    fn eq_kill_attenuates_target_band_without_allocating() {
        let sr = 48_000.0;
        let mut dsp = DeckDspChain::new(sr as f64);

        let base_low = sine_rms(&mut dsp, 70.0, sr, 8_000);
        dsp.update_targets(&DeckDspParams {
            kill_low: true,
            ..Default::default()
        });
        let killed_low = sine_rms(&mut dsp, 70.0, sr, 8_000);
        assert!(
            killed_low < base_low * 0.05,
            "low kill should drastically cut 70 Hz (base={base_low}, killed={killed_low})"
        );
    }

    #[test]
    fn bidirectional_filter_sweeps_lpf_and_hpf_cleanly() {
        let sr = 48_000.0;
        let mut dsp = DeckDspChain::new(sr as f64);

        // LPF swept low (-0.95) cuts 4 kHz heavily while letting 100 Hz pass.
        dsp.update_targets(&DeckDspParams {
            filter: -0.95,
            ..Default::default()
        });
        let lpf_high = sine_rms(&mut dsp, 4_000.0, sr, 8_000);
        let lpf_low = sine_rms(&mut dsp, 100.0, sr, 8_000);
        assert!(lpf_high < lpf_low * 0.08, "LPF high={lpf_high}, low={lpf_low}");

        // HPF swept high (+0.95) cuts 100 Hz heavily while letting 6 kHz pass.
        dsp.reset();
        dsp.update_targets(&DeckDspParams {
            filter: 0.95,
            ..Default::default()
        });
        let hpf_low = sine_rms(&mut dsp, 100.0, sr, 8_000);
        let hpf_high = sine_rms(&mut dsp, 6_000.0, sr, 8_000);
        assert!(hpf_low < hpf_high * 0.05, "HPF low={hpf_low}, high={hpf_high}");
    }

    #[test]
    fn echo_out_mutes_dry_and_rings_stereo_tail() {
        let sr = 48_000.0;
        let mut dsp = DeckDspChain::new(sr);
        let delay_secs = 0.25;
        let delay_frames = (delay_secs * sr as f32) as usize;

        // Feed a 20 ms tone burst into the buffer before triggering Echo Out.
        for i in 0..delay_frames {
            let s = if i < 960 { 0.8 } else { 0.0 };
            let _ = dsp.process_post_fader(s, s, false, delay_secs);
        }

        // Now trigger Echo Out while feeding a loud 0.9 dry tone:
        // after ~30 ms mute, dry should drop to 0 while the delayed repeat rings cleanly.
        let mut muted_dry_sample = 0.0f32;
        let mut tail_peak = 0.0f32;
        for i in 0..(delay_frames * 2) {
            let dry_in = if i < 2000 { 0.9 } else { 0.0 };
            let (out_l, _) = dsp.process_post_fader(dry_in, dry_in, true, delay_secs);
            if i == 1900 {
                muted_dry_sample = out_l.abs();
            }
            if i > 2000 {
                tail_peak = tail_peak.max(out_l.abs());
            }
        }
        assert!(muted_dry_sample < 0.05, "dry should mute rapidly, got {muted_dry_sample}");
        assert!(tail_peak > 0.10, "echo tail should ring out clearly, got {tail_peak}");
    }

    #[test]
    fn flat_eq_settles_to_denormal_free_bypass() {
        let mut dsp = DeckDspChain::new(48_000.0);
        assert!(dsp.eq_low.bypass && dsp.eq_mid.bypass && dsp.eq_high.bypass);

        // Move low EQ to -12 dB and process some signal.
        dsp.update_targets(&DeckDspParams {
            eq_low_db: -12.0,
            ..Default::default()
        });
        assert!(!dsp.eq_low.bypass);
        for _ in 0..2_000 {
            let _ = dsp.process_pre_fader(0.4, -0.4);
        }

        // Return to flat 0 dB and confirm coefficients settle to exact bypass.
        dsp.update_targets(&DeckDspParams::default());
        for _ in 0..16_000 {
            let _ = dsp.process_pre_fader(0.25, -0.25);
        }
        assert!(dsp.eq_low.bypass, "low EQ should settle back to flat bypass");
        assert_eq!(dsp.process_pre_fader(0.3125, -0.625), (0.3125, -0.625));
    }

    #[test]
    fn stereo_reverb_rings_tail_and_stays_bounded_at_max_decay() {
        let sr = 48_000.0;
        let mut fx = StereoFxUnit::new(sr);
        let mut params = FxUnitParams::default_for(FxUnitId::Fx1);
        params.effect = FxEffectType::Reverb;
        params.enabled = true;
        params.wet = 0.7;
        params.decay = 0.95;

        // Prime engage ramp and feed an impulse burst.
        let mut max_abs = 0.0f32;
        for i in 0..2_000 {
            let s = if (800..864).contains(&i) { 0.8 } else { 0.0 };
            let (l, r) = fx.process(s, s, &params, 120.0);
            assert!(l.is_finite() && r.is_finite());
            max_abs = max_abs.max(l.abs()).max(r.abs());
        }

        // Disable FX and confirm tail rings out smoothly and never blows up.
        params.enabled = false;
        let mut tail_after_disable = 0.0f32;
        for i in 0..8_000 {
            let (l, r) = fx.process(0.0, 0.0, &params, 120.0);
            assert!(l.is_finite() && r.is_finite());
            max_abs = max_abs.max(l.abs()).max(r.abs());
            if i > 1_000 {
                tail_after_disable = tail_after_disable.max(l.abs()).max(r.abs());
            }
        }
        assert!(tail_after_disable > 0.01, "reverb tail should ring after turn-off, got {tail_after_disable}");
        assert!(max_abs < 2.5, "reverb must not self-oscillate at max decay, got {max_abs}");

        // Eventually decays back to exact zero-CPU bypass.
        for _ in 0..250_000 {
            let _ = fx.process(0.0, 0.0, &params, 120.0);
        }
        assert_eq!(fx.process(0.25, -0.5, &params, 120.0), (0.25, -0.5));
    }

    #[test]
    fn stereo_echo_syncs_to_bpm_and_beat_division() {
        let sr = 48_000.0;
        let mut fx = StereoFxUnit::new(sr);
        let mut params = FxUnitParams::default_for(FxUnitId::Fx2);
        params.effect = FxEffectType::Echo;
        params.enabled = true;
        params.wet = 0.75;
        params.echo_beats = 0.5; // 250 ms at 120 BPM = 12,000 frames

        // Ramp engage to 1.0 before feeding burst.
        for _ in 0..1_000 {
            let _ = fx.process(0.0, 0.0, &params, 120.0);
        }

        let expected_delay = 12_000usize;
        let mut peak_idx = 0usize;
        let mut peak_val = 0.0f32;
        for i in 0..20_000 {
            let s = if i < 200 { 0.85 } else { 0.0 };
            let (l, _) = fx.process(s, s, &params, 120.0);
            if i > 2_000 && l.abs() > peak_val {
                peak_val = l.abs();
                peak_idx = i;
            }
        }
        assert!(peak_val > 0.15, "expected clear echo repeat, got peak={peak_val}");
        assert!(
            peak_idx.abs_diff(expected_delay) < 350,
            "echo repeat peak at {peak_idx} should be near {expected_delay}"
        );
    }

    #[test]
    fn fx_unit_engage_toggle_is_click_free() {
        let sr = 48_000.0;
        let mut fx = StereoFxUnit::new(sr);
        let mut params = FxUnitParams::default_for(FxUnitId::Fx1);
        params.effect = FxEffectType::Reverb;
        params.wet = 0.8;
        params.enabled = false;

        let mut prev = 0.0f32;
        let mut max_delta = 0.0f32;
        for i in 0..6_000 {
            if i == 1_000 {
                params.enabled = true;
            } else if i == 3_500 {
                params.enabled = false;
            }
            let s = (2.0 * PI * 440.0 * (i as f32 / sr as f32)).sin() * 0.5;
            let (l, _) = fx.process(s, s, &params, 128.0);
            if i > 0 {
                max_delta = max_delta.max((l - prev).abs());
            }
            prev = l;
        }
        assert!(max_delta < 0.12, "FX engage toggle should ramp smoothly, max_delta={max_delta}");
    }

    #[test]
    fn dsp_and_fx_units_recover_cleanly_from_non_finite_inputs() {
        let mut dsp = DeckDspChain::new(48_000.0);
        dsp.update_targets(&DeckDspParams {
            eq_high_db: f32::NAN,
            eq_mid_db: f32::INFINITY,
            eq_low_db: f32::NEG_INFINITY,
            filter: f32::NAN,
            echo_out: true,
            echo_delay_secs: f32::NAN,
            ..Default::default()
        });
        let (pl, pr) = dsp.process_pre_fader(f32::NAN, f32::INFINITY);
        assert!(pl.is_finite() && pr.is_finite());
        let (el, er) = dsp.process_post_fader(f32::NAN, f32::NEG_INFINITY, true, f32::NAN);
        assert!(el.is_finite() && er.is_finite());

        for effect in [FxEffectType::Reverb, FxEffectType::Echo] {
            let mut fx = StereoFxUnit::new(48_000.0);
            let params = FxUnitParams {
                enabled: true,
                effect,
                wet: f32::NAN,
                decay: f32::NAN,
                echo_beats: f32::NAN,
                ..FxUnitParams::default_for(FxUnitId::Fx1)
            };
            let (l, r) = fx.process(f32::NAN, f32::INFINITY, &params, f32::NAN);
            assert!(l.is_finite() && r.is_finite());
            let (l2, r2) = fx.process(0.25, -0.25, &params, 128.0);
            assert!(l2.is_finite() && r2.is_finite());
        }
    }
}
