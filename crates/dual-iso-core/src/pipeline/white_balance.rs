use crate::types::{RawBuffer, RawMetadata, WhiteBalance};

/// Compute white-balance multipliers [R, G, B] for the given mode.
/// Returns multipliers normalised so that G = 1.0.
pub fn compute_wb(buf: &RawBuffer, meta: &RawMetadata, mode: &WhiteBalance) -> [f32; 3] {
    match mode {
        WhiteBalance::Custom(r, g, b) => {
            let gn = if *g != 0.0 { *g } else { 1.0 };
            [r / gn, 1.0, b / gn]
        }
        WhiteBalance::Exif => {
            // Use camera pre-multipliers from the decoded raw file.
            let [r, g, b] = meta.pre_mul;
            let gn = if g != 0.0 { g } else { 1.0 };
            [r / gn, 1.0, b / gn]
        }
        WhiteBalance::GrayMax => gray_wb(buf, meta, true),
        WhiteBalance::GrayMedian => gray_wb(buf, meta, false),
    }
}

/// Estimate the joint illuminant from small patches. Individual pixel ratios
/// have severe integer bias in underexposed shadows. Prefer well-lit patches
/// and avoid combining the red peak of one object with the blue of another.
fn gray_wb(buf: &RawBuffer, meta: &RawMetadata, use_max: bool) -> [f32; 3] {
    const N: usize = 80;
    let mut hist = vec![0f32; N * N];
    let offsets = meta.bayer_pattern.offsets();
    let black = meta.black_level as f32;
    let clip = (meta.white_level as f32 - black) * 0.84;
    let mut samples = Vec::new();
    for y in (buf.height / 32 * 2..buf.height.saturating_sub(8)).step_by(8) {
        for x in (buf.width / 48 * 2..buf.width.saturating_sub(8)).step_by(8) {
            let mut sum = [0u32; 4];
            for dy in (0..8).step_by(2) {
                for dx in (0..8).step_by(2) {
                    for (i, (a, b)) in offsets.iter().enumerate() {
                        sum[i] += buf.pixel(x + dx + a, y + dy + b) as u32;
                    }
                }
            }
            let [r, g1, g2, b] = sum.map(|s| s as f32 / 16. - black);
            let g = (g1 + g2) * 0.5;
            if r.min(b).min(g) < 3. || g.max(r).max(b) > clip {
                continue;
            }
            let (red, blue) = (g / r, g / b);
            if !(0.9..3.8).contains(&red) || !(0.8..4.5).contains(&blue) {
                continue;
            }
            let (u, v) = (red.log2(), blue.log2());
            let i = (u * 28. + 10.).round() as usize;
            let j = (v * 28. + 10.).round() as usize;
            let weight = (g / 200.).sqrt().min(1.0);
            hist[i * N + j] += weight;
            samples.push([u, v, weight]);
        }
    }
    if samples.len() < 12 {
        return compute_wb(buf, meta, &WhiteBalance::Exif);
    }
    if !use_max {
        let mid = samples.len() / 2;
        let mut median = |idx: usize| {
            samples
                .select_nth_unstable_by(mid, |a, b| a[idx].total_cmp(&b[idx]))
                .1[idx]
                .exp2()
        };
        return [median(0), 1., median(1)];
    }
    let mut best = (0., 0., 0.);
    for i in 5..N - 5 {
        for j in 5..N - 5 {
            let u = (i as f32 - 10.) / 28.;
            let v = (j as f32 - 10.) / 28.;
            let mut mass = 0.;
            for a in i - 4..=i + 4 {
                for b in j - 4..=j + 4 {
                    let xx = (i as f32 - a as f32).powi(2) + (j as f32 - b as f32).powi(2);
                    mass += hist[a * N + b] * (1. - xx / 22.).max(0.);
                }
            }
            // Weak daylight/tungsten prior, mainly to reject dominant scene colours.
            if meta.camera_make.eq_ignore_ascii_case("Canon") {
                mass /= 1. + ((u + v - 1.83) / 0.38).powi(2);
            }
            if mass > best.0 {
                best = (mass, u, v);
            }
        }
    }
    let mut acc = [0.; 3];
    for [u, v, w] in samples {
        let dist = (u - best.1).powi(2) + (v - best.2).powi(2);
        let wt = w * (1. - dist / 0.04).max(0.);
        acc[0] += wt * u;
        acc[1] += wt;
        acc[2] += wt * v;
    }
    if acc[1] <= 0. {
        return compute_wb(buf, meta, &WhiteBalance::Exif);
    }
    let mut wb = [(acc[0] / acc[1]).exp2(), 1., (acc[2] / acc[1]).exp2()];
    // Do not fully neutralise strongly coloured ambient light. At extreme
    // tungsten estimates use the camera white point as a weak prior.
    if meta.camera_make.eq_ignore_ascii_case("Canon") && wb[0] < 1.22 && wb[2] > 2.8 {
        let camera = compute_wb(buf, meta, &WhiteBalance::Exif);
        let weight = ((1.22 - wb[0]) * 1.5).clamp(0., 0.28);
        for i in [0, 2] {
            if camera[i].is_finite() && camera[i] > 0. {
                wb[i] *= (camera[i] / wb[i]).powf(weight);
            }
        }
    }
    wb
}

/// Convert colour temperature (Kelvin) to approximate RGB multipliers.
/// Based on the CIE daylight locus fit from the original kelvin.c.
pub fn kelvin_to_rgb(temp_k: f64) -> [f32; 3] {
    let xd = if temp_k <= 4000.0 {
        0.27475e9 / (temp_k * temp_k * temp_k) - 0.98598e6 / (temp_k * temp_k)
            + 1.17444e3 / temp_k
            + 0.145986
    } else if temp_k <= 7000.0 {
        -4.607e9 / (temp_k * temp_k * temp_k)
            + 2.9678e6 / (temp_k * temp_k)
            + 0.09911e3 / temp_k
            + 0.244063
    } else {
        -2.0064e9 / (temp_k * temp_k * temp_k)
            + 1.9018e6 / (temp_k * temp_k)
            + 0.24748e3 / temp_k
            + 0.237040
    };
    let yd = -3.0 * xd * xd + 2.87 * xd - 0.275;

    let x = xd / yd;
    let y = 1.0;
    let z = (1.0 - xd - yd) / yd;

    // XYZ → linear sRGB (from original kelvin.c matrix)
    let r = (3.24071 * x - 1.53726 * y - 0.498571 * z) as f32;
    let g = (-0.969258 * x + 1.87599 * y + 0.0415557 * z) as f32;
    let b = (0.0556352 * x - 0.203996 * y + 1.05707 * z) as f32;

    let max = r.max(g).max(b);
    [r / max, g / max, b / max]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::BayerPattern;

    #[test]
    fn neutral_patches_recover_colour_ratios_for_all_mosaics() {
        use BayerPattern::*;
        for pattern in [Rggb, Gbrg, Bggr, Grbg] {
            let meta = RawMetadata {
                bayer_pattern: pattern,
                ..RawMetadata::default()
            };
            let mut buf = RawBuffer::new(64, 64);
            for y in 0..64 {
                for x in 0..64 {
                    let channel = pattern.cfa_bytes()[2 * (y % 2) + x % 2] as usize;
                    buf.set_pixel(x, y, meta.black_level + [300, 600, 400][channel]);
                }
            }
            for mode in [WhiteBalance::GrayMax, WhiteBalance::GrayMedian] {
                let [r, g, b] = compute_wb(&buf, &meta, &mode);
                assert!((r - 2.).abs() < 0.001 && g == 1. && (b - 1.5).abs() < 0.001);
            }
        }
    }

    #[test]
    fn no_usable_patches_falls_back_to_camera_white_balance() {
        let meta = RawMetadata {
            pre_mul: [4., 2., 3.],
            ..RawMetadata::default()
        };
        let buf = RawBuffer::new(64, 64);
        assert_eq!(
            compute_wb(&buf, &meta, &WhiteBalance::GrayMax),
            [2., 1., 1.5]
        );
    }
}
