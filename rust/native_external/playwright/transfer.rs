use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use base64::{Engine, engine::general_purpose::STANDARD};
use rmcp::{ErrorData, model::JsonObject};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{native_external::chrome_devtools::PlaywrightEdit, tools::ToolResult};

use super::super::{args, unknown_tool};
use super::{Response, Session, error, snapshot};

const MAX_DROP_BYTES: u64 = 32 * 1024 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Upload {
    paths: Option<Vec<PathBuf>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Drop {
    #[serde(rename = "element")]
    _element: Option<String>,
    target: String,
    #[serde(default)]
    paths: Vec<PathBuf>,
    #[serde(default)]
    data: BTreeMap<String, String>,
}

pub(super) enum Action {
    Upload(Upload),
    Drop(Drop),
}

impl Action {
    pub(super) fn parse(name: &str, input: JsonObject) -> Result<Self, ErrorData> {
        match name {
            "browser_file_upload" => Ok(Self::Upload(args(input)?)),
            "browser_drop" => Ok(Self::Drop(args(input)?)),
            _ => Err(unknown_tool()),
        }
    }

    pub(super) async fn run(self, session: &mut Session) -> ToolResult<Response> {
        let page = session.current().await?.id;
        let response = match self {
            Self::Upload(Upload { paths }) => {
                if !session
                    .frontend
                    .playwright_file_chooser_at(&session.endpoint, page)
                    .await?
                {
                    return Err(error("No file chooser visible"));
                }
                let files = paths
                    .as_ref()
                    .map(|paths| {
                        paths
                            .iter()
                            .map(|file| session.open_upload(file))
                            .collect::<ToolResult<Vec<_>>>()
                    })
                    .transpose()?;
                session
                    .frontend
                    .playwright_upload_at(&session.endpoint, page, files.as_deref())
                    .await?;
                paths.map_or_else(Response::default, |paths| {
                    Response::default()
                        .code(format!("await fileChooser.setFiles({});", json!(paths)))
                })
            }
            Self::Drop(Drop {
                target,
                paths,
                data,
                ..
            }) => {
                if paths.is_empty() && data.is_empty() {
                    return Err(error(
                        "At least one of \"paths\" or \"data\" must be provided.",
                    ));
                }
                let uid = session.target_uid(page, &target).await?;
                let mut remaining = MAX_DROP_BYTES;
                let mut files = Vec::with_capacity(paths.len());
                for path in &paths {
                    let file = session.open_upload(path)?;
                    let (bytes, modified) = file.read_for_drop(remaining)?;
                    remaining -= bytes.len() as u64;
                    files.push(json!({
                        "name": file.path.file_name().and_then(|name| name.to_str()).ok_or_else(|| error("Invalid drop file name"))?,
                        "mime": drop_mime(&file.path), "lastModified": modified, "data": STANDARD.encode(bytes)
                    }));
                }
                let payload = data
                    .iter()
                    .map(|(mime, value)| (mime.clone(), Value::String(value.clone())))
                    .collect();
                session
                    .frontend
                    .playwright_edit_at(
                        &session.endpoint,
                        page,
                        uid,
                        PlaywrightEdit::Drop {
                            files,
                            data: payload,
                        },
                    )
                    .await?;
                let mut options = serde_json::Map::new();
                if !paths.is_empty() {
                    options.insert("files".into(), json!(paths));
                }
                if !data.is_empty() {
                    options.insert("data".into(), json!(data));
                }
                Response::default().code(format!(
                    "await page.locator({}).drop({});",
                    json!(target),
                    Value::Object(options)
                ))
            }
        };
        session.refresh_dialog(page).await;
        session.snapshot(response, snapshot::Args::default()).await
    }
}

fn drop_mime(path: &Path) -> &'static str {
    let extension = path
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    match extension.as_str() {
        "txt" | "log" => "text/plain",
        "csv" => "text/csv",
        "html" | "htm" => "text/html",
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        "json" => "application/json",
        "xml" => "application/xml",
        "pdf" => "application/pdf",
        "zip" => "application/zip",
        _ => "application/octet-stream",
    }
}
