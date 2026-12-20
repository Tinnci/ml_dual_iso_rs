use std::path::Path;

use crate::error::DualIsoError;
use crate::types::{BayerPattern, ExifInfo, RawBuffer, RawImage, RawMetadata};

/// Read a CR2 or DNG file using the `rawler` crate and convert it into
/// the crate-internal `RawImage` representation.
pub fn read_raw(path: &Path) -> Result<RawImage, DualIsoError> {
    use rawler::RawImageData;
    use rawler::rawimage::RawPhotometricInterpretation;

    // rawler's simplest public API: decode_file
    let mut raw =
        rawler::decode_file(path).map_err(|e| DualIsoError::DecodeError(e.to_string()))?;

    // Extract 16-bit pixel data.
    let (data, width, height) =
        match std::mem::replace(&mut raw.data, RawImageData::Integer(Vec::new())) {
            RawImageData::Integer(v) => (v, raw.width, raw.height),
            RawImageData::Float(_) => {
                return Err(DualIsoError::UnsupportedFormat(
                    "floating-point raw not supported".into(),
                ));
            }
        };

    // Determine Bayer pattern from photometric interpretation.
    let cfa_name = match &raw.photometric {
        RawPhotometricInterpretation::Cfa(cfg) => cfg.cfa.name.clone(),
        _ => {
            return Err(DualIsoError::UnsupportedFormat(
                "Bayer mosaic required".into(),
            ));
        }
    };
    if !matches!(cfa_name.as_str(), "RGGB" | "GRBG" | "GBRG" | "BGGR")
        || raw.cpp != 1
        || data.len() != width * height
    {
        return Err(DualIsoError::UnsupportedFormat(cfa_name));
    }
    let bayer_pattern = cfa_to_bayer(&cfa_name);

    // Black level: use the first rational value.
    let black_level = raw
        .blacklevel
        .levels
        .first()
        .map(|r| r.as_f32() as u16)
        .unwrap_or(0);

    // White level: first entry from the WhiteLevel wrapper.
    let white_level = raw
        .whitelevel
        .0
        .first()
        .map(|&v| v.min(u16::MAX as u32) as u16)
        .unwrap_or(u16::MAX);

    let pre_mul = [raw.wb_coeffs[0], raw.wb_coeffs[1], raw.wb_coeffs[2]];

    // Extract EXIF via decoder metadata API.
    let (exif, metadata) = extract_exif(path).unwrap_or_else(|err| {
        tracing::warn!(%err, "could not read optional EXIF metadata");
        Default::default()
    });

    let meta = RawMetadata {
        black_level,
        white_level,
        bayer_pattern,
        color_temperature: None,
        pre_mul,
        rgb_cam: Default::default(),
        camera_make: raw.make.clone(),
        camera_model: raw.model.clone(),
        bits_per_pixel: raw.bps as u8,
        exif_blob: Vec::new(),
        exif,
        source: Some(Box::new((raw, metadata))),
    };

    Ok(RawImage {
        buffer: RawBuffer {
            data,
            width,
            height,
        },
        meta,
    })
}

/// Extract EXIF fields using rawler's decoder metadata API.
fn extract_exif(path: &Path) -> Result<(ExifInfo, rawler::decoders::RawMetadata), DualIsoError> {
    use rawler::{decoders::RawDecodeParams, rawsource::RawSource};
    let source = RawSource::new(path).map_err(|e| DualIsoError::DecodeError(e.to_string()))?;
    let decoder =
        rawler::get_decoder(&source).map_err(|e| DualIsoError::DecodeError(e.to_string()))?;
    let meta = decoder
        .raw_metadata(&source, &RawDecodeParams::default())
        .map_err(|e| DualIsoError::DecodeError(e.to_string()))?;
    let e = &meta.exif;

    // Shutter speed: prefer exposure_time rational (e.g. "1/500 s")
    let exposure_time = e.exposure_time.as_ref().map(|r| {
        if r.d == 1 {
            format!("{} s", r.n)
        } else {
            format!("{}/{} s", r.n, r.d)
        }
    });

    // f-number: e.g. "f/2.8"
    let fnumber = e.fnumber.as_ref().map(|r| {
        let v = r.n as f64 / r.d.max(1) as f64;
        format!("f/{v:.1}")
    });

    // ISO: prefer iso_speed over iso_speed_ratings
    let iso = e
        .iso_speed
        .or_else(|| e.iso_speed_ratings.map(|v| v as u32));

    // Focal length: e.g. "50 mm"
    let focal_length = e.focal_length.as_ref().map(|r| {
        let v = r.n as f64 / r.d.max(1) as f64;
        format!("{v:.0} mm")
    });

    Ok((
        ExifInfo {
            exposure_time,
            fnumber,
            iso,
            focal_length,
            date_time_original: e.date_time_original.clone(),
            lens_model: e.lens_model.clone(),
        },
        meta,
    ))
}

/// Extract an embedded JPEG thumbnail from a RAW file.
/// Returns `(width, height, rgb8_bytes)` on success, or `None` on any failure.
pub fn extract_thumbnail(path: &Path) -> Option<(u32, u32, Vec<u8>)> {
    use image::GenericImageView;
    use rawler::decoders::RawDecodeParams;
    use rawler::rawsource::RawSource;

    let source = RawSource::new(path).ok()?;
    let decoder = rawler::get_decoder(&source).ok()?;
    let params = RawDecodeParams::default();

    // Try thumbnail first, then preview.
    let img = decoder
        .thumbnail_image(&source, &params)
        .ok()
        .flatten()
        .or_else(|| decoder.preview_image(&source, &params).ok().flatten())?;

    let (w, h) = img.dimensions();
    let rgb = img.to_rgb8();
    Some((w, h, rgb.into_raw()))
}

/// Read a RAW file and perform quick dual-ISO analysis.
pub fn analyze_file(path: &Path) -> Result<crate::types::DualIsoAnalysis, crate::DualIsoError> {
    let raw = read_raw(path)?;
    Ok(crate::quick_analyze(&raw))
}

fn cfa_to_bayer(name: &str) -> BayerPattern {
    match name.to_uppercase().as_str() {
        "RGGB" => BayerPattern::Rggb,
        "GBRG" => BayerPattern::Gbrg,
        "BGGR" => BayerPattern::Bggr,
        "GRBG" => BayerPattern::Grbg,
        _ => BayerPattern::Rggb,
    }
}
