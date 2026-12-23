pub mod dng_output;
pub mod error;
pub mod pipeline;
pub mod raw_io;
pub mod types;

pub use error::DualIsoError;
pub use types::*;

/// Quickly analyse a `RawImage` to determine whether it is dual-ISO.
///
/// This is a fast pre-processing check: it only examines row-phase
/// statistics.  No pixel interpolation or blending is performed.
pub fn quick_analyze(raw: &RawImage) -> DualIsoAnalysis {
    use pipeline::detect;

    let w = raw.buffer.width;
    let h = raw.buffer.height;

    if h < 8 {
        return DualIsoAnalysis {
            is_dual_iso: false,
            confidence: 0.0,
            phase_means: [0.0; 4],
            pattern: "----".into(),
            iso_low: 0,
            iso_high: 0,
            status: "Image too small for analysis".into(),
        };
    }

    // Compute per-phase means (centre 80%).
    let y0 = h / 10;
    let y1 = h - h / 10;
    let x0 = w / 10;
    let x1 = w - w / 10;

    let mut sum = [0f64; 4];
    let mut count = [0usize; 4];
    for y in y0..y1 {
        let phase = y % 4;
        for x in x0..x1 {
            sum[phase] += raw.buffer.pixel(x, y) as f64;
            count[phase] += 1;
        }
    }

    let phase_means: [f64; 4] = std::array::from_fn(|i| {
        if count[i] > 0 {
            sum[i] / count[i] as f64
        } else {
            0.0
        }
    });

    let found = detect::analyze_iso_lines(raw).ok();
    let (pattern, iso_low, iso_high) = match &found {
        Some(p) => (
            p.is_bright
                .iter()
                .map(|&v| if v { 'B' } else { 'd' })
                .collect::<String>(),
            p.iso_lowlight,
            p.iso_highlight,
        ),
        None => ("----".into(), 0, 0),
    };
    let is_dual_iso = found.is_some();
    let ev = (iso_high.max(1) as f64 / iso_low.max(1) as f64).log2();
    DualIsoAnalysis {
        is_dual_iso,
        phase_means,
        pattern,
        iso_low,
        iso_high,
        confidence: if is_dual_iso {
            (ev / 4.).clamp(0.3, 1.)
        } else {
            0.
        },
        status: if is_dual_iso {
            format!("Dual ISO, {ev:.2} EV")
        } else {
            "No usable dual ISO pattern".into()
        },
    }
}

/// Run the full dual-ISO processing pipeline on a RawImage.
/// Returns the processed 16-bit output image ready for DNG writing.
pub fn process(raw: RawImage, config: &ProcessConfig) -> Result<RawImage, DualIsoError> {
    process_with_pixel_map(raw, config, None)
}

/// Optionally learn recurrent isolated sensor samples in a camera-specific directory.
pub fn process_with_pixel_map(
    mut raw: RawImage,
    config: &ProcessConfig,
    directory: Option<&std::path::Path>,
) -> Result<RawImage, DualIsoError> {
    use pipeline::*;
    let c = detect::calibrate(&raw)?;
    hot_pixels::repair(&mut raw, &c, config, directory);
    let mut blended = fusion::fuse(&raw, &c, config);
    let scale = (65535 / raw.meta.white_level.max(1)).clamp(1, 4);
    raw.meta.black_level *= scale;
    raw.meta.white_level *= scale;
    raw.meta.bits_per_pixel = 16;
    if config.chroma_smooth != ChromaSmoothSize::None
        && matches!(
            raw.meta.bayer_pattern,
            BayerPattern::Rggb | BayerPattern::Bggr
        )
    {
        let (ev2raw, raw2ev) = build_ev_tables(raw.meta.black_level, raw.meta.white_level);
        chroma_smooth::chroma_smooth(&mut blended, config.chroma_smooth, &raw2ev, &ev2raw);
    }

    let wb_multipliers = white_balance::compute_wb(&blended, &raw.meta, &config.white_balance);
    tracing::debug!(?wb_multipliers, "white balance");

    let result = RawImage {
        buffer: blended,
        meta: raw.meta,
    };
    Ok(result)
}

/// Build linear-to-EV and EV-to-linear lookup tables.
/// EV_RESOLUTION slots per stop, range -10..+16 EV.
/// EV is measured in raw counts above black. White clipping happens during blending.
pub fn build_ev_tables(black_level: u16, _white_level: u16) -> (Vec<u16>, Vec<i32>) {
    const EV_RES: i32 = crate::types::EV_RESOLUTION;
    const MAX_EV: i32 = 16 * EV_RES;
    const MIN_EV: i32 = -10 * EV_RES;
    const LUT_SIZE: usize = (MAX_EV - MIN_EV) as usize;

    // ev2raw: EV index (offset by 10*EV_RES) → raw 16-bit value
    let mut ev2raw = vec![0u16; LUT_SIZE];
    for (i, slot) in ev2raw.iter_mut().enumerate() {
        let ev = (i as i32 + MIN_EV) as f64 / EV_RES as f64;
        let linear = 2f64.powf(ev);
        let raw = (linear + black_level as f64).round() as i64;
        *slot = raw.clamp(0, u16::MAX as i64) as u16;
    }

    // All input samples are u16.
    let mut raw2ev = vec![i32::MIN; 0x1_0000];
    for (raw_val, ev_idx) in raw2ev.iter_mut().enumerate() {
        let linear = (raw_val as f64) - black_level as f64;
        if linear <= 0.0 {
            *ev_idx = MIN_EV;
        } else {
            let ev = linear.log2() * EV_RES as f64 + 0.5;
            *ev_idx = (ev as i32).clamp(MIN_EV, MAX_EV - 1);
        }
    }

    (ev2raw, raw2ev)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ev_tables_round_trip_raw_samples() {
        for (black, white) in [(2048, 14000), (0, u16::MAX)] {
            let (ev2raw, raw2ev) = build_ev_tables(black, white);
            for sample in black..=white {
                let ev = raw2ev[usize::from(sample)];
                let restored = ev2raw[(ev + 10 * EV_RESOLUTION) as usize];
                assert!(
                    restored.abs_diff(sample) <= 1,
                    "black={black}, white={white}, sample={sample}, restored={restored}"
                );
            }
        }
    }

    #[test]
    fn raw_ev_roundtrip_preserves_headroom() {
        let (rev, fwd) = build_ev_tables(2048, 14000);
        for x in [2048, 2049, 2077, 2400, 6000, 13999, 45000, 65200] {
            assert!(rev[(fwd[x] + 10 * EV_RESOLUTION) as usize].abs_diff(x as u16) <= 1);
        }
    }
    #[test]
    fn phase_and_colour_survive_all_four_offsets() {
        for shift in 0..4 {
            let mut buffer = RawBuffer::new(72, 64);
            let values = [210, 320, 320, 130];
            for y in 0..64 {
                for x in 0..72 {
                    let gain = if (y + shift) % 4 < 2 { 8 } else { 1 };
                    buffer.set_pixel(x, y, 2048 + gain * values[y % 2 * 2 + x % 2]);
                }
            }
            let raw = RawImage {
                buffer,
                meta: RawMetadata::default(),
            };
            assert!(quick_analyze(&raw).is_dual_iso);
            let output = process(raw, &ProcessConfig::default()).unwrap();
            for y in 0..64 {
                for x in 0..72 {
                    let expected = 4 * (2048 + values[y % 2 * 2 + x % 2]);
                    assert!(output.buffer.pixel(x, y).abs_diff(expected) < 4);
                }
            }
        }
    }
}
