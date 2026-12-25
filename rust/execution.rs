//! Request-scoped orchestration. Only the transport adapters can grant access.
use crate::{
    desktop,
    tools::{Access, Agent, TOOLS},
};
use futures_util::{FutureExt, future::join_all};
use rmcp::{
    model::{
        CallToolResult as Reply, ContentBlock, ProgressNotificationParam, Tool, ToolAnnotations,
    },
    service::{RequestContext, RoleServer},
};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, LazyLock, Mutex, Weak},
    time::Duration,
};
use tokio::{
    sync::{Mutex as Lane, OwnedMutexGuard, Semaphore},
    time::{Instant, sleep, timeout_at},
};

type Args = Map<String, Value>;
type Context = RequestContext<RoleServer>;
type Result<T> = std::result::Result<T, Value>;
#[path = "execution_approval.rs"]
pub(crate) mod approval;
pub const NAME: &str = "execute";
const INPUT: usize = 256 * 1024;
const OUTPUT: usize = 8 * 1024 * 1024;
static SLOTS: Semaphore = Semaphore::const_new(8);
static LANES: LazyLock<Mutex<HashMap<String, Weak<Lane<()>>>>> = LazyLock::new(Default::default);

pub async fn lane(id: &str) -> OwnedMutexGuard<()> {
    let lock = {
        let mut map = LANES.lock().unwrap();
        map.retain(|_, v| v.strong_count() > 0);
        map.get(id).and_then(Weak::upgrade).unwrap_or_else(|| {
            let lock = Arc::new(Lane::new(()));
            map.insert(id.to_owned(), Arc::downgrade(&lock));
            lock
        })
    };
    lock.lock_owned().await
}

pub fn definition(shared: bool) -> Tool {
    let mut schema = json!({"type":"object","additionalProperties":false,"required":["steps"],"properties":{
        "uiSession":{"type":"boolean","default":false,"description":"Managed, <=55s. Serial tracked UI actions + desktop reads. No nested session IDs. Auto full restore, check restore.snapshotMatched. Shared retries busy before start only. UI_CHANGED: stop and re-observe."},
        "requestConfirmation":{"type":"boolean","description":"PS launch, clipboard, fs_copy/move/delete/rmdir: client approval or explicit owner trust for execute + every tool/probe. Flag alone grants nothing."},
        "timeoutMs":{"type":"integer","minimum":1,"maximum":120000,"default":30000},
        "steps":{"type":"array","minItems":1,"maxItems":32,"items":{"type":"object","additionalProperties":false,"required":["id","tool"],"properties":{
            "id":{"type":"string","pattern":"^[a-zA-Z0-9_-]{1,48}$"},"tool":{"type":"string"},"args":{"type":"object","description":"Use {\"$ref\":\"earlierId/path\"} for a previous result."},
            "timeoutMs":{"type":"integer","minimum":1,"maximum":60000,"default":10000},
            "parallel":{"type":"boolean","description":"Up to 4 adjacent independent reads. No refs, when, waits, input, writes or clipboard."},
            "when":{"type":"object","additionalProperties":false,"required":["ref","equals"],"properties":{"ref":{"type":"string"},"equals":{},"not":{"type":"boolean"}}},
            "wait":{"type":"object","additionalProperties":false,"required":["mode"],"properties":{
                "mode":{"enum":["none","fixed","until","stable","event","auto"]},"ms":{"type":"integer"},
                "probe":{"type":"object","additionalProperties":false,"description":"Safe reads only. UI: until + ui_find + /found or /absent = true.","required":["tool"],"properties":{"tool":{"type":"string"},"args":{"type":"object"}}},
                "pointer":{"type":"string"},"equals":{}
            }}
        }}}
    }});
    if shared {
        schema["properties"]["deviceId"] = json!({"type":"string"});
    }
    Tool::new(NAME,"Batch on one device. Stops on failure, no rollback. 256 KiB in, 8 MiB out, 3 explicit captures. Last step inherits capture policy unless managed (off). Sensitive: requestConfirmation=true, literal actions. After powershell_start only status/cancel. List devices separately.",schema.as_object().unwrap().clone())
        .with_annotations(ToolAnnotations::new().read_only(false).destructive(true).open_world(true))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Plan {
    #[serde(default)]
    ui_session: bool,
    #[serde(default)]
    request_confirmation: bool,
    steps: Vec<Step>,
    #[serde(default = "batch_ms")]
    timeout_ms: u64,
}
fn batch_ms() -> u64 {
    30000
}
fn step_ms() -> u64 {
    10000
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Step {
    id: String,
    tool: String,
    #[serde(default)]
    args: Args,
    #[serde(default = "step_ms")]
    timeout_ms: u64,
    #[serde(default)]
    parallel: bool,
    when: Option<Condition>,
    #[serde(default)]
    wait: Wait,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Condition {
    r#ref: String,
    equals: Value,
    #[serde(default)]
    not: bool,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Probe {
    tool: String,
    #[serde(default)]
    args: Args,
}
#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct Wait {
    mode: Mode,
    ms: Option<u64>,
    probe: Option<Probe>,
    #[serde(default)]
    pointer: String,
    equals: Option<Value>,
}
#[derive(Deserialize, Default, PartialEq, Eq, Clone, Copy)]
#[serde(rename_all = "lowercase")]
enum Mode {
    #[default]
    None,
    Fixed,
    Until,
    Stable,
    Event,
    Auto,
}

fn err(code: &str, message: &str) -> Value {
    json!({"code":code,"message":message})
}
fn invalid(message: &str) -> Value {
    err("INVALID_REQUEST", message)
}
fn read(name: &str) -> bool {
    matches!(
        name,
        "fs_read"
            | "fs_read_range"
            | "fs_stat"
            | "fs_batch_stat"
            | "fs_list"
            | "window_list"
            | "ui_find"
            | "powershell_status"
            | "device_status"
    )
}
// Expensive scans are allowed once per step, never as polling probes.
fn parallel_read(name: &str) -> bool {
    read(name)
        || matches!(
            name,
            "fs_batch_read" | "fs_tree" | "fs_search" | "fs_search_context" | "ui_tree"
        )
}
fn input(name: &str) -> bool {
    TOOLS
        .iter()
        .any(|t| t.name == name && t.access == Access::DesktopWrite)
}
fn check(name: &str, args: &Args) -> Result<()> {
    if matches!(name, "session_begin" | "session_end") || args.contains_key("uiSession") {
        return Err(invalid(
            "Use uiSession:true on execute, not nested session controls or IDs",
        ));
    }
    if !crate::shared::preset_allows(name, true) {
        return Err(err("UNKNOWN_TOOL", "Expected a native preset tool"));
    }
    if args.contains_key("deviceId")
        || args.contains_key("inputSession")
        || (matches!(name, "device_list" | "device_status") && !args.is_empty())
    {
        return Err(invalid("Session and device are managed by the batch"));
    }
    Ok(())
}
impl Plan {
    fn validate(&self) -> Result<()> {
        if !(1..=32).contains(&self.steps.len()) || !(1..=120000).contains(&self.timeout_ms) {
            return Err(invalid("Invalid step count or batch deadline"));
        }
        if self.steps.iter().any(|s| approval::required(&s.tool)) && !self.request_confirmation {
            return Err(err(
                "CONFIRMATION_REQUIRED",
                "Resubmit the complete batch with requestConfirmation=true for client review",
            ));
        }
        if self.ui_session {
            if self.timeout_ms > 55000
                || !self
                    .steps
                    .iter()
                    .any(|s| desktop::sessions::tracked(&s.tool))
            {
                return Err(invalid(
                    "Managed UI batch needs a tracked action and timeoutMs <= 55000",
                ));
            }
            let allowed = |name: &str| {
                name == "device_status"
                    || TOOLS
                        .iter()
                        .any(|t| t.name == name && t.access == Access::DesktopRead)
            };
            for s in &self.steps {
                if s.parallel
                    || !(desktop::sessions::tracked(&s.tool) || allowed(&s.tool))
                    || s.wait.probe.as_ref().is_some_and(|p| !allowed(&p.tool))
                {
                    return Err(invalid(
                        "Managed UI batch: serial tracked actions, desktop reads and device_status only",
                    ));
                }
            }
        }
        let mut ids = HashSet::new();
        let mut width = 0;
        let mut captures = 0;
        let mut background: Option<&str> = None;
        for s in &self.steps {
            if background.is_some()
                && !matches!(s.tool.as_str(), "powershell_status" | "powershell_cancel")
            {
                return Err(invalid(
                    "After powershell_start only status/cancel are allowed. Use powershell_exec for sequential work",
                ));
            }
            if s.tool == "powershell_start" {
                background = Some(&s.id);
            }
            if s.id.is_empty()
                || s.id.len() > 48
                || !s
                    .id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
                || !ids.insert(&s.id)
                || !(1..=60000).contains(&s.timeout_ms)
            {
                return Err(invalid("Invalid or duplicate step id or deadline"));
            }
            check(&s.tool, &s.args)?;
            if self.request_confirmation {
                // A start result may only identify that exact session for cancellation.
                let own_cancel = s.tool == "powershell_cancel"
                    && background.is_some_and(|id| {
                        s.args.len() == 1
                            && s.args.get("sessionId")
                                == Some(&json!({"$ref":format!("{id}/sessionId")}))
                    });
                if !own_cancel {
                    approval::preflight(&s.tool, &s.args)?;
                }
                if let Some(p) = &s.wait.probe {
                    approval::preflight(&p.tool, &p.args)?;
                }
            }
            if s.parallel {
                width += 1;
                if width > 4
                    || !parallel_read(&s.tool)
                    || s.when.is_some()
                    || s.wait.mode != Mode::None
                    || has_ref(&Value::Object(s.args.clone()))
                {
                    return Err(invalid(
                        "Parallel groups require 1-4 independent plain reads",
                    ));
                }
            } else {
                width = 0
            }
            if s.tool.ends_with("_screenshot")
                || s.args.get("autoScreenshot").is_some_and(|m| m != "off")
            {
                captures += 1
            }
            let w = &s.wait;
            if let Some(p) = &w.probe {
                check(&p.tool, &p.args)?;
                if !read(&p.tool) {
                    return Err(invalid("Wait probe must be a safe read"));
                }
            }
            if !w.pointer.is_empty() && !w.pointer.starts_with('/') {
                return Err(invalid("Invalid probe JSON pointer"));
            }
            let ok = match w.mode {
                Mode::None | Mode::Fixed => {
                    w.probe.is_none()
                        && w.equals.is_none()
                        && w.pointer.is_empty()
                        && (if w.mode == Mode::Fixed {
                            matches!(w.ms, Some(1..=60000))
                        } else {
                            w.ms.is_none()
                        })
                }
                Mode::Stable => w.probe.is_some() && (1..=60000).contains(&w.ms.unwrap_or(150)),
                Mode::Auto if w.probe.is_none() => {
                    w.equals.is_none() && w.pointer.is_empty() && w.ms.is_none()
                }
                _ => w.probe.is_some() && w.equals.is_some() && w.ms.is_none(),
            };
            if !ok {
                return Err(invalid("Invalid wait parameters"));
            }
        }
        if captures > 3 {
            return Err(invalid("At most three explicit captures"));
        }
        Ok(())
    }
}

fn has_ref(v: &Value) -> bool {
    match v {
        Value::Object(o) => o.contains_key("$ref") || o.values().any(has_ref),
        Value::Array(a) => a.iter().any(has_ref),
        _ => false,
    }
}
type Outputs = HashMap<String, Value>;
fn lookup<'a>(outputs: &'a Outputs, path: &str) -> Result<&'a Value> {
    let (id, ptr) = path.split_at(path.find('/').unwrap_or(path.len()));
    outputs
        .get(id)
        .and_then(|v| v.pointer(ptr))
        .ok_or_else(|| err("INVALID_REFERENCE", "Unknown step or result pointer"))
}
fn resolve(args: &Args, outputs: &Outputs) -> Result<Args> {
    fn visit(v: &mut Value, out: &Outputs, left: &mut usize) -> Result<()> {
        match v {
            Value::Object(o) if o.contains_key("$ref") => {
                if o.len() != 1 {
                    return Err(invalid("Ambiguous reference"));
                }
                let value = lookup(
                    out,
                    o["$ref"]
                        .as_str()
                        .ok_or_else(|| invalid("Invalid reference"))?,
                )?;
                *left = left
                    .checked_sub(value.to_string().len())
                    .ok_or_else(|| invalid("Reference expansion too large"))?;
                *v = value.clone()
            }
            Value::Array(a) => {
                for x in a {
                    visit(x, out, left)?
                }
            }
            Value::Object(o) => {
                for x in o.values_mut() {
                    visit(x, out, left)?
                }
            }
            _ => {}
        }
        Ok(())
    }
    let mut args = args.clone();
    let mut left = INPUT;
    for v in args.values_mut() {
        visit(v, outputs, &mut left)?
    }
    if serde_json::to_vec(&args).unwrap().len() > INPUT {
        return Err(invalid("Resolved arguments too large"));
    }
    Ok(args)
}

tokio::task_local! {
    pub static PROGRESS:(String,tokio::sync::mpsc::Sender<(String,usize)>);
}
pub const COMMAND: &str = "ExecutionBatchV1";

pub struct Routing {
    pub names: std::collections::BTreeSet<String>,
    pub timeout: Duration,
    pub input: bool,
    pub lists: Vec<String>,
}
pub fn inspect(args: &Args) -> Result<Routing> {
    let plan = parse_plan(args)?;
    let mut names = std::collections::BTreeSet::new();
    if plan.ui_session {
        names.extend(["session_begin".to_owned(), "session_end".to_owned()]);
    }
    let mut lists = vec![];
    for step in &plan.steps {
        names.insert(step.tool.clone());
        if step.tool == "device_list" {
            lists.push(step.id.clone());
        }
        if let Some(p) = &step.wait.probe {
            names.insert(p.tool.clone());
        }
    }
    // Account-wide metadata must never travel to a paired device.
    if names.iter().any(|n| !n.starts_with("device_")) && !lists.is_empty() {
        fn uses(v: &Value, ids: &[String]) -> bool {
            match v {
                Value::Object(o) => o.iter().any(|(k, x)| {
                    (matches!(k.as_str(), "$ref" | "ref")
                        && x.as_str().is_some_and(|p| {
                            ids.iter()
                                .any(|id| p.split('/').next() == Some(id.as_str()))
                        }))
                        || uses(x, ids)
                }),
                Value::Array(a) => a.iter().any(|x| uses(x, ids)),
                _ => false,
            }
        }
        if uses(&args["steps"], &lists) {
            return Err(invalid(
                "References to device_list require a gateway-only batch",
            ));
        }
    }
    Ok(Routing {
        input: plan.request_confirmation || names.iter().any(|s| input(s)),
        names,
        timeout: Duration::from_millis(plan.timeout_ms),
        lists,
    })
}

fn parse_plan(args: &Args) -> Result<Plan> {
    if serde_json::to_vec(args).unwrap().len() > INPUT {
        return Err(invalid("Batch exceeds 256 KiB"));
    }
    let plan: Plan =
        serde_json::from_value(Value::Object(args.clone())).map_err(|e| invalid(&e.to_string()))?;
    plan.validate()?;
    if plan.request_confirmation {
        approval::review(args)?;
    }
    Ok(plan)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Grant {
    #[serde(default)]
    approved_plan: Option<String>,
    tools: std::collections::BTreeSet<String>,
    expiry: u64,
    deadline_ms: u64,
    capture: bool,
    screen: bool,
}
pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}
struct Remote<'a> {
    grant: Grant,
    device: &'a str,
    setup: bool,
    lease: tokio::sync::watch::Receiver<Instant>,
}
impl Remote<'_> {
    fn permits(&self, name: &str) -> bool {
        self.grant.tools.contains(name)
            && self.grant.expiry > jsonwebtoken::get_current_timestamp()
            && self.grant.deadline_ms > now_ms()
            && self.lease.has_changed().is_ok()
            && *self.lease.borrow() > Instant::now()
            && (!self.setup
                || crate::setup::full_access_device(&crate::setup::access_path()).as_deref()
                    == Some(self.device))
    }
}

pub async fn remote(
    agent: Arc<Agent>,
    mut cmd: Value,
    setup: bool,
    mut lease: tokio::sync::watch::Receiver<Instant>,
) -> Value {
    let id = cmd["commandId"].take();
    let fail = |e: Value| json!({"commandId":id,"success":false,"error":e});
    let (Some(device), Ok(grant), Value::Object(args)) = (
        cmd["deviceId"].as_str().map(str::to_owned),
        serde_json::from_value::<Grant>(cmd["grant"].take()),
        cmd["plan"].take(),
    ) else {
        return fail(invalid("Malformed batch envelope"));
    };
    let route = match inspect(&args) {
        Ok(r) => r,
        Err(e) => return fail(e),
    };
    if grant.tools != route.names || (route.names.contains("session_begin") && !grant.capture) {
        return fail(err("FORBIDDEN", "Plan does not match grant"));
    }
    let approved = (args.get("requestConfirmation") == Some(&Value::Bool(true)))
        .then(|| approval::digest(&args));
    if grant.approved_plan != approved {
        return fail(err("CONFIRMATION_REQUIRED", "Gateway approval mismatch"));
    }
    let remote = Remote {
        device: &device,
        setup,
        grant,
        lease: lease.clone(),
    };
    if args.get("requestConfirmation") == Some(&Value::Bool(true))
        && !route.names.iter().all(|n| remote.permits(n))
    {
        return fail(err("FORBIDDEN", "Batch lease or access unavailable"));
    }
    let expiry = remote.grant.expiry;
    let left = remote.grant.deadline_ms.saturating_sub(now_ms());
    if left == 0 {
        return fail(timeout_error());
    }
    let budget = Duration::from_millis(left).min(route.timeout);
    let revoked = async {
        loop {
            let until = *lease.borrow_and_update();
            tokio::select! {
                changed=lease.changed()=>if changed.is_err(){break},
                _=tokio::time::sleep_until(until)=>break,
            }
        }
    };
    let mut result = tokio::select! {biased;
        _=revoked=>return fail(cancelled_error()),
        _=sleep(budget)=>return fail(timeout_error()),
        r=on_agent(&agent,args,None,Some(&remote))=>r
    };
    if expiry <= jsonwebtoken::get_current_timestamp() {
        return fail(err("FORBIDDEN", "Expired batch grant"));
    }
    // Avoid duplicating the structured result as text on the wire.
    result
        .content
        .retain(|b| matches!(b, ContentBlock::Image(_)));
    json!({"commandId":id,"success":true,"data":result.structured_content.take(),"images":result.content,"failed":result.is_error.unwrap_or(false)})
}

pub async fn stdio(
    agent: &Arc<Agent>,
    mut request: rmcp::model::CallToolRequestParams,
    ctx: &Context,
) -> rmcp::model::CallToolResponse {
    let args = request.arguments.take().unwrap_or_default();
    if let Err(e) = inspect(&args) {
        return Reply::structured_error(e).into();
    }
    let identity = json!(["stdio", Arc::as_ptr(agent) as usize, agent.desktop]);
    if let Err(response) = approval::confirm(&args, &request, ctx, "stdio", identity, false).await {
        return response;
    }
    on_agent(agent, args, Some(ctx), None).await.into()
}

#[cfg(test)]
pub async fn local(agent: &Arc<Agent>, args: Args, context: Option<&Context>) -> Reply {
    if let Err(e) = inspect(&args) {
        return Reply::structured_error(e);
    }
    if args.get("requestConfirmation") == Some(&Value::Bool(true))
        && !approval::TEST_REVIEW
            .try_with(|f| f(&approval::review(&args).unwrap()))
            .unwrap_or(false)
    {
        return Reply::structured_error(err("CONFIRMATION_DENIED", "Test client declined"));
    }
    on_agent(agent, args, context, None).await
}

async fn on_agent(
    agent: &Arc<Agent>,
    args: Args,
    context: Option<&Context>,
    remote: Option<&Remote<'_>>,
) -> Reply {
    if args.get("requestConfirmation") == Some(&Value::Bool(true)) {
        let route = match inspect(&args) {
            Ok(r) => r,
            Err(e) => return Reply::structured_error(e),
        };
        if route.names.iter().any(|n| {
            (remote.is_none() && n.starts_with("device_"))
                || (!agent.desktop && TOOLS.iter().any(|t| t.name == n && t.access.desktop()))
        }) {
            return Reply::structured_error(err(
                "FORBIDDEN",
                "Unavailable batch tool on this agent",
            ));
        }
    }
    let session = desktop::holds::Session::default();
    run(
        args,
        remote.map_or("stdio", |r| r.device),
        context,
        Some(agent),
        |name, mut args| {
            let owner = session.owner();
            async move {
                if let Some(r) = remote {
                    if !r.permits(&name) {
                        return Reply::structured_error(err(
                            "FORBIDDEN",
                            "Step grant expired or revoked",
                        ));
                    }
                    if name == "device_status" {
                        return Reply::structured(json!({"deviceId":r.device,"online":true}));
                    }
                    if name == "device_list" {
                        return Reply::structured(json!([]));
                    }
                }
                let Some(tool) = TOOLS.iter().find(|t| t.name == name) else {
                    return Reply::structured_error(err("UNKNOWN_TOOL", "Shared-only tool"));
                };
                if let Err(e) = tool.validate_local(&args) {
                    return Reply::structured_error(json!(e));
                }
                tool.apply_alias(&mut args);
                let capture = agent.desktop && remote.is_none_or(|r| r.grant.capture);
                if !capture
                    && (matches!(tool.name, "screen_screenshot" | "window_screenshot")
                        || args.get("autoScreenshot").is_some_and(|v| v != "off"))
                {
                    return Reply::structured_error(err("FORBIDDEN", "Capture not granted"));
                }
                let permit = capture.then_some(desktop::feedback::Permit {
                    expiry: remote.map_or(u64::MAX, |r| r.grant.expiry),
                    screen: remote.is_none_or(|r| r.grant.screen),
                });
                match agent
                    .execute_granted(tool, Value::Object(args), owner, permit)
                    .await
                {
                    Ok(v) => crate::shared::success(v),
                    Err(e) => Reply::structured_error(json!(e)),
                }
            }
            .boxed()
        },
    )
    .await
}

struct Outcome {
    status: &'static str,
    data: Option<Value>,
    images: Vec<ContentBlock>,
    calls: usize,
    probes: usize,
    failure: Option<Value>,
    observation: Option<Value>,
}
impl Default for Outcome {
    fn default() -> Self {
        Self {
            status: "ok",
            data: None,
            images: vec![],
            calls: 0,
            probes: 0,
            failure: None,
            observation: None,
        }
    }
}

fn unpack(mut reply: Reply) -> Result<(Value, Vec<ContentBlock>)> {
    let mut data = reply
        .structured_content
        .take()
        .or_else(|| match reply.content.as_slice() {
            // device_list has a legacy JSON text result.
            [ContentBlock::Text(t)] => serde_json::from_str(&t.text).ok(),
            _ => None,
        })
        .ok_or_else(|| err("INVALID_RESULT", "Missing structured result"))?;
    if reply.is_error == Some(true) {
        return Err(data);
    }
    if let Some(o) = data.as_object_mut() {
        o.remove("inputSession");
    }
    let images = reply
        .content
        .into_iter()
        .filter(|c| matches!(c, ContentBlock::Image(_)))
        .collect();
    Ok((data, images))
}

async fn wait<F, Fut>(
    w: &Wait,
    outputs: &Outputs,
    subscribe: impl FnOnce(&str) -> Option<tokio::sync::watch::Receiver<bool>>,
    call: &F,
    result: &mut Outcome,
) -> Result<()>
where
    F: Fn(String, Args) -> Fut,
    Fut: Future<Output = Reply>,
{
    if w.mode == Mode::Fixed {
        sleep(Duration::from_millis(w.ms.unwrap())).await;
    }
    let Some(probe) = &w.probe else { return Ok(()) };
    let args = resolve(&probe.args, outputs)?;
    // Subscribe before the first read so completion between probe and sleep is visible.
    let mut event = if matches!(w.mode, Mode::Event | Mode::Auto)
        && probe.tool == "powershell_status"
        && w.pointer == "/state"
    {
        args.get("sessionId")
            .and_then(Value::as_str)
            .and_then(subscribe)
    } else {
        None
    };
    let mut interval = 10;
    let mut stable_since = None;
    loop {
        if result.probes >= 128 {
            return Err(err("PROBE_LIMIT", "Wait probe budget exhausted"));
        }
        result.probes += 1;
        result.calls += 1;
        let (data, _) = unpack(call(probe.tool.clone(), args.clone()).await)?;
        let value = data
            .pointer(&w.pointer)
            .ok_or_else(|| err("INVALID_PROBE", "Probe pointer is missing"))?;
        if value.to_string().len() > INPUT {
            return Err(err("RESULT_LIMIT", "Probe value too large"));
        }
        let same = result.observation.as_ref() == Some(value);
        result.observation = Some(value.clone());
        let mut delay = Duration::from_millis(interval);
        if w.equals.as_ref().is_none_or(|target| target == value) {
            if w.mode != Mode::Stable {
                return Ok(());
            }
            if !same {
                stable_since = Some(Instant::now());
            }
            let left = Duration::from_millis(w.ms.unwrap_or(150))
                .saturating_sub(stable_since.get_or_insert_with(Instant::now).elapsed());
            if left.is_zero() {
                return Ok(());
            }
            delay = delay.min(left);
        } else {
            stable_since = None
        }
        if let Some(mut rx) = event.take() {
            if !*rx.borrow_and_update() {
                let _ = rx.changed().await;
                continue;
            }
            // A terminal session never changes state again.
            if value == "running" {
                continue;
            }
            return Err(err("CONDITION_UNMET", "Session ended in a different state"));
        }
        sleep(delay).await;
        interval = (interval * 2).min(500);
    }
}
async fn cancelled(context: Option<&Context>) {
    match context {
        Some(c) => c.ct.cancelled().await,
        None => std::future::pending().await,
    }
}
fn cancelled_error() -> Value {
    err("COMMAND_CANCELLED", "Batch cancelled")
}
fn timeout_error() -> Value {
    err("BATCH_TIMEOUT", "Batch deadline exceeded")
}

async fn execute<F, Fut>(
    s: &Step,
    last: bool,
    outputs: &Outputs,
    deadline: Instant,
    context: Option<&Context>,
    agent: Option<&Agent>,
    call: &F,
) -> Outcome
where
    F: Fn(String, Args) -> Fut,
    Fut: Future<Output = Reply>,
{
    let mut out = Outcome::default();
    let end = deadline.min(Instant::now() + Duration::from_millis(s.timeout_ms));
    let task = async {
        if let Some(c) = &s.when
            && (lookup(outputs, &c.r#ref)? == &c.equals) == c.not
        {
            out.status = "skipped";
            return Ok(());
        }
        let mut args = resolve(&s.args, outputs)?;
        let feedback = TOOLS
            .iter()
            .any(|t| t.name == s.tool && desktop::feedback::supported(t.command));
        if !last && feedback {
            args.entry("autoScreenshot").or_insert(json!("off"));
        }
        let expect_image = matches!(s.tool.as_str(), "window_screenshot" | "screen_screenshot")
            || (feedback && args.get("autoScreenshot").is_none_or(|v| v != "off"));
        if Instant::now() >= end {
            return Err(if end == deadline {
                timeout_error()
            } else {
                err("STEP_TIMEOUT", "Step deadline exceeded")
            });
        }
        // A failed wait must never replay the action.
        out.calls += 1;
        let (data, images) = unpack(call(s.tool.clone(), args).await)?;
        if expect_image {
            out.images = images;
        }
        out.data = Some(data);
        wait(&s.wait, outputs, |id| agent?.completion(id), call, &mut out).await
    };
    let result = tokio::select! {biased;
        _=cancelled(context)=>Err(cancelled_error()),
        _=tokio::time::sleep_until(end)=>Err(if end==deadline{timeout_error()}else{err("STEP_TIMEOUT","Step deadline exceeded")}),
        r=task=>r
    };
    if let Err(e) = result {
        out.status = "failed";
        out.failure = Some(e);
    }
    out
}

pub async fn run<F, Fut>(
    args: Args,
    device: &str,
    context: Option<&Context>,
    agent: Option<&Agent>,
    call: F,
) -> Reply
where
    F: Fn(String, Args) -> Fut,
    Fut: Future<Output = Reply>,
{
    let start = Instant::now();
    let Ok(_slot) = SLOTS.try_acquire() else {
        return Reply::structured_error(err("COMMAND_CAPACITY_EXCEEDED", "Batch capacity reached"));
    };
    let plan = match parse_plan(&args) {
        Ok(plan) => plan,
        Err(e) => return Reply::structured_error(e),
    };
    let deadline = start + Duration::from_millis(plan.timeout_ms);
    let _guard = if plan.request_confirmation || plan.steps.iter().any(|s| input(&s.tool)) {
        tokio::select! {biased;
            _=cancelled(context)=>return Reply::structured_error(cancelled_error()),
            _=tokio::time::sleep_until(deadline)=>return Reply::structured_error(timeout_error()),
            lock=lane(if agent.is_some() && device!="stdio" {"windows-agent"} else {device})=>Some(lock)
        }
    } else {
        None
    };
    // Keep the capability out of outputs and $ref. On cancellation the
    // normal absolute session timer still runs guarded cleanup.
    let tag = if plan.ui_session {
        let begin = json!({"timeoutMs":plan.timeout_ms+5000,"maxSteps":plan.steps.len()});
        let reply = tokio::select! {biased;
            _=cancelled(context)=>return Reply::structured_error(cancelled_error()),
            _=tokio::time::sleep_until(deadline)=>return Reply::structured_error(timeout_error()),
            r=call("session_begin".into(),begin.as_object().unwrap().clone())=>r
        };
        match unpack(reply) {
            Ok((v, _)) if v["uiSession"].is_string() => Some(v["uiSession"].clone()),
            Ok(_) => return Reply::structured_error(err("INVALID_RESULT", "Missing UI session")),
            Err(mut e) => {
                if e.is_object() {
                    e["started"] = json!(false);
                    if e["code"] == "UI_SESSION_BUSY" {
                        e["retryAfterMs"] = json!(500);
                    }
                }
                return Reply::structured_error(e);
            }
        }
    } else {
        None
    };
    let dispatch = |name: String, mut args: Args| {
        if let Some(id) = &tag
            && desktop::sessions::tracked(&name)
        {
            args.insert("uiSession".into(), id.clone());
        }
        call(name, args)
    };
    let mut outputs = Outputs::new();
    let mut rows = Vec::new();
    let mut images = Vec::new();
    let mut remaining = OUTPUT;
    let mut calls = 0;
    let mut failed = false;
    while rows.len() < plan.steps.len() && !failed {
        let rest = &plan.steps[rows.len()..];
        let n = rest.iter().take_while(|s| s.parallel).count().max(1);
        let group = &rest[..n];
        let outcomes = join_all(group.iter().map(|s| {
            execute(
                s,
                tag.is_none() && n == rest.len(),
                &outputs,
                deadline,
                context,
                agent,
                &dispatch,
            )
        }))
        .await;
        for (step, mut o) in group.iter().zip(outcomes) {
            calls += o.calls;
            let bytes = serde_json::to_vec(&(&o.data, &o.observation, &o.failure, &o.images))
                .unwrap()
                .len();
            if bytes > remaining {
                o.status = "failed";
                o.failure = Some(err(
                    "RESULT_LIMIT",
                    "Response budget exhausted after dispatch",
                ));
                o.data = None;
                o.observation = None;
                o.images.clear()
            } else {
                remaining -= bytes
            }
            let mut row = json!({"id":step.id,"status":o.status,"calls":o.calls,"probes":o.probes});
            if let Some(e) = o.failure {
                row["error"] = e;
                failed = true;
            }
            if let Some(v) = o.observation {
                row["observed"] = v;
            }
            if let Some(v) = o.data {
                outputs.insert(step.id.clone(), v);
            }
            if !o.images.is_empty() {
                row["imageIndex"] = json!(images.len());
                images.extend(o.images);
            }
            rows.push(row);
        }
        let _ = PROGRESS.try_with(|(id, tx)| tx.try_send((id.clone(), rows.len())));
        if let Some(c) = context
            && let Some(token) = c.meta.get_progress_token()
        {
            let progress = ProgressNotificationParam::new(token, rows.len() as f64)
                .with_total(plan.steps.len() as f64);
            let _ = timeout_at(
                deadline.min(Instant::now() + Duration::from_millis(50)),
                c.peer.notify_progress(progress),
            )
            .await;
        }
    }
    for (s, row) in plan.steps.iter().zip(&mut rows) {
        if let Some(data) = outputs.remove(&s.id) {
            row["data"] = data
        }
    }
    let restore = if let Some(id) = tag {
        calls += 2;
        let end = json!({"uiSession":id,"restore":"full"});
        let report =
            match unpack(call("session_end".into(), end.as_object().unwrap().clone()).await) {
                Ok((v, _)) => v,
                Err(e) => json!({"snapshotMatched":false,"error":e}),
            };
        failed |= report["snapshotMatched"] != true;
        Some(report)
    } else {
        None
    };
    let mut data = json!({"steps":rows,"ok":!failed,"calls":calls,"images":images.len(),"elapsedMs":start.elapsed().as_millis()});
    if let Some(report) = restore {
        if failed {
            data["recovery"] = json!(
                "Check failed step and restore drift. Wait for idle, re-read focus, cursor and menus before a new plan. Never replay completed input."
            );
        }
        data["restore"] = report;
    }
    let mut reply = if failed {
        Reply::structured_error(data)
    } else {
        Reply::structured(data)
    };
    reply.content.extend(images);
    reply
}
#[cfg(test)]
#[path = "execution_tests.rs"]
pub(crate) mod tests;
