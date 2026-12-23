use std::f32::consts::TAU;

use serde::{Deserialize, Serialize};

/// Time-scaled resolution and bounds for desktop DJ deck waveforms.
pub const DJ_DESKTOP_BINS_PER_SEC: f32 = 80.0;
pub const DJ_DESKTOP_MIN_BARS: usize = 512;
pub const DJ_DESKTOP_MAX_BARS: usize = 16_000;

/// Time-scaled resolution and bounds for compact web companion DJ decks.
pub const DJ_REMOTE_BINS_PER_SEC: f32 = 60.0;
pub const DJ_REMOTE_MIN_BARS: usize = 420;
pub const DJ_REMOTE_MAX_BARS: usize = 6_000;

/// Computes the time-scaled RGB waveform bin count for desktop rendering.
pub fn desktop_bar_count(total_frames: usize, sample_rate: u32) -> usize {
    scaled_bar_count(
        total_frames,
        sample_rate,
        DJ_DESKTOP_BINS_PER_SEC,
        DJ_DESKTOP_MIN_BARS,
        DJ_DESKTOP_MAX_BARS,
    )
}

/// Computes the time-scaled RGB waveform bin count for remote web clients.
pub fn remote_bar_count(total_frames: usize, sample_rate: u32) -> usize {
    scaled_bar_count(
        total_frames,
        sample_rate,
        DJ_REMOTE_BINS_PER_SEC,
        DJ_REMOTE_MIN_BARS,
        DJ_REMOTE_MAX_BARS,
    )
}

fn scaled_bar_count(
    total_frames: usize,
    sample_rate: u32,
    bins_per_sec: f32,
    min_bars: usize,
    max_bars: usize,
) -> usize {
    if total_frames == 0 || sample_rate == 0 {
        return 0;
    }
    let duration_secs = total_frames as f64 / sample_rate as f64;
    let raw = (duration_secs * bins_per_sec as f64).round() as usize;
    raw.clamp(min_bars, max_bars).min(total_frames)
}

const LOW_CROSSOVER_HZ: f32 = 200.0;
const HIGH_CROSSOVER_HZ: f32 = 2_500.0;

/// Perceptual band weighting so mid/vocals and hi-hats remain vivid alongside sub-bass.
const LOW_GAIN_WEIGHT: f32 = 1.0;
const MID_GAIN_WEIGHT: f32 = 1.35;
const HIGH_GAIN_WEIGHT: f32 = 2.1;

/// One normalized bucket of a 3-band RGB DJ waveform (`0.0..=1.0` per field).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RgbWaveformBin {
    pub low: f32,
    pub mid: f32,
    pub high: f32,
    pub total: f32,
}

/// Compact quantized 8-bit representation sent once per track load over WebSocket/HTTP.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompactRgbWaveform {
    pub bins: usize,
    /// Base64-encoded interleaved bytes `[peak, low, mid, high]` per bin (4 * bins bytes raw).
    pub data: String,
}

impl CompactRgbWaveform {
    /// Quantizes normalized `[0.0, 1.0]` RGB waveform bins into Base64-packed interleaved bytes.
    pub fn from_bins(bins: &[RgbWaveformBin]) -> Self {
        let mut raw = Vec::with_capacity(bins.len() * 4);
        for b in bins {
            raw.push(quantize_unit(b.total));
            raw.push(quantize_unit(b.low));
            raw.push(quantize_unit(b.mid));
            raw.push(quantize_unit(b.high));
        }
        Self {
            bins: bins.len(),
            data: encode_base64(&raw),
        }
    }

    /// Decodes the Base64-packed bytes back into interleaved `[peak, low, mid, high]` tuples.
    #[cfg(test)]
    pub fn decode_bytes(&self) -> Option<Vec<u8>> {
        let bytes = decode_base64(&self.data)?;
        if bytes.len() != self.bins * 4 {
            return None;
        }
        Some(bytes)
    }
}

const B64_ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Dependency-free standard RFC 4648 Base64 encoder with `=` padding.
pub fn encode_base64(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0];
        let b1 = if chunk.len() > 1 { chunk[1] } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] } else { 0 };
        let n = ((b0 as u32) << 16) | ((b1 as u32) << 8) | (b2 as u32);

        out.push(B64_ALPHABET[((n >> 18) & 0x3F) as usize] as char);
        out.push(B64_ALPHABET[((n >> 12) & 0x3F) as usize] as char);
        if chunk.len() > 1 {
            out.push(B64_ALPHABET[((n >> 6) & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(B64_ALPHABET[(n & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

/// Dependency-free standard RFC 4648 Base64 decoder with `=` padding validation.
#[cfg(test)]
pub fn decode_base64(input: &str) -> Option<Vec<u8>> {
    fn val(b: u8) -> Option<u32> {
        match b {
            b'A'..=b'Z' => Some((b - b'A') as u32),
            b'a'..=b'z' => Some((b - b'a' + 26) as u32),
            b'0'..=b'9' => Some((b - b'0' + 52) as u32),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }

    let bytes = input.as_bytes();
    if bytes.is_empty() {
        return Some(Vec::new());
    }
    if !bytes.len().is_multiple_of(4) {
        return None;
    }

    let mut out = Vec::with_capacity((bytes.len() / 4) * 3);
    for (ci, chunk) in bytes.chunks_exact(4).enumerate() {
        let is_last = ci + 1 == bytes.len() / 4;
        let v0 = val(chunk[0])?;
        let v1 = val(chunk[1])?;
        match (chunk[2], chunk[3]) {
            (b'=', b'=') if is_last => {
                let n = (v0 << 18) | (v1 << 12);
                out.push(((n >> 16) & 0xFF) as u8);
            }
            (c2, b'=') if is_last => {
                let v2 = val(c2)?;
                let n = (v0 << 18) | (v1 << 12) | (v2 << 6);
                out.push(((n >> 16) & 0xFF) as u8);
                out.push(((n >> 8) & 0xFF) as u8);
            }
            (c2, c3) => {
                let v2 = val(c2)?;
                let v3 = val(c3)?;
                let n = (v0 << 18) | (v1 << 12) | (v2 << 6) | v3;
                out.push(((n >> 16) & 0xFF) as u8);
                out.push(((n >> 8) & 0xFF) as u8);
                out.push((n & 0xFF) as u8);
            }
        }
    }
    Some(out)
}

#[inline]
fn quantize_unit(v: f32) -> u8 {
    if !v.is_finite() {
        return 0;
    }
    (v.clamp(0.0, 1.0) * 255.0).round() as u8
}

/// Computes a stereo-safe 3-band RGB waveform directly from interleaved stereo PCM.
///
/// Each stereo channel is filtered independently through cascaded 1-pole crossovers
/// (`< 200 Hz` low, `200 Hz – 2.5 kHz` mid, `> 2.5 kHz` high), and squared band energies
/// are summed across both channels so wide or out-of-phase stereo material never cancels out.
pub fn compute_rgb_waveform(
    samples: &[f32],
    sample_rate: u32,
    num_bars: usize,
) -> Vec<RgbWaveformBin> {
    let total_frames = samples.len() / 2;
    if total_frames == 0 || num_bars == 0 || sample_rate == 0 {
        return Vec::new();
    }

    let sr = sample_rate as f32;
    let a_low = (1.0 - (-TAU * LOW_CROSSOVER_HZ / sr).exp()).clamp(0.0, 1.0);
    let a_high = (1.0 - (-TAU * HIGH_CROSSOVER_HZ / sr).exp()).clamp(0.0, 1.0);

    let mut lp_low_1 = [0.0f32; 2];
    let mut lp_low_2 = [0.0f32; 2];
    let mut lp_high_1 = [0.0f32; 2];
    let mut lp_high_2 = [0.0f32; 2];

    let mut energy_low = vec![0.0f64; num_bars];
    let mut energy_mid = vec![0.0f64; num_bars];
    let mut energy_high = vec![0.0f64; num_bars];
    let mut bucket_sq_sum = vec![0.0f64; num_bars];
    let mut bucket_peaks = vec![0.0f32; num_bars];
    let mut bucket_counts = vec![0usize; num_bars];
    let mut max_peak = 0.0f32;

    for frame_idx in 0..total_frames {
        let bucket = (frame_idx * num_bars) / total_frames;
        let x_l = samples[frame_idx * 2];
        let x_r = samples[frame_idx * 2 + 1];

        let mut e_l = 0.0f64;
        let mut e_m = 0.0f64;
        let mut e_h = 0.0f64;
        let mut sq_sum = 0.0f64;

        for (ch, raw_x) in [x_l, x_r].into_iter().enumerate() {
            let x = if raw_x.is_finite() { raw_x } else { 0.0 };
            sq_sum += (x as f64) * (x as f64);
            lp_low_1[ch] += a_low * (x - lp_low_1[ch]);
            lp_low_2[ch] += a_low * (lp_low_1[ch] - lp_low_2[ch]);
            lp_high_1[ch] += a_high * (x - lp_high_1[ch]);
            lp_high_2[ch] += a_high * (lp_high_1[ch] - lp_high_2[ch]);

            let low = lp_low_2[ch];
            let mid = lp_high_2[ch] - low;
            let high = x - lp_high_2[ch];

            e_l += (low as f64) * (low as f64);
            e_m += (mid as f64) * (mid as f64);
            e_h += (high as f64) * (high as f64);
        }

        energy_low[bucket] += e_l;
        energy_mid[bucket] += e_m;
        energy_high[bucket] += e_h;
        bucket_sq_sum[bucket] += sq_sum;
        bucket_counts[bucket] += 1;

        let p_l = if x_l.is_finite() { x_l.abs() } else { 0.0 };
        let p_r = if x_r.is_finite() { x_r.abs() } else { 0.0 };
        let frame_peak = p_l.max(p_r);
        if frame_peak > bucket_peaks[bucket] {
            bucket_peaks[bucket] = frame_peak;
        }
        if frame_peak > max_peak {
            max_peak = frame_peak;
        }
    }

    let mut max_rms = 0.0f32;
    let mut bucket_rms = Vec::with_capacity(num_bars);
    for b in 0..num_bars {
        let denom = (bucket_counts[b].max(1) * 2) as f64;
        let rms = (bucket_sq_sum[b] / denom).sqrt() as f32;
        if rms > max_rms {
            max_rms = rms;
        }
        bucket_rms.push(rms);
    }

    let inv_max_peak = 1.0 / max_peak.max(1e-4);
    let inv_max_rms = 1.0 / max_rms.max(1e-4);
    let mut bins = Vec::with_capacity(num_bars);
    for b in 0..num_bars {
        let denom = (bucket_counts[b].max(1) * 2) as f64;
        let rms_low = (energy_low[b] / denom).sqrt() as f32;
        let rms_mid = (energy_mid[b] / denom).sqrt() as f32;
        let rms_high = (energy_high[b] / denom).sqrt() as f32;

        let wl = rms_low * LOW_GAIN_WEIGHT;
        let wm = rms_mid * MID_GAIN_WEIGHT;
        let wh = rms_high * HIGH_GAIN_WEIGHT;
        let band_max = wl.max(wm).max(wh);

        let (low, mid, high) = if band_max > 1e-6 {
            (
                (wl / band_max).clamp(0.0, 1.0),
                (wm / band_max).clamp(0.0, 1.0),
                (wh / band_max).clamp(0.0, 1.0),
            )
        } else {
            (0.0, 0.0, 0.0)
        };

        let peak_norm = (bucket_peaks[b] * inv_max_peak).clamp(0.0, 1.0);
        let rms_norm = (bucket_rms[b] * inv_max_rms).clamp(0.0, 1.0);
        let total = (peak_norm * 0.55 + rms_norm * 0.45).clamp(0.0, 1.0).powf(1.25);
        bins.push(RgbWaveformBin {
            low,
            mid,
            high,
            total,
        });
    }

    smooth_rgb_bands(&mut bins);
    bins
}

/// Applies a light 3-tap `[0.25, 0.50, 0.25]` horizontal smoothing pass over `(low, mid, high)`
/// across adjacent bins while keeping `total` peaks untouched so transients stay crisp.
fn smooth_rgb_bands(bins: &mut [RgbWaveformBin]) {
    if bins.len() < 3 {
        return;
    }
    let src: Vec<RgbWaveformBin> = bins.to_vec();
    let last = src.len() - 1;
    for i in 0..src.len() {
        let prev = src[i.saturating_sub(1)];
        let cur = src[i];
        let next = src[(i + 1).min(last)];
        let l = 0.25 * prev.low + 0.50 * cur.low + 0.25 * next.low;
        let m = 0.25 * prev.mid + 0.50 * cur.mid + 0.25 * next.mid;
        let h = 0.25 * prev.high + 0.50 * cur.high + 0.25 * next.high;
        let band_max = l.max(m).max(h);
        let (low, mid, high) = if band_max > 1e-6 {
            (
                (l / band_max).clamp(0.0, 1.0),
                (m / band_max).clamp(0.0, 1.0),
                (h / band_max).clamp(0.0, 1.0),
            )
        } else {
            (0.0, 0.0, 0.0)
        };
        bins[i] = RgbWaveformBin {
            low,
            mid,
            high,
            total: cur.total,
        };
    }
}

/// Resamples precomputed RGB waveform bins to `target_bars` (max-pooling peaks and
/// energy-averaging band intensities).
pub fn resample_rgb_waveform(bins: &[RgbWaveformBin], target_bars: usize) -> Vec<RgbWaveformBin> {
    if bins.is_empty() || target_bars == 0 {
        return Vec::new();
    }
    if bins.len() == target_bars {
        return bins.to_vec();
    }

    let src_len = bins.len();
    let mut out = Vec::with_capacity(target_bars);
    for b in 0..target_bars {
        let start = (b * src_len) / target_bars;
        let end = (((b + 1) * src_len) / target_bars).max(start + 1).min(src_len);
        let mut sum_l = 0.0f32;
        let mut sum_m = 0.0f32;
        let mut sum_h = 0.0f32;
        let mut peak = 0.0f32;
        let mut count = 0usize;
        for bin in &bins[start..end] {
            sum_l += bin.low * bin.low;
            sum_m += bin.mid * bin.mid;
            sum_h += bin.high * bin.high;
            peak = peak.max(bin.total);
            count += 1;
        }
        let inv = 1.0 / count.max(1) as f32;
        let l = (sum_l * inv).sqrt();
        let m = (sum_m * inv).sqrt();
        let h = (sum_h * inv).sqrt();
        let max_b = l.max(m).max(h);
        let (low, mid, high) = if max_b > 1e-6 {
            (
                (l / max_b).clamp(0.0, 1.0),
                (m / max_b).clamp(0.0, 1.0),
                (h / max_b).clamp(0.0, 1.0),
            )
        } else {
            (0.0, 0.0, 0.0)
        };
        out.push(RgbWaveformBin {
            low,
            mid,
            high,
            total: peak.clamp(0.0, 1.0),
        });
    }
    out
}

/// Maps a normalized 3-band bin to a calm, pro-audio dark-UI RGB palette:
/// Low = warm coral/amber, Mid = soft emerald/teal, High = cool steel-blue.
pub fn rgb_for_bin(bin: RgbWaveformBin) -> [u8; 3] {
    let raw_l = bin.low.clamp(0.0, 1.0);
    let raw_m = bin.mid.clamp(0.0, 1.0);
    let raw_h = bin.high.clamp(0.0, 1.0);
    let floor = raw_l.min(raw_m).min(raw_h) * 0.20;
    let wl = (raw_l - floor).max(0.0).powf(1.60);
    let wm = (raw_m - floor).max(0.0).powf(1.60);
    let wh = (raw_h - floor).max(0.0).powf(1.60);
    let sum = wl + wm + wh;
    if sum <= 1e-5 {
        return [132, 146, 164];
    }

    let r = (wl * 232.0 + wm * 82.0 + wh * 108.0) / sum;
    let g = (wl * 108.0 + wm * 200.0 + wh * 172.0) / sum;
    let b = (wl * 72.0 + wm * 126.0 + wh * 232.0) / sum;
    [
        r.clamp(0.0, 255.0).round() as u8,
        g.clamp(0.0, 255.0).round() as u8,
        b.clamp(0.0, 255.0).round() as u8,
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stereo_sine(freq_hz: f32, sample_rate: u32, frames: usize, invert_right: bool) -> Vec<f32> {
        let mut out = Vec::with_capacity(frames * 2);
        let sign_r = if invert_right { -1.0 } else { 1.0 };
        for i in 0..frames {
            let t = i as f32 / sample_rate as f32;
            let s = (TAU * freq_hz * t).sin() * 0.8;
            out.push(s);
            out.push(s * sign_r);
        }
        out
    }

    #[test]
    fn separates_low_mid_and_high_frequency_sine_waves() {
        let sr = 48_000u32;
        let frames = 24_000usize;
        let low_bins = compute_rgb_waveform(&stereo_sine(60.0, sr, frames, false), sr, 16);
        let mid_bins = compute_rgb_waveform(&stereo_sine(900.0, sr, frames, false), sr, 16);
        let high_bins = compute_rgb_waveform(&stereo_sine(8_000.0, sr, frames, false), sr, 16);

        let low_mid = &low_bins[8];
        let mid_mid = &mid_bins[8];
        let high_mid = &high_bins[8];

        assert!(low_mid.low > low_mid.mid && low_mid.low > low_mid.high);
        assert!(mid_mid.mid > mid_mid.low && mid_mid.mid > mid_mid.high);
        assert!(high_mid.high > high_mid.low && high_mid.high > high_mid.mid);

        let c_low = rgb_for_bin(*low_mid);
        let c_mid = rgb_for_bin(*mid_mid);
        let c_high = rgb_for_bin(*high_mid);
        assert!(c_low[0] > c_low[1] && c_low[0] > c_low[2], "low should be red/orange: {c_low:?}");
        assert!(c_mid[1] > c_mid[0] && c_mid[1] > c_mid[2], "mid should be green: {c_mid:?}");
        assert!(c_high[2] > c_high[0], "high should be blue/cyan: {c_high:?}");
    }

    #[test]
    fn out_of_phase_stereo_does_not_cancel_visually() {
        let sr = 48_000u32;
        let frames = 16_000usize;
        let in_phase = compute_rgb_waveform(&stereo_sine(100.0, sr, frames, false), sr, 12);
        let out_of_phase = compute_rgb_waveform(&stereo_sine(100.0, sr, frames, true), sr, 12);

        for (a, b) in in_phase.iter().zip(out_of_phase.iter()) {
            assert!((a.low - b.low).abs() < 1e-4);
            assert!((a.mid - b.mid).abs() < 1e-4);
            assert!((a.high - b.high).abs() < 1e-4);
            assert!((a.total - b.total).abs() < 1e-4);
            assert!(b.total > 0.9);
        }
    }

    #[test]
    fn time_scaled_bar_counts_clamp_and_scale() {
        let sr = 48_000u32;
        assert_eq!(desktop_bar_count(0, sr), 0);
        assert_eq!(remote_bar_count(0, sr), 0);
        assert_eq!(desktop_bar_count(sr as usize * 2, sr), DJ_DESKTOP_MIN_BARS);
        assert_eq!(remote_bar_count(sr as usize * 2, sr), DJ_REMOTE_MIN_BARS);
        assert_eq!(desktop_bar_count(sr as usize * 180, sr), 14_400);
        assert_eq!(remote_bar_count(sr as usize * 60, sr), 3_600);
        assert_eq!(desktop_bar_count(sr as usize * 1_800, sr), DJ_DESKTOP_MAX_BARS);
        assert_eq!(remote_bar_count(sr as usize * 1_800, sr), DJ_REMOTE_MAX_BARS);
    }

    #[test]
    fn dynamic_contrast_separates_transient_from_quieter_section() {
        let sr = 48_000u32;
        let frames_per_sec = sr as usize;
        let mut samples = Vec::with_capacity(frames_per_sec * 2 * 2);
        // First half: moderate steady signal (0.45 amplitude).
        for i in 0..frames_per_sec {
            let s = (TAU * 120.0 * i as f32 / sr as f32).sin() * 0.45;
            samples.push(s);
            samples.push(s);
        }
        // Second half: loud transient signal (0.95 amplitude).
        for i in 0..frames_per_sec {
            let s = (TAU * 120.0 * i as f32 / sr as f32).sin() * 0.95;
            samples.push(s);
            samples.push(s);
        }
        let bins = compute_rgb_waveform(&samples, sr, 20);
        assert!(
            bins[15].total > bins[5].total * 2.0,
            "loud section ({}) should contrast strongly above quiet section ({})",
            bins[15].total,
            bins[5].total
        );
    }

    #[test]
    fn compact_base64_roundtrip_and_resampling_preserve_bounds() {
        let sr = 48_000u32;
        let mut samples = stereo_sine(80.0, sr, 8_000, false);
        samples.extend(stereo_sine(6_000.0, sr, 8_000, false));
        let full = compute_rgb_waveform(&samples, sr, DJ_DESKTOP_MIN_BARS);
        assert_eq!(full.len(), DJ_DESKTOP_MIN_BARS);

        let resampled = resample_rgb_waveform(&full, DJ_REMOTE_MIN_BARS);
        assert_eq!(resampled.len(), DJ_REMOTE_MIN_BARS);

        let compact = CompactRgbWaveform::from_bins(&resampled);
        assert_eq!(compact.bins, DJ_REMOTE_MIN_BARS);
        let decoded = compact.decode_bytes().expect("valid base64 payload");
        assert_eq!(decoded.len(), DJ_REMOTE_MIN_BARS * 4);

        let low_slice = &decoded[100 * 4..100 * 4 + 4];
        let high_slice = &decoded[320 * 4..320 * 4 + 4];
        assert!(low_slice[1] > low_slice[3], "low bin should favor low band");
        assert!(high_slice[3] > high_slice[1], "high bin should favor high band");

        // Verify padding cases for encode/decode.
        for raw in [vec![1u8], vec![1, 2], vec![1, 2, 3], vec![0, 127, 255, 42]] {
            let enc = encode_base64(&raw);
            assert_eq!(decode_base64(&enc).as_deref(), Some(raw.as_slice()));
        }
        assert!(decode_base64("abc").is_none());
    }

    #[test]
    fn horizontal_color_smoothing_blends_adjacent_band_transition() {
        let mut bins = Vec::new();
        for _ in 0..6 {
            bins.push(RgbWaveformBin {
                low: 1.0,
                mid: 0.0,
                high: 0.0,
                total: 0.8,
            });
        }
        for _ in 0..6 {
            bins.push(RgbWaveformBin {
                low: 0.0,
                mid: 0.0,
                high: 1.0,
                total: 0.4,
            });
        }
        smooth_rgb_bands(&mut bins);
        // Far from boundary remains pure low / high.
        assert!((bins[0].low - 1.0).abs() < 1e-5 && bins[0].high.abs() < 1e-5);
        assert!((bins[11].high - 1.0).abs() < 1e-5 && bins[11].low.abs() < 1e-5);
        // Boundary bins blend smoothly between low and high.
        assert!(bins[5].low > bins[5].high && bins[5].high > 0.2);
        assert!(bins[6].high > bins[6].low && bins[6].low > 0.2);
        // Amplitude totals are left untouched for crisp transients.
        assert!((bins[5].total - 0.8).abs() < 1e-5);
        assert!((bins[6].total - 0.4).abs() < 1e-5);
    }
}
