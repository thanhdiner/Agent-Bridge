use std::{
    collections::{HashMap, VecDeque},
    time::Duration,
};

use serde_json::{Value, json};
use tokio::time::{Instant, timeout_at};

use crate::{
    chrome::Connection,
    tools::{ToolError, ToolResult},
};

use super::{browser_error, required};

#[derive(Clone)]
pub(super) struct Frame {
    pub id: String,
    pub loader: String,
    pub parent: Option<String>,
    pub session: String,
}

pub(super) async fn main_context(
    connection: &mut Connection,
    session: &str,
    frame: &str,
) -> ToolResult<i64> {
    let request = connection
        .request("Runtime.enable", json!({}), Some(session))
        .await?;
    let mut context = None;
    loop {
        let message = connection.receive().await?;
        if message["id"] == request {
            Connection::response(message)?;
            return context
                .ok_or_else(|| browser_error("Chrome did not report the frame's main world"));
        }
        if message["sessionId"] == session && message["method"] == "Runtime.executionContextCreated"
        {
            let data = &message["params"]["context"];
            if data["auxData"]["isDefault"] == true && data["auxData"]["frameId"] == frame {
                context = data["id"].as_i64();
            }
        }
    }
}

pub(super) async fn inspect<T>(
    connection: &mut Connection,
    target: &str,
    operation: impl AsyncFnOnce(&mut Connection, &[Frame]) -> ToolResult<T>,
) -> ToolResult<T> {
    inspect_until(
        connection,
        target,
        Instant::now() + Duration::from_secs(50),
        operation,
    )
    .await
}

pub(super) async fn inspect_until<T>(
    connection: &mut Connection,
    target: &str,
    deadline: Instant,
    operation: impl AsyncFnOnce(&mut Connection, &[Frame]) -> ToolResult<T>,
) -> ToolResult<T> {
    let session = connection.attach(target).await?;
    let result = timeout_at(deadline, async {
        let frames = frames(connection, &session).await?;
        operation(connection, &frames).await
    })
    .await
    .unwrap_or_else(|_| {
        Err(ToolError::new(
            "COMMAND_TIMEOUT",
            "Chrome page inspection timed out",
        ))
    });
    let cleanup = connection.detach(&session).await;
    let result = result?;
    cleanup?;
    Ok(result)
}

pub(super) async fn frames(connection: &mut Connection, root: &str) -> ToolResult<Vec<Frame>> {
    let mut result = Vec::new();
    let mut pending = VecDeque::from([root.to_owned()]);
    let mut known = HashMap::from([(root.to_owned(), None::<String>)]);
    while let Some(session) = pending.pop_front() {
        let request = connection
            .request(
                "Target.setAutoAttach",
                json!({
                    "autoAttach":true,"waitForDebuggerOnStart":false,"flatten":true,
                    "filter":[{"type":"iframe"},{"exclude":true}]
                }),
                Some(&session),
            )
            .await?;
        let mut attached = Vec::new();
        loop {
            let message = connection.receive().await?;
            if message["id"] == request {
                Connection::response(message)?;
                break;
            }
            if message["method"] == "Target.attachedToTarget"
                && message["params"]["targetInfo"]["type"] == "iframe"
            {
                let child = required(&message["params"], "sessionId")?;
                if !known.contains_key(child) {
                    attached.push((
                        child.to_owned(),
                        message["sessionId"].as_str().map(ToOwned::to_owned),
                    ));
                    known.insert(child.to_owned(), None);
                }
            }
        }
        let tree = connection
            .send("Page.getFrameTree", json!({}), Some(&session))
            .await?;
        let frame = required(&tree["frameTree"]["frame"], "id")?;
        let parent = known[&session].as_deref();
        append_tree(&tree["frameTree"], parent, &session, &mut result)?;
        for (child, parent_session) in attached {
            let parent = if parent_session.as_deref() == Some(session.as_str()) {
                Some(frame.to_owned())
            } else {
                result
                    .iter()
                    .find(|candidate| Some(candidate.session.as_str()) == parent_session.as_deref())
                    .map(|candidate| candidate.id.clone())
            };
            known.insert(child.clone(), parent);
            pending.push_back(child);
        }
    }
    Ok(result)
}

fn append_tree(
    tree: &Value,
    parent: Option<&str>,
    session: &str,
    result: &mut Vec<Frame>,
) -> ToolResult<()> {
    let frame = &tree["frame"];
    let id = required(frame, "id")?;
    let loader = required(frame, "loaderId")?;
    let entry = Frame {
        id: id.to_owned(),
        loader: loader.to_owned(),
        parent: frame["parentId"].as_str().or(parent).map(ToOwned::to_owned),
        session: session.to_owned(),
    };
    if let Some(existing) = result.iter_mut().find(|existing| existing.id == id) {
        *existing = entry;
    } else {
        if result.len() >= 256 {
            return Err(browser_error("Chrome returned more than 256 frames"));
        }
        result.push(entry);
    }
    if let Some(children) = tree["childFrames"].as_array() {
        for child in children {
            append_tree(child, Some(id), session, result)?;
        }
    }
    Ok(())
}

impl Frame {
    pub(super) async fn isolated_context(&self, connection: &mut Connection) -> ToolResult<i64> {
        let world = connection
            .send(
                "Page.createIsolatedWorld",
                json!({"frameId":self.id,"worldName":"AgentBridge browser inspection"}),
                Some(&self.session),
            )
            .await?;
        world["executionContextId"]
            .as_i64()
            .ok_or_else(|| browser_error("Chrome did not create an isolated world"))
    }

    pub(super) async fn evaluate(
        &self,
        connection: &mut Connection,
        expression: &str,
    ) -> ToolResult<Value> {
        let context = self.isolated_context(connection).await?;
        let reply = connection
            .send(
                "Runtime.evaluate",
                json!({"expression":expression,"contextId":context,"returnByValue":true}),
                Some(&self.session),
            )
            .await?;
        if reply.get("exceptionDetails").is_some() {
            return Err(browser_error(
                "Chrome could not evaluate the page inspection",
            ));
        }
        Ok(reply["result"]["value"].clone())
    }
}
