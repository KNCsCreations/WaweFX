use std::f64::consts::{PI, SQRT_2};

/// DJ 3-band EQ range (`-24 dB` cut to `+6 dB` boost) and `-60 dB` full kill attenuation.
pub const EQ_MIN_DB: f32 = -24.0;
pub const EQ_MAX_DB: f32 = 6.0;
pub const EQ_KILL_DB: f32 = -60.0;

/// Maximum Echo Out delay line duration (seconds) and feedback / fallback timing constants.
pub const ECHO_MAX_SECS: f32 = 2.5;
pub const ECHO_FEEDBACK: f32 = 0.55;
pub const ECHO_DEFAULT_SECS: f32 = 0.42;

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
        if x.abs() < 1e-18 { 0.0 } else { x }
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

        let delay_frames = (delay_secs.clamp(0.05, ECHO_MAX_SECS - 0.05) as f64) * self.sample_rate;
        let (dl, dr) = self.read_interpolated(delay_frames);

        self.damp_l += self.damp_alpha * (dl - self.damp_l);
        self.damp_r += self.damp_alpha * (dr - self.damp_r);
        if self.damp_l.abs() < 1e-15 {
            self.damp_l = 0.0;
        }
        if self.damp_r.abs() < 1e-15 {
            self.damp_r = 0.0;
        }

        // When Echo Out is active, mute incoming dry send into the delay buffer while recirculating tail.
        let dry_feed_l = in_l * self.dry_gain;
        let dry_feed_r = in_r * self.dry_gain;
        let fb_l = (dry_feed_l + self.damp_l * ECHO_FEEDBACK).clamp(-2.0, 2.0);
        let fb_r = (dry_feed_r + self.damp_r * ECHO_FEEDBACK).clamp(-2.0, 2.0);

        let wbase = self.write_idx * 2;
        self.buffer[wbase] = fb_l;
        self.buffer[wbase + 1] = fb_r;
        self.write_idx = (self.write_idx + 1) % self.capacity_frames;

        let wet_l = dl * self.wet_gain;
        let wet_r = dr * self.wet_gain;
        let peak = wet_l.abs().max(wet_r.abs());
        self.tail_peak = if peak >= self.tail_peak {
            peak
        } else {
            self.tail_peak * 0.999 + peak * 0.001
        };
        if self.tail_peak < 1e-15 {
            self.tail_peak = 0.0;
        }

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
        let eff_high = if params.kill_high {
            EQ_KILL_DB
        } else {
            params.eq_high_db.clamp(EQ_MIN_DB, EQ_MAX_DB)
        };
        let eff_mid = if params.kill_mid {
            EQ_KILL_DB
        } else {
            params.eq_mid_db.clamp(EQ_MIN_DB, EQ_MAX_DB)
        };
        let eff_low = if params.kill_low {
            EQ_KILL_DB
        } else {
            params.eq_low_db.clamp(EQ_MIN_DB, EQ_MAX_DB)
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

        let f = params.filter.clamp(-1.0, 1.0);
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

#[cfg(test)]
mod tests {
    use std::f32::consts::PI;

    use super::{DeckDspChain, DeckDspParams};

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
}
