use crate::{DualIsoError, IsoLinePattern, RawImage};

/// Per-frame exposure and black estimates in original sensor coordinates.
pub struct Calibration {
    pub pattern: IsoLinePattern,
    pub black: [[f32; 2]; 4],
    pub gain: f32,
    pub cap: f32,
    pub border: usize,
}

// Use the masked sensor edge, separately for both columns of the Bayer tile.
// Each amplifier has its own pedestal. A single global black is unreliable at night.
pub fn calibrate(raw: &RawImage) -> Result<Calibration, DualIsoError> {
    let b = &raw.buffer;
    let (w, h) = (b.width, b.height);
    if w < 8 || h < 8 {
        return Err(DualIsoError::ImageTooSmall);
    }
    if raw.meta.white_level <= raw.meta.black_level {
        return Err(DualIsoError::PipelineError("Invalid sensor levels".into()));
    }
    let base = raw.meta.black_level as f32;
    let mut border = raw.meta.left_margin;
    if border < 36 || border > w / 3 {
        border = 0
    }
    let mut black = [[base; 2]; 4];
    if border > 0 {
        for (k, pair) in black.iter_mut().enumerate() {
            for (col, offset) in pair.iter_mut().enumerate() {
                let mut sum = 0u64;
                let mut count = 0;
                for y in (k..h).step_by(4).filter(|&y| y > h / 32) {
                    for x in (12 + col..border - 6).step_by(2) {
                        let px = b.pixel(x, y);
                        if (px as f32 - base).abs() < 220. {
                            sum += px as u64;
                            count += 1;
                        }
                    }
                }
                if count > 64 {
                    *offset = sum as f32 / count as f32;
                }
            }
        }
    }
    let mut hist = vec![vec![0u32; 65536]; 4];
    let mut n = [0usize; 4];
    let step = if w > 512 { 5 } else { 1 };
    for y in h / 16..h - h / 24 {
        let k = y % 4;
        for x in (border.max(w / 40)..w - w / 40).step_by(step) {
            let v = (b.pixel(x, y) as f32 - black[k][x % 2] + 0.5).clamp(0., 65535.) as usize;
            hist[k][v] += 1;
            n[k] += 1;
        }
    }
    for row in &mut hist {
        let mut sum = 0;
        for v in row {
            sum += *v;
            *v = sum;
        }
    }
    let q = |k: usize, p: f32| {
        hist[k].partition_point(|v| *v < ((n[k] as f32 * p).ceil() as u32)) as f32
    };
    let range = (raw.meta.white_level as f32 - base).max(64.);
    let mut bright = [false; 4];
    let mut gains = Vec::new();
    let mut cap = range;
    for k in 0..2 {
        // Compare equal colours two lines apart. Ordinary RGGB rows can have
        // wildly different means but their same-colour distributions agree.
        let mut votes = Vec::new();
        for p in [
            0.12, 0.2, 0.35, 0.5, 0.65, 0.75, 0.85, 0.9, 0.95, 0.98, 0.99, 0.995, 0.998, 0.999,
        ] {
            let a = q(k, p);
            let b = q(k + 2, p);
            if a.max(b) > 48. && a.min(b) < range * 0.85 {
                votes.push(((a + 12.) / (b + 12.)).log2())
            }
        }
        if votes.len() < 3 {
            return Err(DualIsoError::NotDualIso);
        }
        votes.sort_by(f32::total_cmp);
        let ev = votes[votes.len() / 2];
        if ev.abs() < 0.45 {
            return Err(DualIsoError::NotDualIso);
        }
        let (hi, lo) = if ev > 0. { (k, k + 2) } else { (k + 2, k) };
        bright[hi] = true;
        let peak = q(hi, 0.9998);
        if peak > range * 0.65 {
            cap = cap.min(peak);
        }
        for p in [
            0.05, 0.10, 0.15, 0.20, 0.25, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8, 0.85, 0.9, 0.95, 0.97,
            0.98, 0.99, 0.995, 0.998, 0.999, 0.9995, 0.9998,
        ] {
            let a = q(hi, p);
            let b = q(lo, p);
            if a > 90. && a < cap * 0.91 && b >= 10. {
                gains.push(a / b);
            }
        }
    }
    if gains.is_empty() {
        return Err(DualIsoError::PipelineError(
            "Not enough usable exposure overlap".into(),
        ));
    }
    gains.sort_by(f32::total_cmp);
    let initial = gains[gains.len() / 2].min(128.);
    // At night, quantiles of the faint plane tend to measure read noise.
    // Refit on local means with equal counts per colour and symmetric
    // vertical sampling. Drop clipped blocks and use a robust median.
    let mut ratios = Vec::new();
    for y in (h / 16..h.saturating_sub(16)).step_by(16) {
        for x in (border..w.saturating_sub(16)).step_by(16) {
            let mut hi = 0.;
            let mut lo = 0.;
            let mut peak = 0f32;
            for j in (y + 2..y + 14).filter(|j| bright[j % 4]) {
                for i in (x..x + 16).step_by(3) {
                    let signal = b.pixel(i, j) as f32 - black[j % 4][i % 2];
                    hi += signal;
                    peak = peak.max(signal);
                    lo += (b.pixel(i, j - 2) as f32 + b.pixel(i, j + 2) as f32) * 0.5
                        - black[(j + 2) % 4][i % 2];
                }
            }
            if peak < cap * 0.86 && hi > 36. * 160. && lo > 36. * 5. {
                ratios.push(hi / lo);
            }
        }
    }
    let gain = if ratios.len() >= 64 {
        let mid = ratios.len() / 2;
        let fit = *ratios.select_nth_unstable_by(mid, f32::total_cmp).1;
        fit.clamp(initial * 0.67, (initial * 1.6).min(128.))
    } else {
        initial
    };
    if gain < 1.46 {
        return Err(DualIsoError::NotDualIso);
    }
    let pattern = IsoLinePattern {
        is_bright: bright,
        iso_lowlight: 100,
        iso_highlight: (gain * 100.).round() as u32,
    };
    tracing::info!(?bright, gain, ?black, cap, border, "sensor calibration");
    Ok(Calibration {
        pattern,
        black,
        gain,
        cap,
        border,
    })
}
pub fn analyze_iso_lines(raw: &RawImage) -> Result<IsoLinePattern, DualIsoError> {
    Ok(calibrate(raw)?.pattern)
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{RawBuffer, RawMetadata};

    #[test]
    fn coloured_ordinary_frame_is_not_dual() {
        let mut buffer = RawBuffer::new(32, 32);
        for y in 0..32 {
            for x in 0..32 {
                buffer.set_pixel(x, y, if y % 2 == 0 { 9500 } else { 2500 });
            }
        }
        let raw = RawImage {
            buffer,
            meta: RawMetadata::default(),
        };
        assert!(matches!(
            analyze_iso_lines(&raw),
            Err(DualIsoError::NotDualIso)
        ));
        assert!(!crate::quick_analyze(&raw).is_dual_iso);
    }
    #[test]
    fn masked_columns_track_each_row_and_column_phase() {
        let mut buffer = RawBuffer::new(192, 96);
        for y in 0..96 {
            for x in 0..192 {
                let black = 2048 + 10 * (y % 4) + x % 2;
                let signal = if x < 48 {
                    0
                } else if y % 4 < 2 {
                    800
                } else {
                    100
                };
                buffer.set_pixel(x, y, (black + signal) as u16);
            }
        }
        let raw = RawImage {
            buffer,
            meta: RawMetadata {
                left_margin: 48,
                ..RawMetadata::default()
            },
        };
        let cal = calibrate(&raw).unwrap();
        assert_eq!(cal.black[0], [2048., 2049.]);
        assert_eq!(cal.black[3], [2078., 2079.]);
        assert!((cal.gain - 8.).abs() < 0.01);
        assert!(crate::quick_analyze(&raw).is_dual_iso);
    }

    #[test]
    fn detects_alternating_iso() {
        let w = 20;
        let h = 40;
        let mut buf = RawBuffer::new(w, h);
        // Both signals must exceed the default black level of 2048 to estimate gain.
        // Rows 0,1 bright, rows 2,3 dark → phases 0,1 bright
        for y in 0..h {
            let bright = (y % 4) < 2;
            for x in 0..w {
                buf.set_pixel(x, y, if bright { 8000 } else { 3000 });
            }
        }
        let raw = RawImage {
            buffer: buf,
            meta: RawMetadata::default(),
        };
        let pat = analyze_iso_lines(&raw).unwrap();
        assert!(pat.is_bright[0]);
        assert!(pat.is_bright[1]);
        assert!(!pat.is_bright[2]);
        assert!(!pat.is_bright[3]);
    }
}
