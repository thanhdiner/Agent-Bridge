use std::{collections::BTreeSet, path::PathBuf, time::Duration};

use rmcp::model::{CallToolRequestParams, CallToolResponse};
use serde::Deserialize;
use serde_json::{Value, json};
use url::Url;

use crate::{
    external::Host,
    files::Workspaces,
    project,
    tools::{ToolError, ToolResult, parse, within},
};

const EXTENSION_RUNTIME: &str = r#"
async (includeStorage) => {
  const chromeApi = globalThis.chrome;
  const result = {
    url: globalThis.location?.href, title: globalThis.document?.title ?? null,
    extensionContext: Boolean(chromeApi?.runtime?.id),
    extensionId: chromeApi?.runtime?.id ?? null,
    manifest: null, permissions: null, storage: null, serviceWorkers: [], errors: []
  };
  try { result.manifest = chromeApi?.runtime?.getManifest?.() ?? null; }
  catch (error) { result.errors.push(String(error)); }
  try { result.permissions = await chromeApi?.permissions?.getAll?.() ?? null; }
  catch (error) { result.errors.push(String(error)); }
  if (includeStorage) {
    result.storage = {};
    for (const area of ['local', 'session', 'sync', 'managed']) {
      try { result.storage[area] = await chromeApi?.storage?.[area]?.get?.(null) ?? null; }
      catch (error) { result.errors.push(String(error)); }
    }
  }
  try {
    const registrations = await navigator.serviceWorker?.getRegistrations?.() ?? [];
    result.serviceWorkers = registrations.slice(0, 100).map(registration => ({
      scope: registration.scope, active: registration.active?.scriptURL ?? null,
      waiting: registration.waiting?.scriptURL ?? null, installing: registration.installing?.scriptURL ?? null
    }));
  } catch (error) { result.errors.push(String(error)); }
  return result;
}"#;

const RELOAD: &str = r#"
() => {
  const runtime = globalThis.chrome?.runtime;
  if (!runtime?.id || !runtime.reload) return {reloaded:false, reason:'selected_page_is_not_an_extension_context'};
  setTimeout(() => runtime.reload(), 0);
  return {reloaded:true, extensionId:runtime.id};
}"#;

const TRACE: &str = r#"
async (duration, max) => {
  const start = performance.now();
  const samples = {mutations:[], listeners:[], timers:[], intervals:[], animationFrames:[]};
  const counts = {mutations:0, addedNodes:0, removedNodes:0, attributes:0, characterData:0,
    listeners:0, timers:0, intervals:0, animationFrames:0};
  const duplicates = new Map();
  const nativeTimer = globalThis.setTimeout;
  const describe = value => {
    try {
      if (value === window) return 'window';
      if (value === document) return 'document';
      return String(value?.tagName ?? value?.constructor?.name ?? typeof value).slice(0, 100);
    } catch { return 'unknown'; }
  };
  const push = (type, value) => {
    ++counts[type];
    if (samples[type].length < max) samples[type].push({atMs:performance.now()-start,...value});
  };
  const records = records => {
    for (const record of records) {
      counts.addedNodes += record.addedNodes?.length ?? 0;
      counts.removedNodes += record.removedNodes?.length ?? 0;
      if (record.type === 'attributes') counts.attributes++;
      if (record.type === 'characterData') counts.characterData++;
      push('mutations', {type:record.type,target:describe(record.target),attributeName:record.attributeName});
    }
  };
  const observer = new MutationObserver(records);
  const restorers = [];
  const hook = (target, name, report) => {
    const original = target[name];
    if (typeof original !== 'function') return;
    const wrapped = function (...args) {
      try { report(this, args); } catch {}
      return Reflect.apply(original, this, args);
    };
    target[name] = wrapped;
    restorers.push(() => { if (target[name] === wrapped) target[name] = original; });
  };
  try {
    observer.observe(document,{subtree:true,childList:true,attributes:true,characterData:true});
    hook(EventTarget.prototype,'addEventListener',(target,[type,listener]) => {
      const name=String(listener?.name ?? 'anonymous').slice(0,100);
      const event=String(type).slice(0,100);
      const label=describe(target);
      const key=JSON.stringify([label,event,name]);
      const count=(duplicates.get(key) ?? 0)+1;
      if (duplicates.has(key) || duplicates.size < max*2) duplicates.set(key,count);
      push('listeners',{type:event, target:label,listener:name,countForKey:count});
    });
    hook(globalThis,'setTimeout',(_,args)=>push('timers',{delay:typeof args[1]==='number'?args[1]:null}));
    hook(globalThis,'setInterval',(_,args)=>push('intervals',{delay:typeof args[1]==='number'?args[1]:null}));
    hook(globalThis,'requestAnimationFrame',()=>push('animationFrames',{}));
    await new Promise(resolve => Reflect.apply(nativeTimer,globalThis,[resolve,duration]));
    records(observer.takeRecords());
  } finally {
    observer.disconnect();
    for (const restore of restorers.reverse()) { try { restore(); } catch {} }
  }
  return {active:false,url:location.href,durationMs:performance.now()-start,counts,samples,
    duplicateListeners:[...duplicates].filter(([,count])=>count>1).sort((a,b)=>b[1]-a[1])
      .slice(0,max).map(([key,count])=>({key,count}))};
}
"#;

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Args {
    page_id: Option<i32>,
    service_worker_id: Option<String>,
    max_console_messages: Option<i32>,
    max_network_requests: Option<i32>,
    include_storage: Option<bool>,
    duration_ms: Option<i32>,
    max_samples: Option<i32>,
    collect_console: Option<bool>,
    collect_network: Option<bool>,
    path: Option<PathBuf>,
    package_script: Option<String>,
    reload_selected_extension: Option<bool>,
    test_url: Option<String>,
    timeout_seconds: Option<i32>,
}

pub fn authorize(allowlist: &BTreeSet<String>, command: &str, input: &Value) -> ToolResult<()> {
    let mut required = Vec::new();
    if input["pageId"].is_i64() {
        required.push("select_page");
    }
    match command {
        "VisualRegressionCompareCommand" => {
            required.push("take_screenshot");
            if !input["pageId"].is_i64() {
                required.push("list_pages");
            }
        }
        "BrowserExtensionInspectCommand" => {
            required.extend([
                "evaluate_script",
                "list_pages",
                "list_console_messages",
                "list_network_requests",
            ]);
        }
        "DomEventTraceCommand" => {
            required.push("evaluate_script");
            if input["collectConsole"] != false {
                required.push("list_console_messages");
            }
        }
        "ExtensionDevWorkflowCommand" => {
            if input["reloadSelectedExtension"] != false {
                required.push("evaluate_script");
            }
            if input["testUrl"].is_string() {
                required.push("new_page");
            }
            if input["collectConsole"] != false {
                required.push("list_console_messages");
            }
            if input["collectNetwork"] != false {
                required.push("list_network_requests");
            }
        }
        _ => unreachable!("registered Chrome workflow"),
    }
    for tool in required {
        if !allowlist.contains(&format!("chrome-devtools.{tool}")) {
            return Err(ToolError::new(
                "ACCESS_DENIED",
                format!("This device does not share chrome-devtools.{tool}"),
            ));
        }
    }
    Ok(())
}

pub async fn execute(
    host: &Host,
    workspaces: &Workspaces,
    command: &str,
    input: Value,
) -> ToolResult {
    if command == "VisualRegressionCompareCommand" {
        return crate::visual_compare::execute(host, workspaces, input).await;
    }
    let args: Args = parse(input)?;
    if command == "ExtensionDevWorkflowCommand" {
        return extension_build(host, workspaces, args).await;
    }
    if args.page_id.is_some_and(|id| id < 1) {
        return Err(ToolError::invalid("pageId must be positive"));
    }
    let console_limit = within(
        args.max_console_messages.unwrap_or(200),
        1,
        1000,
        "maxConsoleMessages",
    )?;
    let network_limit = within(
        args.max_network_requests.unwrap_or(300),
        1,
        1000,
        "maxNetworkRequests",
    )?;
    if args
        .service_worker_id
        .as_deref()
        .is_some_and(|id| id.len() > 300 || id.chars().any(char::is_control))
    {
        return Err(ToolError::invalid("Invalid serviceWorkerId"));
    }
    let duration = within(args.duration_ms.unwrap_or(3000), 250, 15_000, "durationMs")?;
    let max = within(args.max_samples.unwrap_or(100), 1, 500, "maxSamples")?;
    let selection = if let Some(page) = args.page_id {
        Some(
            require(
                host,
                "select_page",
                json!({"pageId":page,"bringToFront":false}),
            )
            .await?,
        )
    } else {
        None
    };
    if command == "DomEventTraceCommand" {
        let trace = require(
            host,
            "evaluate_script",
            json!({"function":format!("() => ({TRACE})({duration},{max})")}),
        )
        .await?;
        let console = if args.collect_console.unwrap_or(true) {
            Some(
                call(
                    host,
                    "list_console_messages",
                    console_args(console_limit, None),
                )
                .await?,
            )
        } else {
            None
        };
        return Ok(
            json!({"selection":selection,"durationMs":duration,"start":{"success":true},"trace":trace,"console":console}),
        );
    }
    let storage = args.include_storage.unwrap_or(true);
    let runtime = call(
        host,
        "evaluate_script",
        json!({"function":format!("() => ({EXTENSION_RUNTIME})({storage})")}),
    )
    .await?;
    let pages = call(host, "list_pages", json!({})).await?;
    let console = call(
        host,
        "list_console_messages",
        console_args(console_limit, args.service_worker_id.as_deref()),
    )
    .await?;
    let network = call(host, "list_network_requests", network_args(network_limit)).await?;
    Ok(
        json!({"selection":selection,"runtime":runtime,"pages":pages,"console":console,"network":network}),
    )
}

async fn extension_build(host: &Host, workspaces: &Workspaces, args: Args) -> ToolResult {
    let path = args
        .path
        .as_deref()
        .ok_or_else(|| ToolError::invalid("path is required"))?;
    let script = args.package_script.as_deref().unwrap_or("build");
    if script.is_empty()
        || script.len() > 100
        || script.starts_with('-')
        || !script
            .bytes()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, b'.' | b'_' | b':' | b'-'))
    {
        return Err(ToolError::invalid("Invalid package script name"));
    }
    let seconds = within(
        args.timeout_seconds.unwrap_or(300),
        30,
        900,
        "timeoutSeconds",
    )? as u64;
    let test_url = args
        .test_url
        .as_deref()
        .map(|value| {
            Url::parse(value)
                .ok()
                .filter(|url| {
                    matches!(url.scheme(), "http" | "https")
                        && url.host().is_some()
                        && url.username().is_empty()
                        && url.password().is_none()
                })
                .ok_or_else(|| {
                    ToolError::invalid(
                        "testUrl must be an absolute HTTP(S) URL without credentials",
                    )
                })
        })
        .transpose()?;
    let build = project::build_extension(workspaces, path, script, seconds).await?;
    let mut browser = json!({"reload":null,"openedPage":null,"console":null,"network":null});
    if build["success"] == true {
        if args.reload_selected_extension.unwrap_or(true) {
            browser["reload"] = call(host, "evaluate_script", json!({"function":RELOAD})).await?;
        }
        if let Some(url) = test_url {
            browser["openedPage"] = require(
                host,
                "new_page",
                json!({"url":url.to_string(),"background":false,"timeout":30_000}),
            )
            .await?;
        }
        if args.collect_console.unwrap_or(true) {
            browser["console"] =
                call(host, "list_console_messages", console_args(200, None)).await?;
        }
        if args.collect_network.unwrap_or(true) {
            browser["network"] = call(host, "list_network_requests", network_args(300)).await?;
        }
    }
    Ok(
        json!({"build":{"execution":build,"data":{"success":build["success"],"packageScript":script}},"browser":browser}),
    )
}

fn console_args(limit: i32, worker: Option<&str>) -> Value {
    let mut args = json!({"pageSize":limit,"pageIdx":0,"includePreservedMessages":true});
    if let Some(worker) = worker.filter(|value| !value.trim().is_empty()) {
        args["serviceWorkerId"] = json!(worker);
    }
    args
}
fn network_args(limit: i32) -> Value {
    json!({"pageSize":limit,"pageIdx":0,"includePreservedRequests":true})
}

pub(crate) async fn raw_call(
    host: &Host,
    name: &str,
    args: Value,
) -> ToolResult<rmcp::model::CallToolResult> {
    let request = CallToolRequestParams::new(format!("chrome-devtools.{name}"))
        .with_arguments(args.as_object().unwrap().clone());
    match tokio::time::timeout(Duration::from_secs(60), host.call(request)).await {
        Ok(Ok(CallToolResponse::Complete(result))) => Ok(result),
        Ok(Ok(_)) => Err(ToolError::new(
            "EXTERNAL_TOOL_FAILED",
            "Unsupported Chrome tool response",
        )),
        Ok(Err(error)) => Err(ToolError::new("EXTERNAL_TOOL_FAILED", error.message)),
        Err(_) => Err(ToolError::new(
            "COMMAND_TIMEOUT",
            "The Chrome DevTools provider timed out",
        )),
    }
}

async fn call(host: &Host, name: &str, args: Value) -> ToolResult {
    let result = raw_call(host, name, args).await?;
    let mut remaining = 512 * 1024;
    let mut text = Vec::new();
    for block in &result.content {
        if let Some(block) = block.as_text() {
            let mut budget = remaining;
            let end = crate::files::json_text_prefix(&block.text, remaining, &mut budget);
            text.push(block.text[..end].to_owned());
            remaining = budget;
            if remaining == 0 {
                break;
            }
        }
    }
    let non_text = result
        .content
        .iter()
        .filter(|block| block.as_text().is_none())
        .count();
    Ok(
        json!({"success":!result.is_error.unwrap_or(false),"text":text,"nonTextContentCount":non_text}),
    )
}

pub(crate) async fn require(host: &Host, name: &str, args: Value) -> ToolResult {
    let result = call(host, name, args).await?;
    if result["success"] != true {
        let detail = result["text"][0]
            .as_str()
            .unwrap_or("Chrome provider returned an error");
        return Err(ToolError::new(
            "EXTERNAL_TOOL_FAILED",
            detail.chars().take(800).collect::<String>(),
        ));
    }
    Ok(result)
}
