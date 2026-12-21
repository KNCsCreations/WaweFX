use std::collections::VecDeque;
use std::time::Instant;

/// Minimum and maximum tempo (BPM) detected by the automatic beat estimator.
pub const MIN_ESTIMATED_BPM: f32 = 60.0;
pub const MAX_ESTIMATED_BPM: f32 = 200.0;

/// Valid user-configurable BPM range (e.g., via `÷2`, `×2`, or `TAP`).
pub const MIN_BPM_VALUE: f32 = 30.0;
pub const MAX_BPM_VALUE: f32 = 300.0;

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

/// Phase is measured from the beginning of the decoded PCM, including any silence.
/// Keep sub-display precision here and in the mixer. 0.1 BPM drifts ~150 ms in 3 minutes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BeatGrid {
    pub bpm: f32,
    pub offset_secs: f32,
    /// Index of the first bar start relative to offset_secs, if the accents are clear.
    pub downbeat: Option<u8>,
}

impl BeatGrid {
    pub fn new(bpm: f32, anchor: f64) -> Option<Self> {
        if !(MIN_BPM_VALUE..=MAX_BPM_VALUE).contains(&bpm) || !anchor.is_finite() {
            return None;
        }
        let period = 60.0 / bpm as f64;
        Some(Self {
            bpm,
            offset_secs: anchor.rem_euclid(period) as f32,
            downbeat: None,
        })
    }

    pub fn with_downbeat(mut self, downbeat: Option<u8>) -> Self {
        self.downbeat = downbeat.filter(|&index| index < 4);
        self
    }

    /// Keep a beat near the playhead fixed during a manual tempo correction.
    pub fn retime(self, bpm: f32, position: f32) -> Option<Self> {
        let period = 60.0 / self.bpm as f64;
        let offset = self.offset_secs as f64;
        let beat = ((position as f64 - offset) / period).round();
        Self::new(bpm, offset + beat * period)
    }
}

#[derive(Clone, Copy)]
struct Onset {
    time: f64,
    weight: f64,
}

// Measure bass attacks and broadband percussion separately. Sum channel energies
// after filtering, so out-of-phase stereo material does not disappear in a mono mix.
fn onsets(samples: &[f32], rate: u32) -> Vec<Onset> {
    let hop = (rate as f64 / 500.0).round() as usize;
    let dt = hop as f64 / rate as f64;
    let lp = 1.0 - (-std::f32::consts::TAU * 160.0 / rate as f32).exp();
    let mut low = [0.0f32; 2];
    let mut env = Vec::with_capacity(samples.len() / (2 * hop));
    for chunk in samples.chunks_exact(2 * hop) {
        let mut bass = 0.0;
        let mut wide = 0.0;
        for frame in chunk.as_chunks::<2>().0 {
            for ch in 0..2 {
                low[ch] += lp * (frame[ch] - low[ch]);
                bass += low[ch] * low[ch];
                wide += frame[ch] * frame[ch];
            }
        }
        env.push(((bass / hop as f32).sqrt(), (wide / hop as f32).sqrt()));
    }
    let mut events: Vec<Onset> = Vec::new();
    let mut slow = (0.0f32, 0.0f32);
    let mut recent = [(0.0f32, 0.0f32); 4];
    let mut peak = 0.0f32;
    for (i, &(bass, wide)) in env.iter().enumerate() {
        let prev = recent[i % 4];
        recent[i % 4] = (bass, wide);
        let b = (bass - prev.0.max(slow.0) * 1.35).max(0.0);
        let w = (wide - prev.1.max(slow.1) * 1.28).max(0.0);
        slow.0 += 0.045 * (bass - slow.0);
        slow.1 += 0.045 * (wide - slow.1);
        let strength = b + 0.38 * w;
        peak = peak.max(strength);
        if strength <= 0.0001 {
            continue;
        }
        // Backtrack from the attack maximum to its leading edge (not the RMS peak).
        let mut start = i;
        let threshold = (bass + 0.38 * wide) - 0.84 * strength;
        while start > i.saturating_sub(6) {
            let prev = env[start - 1];
            if prev.0 + 0.38 * prev.1 <= threshold {
                break;
            }
            start -= 1;
        }
        let hit = Onset {
            time: start as f64 * dt,
            weight: strength as f64,
        };
        if let Some(last) = events.last_mut()
            && hit.time - last.time < 0.068
        {
            if hit.weight > last.weight {
                *last = hit;
            }
            continue;
        }
        events.push(hit);
    }
    events.retain(|e| e.weight > peak as f64 * 0.055);
    // Limit the influence of a few exceptionally loud accents.
    if !events.is_empty() {
        let mean = events.iter().map(|e| e.weight).sum::<f64>() / events.len() as f64;
        for e in &mut events {
            e.weight = e.weight.min(3.0 * mean);
        }
    }
    events
}

// Each pair of attacks votes for an interval. Integrate several multiples of a
// candidate period, then refine using long baselines instead of rounding one lag.
fn estimate_period(hits: &[Onset]) -> Option<f64> {
    let mut intervals = vec![0.0; 8120];
    for (i, a) in hits.iter().enumerate() {
        for b in &hits[i + 1..] {
            let lag = (1000.0 * (b.time - a.time)).round() as usize;
            if lag > 8100 {
                break;
            }
            intervals[lag] += a.weight * b.weight;
        }
    }
    let mut smooth = vec![0.0; intervals.len()];
    for (i, &v) in intervals.iter().enumerate() {
        if v == 0.0 {
            continue;
        }
        for d in -16i32..=16 {
            smooth[(i as i32 + d) as usize] += v * (1.0 - (d as f64 / 17.0).powi(2)).powi(2);
        }
    }
    let vote = |ms: f64| smooth[ms.round() as usize];
    let mut best = 0.0;
    let mut period = 0.0;
    let min = 60_000.0 / MAX_ESTIMATED_BPM as f64;
    let max = 60_000.0 / MIN_ESTIMATED_BPM as f64;
    for tick in (min * 4.0) as usize..=(max * 4.0) as usize {
        let p = tick as f64 * 0.25;
        let mut score = 0.0;
        for n in 1..=8 {
            score += vote(p * n as f64) / (n as f64).sqrt();
        }
        // A repeating four-beat pattern is stronger evidence than a single
        // syncopated kick interval. Compare subdivisions against two beats
        // as well, so alternating kick/snare accents do not double the tempo.
        score += 0.5 * vote(4.0 * p);
        for divisor in [2.0, 3.0] {
            let sub = vote(p / divisor);
            if p / divisor >= min - 2.0
                && (sub > 0.80 * vote(p).max(vote(2.0 * p)) || sub > 1.65 * vote(p))
            {
                score *= 0.65;
            }
        }
        // Ambiguous half/double pulses are common in breaks. Use a gentle
        // tempo prior only at the edges of the detection range.
        let bpm = 60_000.0 / p;
        score *= 1.0 - 0.18 * ((bpm - bpm.clamp(90.0, 155.0)).abs() / 25.0).min(1.0);
        if score > best {
            best = score;
            period = p * 0.001;
        }
    }
    if best <= 0.0 {
        return None;
    }
    Some(refine(hits, period))
}

fn refine(hits: &[Onset], mut period: f64) -> f64 {
    // A sub-millisecond initial error still matters for long tracks. Fit pairs
    // over progressively wider time spans before folding everything onto one beat.
    for horizon in [8.0, 32.0, 96.0] {
        let mut num = 0.0;
        let mut denom = 0.0;
        for (i, a) in hits.iter().enumerate() {
            for b in &hits[i + 1..] {
                let elapsed = b.time - a.time;
                if elapsed > horizon {
                    break;
                }
                let beats = (elapsed / period).round();
                let residual = elapsed - beats * period;
                if residual.abs() < 0.022 {
                    let weight = a.weight * b.weight * (1.0 - (residual / 0.022).powi(2));
                    num += weight * elapsed * beats;
                    denom += weight * beats * beats;
                }
            }
        }
        if denom > 0.0 {
            period = num / denom;
        }
    }
    period
}

fn estimate_phase(hits: &[Onset], period: f64) -> f64 {
    const BINS: usize = 256;
    let mut phases = [0.0; BINS];
    let radius = (0.022 * BINS as f64 / period).round() as isize;
    for hit in hits {
        let center = (hit.time / period * BINS as f64).round() as isize;
        for d in -radius..=radius {
            let i = (center + d).rem_euclid(BINS as isize) as usize;
            phases[i] += hit.weight * (1.0 - (d as f64 / radius as f64).powi(2)).powi(2);
        }
    }
    let bin = (0..BINS)
        .max_by(|&a, &b| phases[a].total_cmp(&phases[b]))
        .unwrap_or(0);
    bin as f64 * period / BINS as f64
}

// Separate the attacks of hats and snares even when bass notes are sustained.
fn percussion(samples: &[f32], rate: u32) -> (Vec<Onset>, Vec<f32>) {
    let hop = (rate as f64 / 500.0).round() as usize;
    let dt = hop as f64 / rate as f64;
    let lp = 1.0 - (-std::f32::consts::TAU * 4000.0 / rate as f32).exp();
    let bass_lp = 1.0 - (-std::f32::consts::TAU * 125.0 / rate as f32).exp();
    let mut bass = [0.0f32; 2];
    let mut bass_env = Vec::with_capacity(samples.len() / (2 * hop));
    let mut low = [0.0f32; 2];
    let mut env = Vec::with_capacity(samples.len() / (2 * hop));
    for chunk in samples.chunks_exact(2 * hop) {
        let mut wide = 0.0;
        let mut energy = 0.0;
        for frame in chunk.as_chunks::<2>().0 {
            for ch in 0..2 {
                bass[ch] += bass_lp * (frame[ch] - bass[ch]);
                energy += bass[ch] * bass[ch];
                low[ch] += lp * (frame[ch] - low[ch]);
                wide += (frame[ch] - low[ch]).powi(2);
            }
        }
        bass_env.push((energy / hop as f32).sqrt());
        env.push((wide / hop as f32).sqrt());
    }
    let mut events: Vec<Onset> = vec![];
    let mut trend = 0.0f32;
    let mut peak = 0.0f32;
    for (i, &e) in env.iter().enumerate() {
        let strength = e - 1.28 * trend;
        trend += 0.12 * (e - trend);
        if strength < 0.0005 {
            continue;
        }
        peak = peak.max(strength);
        let mut start = i;
        while start > i.saturating_sub(5) && env[start - 1] > e - 0.8 * strength {
            start -= 1;
        }
        let hit = Onset {
            time: start as f64 * dt,
            weight: strength as f64,
        };
        if let Some(last) = events.last_mut()
            && hit.time - last.time < 0.055
        {
            if hit.weight > last.weight {
                *last = hit;
            }
        } else {
            events.push(hit);
        }
    }
    events.retain(|e| e.weight > peak as f64 * 0.095);
    (events, bass_env)
}

// Compare low-frequency energy before and after each eighth note over whole bars.
// In a two-step break, one kick lands on the downbeat, the other 2½ beats later.
// Require both accents to stand out before using the bar to line up two tracks.
fn break_downbeat(grid: BeatGrid, bass: &[f32], dt: f64) -> Option<u8> {
    let period = 60.0 / grid.bpm as f64;
    let mut accents = [0.0; 8];
    let mut counts = [0usize; 8];
    let window = |start: f64, end: f64| {
        let bins = &bass[(start / dt).round() as usize..(end / dt).round() as usize];
        bins.iter().sum::<f32>() as f64 / bins.len() as f64
    };
    for (i, t) in (0..).map(|i| (i, grid.offset_secs as f64 + i as f64 * period * 0.5)) {
        if t + 0.090 >= bass.len() as f64 * dt {
            break;
        }
        if t < 0.080 {
            continue;
        }
        let before = window(t - 0.018, t + 0.018);
        let after = window(t + 0.040, t + 0.085);
        accents[i % 8] += (after - before) / (after + before + 0.02);
        counts[i % 8] += 1;
    }
    if counts.iter().any(|&count| count < 6) {
        return None;
    }
    for (v, n) in accents.iter_mut().zip(counts) {
        *v /= n as f64;
    }
    for first in (0..8).step_by(2) {
        let other = (first + 5) % 8;
        let rest = (0..8)
            .filter(|&i| i != first && i != other)
            .map(|i| accents[i])
            .fold(0.0, f64::max);
        if accents[first].min(accents[other]) > (rest + 0.04).max(0.08) {
            return Some((first / 2) as u8);
        }
    }
    None
}

// Compare half-time, straight and syncopated pulses on the same set of
// percussive events. A fast pulse needs real attacks on both alternating beats.
fn percussion_grid(samples: &[f32], rate: u32, bass_period: f64) -> Option<BeatGrid> {
    let (hits, bass) = percussion(samples, rate);
    if hits.len() < 12 {
        return None;
    }
    let dt = (rate as f64 / 500.0).round() / rate as f64;
    let high_period = estimate_period(&hits)?;
    let total = hits.iter().map(|h| h.weight).sum::<f64>();
    let mut best = None;
    let mut best_score = 0.0;
    let mut tried: Vec<f64> = Vec::new();
    for seed in [high_period, bass_period] {
        for multiplier in [1.0, 2.0, 0.5, 1.5, 2.0 / 3.0] {
            let period = seed / multiplier;
            if !((60.0 / MAX_ESTIMATED_BPM as f64 - 0.001)
                ..=(60.0 / MIN_ESTIMATED_BPM as f64 + 0.002))
                .contains(&period)
                || tried.iter().any(|&p| (p - period).abs() < 0.0005)
            {
                continue;
            }
            tried.push(period);
            let Some(mut grid) = fit(&hits, refine(&hits, period)) else {
                continue;
            };
            let p = 60.0 / grid.bpm as f64;
            let mut weight = [0.0; 2];
            for hit in &hits {
                let beat = (hit.time - grid.offset_secs as f64) / p;
                let err = (beat - beat.round()).abs() * p;
                if err < 0.014 {
                    weight[(beat.round() as i64 & 1) as usize] += hit.weight;
                }
            }
            let support = (weight[0] + weight[1]) / total;
            let balance = weight[0].min(weight[1]) / weight[0].max(weight[1]);
            if support < 0.34 || balance < 0.18 {
                continue;
            }
            grid.downbeat = break_downbeat(grid, &bass, dt);
            let score =
                support * (0.6 + 0.4 * balance) + if grid.downbeat.is_some() { 0.25 } else { 0.0 };
            if score > best_score {
                best = Some(grid);
                best_score = score;
            }
        }
    }
    best
}

pub fn analyze_beats(samples: &[f32], sample_rate: u32) -> Option<BeatGrid> {
    if sample_rate < 4000 || samples.len() < sample_rate as usize * 6 {
        return None;
    }
    let hits = onsets(samples, sample_rate);
    if hits.len() < 4 {
        return None;
    }
    let period = estimate_period(&hits)?;
    let basic = fit(&hits, period);
    if let Some(grid) = percussion_grid(samples, sample_rate, period)
        && (basic.is_none() || grid.downbeat.is_some())
    {
        return Some(grid);
    }
    basic
}

fn fit(hits: &[Onset], mut period: f64) -> Option<BeatGrid> {
    let mut offset = estimate_phase(hits, period);
    let mut aligned = 0.0;
    let mut count = 0;
    // Robust weighted regression on the actual beat times rejects offbeats,
    // missed kicks, fills and isolated transients without shifting beat indices.
    for tolerance in [0.040, 0.022, 0.014] {
        aligned = 0.0;
        count = 0;
        let (mut sum, mut x, mut y, mut xx, mut xy) = (0.0, 0.0, 0.0, 0.0, 0.0);
        for hit in hits {
            let n = ((hit.time - offset) / period).round();
            let residual = hit.time - (offset + n * period);
            if residual.abs() >= tolerance {
                continue;
            }
            let w = hit.weight * (1.0 - (residual / tolerance).powi(2)).powi(2);
            aligned += hit.weight;
            count += 1;
            sum += w;
            x += w * n;
            y += w * hit.time;
            xx += w * n * n;
            xy += w * n * hit.time;
        }
        let det = sum * xx - x * x;
        if count < 4 || det <= 0.0 {
            return None;
        }
        period = (sum * xy - x * y) / det;
        offset = (y - period * x) / sum;
    }
    let total = hits.iter().map(|h| h.weight).sum::<f64>();
    let span = hits.last()?.time - hits.first()?.time;
    if aligned < 0.21 * total || (count as f64) < 0.25 * span / period {
        return None;
    }
    let bpm = (60.0 / period) as f32;
    if !(MIN_ESTIMATED_BPM - 0.1..=MAX_ESTIMATED_BPM + 0.1).contains(&bpm) {
        return None;
    }
    BeatGrid::new(bpm, offset)
}

pub fn estimate_bpm(samples: &[f32], sample_rate: u32) -> Option<f32> {
    analyze_beats(samples, sample_rate).map(|grid| grid.bpm)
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
    fn grid_tracks_fractional_tempo_across_intro_break_and_offbeats() {
        for (rate, tempo) in [
            (48_000u32, 126.73f64),
            (44_100, 91.25),
            (48_000, 174.0),
            (48_000, 77.0),
        ] {
            let sr = rate as f64;
            let mut pcm = vec![0.0; 2 * rate as usize * 36];
            let intro = 2.183;
            let beat = 60.0 / tempo;
            let mut seed = 1985u32;
            for (i, pair) in pcm.as_chunks_mut::<2>().0.iter_mut().enumerate() {
                let t = i as f64 / sr - intro;
                if t < 0.0 || (13.0..17.0).contains(&t) {
                    continue;
                }
                let n = (t / beat).floor() as i32;
                let x = t.rem_euclid(beat);
                let kick = if n % 11 != 7 {
                    (std::f64::consts::TAU * x * (55.0 + 92.0 * (-x * 35.0).exp())).sin()
                        * (-x * 28.0).exp()
                        * if n % 4 == 0 { 0.91 } else { 0.74 }
                } else {
                    0.0
                };
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                let noise = seed as i32 as f64 / i32::MAX as f64;
                let hat = noise * 0.26 * (-x.rem_euclid(beat * 0.5) * 85.0).exp();
                let snare = if n % 2 == 1 {
                    noise * 0.43 * (-x * 28.0).exp()
                } else {
                    0.0
                };
                let bass = 0.16 * (t * std::f64::consts::TAU * 82.4).sin();
                let synth = 0.09 * (t * std::f64::consts::TAU * 329.63).sin();
                pair[0] = (kick + hat + bass + synth + snare) as f32;
                pair[1] = (kick - hat + bass - synth + snare) as f32;
            }
            let grid =
                super::analyze_beats(&pcm, rate).unwrap_or_else(|| panic!("no grid at {tempo}"));
            let inferred = 60.0 / grid.bpm as f64;
            let phase_error = |time: f64| {
                let cycle = (time - grid.offset_secs as f64) / inferred;
                (cycle - cycle.round()).abs() * inferred
            };
            let last = intro + ((35.9 - intro) / beat).floor() * beat;
            eprintln!(
                "target={tempo}, grid={grid:?}, first/last error (ms) {:.3}/{:.3}",
                phase_error(intro) * 1000.0,
                phase_error(last) * 1000.0
            );
            assert!((grid.bpm as f64 - tempo).abs() < 0.025);
            assert!(phase_error(intro) < 0.004 && phase_error(last) < 0.004);
        }
    }

    #[test]
    fn syncopated_kicks_follow_the_pulse_instead_of_the_loudest_interval() {
        // Eight eighth notes per bar. The first pattern used to produce 116 BPM
        // because the gap between two kicks can span one and a half beats.
        for (tempo, kicks) in [
            (174.0f64, &[0usize, 5][..]),
            (135.0, &[0, 3, 4, 5]),
            (94.0, &[0, 3, 4]),
        ] {
            let mut pcm = vec![0.0; 48_000 * 2 * 36];
            let mut seed = 56u32;
            for (i, frame) in pcm.as_chunks_mut::<2>().0.iter_mut().enumerate() {
                let t = i as f64 / 48000.0 - 0.18;
                if t < 0.0 {
                    continue;
                }
                let eighth = t * tempo / 30.0;
                let n = eighth.floor() as usize % 8;
                let x = eighth.fract() * 30.0 / tempo;
                let kick = if kicks.contains(&n) {
                    0.8 * ((360.0 + 200.0 * (-x * 22.0).exp()) * x).sin() * (-x * 24.0).exp()
                } else {
                    0.0
                };
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                let noise = seed as i32 as f64 / i32::MAX as f64;
                let snare = if [2, 6].contains(&n) {
                    (0.57 * noise + 0.38 * (1200.0 * x).sin()) * (-x * 24.0).exp()
                } else {
                    0.0
                };
                let hat = if n % 2 == 1 {
                    0.38 * noise * (-x * 70.0).exp()
                } else {
                    0.0
                };
                let tone = |hz: f64| (std::f64::consts::TAU * hz * t).sin();
                let bed = 0.11 * tone(82.41) + 0.09 * tone(329.63) + 0.065 * tone(440.0);
                frame.fill((bed + kick + snare + hat) as f32);
            }
            let grid =
                super::analyze_beats(&pcm, 48000).unwrap_or_else(|| panic!("no grid at {tempo}"));
            assert!(
                (grid.bpm as f64 - tempo).abs() < 0.025,
                "{tempo} -> {grid:?}"
            );
            assert!(
                (grid.offset_secs - 0.18).abs() < 0.004,
                "{tempo} -> {grid:?}"
            );
        }
    }

    #[test]
    fn phase_survives_silent_intro_stereo_cancellation_and_sparse_clicks() {
        for bpm in [60.0, 87.6, 112.4, 129.89, 180.0, 200.0] {
            let mut pcm = vec![0.0; 2 * 48_000 * 16];
            let mut t = 0.237;
            while t < 15.9 {
                let i = (t * 48000.0_f64).round() as usize;
                pcm[2 * i] = 0.5;
                pcm[2 * i + 1] = -0.5;
                t += 60.0 / bpm;
            }
            let grid =
                super::analyze_beats(&pcm, 48000).unwrap_or_else(|| panic!("no grid at {bpm}"));
            assert!((grid.bpm as f64 - bpm).abs() < 0.025, "{bpm} -> {grid:?}");
            assert!((grid.offset_secs - 0.237).abs() < 0.003, "{grid:?}");
        }
    }

    #[test]
    fn sustained_tones_do_not_invent_a_grid() {
        for freq in [55.0, 220.0, 440.0, 1000.0] {
            let mut pcm = Vec::new();
            for i in 0..48000 * 7 {
                let v = (std::f64::consts::TAU * freq * i as f64 / 48000.0).sin() as f32;
                pcm.extend([v, v]);
            }
            assert_eq!(super::analyze_beats(&pcm, 48000), None, "{freq}Hz");
        }
    }

    #[test]
    fn compressed_two_step_break_recovers_full_tempo_and_bar_phase() {
        for (tempo, intro) in [(172.67, 0.587), (176.0, 1.05)] {
            let mut pcm = vec![0.0; 48_000 * 2 * 42];
            let mut seed = 92u32;
            for (i, pair) in pcm.as_chunks_mut::<2>().0.iter_mut().enumerate() {
                let t = i as f64 / 48000.0;
                let b = (t - intro) * tempo / 60.0;
                let step = (2.0 * b).floor().rem_euclid(8.0) as usize;
                let x = (2.0 * b).rem_euclid(1.0) * 30.0 / tempo;
                let synth = 0.16 * (t * std::f64::consts::TAU * 82.41).sin()
                    + 0.19 * (t * std::f64::consts::TAU * 333.33).sin();
                let mut drum = 0.0;
                if b >= 0.0 && !(15.0..20.0).contains(&t) {
                    seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                    let noise = seed as i32 as f64 / i32::MAX as f64;
                    let accent = if [2, 6].contains(&step) {
                        1.0
                    } else if step.is_multiple_of(2) {
                        0.6
                    } else {
                        0.4
                    };
                    drum += noise * accent * (-x * 110.0).exp();
                    if [0, 5].contains(&step) {
                        let time = (x - 0.017).max(0.0);
                        drum += 0.95 * (time * 381.0).sin() * (-time * 20.0).exp();
                    }
                }
                pair[0] = (3.8 * (drum + synth)).tanh() as f32;
                pair[1] = (3.8 * (drum - synth)).tanh() as f32;
            }
            let grid = super::analyze_beats(&pcm, 48000).unwrap();
            assert!((grid.bpm as f64 - tempo).abs() < 0.015, "{tempo} {grid:?}");
            let first =
                grid.offset_secs as f64 + grid.downbeat.unwrap() as f64 * 60.0 / grid.bpm as f64;
            assert!((first - intro).abs() < 0.004, "{tempo} {grid:?}");
        }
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
