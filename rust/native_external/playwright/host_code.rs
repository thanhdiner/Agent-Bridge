//! Embedded host runtime for the compatibility suite. It is deliberately
//! outside the published tool catalog while the Page surface is incomplete.

use std::{
    path::PathBuf,
    time::{Duration, Instant},
};

use rquickjs::{CatchResultExt, Context, Function, Promise, Runtime};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};

use crate::tools::ToolResult;

use super::super::chrome_devtools::{MouseButton, PlaywrightEdit};
use super::{Session, error, normalize_url};

const CODE_LIMIT: usize = 256 * 1024;
const DATA_LIMIT: usize = 1024 * 1024;
const MAX_CALLS: usize = 32;
const BUDGET: Duration = Duration::from_secs(12);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Args {
    code: Option<String>,
    filename: Option<PathBuf>,
}

#[derive(Deserialize)]
#[serde(tag = "method", rename_all = "camelCase", deny_unknown_fields)]
enum PageCall {
    Url,
    Title,
    Goto {
        url: String,
    },
    Evaluate {
        target: Option<String>,
        expression: String,
        argument: Option<Value>,
    },
    Click {
        target: String,
    },
    Fill {
        target: String,
        text: String,
    },
}

struct Operation {
    call: PageCall,
    result: oneshot::Sender<Result<Value, String>>,
}

impl Args {
    pub(super) async fn execute(self, session: &mut Session) -> ToolResult<Option<String>> {
        let code = match (self.filename, self.code) {
            (Some(path), _) => {
                String::from_utf8(session.open_upload(&path)?.read_script(CODE_LIMIT as u64)?)
                    .map_err(|_| error("Playwright script must be UTF-8"))?
            }
            (None, Some(code)) => code,
            (None, None) => return Err(error("At least one of code or filename must be provided")),
        };
        if code.is_empty() || code.len() > CODE_LIMIT {
            return Err(error("Playwright script must contain 1 to 262144 bytes"));
        }
        let page = session.current().await?.id;
        let (tx, mut rx) = mpsc::channel(1);
        let deadline = Instant::now() + BUDGET;
        let worker = tokio::task::spawn_blocking(move || run(code, tx, deadline));
        let mut count = 0;
        while let Some(Operation { call, result }) = rx.recv().await {
            count += 1;
            let output = if count > MAX_CALLS {
                Err(error("Playwright host command budget exceeded"))
            } else {
                tokio::time::timeout(
                    deadline.saturating_duration_since(Instant::now()),
                    session.host_page_call(page, call),
                )
                .await
                .unwrap_or_else(|_| Err(error("Playwright host command timed out")))
            };
            let _ = result.send(output.map_err(|error| error.message().to_owned()));
        }
        worker
            .await
            .map_err(|failure| error(failure.to_string()))?
            .map_err(error)
    }
}

impl Session {
    async fn host_page_call(&mut self, page: u64, call: PageCall) -> ToolResult<Value> {
        if self.current().await?.id != page {
            return Err(error("The original Playwright page is no longer selected"));
        }
        match call {
            PageCall::Url => Ok(json!(self.current().await?.url)),
            PageCall::Title => Ok(json!(self.current().await?.title)),
            PageCall::Goto { url } => {
                let old = self.current().await?.url;
                self.navigate(page, &normalize_url(&url)?).await?;
                self.refresh_dialog(page).await;
                if self.modal.is_some() {
                    return Err(error("The page opened a dialog"));
                }
                let current = self.current().await?.url;
                if current == "about:blank" || fragment_navigation(&old, &current) {
                    return Ok(Value::Null);
                }
                let status = self.evaluate(page, "() => performance.getEntriesByType('navigation')[0]?.responseStatus || null").await?;
                if status.is_null() {
                    return Ok(Value::Null);
                }
                Ok(json!({"status":status,"url":current}))
            }
            PageCall::Evaluate {
                target,
                expression,
                argument,
            } => {
                let argument =
                    argument.map_or_else(|| "undefined".to_owned(), |value| value.to_string());
                match target {
                    Some(target) => {
                        let uid = self.target_uid(page, &target).await?;
                        let expression =
                            format!("element => (\n{expression}\n)(element, {argument})");
                        let result = self
                            .frontend
                            .playwright_evaluate_at(&self.endpoint, page, Some(uid), expression)
                            .await?;
                        self.refresh_dialog(page).await;
                        if self.modal.is_some() {
                            return Err(error("The page opened a dialog"));
                        }
                        let data = result
                            .content
                            .first()
                            .and_then(|part| part.as_text())
                            .ok_or_else(|| error("Chrome returned no evaluation data"))?;
                        let result: Value = serde_json::from_str(&data.text)
                            .map_err(|_| error("Chrome returned invalid evaluation data"))?;
                        let serialized = result["output"]
                            .as_str()
                            .ok_or_else(|| error("Chrome returned no evaluation data"))?;
                        if serialized == "undefined" {
                            return Ok(Value::Null);
                        }
                        serde_json::from_str(serialized)
                            .map_err(|_| error("The result is not JSON serializable"))
                    }
                    None => {
                        let expression =
                            format!("async () => (await (\n{expression}\n)({argument})) ?? null");
                        self.evaluate(page, &expression).await
                    }
                }
            }
            call @ (PageCall::Click { .. } | PageCall::Fill { .. }) => {
                let (target, action) = match call {
                    PageCall::Click { target } => (
                        target,
                        PlaywrightEdit::Click {
                            count: 1,
                            button: MouseButton::Left,
                            modifiers: Vec::new(),
                        },
                    ),
                    PageCall::Fill { target, text } => (
                        target,
                        PlaywrightEdit::Type {
                            text,
                            slowly: false,
                            submit: false,
                        },
                    ),
                    _ => unreachable!(),
                };
                let uid = self.target_uid(page, &target).await?;
                self.frontend
                    .playwright_edit_at(&self.endpoint, page, uid, action)
                    .await?;
                self.refresh_dialog(page).await;
                if self.modal.is_some() {
                    return Err(error("The page opened a dialog"));
                }
                Ok(Value::Null)
            }
        }
    }
}

fn fragment_navigation(old: &str, new: &str) -> bool {
    if old == new {
        return false;
    }
    let resource = |url: &str| url.split('#').next().unwrap_or_default().to_owned();
    resource(old) == resource(new)
}

fn run(
    code: String,
    operations: mpsc::Sender<Operation>,
    deadline: Instant,
) -> Result<Option<String>, String> {
    let runtime = Runtime::new().map_err(|error| error.to_string())?;
    runtime.set_memory_limit(16 * 1024 * 1024);
    runtime.set_max_stack_size(512 * 1024);
    runtime.set_interrupt_handler(Some(Box::new(move || Instant::now() >= deadline)));
    let context = Context::full(&runtime).map_err(|error| error.to_string())?;
    let result = context.with(|ctx| {
        let call = Function::new(ctx.clone(), move |request: String| {
            let result = dispatch(&operations, &request, deadline);
            let envelope = match result {
                Ok(value) => json!({"result":value}),
                Err(error) => json!({"error":error}),
            };
            let text = envelope.to_string();
            if text.len() > DATA_LIMIT {
                return String::from(r#"{"error":"Page result exceeds the maximum size"}"#);
            }
            text
        })
        .map_err(|error| error.to_string())?;
        ctx.globals()
            .set("__hostCall", call)
            .map_err(|error| error.to_string())?;
        ctx.globals()
            .set("__hostCode", code)
            .map_err(|error| error.to_string())?;
        let pending: Promise = ctx
            .eval(BOOTSTRAP)
            .catch(&ctx)
            .map_err(|error| error.to_string())?;
        pending
            .finish::<Option<String>>()
            .catch(&ctx)
            .map_err(|error| error.to_string())
            .and_then(|result| {
                if result
                    .as_ref()
                    .is_some_and(|result| result.len() > DATA_LIMIT)
                {
                    Err("Playwright host result exceeds the maximum size".to_owned())
                } else {
                    Ok(result)
                }
            })
    });
    if Instant::now() >= deadline {
        return Err("Playwright host script exceeded its time budget".to_owned());
    }
    result
}

fn dispatch(
    operations: &mpsc::Sender<Operation>,
    request: &str,
    deadline: Instant,
) -> Result<Value, String> {
    if request.len() > DATA_LIMIT || Instant::now() >= deadline {
        return Err("Playwright host command exceeds its budget".into());
    }
    let call = serde_json::from_str(request)
        .map_err(|_| "Unsupported Playwright Page operation or arguments")?;
    let (result, receiver) = oneshot::channel();
    operations
        .blocking_send(Operation { call, result })
        .map_err(|_| "Playwright Page session closed")?;
    receiver
        .blocking_recv()
        .map_err(|_| "Playwright Page session closed")?
}

const BOOTSTRAP: &str = r#"(async (invoke, source) => {
    delete globalThis.__hostCall;
    delete globalThis.__hostCode;
    const stringify = JSON.stringify;
    const parse = JSON.parse;
    const functionSource = Function.prototype.toString;
    const callbackText = callback => typeof callback === "function" ? functionSource.call(callback) : String(callback);
    const call = (method, args) => {
        const reply = parse(invoke(stringify({method, ...args})));
        if (Object.hasOwn(reply, "error")) throw new Error(reply.error);
        return reply.result;
    };
    const locator = target => Object.freeze({
        click: async () => { call("click", {target}); },
        fill: async text => { call("fill", {target, text}); },
        evaluate: async (fn, argument) => call("evaluate", {target, expression: callbackText(fn), argument}),
    });
    const page = Object.freeze({
        url: () => call("url"),
        title: async () => call("title"),
        goto: async url => {
            const response = call("goto", {url});
            if (response === null) return null;
            return Object.freeze({
                status: () => response.status,
                ok: () => response.status >= 200 && response.status < 300,
                url: () => response.url,
            });
        },
        evaluate: async (fn, argument) => call("evaluate", {expression: callbackText(fn), argument}),
        locator,
        getByRole: (role, options = {}) => locator(
            "getByRole(" + stringify(role) + (options.name === undefined ? "" :
                ", {name:" + stringify(options.name) + ",exact:" + !!options.exact + "}") + ")"),
    });
    const fn = (0, eval)("(\n" + source + "\n)");
    if (typeof fn !== "function") throw new TypeError("Expected a JavaScript function");
    return stringify(await fn(page));
})(globalThis.__hostCall, globalThis.__hostCode)"#;

#[test]
fn embedded_runtime_interrupts_an_overdue_script() -> anyhow::Result<()> {
    let (tx, _rx) = mpsc::channel(1);
    let result = run(
        "async () => { await Promise.resolve(); while (true) {} }".to_owned(),
        tx,
        Instant::now() + Duration::from_millis(50),
    );
    let message = result.expect_err("endless host callback must be interrupted");
    assert_eq!(message, "Playwright host script exceeded its time budget");
    Ok(())
}
