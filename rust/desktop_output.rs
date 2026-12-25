//! Stateless image deltas, grayscale PNG and local Windows text recognition.
use super::*;
use sha2::{Digest, Sha256};

fn gray(rgb: &[u8]) -> Vec<u8> {
    rgb.chunks_exact(3)
        .map(|c| ((77 * u32::from(c[0]) + 150 * u32::from(c[1]) + 29 * u32::from(c[2])) >> 8) as u8)
        .collect()
}

fn recognize(data: &[u8], w: i32, h: i32) -> ToolResult<String> {
    use windows::{
        Graphics::Imaging::{BitmapPixelFormat, SoftwareBitmap},
        Media::Ocr::OcrEngine,
        Storage::Streams::DataWriter,
        Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize, RoUninitialize},
    };
    struct Runtime;
    impl Drop for Runtime {
        fn drop(&mut self) {
            unsafe { RoUninitialize() }
        }
    }
    let run = || -> windows::core::Result<String> {
        unsafe { RoInitialize(RO_INIT_MULTITHREADED)? };
        let _runtime = Runtime;
        let engine = OcrEngine::TryCreateFromUserProfileLanguages()?;
        let writer = DataWriter::new()?;
        writer.WriteBytes(data)?;
        let bitmap = SoftwareBitmap::CreateCopyFromBuffer(
            &writer.DetachBuffer()?,
            BitmapPixelFormat::Gray8,
            w,
            h,
        )?;
        let result = engine.RecognizeAsync(&bitmap)?.join()?;
        Ok(result.Text()?.to_string())
    };
    run().map_err(|_| {
        ToolError::new(
            "OCR_UNAVAILABLE",
            "Windows OCR unavailable. Check installed language or use a smaller region.",
        )
    })
}

// 8 x 6 bounded tile grid. Keep only hashes on the client, never a history of pixels.
fn delta(
    rgb: &[u8],
    w: usize,
    h: usize,
    context: &Value,
    previous: Option<&str>,
) -> (String, Option<[usize; 4]>) {
    let (nx, ny) = (w.min(8), h.min(6));
    let mut key = sha256(context.to_string().as_bytes());
    let prev = previous.unwrap_or_default();
    let compatible = prev.len() == 64 + nx * ny * 16 && prev.starts_with(&key);
    let (mut l, mut t, mut r, mut b) = (w, h, 0, 0);
    for iy in 0..ny {
        for ix in 0..nx {
            let (x, x2, y, y2) = (
                ix * w / nx,
                (ix + 1) * w / nx,
                iy * h / ny,
                (iy + 1) * h / ny,
            );
            let mut digest = Sha256::new();
            for row in y..y2 {
                digest.update(&rgb[(row * w + x) * 3..(row * w + x2) * 3]);
            }
            let tile = format!("{:x}", digest.finalize());
            let start = key.len();
            key.push_str(&tile[..16]);
            if compatible && prev.get(start..key.len()) != Some(&tile[..16]) {
                l = l.min(x);
                t = t.min(y);
                r = r.max(x2);
                b = b.max(y2);
            }
        }
    }
    let rect = if r > l && b > t && (r - l) * (b - t) * 2 < w * h {
        Some([l, t, r - l, b - t])
    } else {
        None
    };
    (key, rect)
}

pub(super) fn render(
    mut rgb: Vec<u8>,
    mut w: i32,
    mut h: i32,
    args: &Screenshot,
    context: &Value,
    out: &mut Value,
) -> ToolResult<Option<Vec<u8>>> {
    if let Some(mode) = args.ocr.as_deref() {
        out["text"] = json!(recognize(&gray(&rgb), w, h)?);
        if mode == "only" {
            return Ok(None);
        }
    }
    if args.diff || args.previous_tiles.is_some() {
        let (tiles, patch) = delta(
            &rgb,
            w as usize,
            h as usize,
            context,
            args.previous_tiles.as_deref(),
        );
        out["tiles"] = json!(tiles);
        if let Some([x, y, width, height]) = patch {
            let mut part = Vec::with_capacity(width * height * 3);
            for row in y..y + height {
                let start = (row * w as usize + x) * 3;
                part.extend_from_slice(&rgb[start..start + width * 3]);
            }
            out["patch"] = json!({"x":x,"y":y,"width":width,"height":height});
            (w, h) = (width as i32, height as i32);
            rgb = part;
        }
    }
    if args.grayscale {
        out["grayscale"] = json!(true);
        let mut bytes = vec![];
        let mut encoder = png::Encoder::new(&mut bytes, w as u32, h as u32);
        encoder.set_color(png::ColorType::Grayscale);
        encoder.set_compression(png::Compression::Fast);
        encoder.set_filter(png::Filter::Up);
        let mut writer = encoder.write_header().map_err(|e| os("PNG_FAILED", e))?;
        writer
            .write_image_data(&gray(&rgb))
            .map_err(|e| os("PNG_FAILED", e))?;
        writer.finish().map_err(|e| os("PNG_FAILED", e))?;
        Ok(Some(bytes))
    } else {
        Ok(Some(encode_png(&rgb, w, h)?))
    }
}

#[test]
fn delta_pixel() {
    let mut rgb = vec![255; 240 * 180 * 3];
    let base = json!([240, 180]);
    let (key, patch) = delta(&rgb, 240, 180, &base, None);
    assert_eq!(patch, None);
    rgb[3 * (240 * 64 + 99)] = 0;
    assert_eq!(
        delta(&rgb, 240, 180, &base, Some(&key)).1,
        Some([90, 60, 30, 30])
    );
    assert!(
        delta(&rgb, 240, 180, &json!([1, 180]), Some(&key))
            .1
            .is_none()
    );
}

#[test]
fn efficiency_single_line_delta() {
    let mut rgb = vec![255; 800 * 450 * 3];
    let ctx = json!([800, 450]);
    let started = std::time::Instant::now();
    let (key, _) = delta(&rgb, 800, 450, &ctx, None);
    let first = started.elapsed();
    for i in 0..200 {
        rgb[(800 * 134 + 304 + i) * 3..(800 * 134 + 304 + i) * 3 + 3].fill(0);
    }
    let args: Screenshot = parse(json!({"diff":true,"previousTiles":key})).unwrap();
    let mut out = json!({});
    let t = std::time::Instant::now();
    let png = render(rgb.clone(), 800, 450, &args, &ctx, &mut out)
        .unwrap()
        .unwrap();
    let patch = t.elapsed();
    let t = std::time::Instant::now();
    let full = encode_png(&rgb, 800, 450).unwrap();
    eprintln!(
        "synthetic line initial-hash={first:?} full={} {:?} patch={} {patch:?} + tiles={}B",
        full.len(),
        t.elapsed(),
        png.len(),
        out["tiles"].as_str().unwrap().len()
    );
    assert_eq!(
        out["patch"],
        json!({"x":300,"y":75,"width":300,"height":75})
    );
}
