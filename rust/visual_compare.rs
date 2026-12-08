use std::{
    io::Cursor,
    path::{Path, PathBuf},
};

use base64::{Engine, engine::general_purpose::STANDARD};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    chrome_workflows::{raw_call, require},
    external::Host,
    files::{self, Workspaces},
    tools::{ToolError, ToolResult, parse, sha256, within},
};

const MAX_PNG: usize = 16 * 1024 * 1024;
const MAX_PIXELS: usize = 8_000_000;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Args {
    path: PathBuf,
    action: String,
    name: String,
    page_id: Option<i32>,
    full_page: Option<bool>,
    channel_threshold: Option<i32>,
}

struct Pixels {
    width: u32,
    height: u32,
    rgb: Vec<[u8; 3]>,
}

pub async fn execute(host: &Host, workspaces: &Workspaces, input: Value) -> ToolResult {
    let args: Args = parse(input)?;
    let action = args.action.trim().to_ascii_lowercase();
    if !matches!(action.as_str(), "baseline" | "compare") {
        return Err(ToolError::invalid("action must be baseline or compare"));
    }
    if args.name.is_empty()
        || args.name.len() > 100
        || matches!(args.name.as_str(), "." | "..")
        || !args
            .name
            .bytes()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, b'.' | b'_' | b'-'))
    {
        return Err(ToolError::invalid("Invalid capture name"));
    }
    let threshold = within(
        args.channel_threshold.unwrap_or(8),
        0,
        255,
        "channelThreshold",
    )? as u8;
    if args.page_id.is_some_and(|id| id < 1) {
        return Err(ToolError::invalid("pageId must be positive"));
    }
    let root = workspaces.check(&args.path, true)?;
    let _directory = files::pin_directory(&root.path).map_err(ToolError::io)?;
    let folder = root.path.join(".agentbridge/visual-regression");
    let baseline = folder.join(format!("{}.baseline.png", args.name));
    let current = folder.join(format!("{}.current.png", args.name));
    let diff = folder.join(format!("{}.diff.png", args.name));
    for path in [&baseline, &current, &diff] {
        workspaces.check(path, true)?;
    }
    let prior = if action == "compare" {
        let checked = workspaces.check(&baseline, false)?;
        Some(
            files::read_bounded_file(&checked.path, MAX_PNG).map_err(|error| {
                if error.code() == "FILE_NOT_FOUND" {
                    ToolError::new(
                        "BASELINE_NOT_FOUND",
                        "Capture a baseline with this name first",
                    )
                } else {
                    error
                }
            })?,
        )
    } else {
        None
    };
    let selection = if let Some(id) = args.page_id {
        Some(
            require(
                host,
                "select_page",
                json!({"pageId":id,"bringToFront":false}),
            )
            .await?,
        )
    } else {
        None
    };
    let page_id = if let Some(id) = args.page_id {
        json!(id)
    } else {
        let listed = raw_call(host, "list_pages", json!({})).await?;
        listed
            .structured_content
            .as_ref()
            .and_then(|content| {
                content["pages"]
                    .as_array()?
                    .iter()
                    .find(|page| page["selected"] == true)
                    .map(|page| page["id"].clone())
            })
            .filter(Value::is_number)
            .or_else(|| {
                listed
                    .content
                    .iter()
                    .filter_map(|block| block.as_text())
                    .flat_map(|block| block.text.lines())
                    .find_map(|line| {
                        if !line.trim_end().ends_with("[selected]") {
                            return None;
                        }
                        line.split_once(':')?
                            .0
                            .trim()
                            .parse::<u64>()
                            .ok()
                            .map(|id| json!(id))
                    })
            })
            .ok_or_else(|| {
                ToolError::new(
                    "CHROME_CAPTURE_FAILED",
                    "Select a Chrome page before starting a visual comparison",
                )
            })?
    };
    let image = raw_call(
        host,
        "take_screenshot",
        json!({"pageId":page_id,"format":"png","fullPage":args.full_page.unwrap_or(false)}),
    )
    .await?;
    if image.is_error.unwrap_or(false) {
        return Err(ToolError::new(
            "CHROME_CAPTURE_FAILED",
            "Chrome DevTools could not capture the selected page",
        ));
    }
    let encoded = image
        .content
        .iter()
        .filter_map(|item| item.as_image())
        .find(|item| item.mime_type == "image/png")
        .map(|item| &item.data)
        .ok_or_else(|| {
            ToolError::new(
                "CHROME_CAPTURE_FAILED",
                "No PNG was returned by Chrome DevTools",
            )
        })?;
    if encoded.len() > MAX_PNG.div_ceil(3) * 4 {
        return Err(ToolError::new(
            "FILE_TOO_LARGE",
            "Chrome capture exceeds 16 MiB",
        ));
    }
    let png = STANDARD
        .decode(encoded)
        .map_err(|_| ToolError::new("CHROME_CAPTURE_FAILED", "Invalid PNG payload"))?;
    let (comparison, overlay) = tokio::task::spawn_blocking(move || {
        let actual = decode(&png)?;
        let (comparison, overlay) = if let Some(prior) = prior {
            let reference = decode(&prior)?;
            let (metrics, overlay) = compare(&reference, &actual, threshold)?;
            (Some(metrics), overlay)
        } else {
            (None, None)
        };
        Ok::<_, ToolError>(((comparison, png), overlay))
    })
    .await
    .map_err(|_| ToolError::new("INTERNAL_ERROR", "PNG worker stopped unexpectedly"))??;
    let (comparison, png) = comparison;
    workspaces.execute(
        "CreateDirectoryCommand",
        json!({"path":folder,"recursive":true}),
    )?;
    if let Some(mut comparison) = comparison {
        write(workspaces, &current, &png)?;
        if let Some(overlay) = overlay {
            write(workspaces, &diff, &overlay)?;
        }
        comparison["baselinePath"] = json!(baseline);
        comparison["currentPath"] = json!(current);
        comparison["diffPath"] = json!(diff);
        Ok(
            json!({"action":action,"selection":selection,"capture":{"success":true,"nonTextContentCount":1},"comparison":comparison}),
        )
    } else {
        write(workspaces, &baseline, &png)?;
        Ok(
            json!({"action":action,"selection":selection,"capture":{"success":true,"nonTextContentCount":1},
            "baselinePath":baseline,"currentPath":current,"diffPath":diff}),
        )
    }
}

fn write(workspaces: &Workspaces, path: &Path, bytes: &[u8]) -> ToolResult<()> {
    let checked = workspaces.check(path, true)?;
    let expected = files::metadata(&checked.path)?
        .map(|_| files::read_bounded_file(&checked.path, MAX_PNG).map(|before| sha256(&before)))
        .transpose()?;
    files::save_bounded_bytes(&checked.path, bytes, expected.as_deref(), MAX_PNG)
}

fn decode(bytes: &[u8]) -> ToolResult<Pixels> {
    let mut decoder = png::Decoder::new(Cursor::new(bytes));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    decoder.set_limits(png::Limits {
        bytes: 64 * 1024 * 1024,
    });
    let mut reader = decoder.read_info().map_err(png_error)?;
    let info = reader.info();
    let dimensions = (info.width as usize)
        .checked_mul(info.height as usize)
        .filter(|pixels| *pixels <= MAX_PIXELS)
        .ok_or_else(|| {
            ToolError::new(
                "FILE_TOO_LARGE",
                "PNG dimensions exceed eight million pixels",
            )
        })?;
    let mut bytes = vec![
        0;
        reader
            .output_buffer_size()
            .ok_or_else(|| ToolError::invalid("Invalid PNG dimensions"))?
    ];
    let output = reader.next_frame(&mut bytes).map_err(png_error)?;
    let color = output.color_type;
    let samples = color.samples();
    let rgb: Vec<_> = bytes[..output.buffer_size()]
        .chunks_exact(samples)
        .map(|pixel| match color {
            png::ColorType::Grayscale | png::ColorType::GrayscaleAlpha => [pixel[0]; 3],
            _ => [pixel[0], pixel[1], pixel[2]],
        })
        .collect();
    if rgb.len() != dimensions {
        return Err(ToolError::invalid("Unexpected decoded PNG shape"));
    }
    Ok(Pixels {
        width: output.width,
        height: output.height,
        rgb,
    })
}

fn compare(a: &Pixels, b: &Pixels, threshold: u8) -> ToolResult<(Value, Option<Vec<u8>>)> {
    if (a.width, a.height) != (b.width, b.height) {
        return Ok((
            json!({"success":false,"reason":"dimension_mismatch",
            "baseline":{"width":a.width,"height":a.height},"current":{"width":b.width,"height":b.height}}),
            None,
        ));
    }
    let mut different = 0usize;
    let mut total_delta = 0u64;
    let mut rgba = Vec::with_capacity(b.rgb.len() * 4);
    for (&a, &b) in a.rgb.iter().zip(&b.rgb) {
        let largest = a[0]
            .abs_diff(b[0])
            .max(a[1].abs_diff(b[1]))
            .max(a[2].abs_diff(b[2]));
        total_delta += u64::from(largest);
        if largest > threshold {
            different += 1;
            rgba.extend_from_slice(&[255, 0, 255, 255]);
        } else {
            let gray = ((u16::from(b[0]) + u16::from(b[1]) + u16::from(b[2])) / 9) as u8;
            rgba.extend_from_slice(&[gray, gray, gray, 110]);
        }
    }
    let mut png = Vec::new();
    let mut encoder = png::Encoder::new(&mut png, b.width, b.height);
    encoder.set_color(png::ColorType::Rgba);
    let mut writer = encoder.write_header().map_err(png_error)?;
    writer.write_image_data(&rgba).map_err(png_error)?;
    writer.finish().map_err(png_error)?;
    let total = b.rgb.len();
    Ok((
        json!({"success":true,"width":b.width,"height":b.height,"channelThreshold":threshold,
        "differentPixels":different,"totalPixels":total,"differenceRatio":different as f64/total as f64,
        "meanChannelDelta":total_delta as f64/total as f64}),
        Some(png),
    ))
}

fn png_error(error: impl std::fmt::Display) -> ToolError {
    ToolError::new("PNG_PROCESSING_FAILED", error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn overlay_marks_pixels_above_threshold_and_reports_ratio() {
        let a = Pixels {
            width: 2,
            height: 1,
            rgb: vec![[0, 0, 0], [50, 50, 50]],
        };
        let b = Pixels {
            width: 2,
            height: 1,
            rgb: vec![[8, 0, 0], [50, 75, 50]],
        };
        let (report, png) = compare(&a, &b, 8).unwrap();
        assert_eq!(report["differentPixels"], 1);
        assert_eq!(report["differenceRatio"], 0.5);
        let result = decode(&png.unwrap()).unwrap();
        assert_eq!(result.rgb[1], [255, 0, 255]);
    }
}
