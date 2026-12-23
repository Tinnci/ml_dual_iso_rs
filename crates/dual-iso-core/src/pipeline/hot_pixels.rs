//! Reject isolated high samples before they can leak into reconstructed rows.
use super::detect::Calibration;
use crate::{BadPixelFix, ProcessConfig, RawImage};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::Path;

const WINDOW: usize = 12;
const MAX_VOTES: usize = 16384;

#[derive(Serialize, Deserialize)]
struct Frame {
    id: u64,
    sites: Vec<usize>,
}

#[derive(Default, Serialize, Deserialize)]
struct History {
    frames: Vec<Frame>,
}

impl History {
    fn observe(&mut self, frame: Frame) -> HashSet<usize> {
        // Count each prior capture once, even when reprocessing the same file.
        let mut votes = HashMap::new();
        for old in self.frames.iter().filter(|old| old.id != frame.id) {
            for &site in &old.sites {
                *votes.entry(site).or_insert(0usize) += 1;
            }
        }
        if !self.frames.iter().any(|old| old.id == frame.id) {
            self.frames.push(frame);
            if self.frames.len() > WINDOW {
                self.frames.remove(0);
            }
        }
        votes
            .into_iter()
            .filter_map(|(site, n)| (n >= 3).then_some(site))
            .collect()
    }
}

// A short exclusive transaction allows several CLI processes to share the
// profile. A busy or damaged cache must never prevent an image conversion.
fn update(dir: &Path, raw: &RawImage, frame: Frame) -> io::Result<HashSet<usize>> {
    fs::create_dir_all(dir)?;
    let b = &raw.buffer;
    let path = dir.join(format!(
        "hot-v1-{}x{}-{:?}-{}.json",
        b.width, b.height, raw.meta.bayer_pattern, raw.meta.left_margin
    ));
    let tmp = path.with_extension("tmp");
    let mut retries = 0;
    let mut file = loop {
        match File::create_new(&tmp) {
            Ok(f) => break f,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists && retries < 40 => {
                retries += 1;
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Err(e) => return Err(e),
        }
    };
    let result = (|| {
        let mut history: History = match fs::symlink_metadata(&path) {
            Ok(info) if info.is_file() && info.len() <= 4_000_000 => {
                serde_json::from_slice(&fs::read(&path)?)?
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => History::default(),
            Err(e) => return Err(e),
            _ => return Err(io::Error::other("invalid pixel history file")),
        };
        let mut seen = HashSet::new();
        if history.frames.len() > WINDOW
            || history.frames.iter().any(|f| {
                !seen.insert(f.id)
                    || f.sites.len() > MAX_VOTES
                    || f.sites.iter().any(|&i| i >= b.data.len())
                    || f.sites.windows(2).any(|p| p[0] >= p[1])
            })
        {
            return Err(io::Error::other("invalid pixel history"));
        }
        let known = history.observe(frame);
        file.write_all(&serde_json::to_vec(&history)?)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp, &path)?;
        Ok(known)
    })();
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}

struct Candidate {
    index: usize,
    replacement: u16,
    strength: f32,
}

pub(crate) fn repair(
    raw: &mut RawImage,
    c: &Calibration,
    cfg: &ProcessConfig,
    directory: Option<&Path>,
) {
    if cfg.bad_pixels == BadPixelFix::Disabled {
        return;
    }
    let b = &raw.buffer;
    let (w, h) = (b.width, b.height);
    if w < 7 || h < 9 {
        return;
    }
    let aggressive = cfg.bad_pixels == BadPixelFix::Aggressive;
    let start = c.border.max(2);
    // Compare eight samples of the same colour AND exposure. On a four-row
    // cycle the nearest vertical neighbours of that exposure are four rows away.
    let candidates: Vec<Candidate> = (4..h - 4)
        .into_par_iter()
        .flat_map_iter(|y| {
            let offset = &c.black[y % 4];
            let base = y * w;
            (start..w - 2).filter_map(move |x| {
                let i = base + x;
                let v = b.data[i] as f32;
                let black = offset[x % 2];
                if v < black + 32.
                    || v < b.data[i - 2] as f32 + 24.
                    || v < b.data[i + 2] as f32 + 24.
                {
                    return None;
                }
                let mut ring = [
                    i - 2,
                    i + 2,
                    i - 4 * w,
                    i + 4 * w,
                    i - 4 * w - 2,
                    i - 4 * w + 2,
                    i + 4 * w - 2,
                    i + 4 * w + 2,
                ]
                .map(|j| b.data[j]);
                ring.sort_unstable();
                let peak = ring[7] as f32;
                let median = (ring[3] as f32 + ring[4] as f32) * 0.5;
                if median > black + 96. || peak > black + 180. || v <= peak + 24. {
                    return None;
                }
                // A real small light usually also illuminates adjacent colours
                // on this row or the other row at the same gain.
                let paired = if c.pattern.is_bright[(y + 1) % 4] == c.pattern.is_bright[y % 4] {
                    i + w
                } else {
                    i - w
                };
                let support = [i - 1, i + 1, paired - 1, paired, paired + 1]
                    .into_iter()
                    .map(|j| b.data[j])
                    .max()
                    .unwrap() as f32;
                if support > black + 0.35 * (v - black).max(100.) {
                    return None;
                }
                let spread = (ring[6] - ring[1]) as f32;
                let strength = (v - peak) / (32. + spread + 0.5 * (median - black).max(0.));
                if strength < 0.6 {
                    return None;
                }
                Some(Candidate {
                    index: i,
                    replacement: if cfg.mark_bad_pixels_black {
                        black.round() as u16
                    } else {
                        median.round() as u16
                    },
                    strength,
                })
            })
        })
        .collect();
    let mut known = HashSet::new();
    if let Some(dir) = directory {
        let mut sites: Vec<_> = candidates
            .iter()
            .filter(|p| p.strength >= 1.2)
            .map(|p| p.index)
            .collect();
        sites.sort_unstable();
        if sites.len() <= MAX_VOTES {
            // Stable FNV-1a fingerprint of a sparse sensor sample, independent
            // of path and filename. No image data is saved in the history.
            let id = b
                .data
                .iter()
                .step_by(509)
                .fold(0xcbf29ce484222325u64, |h, &v| {
                    (h ^ u64::from(v)).wrapping_mul(0x100000001b3)
                });
            match update(dir, raw, Frame { id, sites }) {
                Ok(s) => known = s,
                Err(err) => {
                    tracing::warn!(%err, "pixel history unavailable, using single-frame correction")
                }
            }
        } else {
            tracing::warn!("too many candidates for pixel history, using single-frame correction");
        }
    }
    let mut strong = 0;
    let mut recurrent = 0;
    // A mapped site must still be a local outlier in this frame.
    for p in candidates {
        if p.strength >= if aggressive { 1.6 } else { 2.5 } {
            strong += 1;
        } else if known.contains(&p.index) {
            recurrent += 1;
        } else {
            continue;
        }
        raw.buffer.data[p.index] = p.replacement;
    }
    tracing::info!(
        strong,
        recurrent,
        known = known.len(),
        "shadow pixel repair"
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{IsoLinePattern, RawBuffer, RawMetadata};

    fn scene() -> (RawImage, Calibration) {
        let mut buffer = RawBuffer::new(32, 32);
        buffer.data.fill(2056);
        let raw = RawImage {
            buffer,
            meta: RawMetadata::default(),
        };
        let cal = Calibration {
            pattern: IsoLinePattern {
                is_bright: [true, true, false, false],
                iso_lowlight: 100,
                iso_highlight: 800,
            },
            black: [[2048.; 2]; 4],
            gain: 8.,
            cap: 12000.,
            border: 0,
        };
        (raw, cal)
    }

    #[test]
    fn isolated_sample_is_repaired_but_supported_light_survives() {
        let (mut raw, cal) = scene();
        raw.buffer.set_pixel(8, 8, 2450);
        raw.buffer.set_pixel(16, 16, 2450);
        raw.buffer.set_pixel(16, 17, 2380);
        let mut off = raw.clone();
        repair(&mut off, &cal, &ProcessConfig::fast(), None);
        assert_eq!(raw.buffer.data, off.buffer.data);
        repair(&mut raw, &cal, &ProcessConfig::default(), None);
        assert_eq!(raw.buffer.pixel(8, 8), 2056);
        assert_eq!(raw.buffer.pixel(16, 16), 2450);
        assert_eq!(raw.buffer.pixel(16, 17), 2380);
    }

    #[test]
    fn duplicate_frames_do_not_vote_and_old_observations_expire() {
        let mut history = History::default();
        for id in [1, 1, 1, 2, 2, 3] {
            assert!(history.observe(Frame { id, sites: vec![5] }).is_empty());
        }
        assert!(
            history
                .observe(Frame {
                    id: 4,
                    sites: vec![]
                })
                .contains(&5)
        );
        for id in 5..24 {
            history.observe(Frame { id, sites: vec![] });
        }
        assert_eq!(history.frames.len(), WINDOW);
        assert!(
            history
                .observe(Frame {
                    id: 24,
                    sites: vec![]
                })
                .is_empty()
        );
    }

    #[test]
    fn persistent_map_only_lowers_threshold_for_current_outliers() {
        let dir = std::env::temp_dir().join(format!(
            "dual-iso-test-{}-{}",
            std::process::id(),
            rand::random::<u64>()
        ));
        fs::create_dir(&dir).unwrap();
        let (original, cal) = scene();
        for (frame, value, expected) in [
            (1, 2110, 2110),
            (2, 2110, 2110),
            (3, 2110, 2110),
            (4, 2090, 2056),
            (5, 2060, 2060),
        ] {
            let mut raw = original.clone();
            raw.buffer.data[0] = frame;
            raw.buffer.set_pixel(10, 12, value);
            repair(&mut raw, &cal, &ProcessConfig::default(), Some(&dir));
            assert_eq!(raw.buffer.pixel(10, 12), expected);
        }
        fs::remove_dir_all(dir).unwrap();
    }
}
