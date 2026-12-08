use std::path::PathBuf;

use base64::{Engine, engine::general_purpose::STANDARD};
use rmcp::model::{CallToolResult, ContentBlock};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    chrome::Connection,
    tools::{ToolError, ToolResult},
};

use super::{browser_error, output, page::Frame, snapshot::Snapshots};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Args {
    pub page_id: f64,
    #[serde(default)]
    format: Format,
    quality: Option<f64>,
    uid: Option<String>,
    #[serde(default)]
    full_page: bool,
    #[serde(default)]
    omit_background: bool,
    file_path: Option<PathBuf>,
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Format {
    #[default]
    Png,
    Jpeg,
    Webp,
}

impl Format {
    fn extension(self) -> &'static str {
        match self {
            Self::Png => "png",
            Self::Jpeg => "jpeg",
            Self::Webp => "webp",
        }
    }
}

impl Args {
    pub(super) async fn capture(
        self,
        connection: &mut Connection,
        frames: &[Frame],
        snapshots: &Snapshots,
        target: &str,
    ) -> ToolResult<CallToolResult> {
        if self.full_page && self.uid.is_some() {
            return Err(ToolError::invalid(
                "Providing both uid and fullPage is not allowed",
            ));
        }
        if self
            .quality
            .is_some_and(|value| !(0.0..=100.0).contains(&value))
        {
            return Err(ToolError::invalid("quality must be between 0 and 100"));
        }
        if let Some(path) = &self.file_path {
            output::check(path)?;
        }
        let root = &frames[0];
        let extension = self.format.extension();
        let mut args = json!({"format":extension,"optimizeForSpeed":true,"fromSurface":true});
        if self.format != Format::Png
            && let Some(quality) = self.quality
        {
            args["quality"] = json!(quality.round() as u8);
        }
        let notice = if let Some(uid) = &self.uid {
            let (frame, backend) = snapshots.element(target, uid, frames)?;
            args["clip"] = element_clip(connection, frames, frame, backend).await?;
            format!("Took a screenshot of node with uid \"{uid}\".")
        } else if self.full_page {
            let metrics = connection
                .send("Page.getLayoutMetrics", json!({}), Some(&root.session))
                .await?;
            let content = &metrics["cssContentSize"];
            args["clip"] = clip(
                number(content, "x")?,
                number(content, "y")?,
                number(content, "width")?,
                number(content, "height")?,
            )?;
            "Took a screenshot of the full current page.".to_owned()
        } else {
            "Took a screenshot of the current page's viewport.".to_owned()
        };
        args["captureBeyondViewport"] = json!(args.get("clip").is_some());
        let transparent = self.omit_background && self.format != Format::Jpeg;
        if transparent {
            connection
                .send(
                    "Emulation.setDefaultBackgroundColorOverride",
                    json!({"color":{"r":0,"g":0,"b":0,"a":0}}),
                    Some(&root.session),
                )
                .await?;
        }
        let captured = connection
            .send("Page.captureScreenshot", args, Some(&root.session))
            .await;
        if transparent {
            let reset = connection
                .send(
                    "Emulation.setDefaultBackgroundColorOverride",
                    json!({}),
                    Some(&root.session),
                )
                .await;
            if captured.is_ok() {
                reset?;
            }
        }
        let mut captured = captured?;
        let Value::String(encoded) = captured["data"].take() else {
            return Err(browser_error("Chrome did not return screenshot data"));
        };
        let mut content = vec![ContentBlock::text(notice)];
        if self.file_path.is_some() || encoded.len() >= 2_000_000_u32.div_ceil(3) as usize * 4 {
            let bytes = STANDARD
                .decode(encoded)
                .map_err(|_| browser_error("Chrome returned invalid screenshot data"))?;
            let path = match &self.file_path {
                Some(path) => output::save(path, extension, &bytes)?,
                None => output::save_temporary(extension, &bytes)?,
            };
            content.push(ContentBlock::text(format!(
                "Saved screenshot to {}.",
                path.display()
            )));
        } else {
            content.push(ContentBlock::image(encoded, format!("image/{extension}")));
        }
        Ok(CallToolResult::success(content))
    }
}

async fn element_clip(
    connection: &mut Connection,
    frames: &[Frame],
    frame: &Frame,
    backend: i64,
) -> ToolResult<Value> {
    connection
        .send(
            "DOM.scrollIntoViewIfNeeded",
            json!({"backendNodeId":backend}),
            Some(&frame.session),
        )
        .await?;
    let model = connection
        .send(
            "DOM.getBoxModel",
            json!({"backendNodeId":backend}),
            Some(&frame.session),
        )
        .await?;
    let corners = quadrilateral(&model["model"]["border"])?;
    let (mut x, mut y) = (corners[0], corners[1]);
    let (mut right, mut bottom) = (x, y);
    for pair in corners.chunks_exact(2) {
        x = x.min(pair[0]);
        y = y.min(pair[1]);
        right = right.max(pair[0]);
        bottom = bottom.max(pair[1]);
    }
    let mut current = frame;
    for _ in 0..frames.len() {
        let Some(parent) = frames
            .iter()
            .find(|parent| Some(parent.id.as_str()) == current.parent.as_deref())
        else {
            break;
        };
        if current.session != parent.session {
            let owner = connection
                .send(
                    "DOM.getFrameOwner",
                    json!({"frameId":current.id}),
                    Some(&parent.session),
                )
                .await?;
            let owner_model = connection
                .send(
                    "DOM.getBoxModel",
                    json!({"backendNodeId":owner["backendNodeId"]}),
                    Some(&parent.session),
                )
                .await?;
            let parent_box = quadrilateral(&owner_model["model"]["content"])?;
            x += parent_box[0];
            y += parent_box[1];
            right += parent_box[0];
            bottom += parent_box[1];
        }
        current = parent;
    }
    let metrics = connection
        .send("Page.getLayoutMetrics", json!({}), Some(&frames[0].session))
        .await?;
    let viewport = &metrics["cssVisualViewport"];
    clip(
        x + number(viewport, "pageX")?,
        y + number(viewport, "pageY")?,
        right - x,
        bottom - y,
    )
}

fn quadrilateral(value: &Value) -> ToolResult<[f64; 8]> {
    let quad = value
        .as_array()
        .filter(|quad| quad.len() == 8)
        .ok_or_else(|| browser_error("The requested element has no bounding box"))?;
    let mut points = [0.0; 8];
    for (point, value) in points.iter_mut().zip(quad) {
        *point = value
            .as_f64()
            .ok_or_else(|| browser_error("Chrome returned invalid element coordinates"))?;
    }
    Ok(points)
}

fn number(value: &Value, name: &str) -> ToolResult<f64> {
    value[name]
        .as_f64()
        .ok_or_else(|| browser_error("Chrome did not return viewport dimensions"))
}

fn clip(x: f64, y: f64, width: f64, height: f64) -> ToolResult<Value> {
    if width <= 0.0 || height <= 0.0 {
        return Err(browser_error(
            "The requested area has no visible dimensions",
        ));
    }
    Ok(json!({"x":x,"y":y,"width":width,"height":height,"scale":1}))
}
