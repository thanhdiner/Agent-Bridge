use std::{path::PathBuf, time::Duration};

use serde::Deserialize;
use serde_json::json;
use tokio::time::timeout;

use crate::tools::{ToolError, ToolResult};

use super::super::output;
use super::{Element, Frame, InputSession, Snapshots, browser_error};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(in crate::native_external::chrome_devtools) struct Upload {
    pub(super) page_id: f64,
    uid: String,
    file_paths: Vec<PathBuf>,
    #[serde(default)]
    pub(super) include_snapshot: bool,
}

impl Upload {
    pub(super) async fn execute(
        &self,
        session: &mut InputSession<'_>,
        frames: &[Frame],
        snapshots: &Snapshots,
        target: &str,
    ) -> ToolResult<String> {
        if self.file_paths.is_empty() {
            return Err(ToolError::invalid("Provide at least one file to upload"));
        }
        let files = self
            .file_paths
            .iter()
            .map(|path| output::open_input(path))
            .collect::<ToolResult<Vec<_>>>()?;
        let element = Element::from_uid(session, frames, snapshots, target, &self.uid).await?;
        let direct = element.run(session,
            "function() { return this instanceof HTMLInputElement && this.type === 'file' ? {multiple:this.multiple} : null; }",
            Vec::new(), false,
        ).await?;
        let (target_session, backend, multiple) = if direct.is_object() {
            (
                element.frame.session.clone(),
                element.backend,
                direct["multiple"] == true,
            )
        } else {
            choose(session, frames, &element).await?
        };
        if !multiple && files.len() > 1 {
            return Err(ToolError::invalid(
                "Multiple file uploads require an input with the multiple attribute",
            ));
        }
        session
            .send(
                &target_session,
                "DOM.setFileInputFiles",
                json!({
                    "backendNodeId":backend,
                    "files":files.iter().map(|file| &file.path).collect::<Vec<_>>()
                }),
            )
            .await?;
        let label = self
            .file_paths
            .iter()
            .map(|path| path.display().to_string())
            .collect::<Vec<_>>()
            .join(", ");
        Ok(format!("File uploaded from {label}."))
    }
}

async fn choose<'a>(
    session: &mut InputSession<'_>,
    frames: &'a [Frame],
    element: &Element<'a>,
) -> ToolResult<(String, i64, bool)> {
    let point = element.point(session, frames, true).await?;
    let root = session.root.clone();
    let source = element.frame.session.clone();
    let intercept = if root == source {
        vec![root]
    } else {
        vec![root, source]
    };
    let result = timeout(Duration::from_secs(3), async {
        session.chooser = None;
        for target in &intercept {
            session.send(target, "Page.enable", json!({})).await?;
            session
                .send(
                    target,
                    "Page.setInterceptFileChooserDialog",
                    json!({"enabled":true}),
                )
                .await?;
        }
        session.move_mouse(point).await?;
        session.click_at(point, 1).await?;
        let (target, data) = loop {
            if let Some(chooser) = session.chooser.take() {
                break chooser;
            }
            let message = session.connection.receive().await?;
            session.observe(&message)?;
        };
        let frame = frames
            .iter()
            .find(|frame| frame.id == data["frameId"])
            .filter(|frame| frame.session == target || target == session.root)
            .ok_or_else(|| browser_error("The file chooser did not belong to the requested tab"))?;
        let backend = data["backendNodeId"]
            .as_i64()
            .ok_or_else(|| browser_error("Chrome did not identify the file input"))?;
        Ok::<_, ToolError>((
            frame.session.clone(),
            backend,
            data["mode"] == "selectMultiple",
        ))
    })
    .await
    .unwrap_or_else(|_| {
        Err(browser_error(
            "Clicking the element did not open a file chooser",
        ))
    });
    for target in &intercept {
        let _ = timeout(
            Duration::from_secs(1),
            session.connection.send(
                "Page.setInterceptFileChooserDialog",
                json!({"enabled":false}),
                Some(target),
            ),
        )
        .await;
    }
    result
}
