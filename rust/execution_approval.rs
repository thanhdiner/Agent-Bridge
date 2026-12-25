//! Client-mediated approval. Never take a decision from tool arguments.
use super::*;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, ElicitRequestParams, InputRequest,
    InputRequiredResult, ProtocolVersion,
};
use uuid::Uuid;

pub(super) fn required(name: &str) -> bool {
    matches!(
        name,
        "powershell_exec"
            | "powershell_exec_visible"
            | "powershell_start"
            | "clipboard_read"
            | "clipboard_write"
            | "fs_delete"
            | "fs_copy"
            | "fs_move"
            | "fs_rmdir"
    )
}

pub(super) fn preflight(name: &str, args: &Args) -> Result<()> {
    // Avoid mixing account-wide metadata into an agent review.
    if name == "device_list" {
        return Err(invalid("List devices before requesting batch confirmation"));
    }
    if name == "device_status" {
        return Ok(());
    }
    let tool = TOOLS
        .iter()
        .find(|t| t.name == name)
        .ok_or_else(|| invalid("Unknown batch tool"))?;
    if has_ref(&Value::Object(args.clone())) {
        if required(name) || !tool.access.read_only() {
            return Err(invalid("Confirmed actions require literal arguments"));
        }
        // Read-only refs are validated again after resolution.
        let schema = tool.schema();
        if args.keys().any(|k| schema["properties"].get(k).is_none())
            || schema["required"]
                .as_array()
                .is_some_and(|a| a.iter().any(|k| !args.contains_key(k.as_str().unwrap())))
        {
            return Err(invalid("Invalid read arguments"));
        }
    } else {
        tool.validate_local(args).map_err(|e| json!(e))?;
    }
    Ok(())
}

pub(super) fn review(args: &Args) -> Result<String> {
    let mut text = format!(
        "Thời hạn cả lô: {} ms.\r\n",
        args.get("timeoutMs")
            .and_then(Value::as_u64)
            .unwrap_or_else(batch_ms)
    );
    if args.get("uiSession")==Some(&Value::Bool(true)) {
        text.push_str("Managed UI session: begin + guarded full restore.\r\n");
    }
    for (i, step) in args["steps"].as_array().unwrap().iter().enumerate() {
        // JSON escapes control characters. Escape bidi and invisible format controls too.
        let row = step.to_string();
        text.push_str(&format!("{}. ", i + 1));
        for c in row.chars() {
            if matches!(c,'\u{061c}'|'\u{200b}'..='\u{200f}'|'\u{2028}'..='\u{202e}'|'\u{2060}'..='\u{206f}'|'\u{feff}')
            {
                text.extend(c.escape_unicode());
            } else {
                text.push(c);
            }
        }
        text.push_str("\r\n");
    }
    if text.encode_utf16().count() > 2400 {
        return Err(invalid(
            "Review exceeds 2400 UTF-16 units. Split the batch; no steps were run.",
        ));
    }
    Ok(text)
}

struct Pending {
    binding: String,
    expires: Instant,
}
static PENDING: LazyLock<Mutex<HashMap<String, Pending>>> = LazyLock::new(Default::default);
const TTL: Duration = Duration::from_secs(120);

pub(crate) fn digest(args: &Args) -> String {
    crate::tools::sha256(&serde_json::to_vec(args).unwrap())
}
fn unsupported() -> CallToolResponse {
    Reply::structured_error(err("CONFIRMATION_UNSUPPORTED","Use a client supporting MCP form elicitation (Shared: input_required), or review and confirm separate single calls. No steps ran.")).into()
}
fn denied() -> CallToolResponse {
    Reply::structured_error(err(
        "CONFIRMATION_DENIED",
        "Declined, missing, expired, changed or already used review. No steps ran.",
    ))
    .into()
}
fn accepted(value: &Value) -> bool {
    value["action"] == "accept" && value["content"] == json!({"approve":true})
}
fn form(message: &str) -> Value {
    json!({"mode":"form","message":message,"requestedSchema":{"type":"object","required":["approve"],
        "properties":{"approve":{"type":"boolean","title":"Duyệt toàn bộ lô này","default":false}}}})
}

// Only a trusted MCP host can return protocol-level inputResponses. Store no scripts or tokens.
fn roundtrip(
    binding: String,
    message: &str,
    request: &CallToolRequestParams,
) -> std::result::Result<(), CallToolResponse> {
    let mut cache = PENDING.lock().unwrap();
    let now = Instant::now();
    cache.retain(|_, p| p.expires > now);
    if let Some(state) = &request.request_state {
        if !cache.get(state).is_some_and(|p| p.binding == binding) {
            return Err(denied());
        }
        cache.remove(state);
        return if request
            .input_responses
            .as_ref()
            .is_some_and(|r| r.len() == 1 && r.get("batch").is_some_and(accepted))
        {
            Ok(())
        } else {
            Err(denied())
        };
    }
    if request.input_responses.is_some() {
        return Err(denied());
    }
    if cache.len() >= 256 {
        return Err(
            Reply::structured_error(err("CONFIRMATION_BUSY", "Too many pending reviews")).into(),
        );
    }
    let state = Uuid::new_v4().to_string();
    let input: InputRequest =
        serde_json::from_value(json!({"method":"elicitation/create","params":form(message)}))
            .map_err(|_| unsupported())?;
    cache.insert(
        state.clone(),
        Pending {
            binding,
            expires: now + TTL,
        },
    );
    Err(InputRequiredResult::new(Some([("batch".into(), input)].into()), Some(state)).into())
}

pub(crate) async fn confirm(
    args: &Args,
    request: &CallToolRequestParams,
    ctx: &Context,
    device: &str,
    identity: Value,
    shared: bool,
) -> std::result::Result<(), CallToolResponse> {
    if args.get("requestConfirmation") != Some(&Value::Bool(true)) {
        return if request.input_responses.is_none() && request.request_state.is_none() {
            Ok(())
        } else {
            Err(denied())
        };
    }
    let summary = review(args).map_err(|v| CallToolResponse::from(Reply::structured_error(v)))?;
    let message = format!(
        "Thiết bị {device}. Duyệt một lần cho tất cả bước và nhánh sau? Dữ liệu do client cung cấp. Không tự hoàn tác.\n{summary}"
    );
    let modern = if shared {
        ctx.extensions
            .get::<axum::http::request::Parts>()
            .and_then(|p| p.headers.get("mcp-protocol-version"))
            .is_some_and(|v| v == "2026-07-28")
    } else {
        ctx.peer
            .peer_info()
            .is_some_and(|p| p.protocol_version >= ProtocolVersion::V_2026_07_28)
    };
    if modern || ctx.meta.protocol_version() == Some(ProtocolVersion::V_2026_07_28) {
        if !ctx
            .meta
            .client_capabilities()
            .and_then(|c| c.elicitation)
            .is_some_and(|e| e.form.is_some() || e.url.is_none())
        {
            return Err(unsupported());
        }
        let binding =
            crate::tools::sha256(&serde_json::to_vec(&(identity, device, digest(args))).unwrap());
        return roundtrip(binding, &message, request);
    }
    if shared
        || request.input_responses.is_some()
        || request.request_state.is_some()
        || !ctx.peer.peer_info().is_some_and(|p| {
            p.capabilities
                .elicitation
                .as_ref()
                .is_some_and(|e| e.form.is_some() || e.url.is_none())
        })
    {
        return Err(unsupported());
    }
    let params: ElicitRequestParams =
        serde_json::from_value(form(&message)).map_err(|_| unsupported())?;
    let response = tokio::select! {biased;
        _=ctx.ct.cancelled()=>return Err(denied()),
        r=tokio::time::timeout(TTL,ctx.peer.create_elicitation(params))=>r
    };
    match response {
        Ok(Ok(r)) if accepted(&json!(r)) => Ok(()),
        _ => Err(denied()),
    }
}

#[cfg(test)]
tokio::task_local! {
    pub(super) static TEST_REVIEW: Box<dyn Fn(&str)->bool+Send+Sync>;
}
