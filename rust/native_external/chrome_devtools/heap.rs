use std::{path::PathBuf, time::Duration};

use serde::Deserialize;
use serde_json::json;
use tokio::time::timeout;

use crate::{
    chrome::Connection,
    tools::{ToolError, ToolResult},
};

use super::{browser_error, output, required};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Args {
    pub(super) page_id: f64,
    file_path: PathBuf,
}

impl Args {
    pub(super) async fn capture(
        self,
        connection: &mut Connection,
        target: &str,
    ) -> ToolResult<String> {
        let mut file = output::create(&self.file_path, "heapsnapshot")?;
        let session = connection.attach(target).await?;
        let result = timeout(Duration::from_secs(50), async {
            connection
                .send("HeapProfiler.enable", json!({}), Some(&session))
                .await?;
            connection
                .send("HeapProfiler.collectGarbage", json!({}), Some(&session))
                .await?;
            let request = connection
                .request(
                    "HeapProfiler.takeHeapSnapshot",
                    json!({"reportProgress":false}),
                    Some(&session),
                )
                .await?;
            let mut received_data = false;
            loop {
                let message = connection.receive().await?;
                if message["id"] == request {
                    Connection::response(message)?;
                    break;
                }
                if message["sessionId"] == session
                    && message["method"] == "HeapProfiler.addHeapSnapshotChunk"
                {
                    let chunk = required(&message["params"], "chunk")?;
                    file.write(chunk.as_bytes())?;
                    received_data |= !chunk.is_empty();
                }
            }
            if !received_data {
                return Err(browser_error("Chrome returned an empty heap snapshot"));
            }
            Ok(())
        })
        .await
        .unwrap_or_else(|_| {
            Err(ToolError::new(
                "COMMAND_TIMEOUT",
                "Chrome heap snapshot timed out",
            ))
        });
        let detached = connection.detach(&session).await;
        result?;
        detached?;
        let notice = format!("Heap snapshot saved to {}", file.canonical_path().display());
        file.finish()?;
        Ok(notice)
    }
}
