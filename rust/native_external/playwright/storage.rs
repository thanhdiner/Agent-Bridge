use std::{path::Path, time::Duration};

use serde::Deserialize;
use serde_json::{Value, json};
use tokio::time::timeout;
use url::Url;

use crate::{chrome::Connection, files::Workspaces, tools::ToolResult};

use super::{error, output};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::native_external) struct State {
    cookies: Vec<Cookie>,
    origins: Vec<Origin>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Cookie {
    name: String,
    value: String,
    domain: String,
    path: String,
    expires: f64,
    http_only: bool,
    secure: bool,
    same_site: Option<SameSite>,
}

#[derive(Deserialize, serde::Serialize)]
enum SameSite {
    Strict,
    Lax,
    None,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Origin {
    origin: String,
    local_storage: Vec<Entry>,
}

#[derive(Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    name: String,
    value: String,
}

impl State {
    pub(super) fn read(workspaces: &Workspaces, path: &Path) -> ToolResult<Self> {
        let checked = workspaces.check(path, false)?;
        let file = output::open_input_in(&checked.workspace.path, &checked.path)?;
        let state: Self = serde_json::from_slice(&file.read_script(1024 * 1024)?)
            .map_err(|err| error(format!("Invalid Playwright storageState: {err}")))?;
        for entry in &state.origins {
            let origin =
                Url::parse(&entry.origin).map_err(|_| error("Invalid storageState origin"))?;
            if !matches!(origin.scheme(), "http" | "https")
                || origin.origin().ascii_serialization() != entry.origin
            {
                return Err(error("storageState origins must be HTTP(S) origins"));
            }
        }
        Ok(state)
    }

    pub(in crate::native_external) async fn apply(
        &self,
        connection: &mut Connection,
        context: Option<&str>,
    ) -> ToolResult<()> {
        let mut cookies = json!({"cookies": self.cookies.iter().map(|cookie| {
            let mut params = json!({
                "name":cookie.name, "value":cookie.value, "domain":cookie.domain, "path":cookie.path,
                "httpOnly":cookie.http_only, "secure":cookie.secure,
            });
            if cookie.expires != -1.0 {
                params["expires"] = json!(cookie.expires);
            }
            if let Some(same_site) = &cookie.same_site {
                params["sameSite"] = json!(same_site);
            }
            params
        }).collect::<Vec<_>>()});
        let mut target = json!({"url":"about:blank","background":true});
        if let Some(context) = context {
            cookies["browserContextId"] = json!(context);
            target["browserContextId"] = json!(context);
        }
        if !self.cookies.is_empty() {
            connection.send("Storage.setCookies", cookies, None).await?;
        }
        if self.origins.is_empty() {
            return Ok(());
        }
        let created = connection.send("Target.createTarget", target, None).await?;
        let id = created["targetId"]
            .as_str()
            .ok_or_else(|| error("Chrome did not create a storageState tab"))?;
        let result = timeout(Duration::from_secs(15), async {
            let session = connection.attach(id).await?;
            connection
                .send("Page.enable", json!({}), Some(&session))
                .await?;
            connection
                .send(
                    "Network.setBypassServiceWorker",
                    json!({"bypass":true}),
                    Some(&session),
                )
                .await?;
            connection
                .send(
                    "Fetch.enable",
                    json!({"patterns":[{"resourceType":"Document"}]}),
                    Some(&session),
                )
                .await?;
            for entry in &self.origins {
                entry.restore(connection, &session).await?;
            }
            Ok(())
        })
        .await
        .unwrap_or_else(|_| Err(error("Timed out restoring Playwright storageState")));
        let closed = connection
            .send("Target.closeTarget", json!({"targetId":id}), None)
            .await;
        result.and(closed.map(drop))
    }
}

impl Origin {
    async fn restore(&self, connection: &mut Connection, session: &str) -> ToolResult<()> {
        let url = format!("{}/", self.origin);
        let navigation = connection
            .request("Page.navigate", json!({"url":url}), Some(session))
            .await?;
        let mut committed = false;
        let mut loaded = false;
        let mut navigated = false;
        let mut fulfilled = None;
        while !loaded || !navigated || fulfilled.is_some() {
            let event = connection.receive().await?;
            if event["id"] == navigation {
                let result = Connection::response(event)?;
                if result["errorText"].is_string() {
                    return Err(error("Chrome rejected a storageState origin"));
                }
                navigated = true;
                continue;
            }
            if fulfilled.is_some_and(|id| event["id"] == id) {
                Connection::response(event)?;
                fulfilled = None;
                continue;
            }
            if event["sessionId"] != session {
                continue;
            }
            let params = &event["params"];
            match event["method"].as_str() {
                Some("Fetch.requestPaused") if params["request"]["url"] == url => {
                    fulfilled = Some(
                        connection
                            .request(
                                "Fetch.fulfillRequest",
                                json!({
                                    "requestId":params["requestId"], "responseCode":200,
                                    "responseHeaders":[{"name":"Content-Type","value":"text/html"}],
                                    "body":"PGh0bWw+PC9odG1sPg=="
                                }),
                                Some(session),
                            )
                            .await?,
                    );
                }
                Some("Fetch.requestPaused") => {
                    connection
                        .request(
                            "Fetch.failRequest",
                            json!({
                                "requestId":params["requestId"], "errorReason":"Aborted"
                            }),
                            Some(session),
                        )
                        .await?;
                }
                Some("Page.frameNavigated") if params["frame"]["url"] == url => committed = true,
                Some("Page.loadEventFired") if committed => loaded = true,
                _ => {}
            }
        }
        let expression = format!(
            "(() => {{ if (location.origin !== {}) throw Error('Unexpected storage origin'); for (const entry of {}) localStorage.setItem(entry.name, entry.value); }})()",
            json!(self.origin),
            json!(self.local_storage)
        );
        let result: Value = connection
            .send(
                "Runtime.evaluate",
                json!({"expression":expression}),
                Some(session),
            )
            .await?;
        if result.get("exceptionDetails").is_some() {
            return Err(error(
                "Chrome could not restore localStorage for the requested origin",
            ));
        }
        Ok(())
    }
}
