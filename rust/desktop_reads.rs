//! Desktop metadata snapshots, only requested by clients accepting stale reads.
use super::*;
use std::{
    sync::{Arc, Mutex},
    time::Instant,
};
struct Entry {
    key: String,
    owner: holds::Owner,
    at: Instant,
    expires: Instant,
    value: Value,
}
#[derive(Default)]
pub(crate) struct Cache(Arc<Mutex<Vec<Entry>>>);
impl Cache {
    pub fn clear(&self) {
        self.0.lock().unwrap().clear();
    }
    pub fn read(&self, command: &str, mut args: Value, owner: &holds::Owner) -> ToolResult {
        let run = |v| {
            if command == "UiTreeCommand" {
                uia::execute(command, v)
            } else {
                execute(command, v)
            }
        };
        let Some(ms) = args.get("cacheMs") else {
            return run(args);
        };
        let ms = ms
            .as_u64()
            .filter(|v| *v <= 3000)
            .ok_or_else(|| ToolError::invalid("cacheMs must be 0..3000"))?;
        if ms == 0 {
            return run(args);
        }
        let refresh = args["refresh"] == true;
        for k in [
            "cacheMs",
            "refresh",
            "commandId",
            "inputOwner",
            "inputExpiry",
        ] {
            args.as_object_mut().unwrap().remove(k);
        }
        let identity = if command == "UiTreeCommand" {
            let hwnd = handle(
                args["windowHandle"]
                    .as_str()
                    .ok_or_else(|| ToolError::invalid("Missing HWND"))?,
            )?;
            guard_pid(
                hwnd,
                args["expectedProcessId"]
                    .as_u64()
                    .and_then(|n| n.try_into().ok()),
            )?;
            Some(window_identity(hwnd)?)
        } else {
            None
        };
        let key = sha256(json!([command, args, identity]).to_string().as_bytes());
        let ttl = Duration::from_millis(ms);
        {
            let mut items = self.0.lock().unwrap();
            items.retain(|e| e.expires > Instant::now() && e.owner.live());
            if !refresh
                && let Some(hit) = items
                    .iter()
                    .find(|e| e.owner.same(owner) && e.key == key && e.at.elapsed() < ttl)
            {
                let mut data = hit.value.clone();
                data["cacheAgeMs"] = json!(hit.at.elapsed().as_millis());
                data["cacheHit"] = json!(true);
                return Ok(data);
            }
        }
        let mut value = run(args)?;
        if owner.live() && serde_json::to_vec(&value).is_ok_and(|b| b.len() <= 128 * 1024) {
            let mut items = self.0.lock().unwrap();
            items.retain(|e| !(e.owner.same(owner) && e.key == key));
            if items.len() >= 4 {
                items.remove(0);
            }
            let at = Instant::now();
            items.push(Entry {
                key,
                owner: owner.clone(),
                at,
                expires: at + ttl,
                value: value.clone(),
            });
            let weak = Arc::downgrade(&self.0);
            tokio::spawn(async move {
                tokio::time::sleep(ttl).await;
                if let Some(entries) = weak.upgrade() {
                    entries
                        .lock()
                        .unwrap()
                        .retain(|e| e.expires > Instant::now());
                }
            });
        }
        value["cacheHit"] = json!(false);
        value["cacheAgeMs"] = json!(0);
        Ok(value)
    }
}
