use super::detect::Calibration;
use crate::*;
use rayon::prelude::*;

fn smooth(x: f32) -> f32 {
    let t = x.clamp(0., 1.);
    t * t * (3. - 2. * t)
}

// Preserve the actual row position of every measurement. Opposite exposure
// samples of the same colour are two rows away in the original mosaic.
pub(crate) fn fuse(raw: &RawImage, c: &Calibration, cfg: &ProcessConfig) -> RawBuffer {
    let input = &raw.buffer;
    let (w, h) = (input.width, input.height);
    let base = raw.meta.black_level as f32;
    let black: Vec<[f32; 2]> = (0..h)
        .map(|y| {
            let mut offsets = c.black[y % 4];
            if cfg.use_stripe_fix && c.border > 0 {
                for (parity, bias) in offsets.iter_mut().enumerate() {
                    let mut sum = 0.;
                    let mut count = 0;
                    for x in (12 + parity..c.border - 6).step_by(2) {
                        let delta = input.pixel(x, y) as f32 - *bias;
                        if delta.abs() < 100. {
                            sum += delta;
                            count += 1;
                        }
                    }
                    // Shrink the correction: the masked strip is a noisy estimate.
                    if count > 8 {
                        *bias += 0.32 * sum / count as f32;
                    }
                }
            }
            offsets
        })
        .collect();
    let mut out = RawBuffer::new(w, h);
    let scale = (65535. / raw.meta.white_level.max(1) as f32)
        .floor()
        .clamp(1., 4.);
    let edge = matches!(cfg.interp_method, InterpolationMethod::AmazeEdge);
    out.data.par_chunks_mut(w).enumerate().for_each(|(y, row)| {
        let bright = c.pattern.is_bright[y % 4];
        let up = if y >= 2 { y - 2 } else { y + 2 };
        let down = if y + 2 < h { y + 2 } else { y - 2 };
        let sample = |i: usize, j: usize| input.data[j * w + i] as f32 - black[j][i % 2];
        for (x, pixel) in row.iter_mut().enumerate() {
            let mut here = sample(x, y);
            if cfg.bad_pixels != BadPixelFix::Disabled && x >= 2 && x + 2 < w && y >= 4 && y + 4 < h
            {
                let left = sample(x - 2, y);
                let right = sample(x + 2, y);
                let limit = if cfg.bad_pixels == BadPixelFix::Normal {
                    650.
                } else {
                    320.
                };
                if (here - left).abs() > limit && (here - right).abs() > limit {
                    let top = sample(x, y - 4);
                    let bottom = sample(x, y + 4);
                    let max = left.max(right).max(top).max(bottom);
                    let min = left.min(right).min(top).min(bottom);
                    if here > max + limit + max.max(0.) * 0.8
                        || here < min - limit - min.max(0.) * 0.8
                    {
                        here = if cfg.mark_bad_pixels_black {
                            0.
                        } else {
                            (left + right + top + bottom) * 0.25
                        };
                    }
                }
            }
            let a = sample(x, up);
            let b = sample(x, down);
            let mut other = (a + b) * 0.5;
            if edge && x >= 2 && x + 2 < w && (a - b).abs() > 12. {
                let sigma = if bright { 14. } else { 45. };
                let weight = |u: f32, v: f32| 1. / (sigma * sigma + (u - v) * (u - v));
                let (l, r) = (sample(x - 2, up), sample(x + 2, down));
                let (s, t) = (sample(x + 2, up), sample(x - 2, down));
                let (wv, wl, wr) = (2. * weight(a, b), weight(l, r), weight(s, t));
                other = 0.5 * ((a + b) * wv + (l + r) * wl + (s + t) * wr) / (wv + wl + wr);
            }
            let (hi, lo) = if bright { (here, other) } else { (other, here) };
            let norm = hi / c.gain;
            // Blend in linear low-ISO units. Never reconstruct clipped detail
            // from the high-ISO plane. Near black prefer the lower noise plane.
            let fraction = hi / c.cap;
            let clipping = smooth((fraction - 0.46) / 0.42);
            let mut low_weight = clipping;
            if cfg.use_fullres {
                let reliable = smooth((norm - 18.) / 110.) * (1. - smooth((fraction - 0.46) / 0.4));
                let agreement = if cfg.use_alias_map {
                    1. - smooth(((norm - lo).abs() - 18.) / (norm.abs() * 0.32 + 28.))
                } else {
                    1.
                };
                let measured = if bright { 0. } else { 1. };
                low_weight += (measured - low_weight) * reliable * agreement;
            }
            let v = norm + (lo - norm) * low_weight;
            *pixel = ((base + v) * scale + 0.5).clamp(0., 65535.) as u16;
        }
    });
    out
}
