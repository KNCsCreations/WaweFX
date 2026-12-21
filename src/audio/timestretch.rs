// The source is always 48 kHz stereo. Render one hop at a time, retaining the
// unwindowed tail for the *next* overlap. The transport never follows read-ahead.
const HOP: usize = 768;
const OVERLAP: usize = 576;
const GRAIN: usize = HOP + OVERLAP;
const SEARCH: usize = 600;
type Stereo = (f32, f32);

/// Stereo waveform-similarity overlap-add. One shared alignment for L/R, even
/// when the channels cancel in mono. All storage is allocated off the callback.
pub struct SolaTimeStretcher {
    window: Box<[f32]>,
    grain: Box<[Stereo]>,
    candidates: Box<[Stereo]>,
    phase: f64,
    primed: bool,
    region: (usize, usize, bool),
    beat_grid: Option<(f64, f64)>,
}

impl Default for SolaTimeStretcher {
    fn default() -> Self {
        Self::new()
    }
}

impl SolaTimeStretcher {
    pub fn new() -> Self {
        Self {
            window: (0..OVERLAP)
                .map(|i| 0.5 - 0.5 * (std::f32::consts::PI * i as f32 / OVERLAP as f32).cos())
                .collect(),
            grain: vec![(0.0, 0.0); GRAIN].into_boxed_slice(),
            candidates: vec![(0.0, 0.0); GRAIN + 2 * SEARCH].into_boxed_slice(),
            phase: 0.0,
            primed: false,
            region: (0, 0, false),
            beat_grid: None,
        }
    }

    /// Offset and period are source frames, independent of the output device.
    pub fn set_beat_grid(&mut self, grid: Option<(f64, f64)>) {
        self.beat_grid = grid;
    }

    pub fn reset(&mut self) {
        self.phase = 0.0;
        self.primed = false;
    }

    #[inline]
    fn sample(&self, pcm: &[f32], index: isize) -> Stereo {
        let (start, end, looping) = self.region;
        let i = if index >= start as isize && index < end as isize {
            index as usize
        } else if looping {
            start + (index - start as isize).rem_euclid((end - start) as isize) as usize
        } else {
            return (0.0, 0.0);
        };
        (pcm[2 * i], pcm[2 * i + 1])
    }

    // Protect the entire search region around a grid beat. With dense backing
    // music a kick can be quieter than the preceding synth, and correlation
    // alone may select it twice at half speed or miss it at double speed.
    fn grid_anchor(&self, pcm: &[f32], pos: f64, speed: f64) -> Option<isize> {
        let (offset, period) = self.beat_grid?;
        let center = pos + GRAIN as f64 * speed * 0.5;
        let beat = offset + ((center - offset) / period).round() * period;
        let radius = (GRAIN as f64 * 0.5 + SEARCH as f64).max(GRAIN as f64 * speed * 0.5);
        if (center - beat).abs() > radius + 96.0 {
            return None;
        }
        // During a breakdown the grid may cross sustained notes. Leave these
        // to the phase search unless this beat actually contains an attack.
        let at = beat.round() as isize;
        let peak = |from, to| {
            (from..to)
                .map(|k| {
                    let (l, r) = self.sample(pcm, k);
                    l.abs().max(r.abs())
                })
                .fold(0.0, f32::max)
        };
        let before = peak(at - 960, at - 192);
        let attack = peak(at - 192, at + 480);
        if attack < 0.001 {
            return None;
        }
        if attack < 1.22 * before {
            // A limiter can keep the peak level constant for an entire drop.
            // Look for a burst of treble on the beat even at the same peak.
            let brightness = |start: isize| {
                let mut prev = self.sample(pcm, start - 1);
                let mut treble = 0.0;
                let mut energy = 0.0;
                for k in start..start + 576 {
                    let s = self.sample(pcm, k);
                    treble += (s.0 - prev.0).powi(2) + (s.1 - prev.1).powi(2);
                    energy += s.0 * s.0 + s.1 * s.1;
                    prev = s;
                }
                (treble, energy)
            };
            let (now, power) = brightness(at - 96);
            if now < 0.003 || (now < 0.04 * power && now < 2.0 * brightness(at - 768).0) {
                return None;
            }
        }
        Some((beat - (beat - pos) / speed).round() as isize)
    }

    // A loud attack must land at the same time in both overlapping grains.
    // Pin it to the transport before the similarity search can double or skip it.
    fn attack_anchor(&self, pcm: &[f32], pos: f64, speed: f64) -> Option<isize> {
        const BIN: isize = 48;
        let from = pos.floor() as isize - 12 * BIN;
        let to = (pos + GRAIN as f64 * speed).ceil() as isize + 4 * BIN;
        let mut history = [0.0f32; 6];
        let mut best = 0.0;
        let mut anchor = None;
        for (i, start) in (from..to).step_by(BIN as usize).enumerate() {
            let mut peak = 0.0f32;
            for k in 0..BIN {
                let (l, r) = self.sample(pcm, start + k);
                peak = peak.max(l.abs()).max(r.abs());
            }
            let previous = history.iter().copied().fold(0.0, f32::max);
            history[i % 6] = peak;
            if i >= 6 && peak > 0.001 && peak > 3.5 * previous && peak > best {
                best = peak;
                let onset = (start..start + BIN)
                    .find(|&j| {
                        let (l, r) = self.sample(pcm, j);
                        l.abs().max(r.abs()) >= peak * 0.18
                    })
                    .unwrap_or(start);
                let distance = onset as f64 - pos;
                anchor = Some((pos + distance * (1.0 - 1.0 / speed)).round() as isize);
            }
        }
        anchor
    }

    fn alignment(&mut self, pcm: &[f32], nominal: isize) -> isize {
        for i in 0..self.candidates.len() {
            self.candidates[i] = self.sample(pcm, nominal - SEARCH as isize + i as isize);
        }
        let tail = &self.grain[HOP..];
        // Normalization avoids a bias toward louder samples. The distance cost
        // breaks ties between equally good cycles without accumulating drift.
        let score = |off: usize, stride: usize| {
            let candidate = &self.candidates[off..off + OVERLAP];
            let mut dot = 0.0;
            let mut energy = 0.0;
            for i in (0..OVERLAP).step_by(stride) {
                let (a, b) = tail[i];
                let (c, d) = candidate[i];
                dot += a * c + b * d;
                energy += a * a + b * b + c * c + d * d;
            }
            let distance = off.abs_diff(SEARCH) as f32 / SEARCH as f32;
            2.0 * dot / (energy + 1e-10) - 0.06 * distance * distance
        };
        let mut best = SEARCH;
        let mut max = score(best, 6);
        for off in (0..=2 * SEARCH).step_by(4) {
            let value = score(off, 6);
            if value > max {
                best = off;
                max = value;
            }
        }
        max = f32::NEG_INFINITY;
        for off in best.saturating_sub(4)..=(best + 4).min(2 * SEARCH) {
            let value = score(off, 1);
            if value > max {
                best = off;
                max = value;
            }
        }
        nominal + best as isize - SEARCH as isize
    }

    fn synthesize(&mut self, pcm: &[f32], pos: f64, speed: f64) {
        let start = if (speed - 1.0).abs() < 1e-7 {
            pos.round() as isize
        } else if let Some(anchor) = self
            .grid_anchor(pcm, pos, speed)
            .or_else(|| self.attack_anchor(pcm, pos, speed))
        {
            anchor
        } else if !self.primed {
            pos.round() as isize
        } else {
            // Center the timing error around the middle of the grain.
            let nominal = pos + 0.5 * GRAIN as f64 * (speed - 1.0);
            self.alignment(pcm, nominal.round() as isize)
        };
        for i in 0..GRAIN {
            let (l, r) = self.sample(pcm, start + i as isize);
            self.grain[i] = if self.primed && i < OVERLAP {
                let (a, b) = self.grain[i + HOP];
                let w = self.window[i];
                (a + (l - a) * w, b + (r - b) * w)
            } else {
                (l, r)
            };
        }
        self.primed = true;
    }

    /// The caller's cursor always represents the next audible source frame.
    /// Grain alignment, output resampling and loop wrapping never advance it twice.
    #[allow(clippy::too_many_arguments)]
    #[inline]
    pub fn next_frame(
        &mut self,
        samples: &[f32],
        cursor: &mut f64,
        range_start: usize,
        range_end: usize,
        wrap_loop: bool,
        speed: f64,
        base_rate_step: f64,
    ) -> Option<Stereo> {
        let end = range_end.min(samples.len() / 2);
        if range_start >= end {
            return None;
        }
        let region = (range_start, end, wrap_loop);
        if self.region != region {
            self.reset();
            self.region = region;
        }
        let start = range_start as f64;
        let span = (end - range_start) as f64;
        if *cursor < start || *cursor >= end as f64 {
            if !wrap_loop {
                return None;
            }
            *cursor = start + (*cursor - start).rem_euclid(span);
        }
        if !self.primed || self.phase >= HOP as f64 {
            self.phase %= HOP as f64;
            self.synthesize(samples, *cursor - self.phase * speed, speed);
        }
        let i = self.phase as usize;
        let t = (self.phase - i as f64) as f32;
        let (l, r) = self.grain[i];
        let (a, b) = self.grain[i + 1];
        self.phase += base_rate_step;
        *cursor += speed * base_rate_step;
        if wrap_loop && *cursor >= end as f64 {
            *cursor = start + (*cursor - start).rem_euclid(span);
        }
        Some((l + (a - l) * t, r + (b - r) * t))
    }
}

#[cfg(test)]
mod tests {
    use std::f32::consts::PI;

    use super::SolaTimeStretcher;

    fn estimate_freq_zero_crossings(samples: &[f32], sr: f32) -> f32 {
        let mut crossings = 0usize;
        let skip = samples.len() / 5;
        for w in samples[skip..].windows(2) {
            if w[0] <= 0.0 && w[1] > 0.0 {
                crossings += 1;
            }
        }
        let dur_secs = (samples.len() - skip) as f32 / sr;
        crossings as f32 / dur_secs
    }

    #[test]
    fn exact_clock_and_pitch_on_stereo_signals_and_multiple_output_rates() {
        let frames = 48000 * 3;
        for (freq, rate, speed) in [
            (440.0, 48000, 0.5),
            (220.0, 44100, 1.08),
            (110.0, 96000, 1.33),
            (55.0, 48000, 0.87),
            (440.0, 48000, 2.0),
            (330.0, 44100, 0.9985),
        ] {
            let mut pcm = Vec::with_capacity(frames * 2);
            for i in 0..frames {
                let t = i as f64 / 48000.0;
                let v = (std::f64::consts::TAU * freq * t).sin() as f32 * 0.6;
                pcm.extend([v, -v]);
            }
            let mut s = SolaTimeStretcher::new();
            let step = 48000.0 / rate as f64;
            let mut pos = 0.0;
            let mut output = Vec::new();
            while let Some((l, r)) = s.next_frame(&pcm, &mut pos, 0, frames, false, speed, step) {
                assert!((l + r).abs() < 1e-6);
                output.push(l);
                assert!(output.len() <= rate * 7);
            }
            let len_error = (output.len() as f64 - 3.0 * rate as f64 / speed).abs();
            let hz = estimate_freq_zero_crossings(&output, rate as f32);
            let rms = (output.iter().map(|x| x * x).sum::<f32>() / output.len() as f32).sqrt();
            eprintln!(
                "{freq}Hz @ {speed}x -> {hz:.3}Hz rms={rms:.4} length error={len_error:.3} sample"
            );
            assert!(len_error <= 1.01);
            assert!((hz as f64 - freq).abs() < 1.0, "{freq} -> {hz}");
            assert!(rms > 0.38, "loss of energy: {rms}");
        }
    }

    #[test]
    fn transient_timing_and_count_survive_stretch() {
        let frames = 48000 * 4;
        let mut pcm = vec![0.0; frames * 2];
        let clicks: Vec<_> = (6000..frames - 2000).step_by(19237).collect();
        for &i in &clicks {
            pcm[2 * i] = 1.0;
            pcm[2 * i + 1] = -1.0;
        }
        for speed in [0.5, 0.87, 1.0, 1.13, 1.5, 2.0] {
            let mut s = SolaTimeStretcher::new();
            let mut pos = 0.0;
            let mut peaks = Vec::new();
            let mut n = 0;
            while let Some((l, _)) = s.next_frame(&pcm, &mut pos, 0, frames, false, speed, 1.0) {
                if l > 0.25 {
                    peaks.push(n);
                }
                n += 1;
            }
            assert_eq!(peaks.len(), clicks.len(), "{speed}: {peaks:?}");
            for (&p, &c) in peaks.iter().zip(&clicks) {
                assert!(
                    (p as f64 - c as f64 / speed).abs() <= 1.1,
                    "{speed}: {p} vs {c}"
                );
            }
        }
    }

    #[test]
    fn loop_and_live_tempo_changes_keep_an_exact_musical_clock() {
        let mut s = SolaTimeStretcher::new();
        let mut pcm = vec![0.6; 48000 * 2];
        pcm[0..6000].fill(0.0);
        pcm[44000..].fill(0.0);
        let mut pos = 3000.0;
        let mut expected = pos;
        for i in 0..160000 {
            let speed = 1.0 + 0.3 * (i as f64 / 17000.0).sin();
            let (l, _) = s
                .next_frame(&pcm, &mut pos, 3000, 22000, true, speed, 48000.0 / 44100.0)
                .unwrap();
            expected = 3000.0 + (expected - 3000.0 + speed * 48000.0 / 44100.0).rem_euclid(19000.0);
            assert!((l - 0.6).abs() < 1e-5 && (pos - expected).abs() < 1e-6);
        }
    }

    #[test]
    fn sola_timestretcher_preserves_pitch_across_speed_changes() {
        let sr = 48_000usize;
        let frames = sr * 3;
        let mut pcm = Vec::with_capacity(frames * 2);
        for i in 0..frames {
            let v = (2.0 * PI * 440.0 * (i as f32 / sr as f32)).sin() * 0.6;
            pcm.push(v);
            pcm.push(v);
        }

        for &speed in &[0.75f64, 1.35f64] {
            let mut stretcher = SolaTimeStretcher::new();
            let mut analysis_pos = 0.0f64;
            let render_frames = sr;
            let mut rendered = Vec::with_capacity(render_frames);

            for _ in 0..render_frames {
                let (l, _) = stretcher
                    .next_frame(&pcm, &mut analysis_pos, 0, frames, true, speed, 1.0)
                    .expect("stretched frame");
                rendered.push(l);
            }

            // Analysis cursor advances proportionally to speed while pitch stays near 440 Hz.
            let measured_hz = estimate_freq_zero_crossings(&rendered, sr as f32);
            assert!(
                (measured_hz - 440.0).abs() <= 1.5,
                "speed={speed}: expected ~440 Hz, got {measured_hz} Hz"
            );
            let expected_frames = render_frames as f64 * speed;
            assert!(
                (analysis_pos - expected_frames).abs() < 1.0,
                "speed={speed}: analysis_pos={analysis_pos}, expected~{expected_frames}"
            );
        }
    }
}
