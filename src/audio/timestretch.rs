use std::f32::consts::PI;

const GRAIN_SIZE: usize = 1920; // 40 ms at 48 kHz
const SYNTH_HOP: usize = GRAIN_SIZE / 2; // 20 ms (50% Hann overlap)
const SEARCH_RADIUS: isize = 240; // +/- 5 ms phase-alignment window
const CORR_STRIDE: usize = 4;
const RING_CAP_FRAMES: usize = GRAIN_SIZE * 4;

/// Pre-allocated pure-Rust SOLA (Synchronized Overlap-Add) time-stretcher for Key Lock / Master Tempo.
///
/// Synthesizes 40 ms Hann-windowed grains with cross-correlation phase alignment so tempo
/// can vary across `0.50x..=2.00x` at original pitch with zero real-time heap allocations.
pub struct SolaTimeStretcher {
    hann: Box<[f32]>,
    ring: Box<[f32]>,
    prev_tail_mono: Box<[f32]>,
    read_idx: usize,
    write_idx: usize,
    buffered_frames: usize,
    resample_frac: f64,
    prev_out: (f32, f32),
    cur_out: (f32, f32),
    primed: bool,
    has_prev_tail: bool,
}

impl Default for SolaTimeStretcher {
    fn default() -> Self {
        Self::new()
    }
}

impl SolaTimeStretcher {
    /// Allocates all grain and ring buffers once upfront.
    pub fn new() -> Self {
        let mut hann = Vec::with_capacity(GRAIN_SIZE);
        for i in 0..GRAIN_SIZE {
            let w = 0.5 * (1.0 - (2.0 * PI * i as f32 / GRAIN_SIZE as f32).cos());
            hann.push(w);
        }
        Self {
            hann: hann.into_boxed_slice(),
            ring: vec![0.0f32; RING_CAP_FRAMES * 2].into_boxed_slice(),
            prev_tail_mono: vec![0.0f32; SYNTH_HOP].into_boxed_slice(),
            read_idx: 0,
            write_idx: 0,
            buffered_frames: 0,
            resample_frac: 0.0,
            prev_out: (0.0, 0.0),
            cur_out: (0.0, 0.0),
            primed: false,
            has_prev_tail: false,
        }
    }

    /// Clears buffered grains without freeing or reallocating memory.
    pub fn reset(&mut self) {
        self.ring.fill(0.0);
        self.prev_tail_mono.fill(0.0);
        self.read_idx = 0;
        self.write_idx = 0;
        self.buffered_frames = 0;
        self.resample_frac = 0.0;
        self.prev_out = (0.0, 0.0);
        self.cur_out = (0.0, 0.0);
        self.primed = false;
        self.has_prev_tail = false;
    }

    #[inline]
    fn sample_source(
        samples: &[f32],
        frame_idx: isize,
        range_start: usize,
        range_end: usize,
        wrap_loop: bool,
    ) -> (f32, f32) {
        let total_frames = samples.len() / 2;
        let end = range_end.min(total_frames);
        let start = range_start.min(end);
        if end <= start {
            return (0.0, 0.0);
        }
        let resolved = if wrap_loop {
            let span = (end - start) as isize;
            (start as isize + (frame_idx - start as isize).rem_euclid(span)) as usize
        } else {
            if frame_idx < start as isize || frame_idx >= end as isize {
                return (0.0, 0.0);
            }
            frame_idx as usize
        };
        let base = resolved * 2;
        (samples[base], samples[base + 1])
    }

    fn push_next_grain(
        &mut self,
        samples: &[f32],
        analysis_pos: &mut f64,
        range_start: usize,
        range_end: usize,
        wrap_loop: bool,
        speed: f64,
    ) -> bool {
        let total_frames = samples.len() / 2;
        let end = range_end.min(total_frames);
        let start = range_start.min(end);
        if end <= start {
            return false;
        }
        if !wrap_loop && *analysis_pos >= end as f64 {
            return false;
        }

        let nominal = analysis_pos.round() as isize;
        let best_start = if self.has_prev_tail {
            let mut best_off = 0isize;
            let mut best_corr = f32::NEG_INFINITY;
            let mut off = -SEARCH_RADIUS;
            while off <= SEARCH_RADIUS {
                let cand = nominal + off;
                let mut dot = 0.0f32;
                let mut i = 0usize;
                while i < SYNTH_HOP {
                    let (sl, sr) = Self::sample_source(
                        samples,
                        cand + i as isize,
                        start,
                        end,
                        wrap_loop,
                    );
                    let mono = 0.5 * (sl + sr);
                    dot += self.prev_tail_mono[i] * mono;
                    i += CORR_STRIDE;
                }
                if dot > best_corr {
                    best_corr = dot;
                    best_off = off;
                }
                off += 2;
            }
            nominal + best_off
        } else {
            nominal
        };

        // Zero out the newly claimed future tail segment (`SYNTH_HOP..GRAIN_SIZE`) before overlap-add.
        for i in SYNTH_HOP..GRAIN_SIZE {
            let ring_i = (self.write_idx + i) % RING_CAP_FRAMES;
            self.ring[ring_i * 2] = 0.0;
            self.ring[ring_i * 2 + 1] = 0.0;
        }

        for i in 0..GRAIN_SIZE {
            let w = self.hann[i];
            let (sl, sr) =
                Self::sample_source(samples, best_start + i as isize, start, end, wrap_loop);
            let ring_i = (self.write_idx + i) % RING_CAP_FRAMES;
            let base = ring_i * 2;
            self.ring[base] += sl * w;
            self.ring[base + 1] += sr * w;

            if i >= SYNTH_HOP {
                self.prev_tail_mono[i - SYNTH_HOP] = 0.5 * (sl + sr);
            }
        }
        self.has_prev_tail = true;

        self.write_idx = (self.write_idx + SYNTH_HOP) % RING_CAP_FRAMES;
        self.buffered_frames += SYNTH_HOP;

        *analysis_pos += SYNTH_HOP as f64 * speed.max(0.1);
        if wrap_loop {
            let span = (end - start).max(1) as f64;
            let s = start as f64;
            if *analysis_pos < s || *analysis_pos >= end as f64 {
                *analysis_pos = s + (*analysis_pos - s).rem_euclid(span);
            }
        }

        true
    }

    #[inline]
    fn pop_ring_frame(&mut self) -> Option<(f32, f32)> {
        if self.buffered_frames == 0 {
            return None;
        }
        let base = self.read_idx * 2;
        let out = (self.ring[base], self.ring[base + 1]);
        self.ring[base] = 0.0;
        self.ring[base + 1] = 0.0;
        self.read_idx = (self.read_idx + 1) % RING_CAP_FRAMES;
        self.buffered_frames -= 1;
        Some(out)
    }

    /// Produces the next stereo frame at the output stream's sample rate while holding pitch constant.
    pub fn next_frame(
        &mut self,
        samples: &[f32],
        analysis_pos: &mut f64,
        range_start: usize,
        range_end: usize,
        wrap_loop: bool,
        speed: f64,
        base_rate_step: f64,
    ) -> Option<(f32, f32)> {
        while self.buffered_frames < SYNTH_HOP + 4 {
            if !self.push_next_grain(samples, analysis_pos, range_start, range_end, wrap_loop, speed) {
                break;
            }
        }

        if !self.primed {
            let first = self.pop_ring_frame()?;
            let second = self.pop_ring_frame().unwrap_or(first);
            self.prev_out = first;
            self.cur_out = second;
            self.resample_frac = 0.0;
            self.primed = true;
        }

        while self.resample_frac >= 1.0 {
            if let Some(next_f) = self.pop_ring_frame() {
                self.prev_out = self.cur_out;
                self.cur_out = next_f;
                self.resample_frac -= 1.0;
            } else {
                return None;
            }
        }

        let t = self.resample_frac as f32;
        let out_l = self.prev_out.0 + t * (self.cur_out.0 - self.prev_out.0);
        let out_r = self.prev_out.1 + t * (self.cur_out.1 - self.prev_out.1);
        self.resample_frac += base_rate_step.max(0.01);
        Some((out_l, out_r))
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
                (measured_hz - 440.0).abs() <= 15.0,
                "speed={speed}: expected ~440 Hz, got {measured_hz} Hz"
            );
            let expected_frames = render_frames as f64 * speed;
            assert!(
                (analysis_pos - expected_frames).abs() < 3_000.0,
                "speed={speed}: analysis_pos={analysis_pos}, expected~{expected_frames}"
            );
        }
    }
}
