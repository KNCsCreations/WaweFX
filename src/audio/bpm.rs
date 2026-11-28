use std::collections::VecDeque;
use std::time::Instant;

/// Minimum and maximum tempo (BPM) detected by the automatic beat estimator.
pub const MIN_ESTIMATED_BPM: f32 = 68.0;
pub const MAX_ESTIMATED_BPM: f32 = 172.0;

/// Valid user-configurable BPM range (e.g., via `÷2`, `×2`, or `TAP`).
pub const MIN_BPM_VALUE: f32 = 30.0;
pub const MAX_BPM_VALUE: f32 = 300.0;

const MAX_ANALYZE_SECS: usize = 90;
const TARGET_DECIM_RATE: f64 = 11_025.0;
const LOWPASS_CUTOFF_HZ: f64 = 200.0;
const WINDOW_SECS: f64 = 0.020;
const HOP_SECS: f64 = 0.005;

/// Clamps a BPM into `[MIN_BPM_VALUE, MAX_BPM_VALUE]` and rounds to 1 decimal place.
pub fn clamp_and_round_bpm(bpm: f32) -> Option<f32> {
    if !bpm.is_finite() || bpm < MIN_BPM_VALUE || bpm > MAX_BPM_VALUE {
        return None;
    }
    Some((bpm * 10.0).round() / 10.0)
}

/// Interactive manual Tap Tempo helper (averaged across up to 8 recent taps).
#[derive(Debug, Clone, Default)]
pub struct TapTempo {
    taps: VecDeque<Instant>,
}

impl TapTempo {
    const MAX_TAPS: usize = 8;
    const RESET_GAP_SECS: f64 = 2.5;

    /// Records a tap at `now` and returns the estimated BPM once at least 2 taps exist.
    pub fn record_tap_at(&mut self, now: Instant) -> Option<f32> {
        if let Some(&last) = self.taps.back()
            && now.saturating_duration_since(last).as_secs_f64() > Self::RESET_GAP_SECS
        {
            self.taps.clear();
        }
        self.taps.push_back(now);
        while self.taps.len() > Self::MAX_TAPS {
            self.taps.pop_front();
        }
        if self.taps.len() < 2 {
            return None;
        }

        let first = *self.taps.front()?;
        let last = *self.taps.back()?;
        let total_secs = last.saturating_duration_since(first).as_secs_f64();
        if total_secs <= 1e-4 {
            return None;
        }
        let intervals = (self.taps.len() - 1) as f64;
        let avg_beat_secs = total_secs / intervals;
        let bpm = (60.0 / avg_beat_secs) as f32;
        clamp_and_round_bpm(bpm.clamp(MIN_BPM_VALUE, MAX_BPM_VALUE))
    }

    /// Convenience wrapper using `Instant::now()`.
    pub fn tap(&mut self) -> Option<f32> {
        self.record_tap_at(Instant::now())
    }
}

/// Pure-Rust background BPM estimator operating on interleaved stereo `f32` PCM samples.
///
/// Analyzes up to 90 seconds from the middle of the track using low-passed (~200 Hz)
/// percussive onset energy and harmonic-weighted normalized autocorrelation across 68–172 BPM.
pub fn estimate_bpm(samples: &[f32], sample_rate: u32) -> Option<f32> {
    if sample_rate < 4_000 || samples.len() < (sample_rate as usize) * 6 {
        return None;
    }

    let total_frames = samples.len() / 2;
    let min_frames = (sample_rate as usize) * 3;
    if total_frames < min_frames {
        return None;
    }

    // Analyze up to 90s from the middle/active section so long tracks stay fast and representative.
    let max_frames = (sample_rate as usize).saturating_mul(MAX_ANALYZE_SECS);
    let analyze_frames = total_frames.min(max_frames);
    let start_frame = if total_frames > max_frames {
        (total_frames - max_frames) / 2
    } else {
        0
    };

    let decim = ((sample_rate as f64 / TARGET_DECIM_RATE).round() as usize).max(1);
    let eff_sr = sample_rate as f64 / decim as f64;
    let decimated_len = analyze_frames / decim;
    if decimated_len < (eff_sr * 3.0) as usize {
        return None;
    }

    // 1. Convert to mono, decimate via boxcar average, and apply 1-pole low-pass around 200 Hz.
    let rc = 1.0 / (2.0 * std::f64::consts::PI * LOWPASS_CUTOFF_HZ);
    let dt = 1.0 / eff_sr;
    let alpha = (dt / (rc + dt)) as f32;
    let mut lp = 0.0f32;
    let mut filtered = Vec::with_capacity(decimated_len);
    let mut abs_sum = 0.0f64;

    for chunk_idx in 0..decimated_len {
        let base_frame = start_frame + chunk_idx * decim;
        let mut mono_sum = 0.0f32;
        for j in 0..decim {
            let idx = (base_frame + j) * 2;
            mono_sum += 0.5 * (samples[idx] + samples[idx + 1]);
        }
        let mono = mono_sum / decim as f32;
        lp += alpha * (mono - lp);
        abs_sum += lp.abs() as f64;
        filtered.push(lp);
    }

    if (abs_sum / filtered.len() as f64) < 1e-4 {
        return None;
    }

    // 2. Compute ~20 ms RMS energy envelope (5 ms hop) and subtract local moving average.
    let win_len = (eff_sr * WINDOW_SECS).round().max(16.0) as usize;
    let hop_len = (eff_sr * HOP_SECS).round().max(8.0) as usize;
    if filtered.len() <= win_len {
        return None;
    }
    let env_sr = eff_sr / hop_len as f64;
    let num_env = (filtered.len() - win_len) / hop_len + 1;
    let mut energy = Vec::with_capacity(num_env);

    for i in 0..num_env {
        let s = i * hop_len;
        let e = s + win_len;
        let sq_sum: f32 = filtered[s..e].iter().map(|&x| x * x).sum();
        energy.push((sq_sum / win_len as f32).sqrt());
    }

    let avg_radius = (0.25 * env_sr).round().max(3.0) as usize;
    let mut onset = Vec::with_capacity(num_env);
    let mut prefix = Vec::with_capacity(num_env + 1);
    prefix.push(0.0f64);
    for &e in &energy {
        prefix.push(prefix.last().copied().unwrap_or(0.0) + e as f64);
    }

    let mut onset_sum = 0.0f64;
    for (i, &e) in energy.iter().enumerate() {
        let lo = i.saturating_sub(avg_radius);
        let hi = (i + avg_radius + 1).min(num_env);
        let local_avg = ((prefix[hi] - prefix[lo]) / (hi - lo) as f64) as f32;
        let val = (e - local_avg).max(0.0);
        onset_sum += val as f64;
        onset.push(val);
    }

    let onset_mean = (onset_sum / num_env as f64) as f32;
    let mut var_acc = 0.0f64;
    let mut centered = Vec::with_capacity(num_env);
    for &v in &onset {
        let d = v - onset_mean;
        var_acc += (d as f64) * (d as f64);
        centered.push(d);
    }
    if (var_acc / num_env as f64) < 1e-10 {
        return None;
    }

    // 3. Normalized autocorrelation across lags covering 68..=172 BPM (+ harmonics).
    let lag_min = (60.0 * env_sr / MAX_ESTIMATED_BPM as f64).floor().max(2.0) as usize;
    let lag_max = (60.0 * env_sr / MIN_ESTIMATED_BPM as f64).ceil() as usize;
    if lag_max + 2 >= num_env / 2 {
        return None;
    }
    let acf_limit = (lag_max * 3 + 2).min(num_env - 8);
    let mut acf = vec![0.0f32; acf_limit + 1];

    // Prefix sum of squares for fast exact O(1) window normalization per lag.
    let mut sq_prefix = Vec::with_capacity(num_env + 1);
    sq_prefix.push(0.0f64);
    for &c in &centered {
        sq_prefix.push(sq_prefix.last().copied().unwrap_or(0.0) + (c as f64) * (c as f64));
    }

    for (lag, acf_slot) in acf.iter_mut().enumerate().take(acf_limit + 1).skip(lag_min.saturating_sub(1)) {
        let overlap = num_env - lag;
        let dot: f64 = centered[..overlap]
            .iter()
            .zip(&centered[lag..])
            .map(|(&a, &b)| (a as f64) * (b as f64))
            .sum();
        let e0 = sq_prefix[overlap];
        let e1 = sq_prefix[num_env] - sq_prefix[lag];
        let denom = (e0 * e1).sqrt();
        if denom > 1e-12 {
            *acf_slot = (dot / denom) as f32;
        }
    }

    // Gather in-range ACF statistics for prominence filtering against speech/noise.
    let range_count = (lag_max - lag_min + 1) as f64;
    let acf_slice = &acf[lag_min..=lag_max];
    let acf_mean = acf_slice.iter().map(|&v| v as f64).sum::<f64>() / range_count;
    let acf_std = (acf_slice
        .iter()
        .map(|&v| {
            let d = v as f64 - acf_mean;
            d * d
        })
        .sum::<f64>()
        / range_count)
        .sqrt();

    let mut best_lag = None;
    let mut best_score = f32::NEG_INFINITY;

    for lag in lag_min..=lag_max {
        let raw = acf[lag];
        if raw <= 0.05 {
            continue;
        }
        let h2 = acf.get(lag * 2).copied().unwrap_or(0.0).max(0.0);
        let h3 = acf.get(lag * 3).copied().unwrap_or(0.0).max(0.0);
        let mut score = raw + 0.35 * h2 + 0.15 * h3;

        // Avoid picking sub-harmonic (half-tempo) when the double-tempo lag has nearly equal periodicity.
        let half_lag = lag / 2;
        if half_lag >= lag_min && acf[half_lag] >= 0.72 * raw {
            score *= 0.45;
        }

        let bpm = (60.0 * env_sr / lag as f64) as f32;
        let prior = 0.88 + 0.12 * (-0.5 * ((bpm - 120.0) / 45.0).powi(2)).exp();
        score *= prior;

        if score > best_score {
            best_score = score;
            best_lag = Some(lag);
        }
    }

    let lag = best_lag?;
    let peak_acf = acf[lag] as f64;
    let prominence = peak_acf - acf_mean;
    if peak_acf < 0.16 || prominence < 1.6 * acf_std.max(0.02) {
        return None;
    }

    // Parabolic interpolation around `lag` for sub-frame BPM accuracy.
    let refined_lag = if lag > lag_min && lag < lag_max {
        let y0 = acf[lag - 1] as f64;
        let y1 = acf[lag] as f64;
        let y2 = acf[lag + 1] as f64;
        let denom = 2.0 * (2.0 * y1 - y0 - y2);
        if denom.abs() > 1e-9 {
            let delta = ((y0 - y2) / denom).clamp(-0.5, 0.5);
            lag as f64 + delta
        } else {
            lag as f64
        }
    } else {
        lag as f64
    };

    let bpm = (60.0 * env_sr / refined_lag) as f32;
    let clamped = bpm.clamp(MIN_ESTIMATED_BPM, MAX_ESTIMATED_BPM);
    Some((clamped * 10.0).round() / 10.0)
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::{TapTempo, clamp_and_round_bpm, estimate_bpm};

    fn make_synthetic_kick_track(bpm: f32, sample_rate: u32, duration_secs: f32) -> Vec<f32> {
        let total_frames = (sample_rate as f32 * duration_secs) as usize;
        let mut samples = vec![0.0f32; total_frames * 2];
        let beat_interval = (60.0 / bpm) * sample_rate as f32;
        let kick_len = (0.09 * sample_rate as f32) as usize;

        let mut beat_idx = 0usize;
        loop {
            let start_frame = (beat_idx as f32 * beat_interval).round() as usize;
            if start_frame >= total_frames {
                break;
            }
            for k in 0..kick_len {
                let frame = start_frame + k;
                if frame >= total_frames {
                    break;
                }
                let t = k as f32 / sample_rate as f32;
                let freq = 140.0 * (-t * 28.0).exp() + 50.0;
                let env = (-t * 32.0).exp();
                let val = (2.0 * std::f32::consts::PI * freq * t).sin() * env * 0.85;
                samples[frame * 2] += val;
                samples[frame * 2 + 1] += val;
            }
            beat_idx += 1;
        }
        samples
    }

    #[test]
    fn estimates_bpm_on_synthetic_kick_tracks() {
        for target_bpm in [92.0f32, 120.0, 128.0, 145.0] {
            let pcm = make_synthetic_kick_track(target_bpm, 48_000, 12.0);
            let detected = estimate_bpm(&pcm, 48_000)
                .unwrap_or_else(|| panic!("expected BPM detection for {target_bpm} BPM"));
            assert!(
                (detected - target_bpm).abs() <= 1.5,
                "target={target_bpm}, detected={detected}"
            );
        }
    }

    #[test]
    fn returns_none_for_silence_and_white_noise() {
        let silence = vec![0.0f32; 48_000 * 2 * 6];
        assert_eq!(estimate_bpm(&silence, 48_000), None);

        // Deterministic pseudo-random noise lacks periodic beat peaks.
        let mut state: u64 = 0x1234_5678_9abc_def0;
        let mut noise = Vec::with_capacity(48_000 * 2 * 8);
        for _ in 0..(48_000 * 2 * 8) {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
            let sample = ((state >> 32) as i32 as f32) / (i32::MAX as f32) * 0.2;
            noise.push(sample);
        }
        assert_eq!(estimate_bpm(&noise, 48_000), None);
    }

    #[test]
    fn tap_tempo_computes_bpm_and_resets_after_pause() {
        let t0 = Instant::now();
        let mut tap = TapTempo::default();
        assert_eq!(tap.record_tap_at(t0), None);

        // 500 ms interval = 120.0 BPM
        assert_eq!(
            tap.record_tap_at(t0 + Duration::from_millis(500)),
            Some(120.0)
        );
        assert_eq!(
            tap.record_tap_at(t0 + Duration::from_millis(1000)),
            Some(120.0)
        );

        // Pause > 2.5s resets history and requires a new second tap.
        let after_pause = t0 + Duration::from_secs(4);
        assert_eq!(tap.record_tap_at(after_pause), None);
        // 400 ms interval = 150.0 BPM
        assert_eq!(
            tap.record_tap_at(after_pause + Duration::from_millis(400)),
            Some(150.0)
        );

        assert_eq!(clamp_and_round_bpm(127.96), Some(128.0));
        assert_eq!(clamp_and_round_bpm(15.0), None);
        assert_eq!(clamp_and_round_bpm(f32::NAN), None);
    }
}
