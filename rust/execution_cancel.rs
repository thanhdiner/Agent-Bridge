//! rmcp stateless HTTP acknowledges notifications without routing them to
//! previous POSTs. Only bind live execute requests under the same bearer.
use super::*;
use rmcp::model::RequestId;
use std::{collections::HashMap, sync::LazyLock};

type Key = (usize, String, RequestId);
type Cancel = Arc<dyn Fn() + Send + Sync>;
static LIVE: LazyLock<Mutex<HashMap<Key, Cancel>>> = LazyLock::new(Default::default);

pub(super) struct Registration(Key);
impl Drop for Registration {
    fn drop(&mut self) {
        LIVE.lock().unwrap().remove(&self.0);
    }
}

pub(super) fn register(
    gateway: &Arc<Gateway>,
    claims: &Claims,
    context: &RequestContext<RoleServer>,
) -> Option<Registration> {
    let mut live = LIVE.lock().unwrap();
    let key = (
        Arc::as_ptr(gateway) as usize,
        claims.capture_session.clone(),
        context.id.clone(),
    );
    if key.1.is_empty() || live.len() >= 64 || live.contains_key(&key) {
        return None;
    }
    let ct = context.ct.clone();
    live.insert(key.clone(), Arc::new(move || ct.cancel()));
    Some(Registration(key))
}

pub(super) async fn forward(gateway: &Arc<Gateway>, request: Request, next: Next) -> Response {
    // Called only after bearer verification. Retain rmcp origin, host,
    // protocol and body checks. Never let an old notification cancel a
    // different request that later reuses the same JSON-RPC ID.
    if request.method() != axum::http::Method::POST || LIVE.lock().unwrap().is_empty() {
        return next.run(request).await;
    }
    let (parts, body) = request.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, 1024 * 1024).await else {
        return StatusCode::PAYLOAD_TOO_LARGE.into_response();
    };
    let cancel = (|| {
        let claims = parts.extensions.get::<Claims>()?;
        let msg = serde_json::from_slice::<Value>(&bytes).ok()?;
        if msg["jsonrpc"] != "2.0"
            || msg.get("id").is_some()
            || msg["method"] != "notifications/cancelled"
        {
            return None;
        }
        let id = serde_json::from_value::<RequestId>(msg["params"]["requestId"].clone()).ok()?;
        let key = (
            Arc::as_ptr(gateway) as usize,
            claims.capture_session.clone(),
            id,
        );
        LIVE.lock().unwrap().get(&key).cloned()
    })();
    let response = next.run(Request::from_parts(parts, bytes.into())).await;
    if response.status() == StatusCode::ACCEPTED
        && let Some(cancel) = cancel
    {
        cancel()
    }
    response
}
