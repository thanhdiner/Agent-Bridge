//! Opt-in discovery and bounded in-memory measurements for MCP calls.
use rmcp::{
    ErrorData,
    model::{CallToolResponse, CallToolResult, RequestMetaObject, Tool, ToolAnnotations},
};
use serde_json::{Value, json};
use std::{
    io::Write,
    sync::{Mutex, OnceLock},
    time::Instant,
};

const MAX: usize = 16 * 1024 * 1024;
pub fn options(meta: &RequestMetaObject) -> &Value {
    meta.get("agentbridge").unwrap_or(&Value::Null)
}
pub fn select(opts: &Value, name: &str) -> bool {
    opts["only"].as_str().is_none_or(|s| s == name)
}
pub fn brief(opts: &Value) -> bool {
    opts["catalog"] == "brief"
}
pub fn catalog(tools: &mut Vec<Tool>, opts: &Value) {
    if opts["only"] == "agent_stats"
        || (!tools.is_empty() && (brief(opts) || opts["extras"] == true))
    {
        tools.push(Tool::new("agent_stats","Per-session RAM counters or one-line progress.",json!({"type":"object","properties":{"summary":{"type":"boolean"}},"additionalProperties":false}).as_object().unwrap().clone()).with_annotations(ToolAnnotations::new().read_only(true).destructive(false).open_world(false)));
    }
    tools.retain(|t| select(opts, t.name.as_ref()));
    if brief(opts) {
        for t in tools.iter_mut() {
            let desc = t.description.as_deref().unwrap_or_default();
            let short = desc.split_once(". ").map_or(desc, |(first, _)| first);
            let mut minimal = Tool::new(
                t.name.clone(),
                short.to_string(),
                json!({"type":"object"}).as_object().unwrap().clone(),
            );
            minimal.annotations = t.annotations.take();
            *t = minimal;
        }
    }
}

#[derive(Default)]
struct Counter {
    owner: u64,
    name: String,
    count: u64,
    bytes: u64,
    us: u64,
    last: u64,
    failed: u64,
}
fn counters() -> std::sync::MutexGuard<'static, Vec<Counter>> {
    static STORE: OnceLock<Mutex<Vec<Counter>>> = OnceLock::new();
    STORE
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}
pub fn owner(session: &str) -> u64 {
    use std::hash::{BuildHasher, RandomState};
    static STATE: OnceLock<RandomState> = OnceLock::new();
    STATE.get_or_init(RandomState::new).hash_one(session)
}
static ACTIVE: Mutex<Vec<u64>> = Mutex::new(Vec::new());
pub struct Activity(Option<u64>);
impl Activity {
    pub fn start(owner: u64, name: &str) -> Self {
        let mut live = ACTIVE.lock().unwrap();
        if name == "agent_stats" || live.len() >= 96 {
            return Self(None);
        }
        live.push(owner);
        Self(Some(owner))
    }
}
impl Drop for Activity {
    fn drop(&mut self) {
        if let Some(key) = self.0 {
            let mut live = ACTIVE.lock().unwrap();
            if let Some(i) = live.iter().position(|k| *k == key) {
                live.swap_remove(i);
            }
        }
    }
}
pub fn report(owner: u64, one: bool) -> CallToolResponse {
    let active = ACTIVE
        .lock()
        .unwrap()
        .iter()
        .filter(|k| **k == owner)
        .count();
    let list = counters();
    let rows = list.iter().filter(|r| r.owner == owner);
    if one {
        let last = rows.clone().max_by_key(|r| r.last);
        let total: u64 = rows.clone().map(|r| r.count).sum();
        let failed: u64 = rows.map(|r| r.failed).sum();
        return CallToolResult::structured(json!({"summary":format!("{active} running, {total} calls, {failed} errors, last={}",last.map_or("-",|x|x.name.as_str()))})).into();
    }
    let tools=rows.map(|r|json!({"tool":r.name,"calls":r.count,"errors":r.failed,"bytes":r.bytes,"meanBytes":r.bytes/r.count,"us":r.us,"meanUs":r.us/r.count})).collect::<Vec<_>>();
    CallToolResult::structured(json!({"tools":tools,"capacity":96,"running":active})).into()
}
struct Size {
    bytes: usize,
    max: usize,
}
impl Write for Size {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.bytes += b.len();
        if self.bytes > self.max {
            return Err(std::io::ErrorKind::FileTooLarge.into());
        }
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
pub fn limit(opts: &Value) -> Result<usize, ErrorData> {
    match opts.get("maxResponseBytes") {
        None => Ok(MAX),
        Some(v) => v
            .as_u64()
            .filter(|n| (1024..=MAX as u64).contains(n))
            .map(|n| n as usize)
            .ok_or_else(|| {
                ErrorData::invalid_params("maxResponseBytes must be 1024..16777216", None)
            }),
    }
}

pub fn finish(
    owner: u64,
    name: &str,
    start: Instant,
    max: usize,
    mut response: CallToolResponse,
) -> CallToolResponse {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(1);
    let mut size = Size { bytes: 0, max };
    let encoded = match &response {
        CallToolResponse::Complete(x) => serde_json::to_writer(&mut size, x),
        CallToolResponse::InputRequired(x) => serde_json::to_writer(&mut size, x),
        CallToolResponse::Task(x) => serde_json::to_writer(&mut size, x),
        _ => return response,
    };
    if encoded.is_err() {
        response=CallToolResult::structured_error(json!({"code":"RESPONSE_LIMIT","maxBytes":max,"message":"Result suppressed. Action may have run; do not repeat a write. For reads use compact, smaller maxResults/maxEntries/limit with offset, fs_read_range or a screenshot crop."})).into();
        if let CallToolResponse::Complete(x) = &response {
            size.bytes = serde_json::to_vec(x).unwrap_or_default().len();
        }
    }
    let elapsed = start.elapsed().as_micros() as u64;
    if name != "agent_stats"
        && name.len() <= 96
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    {
        let mut list = counters();
        let i = list
            .iter()
            .position(|r| r.owner == owner && r.name == name)
            .unwrap_or_else(|| {
                let r = Counter {
                    owner,
                    name: name.to_owned(),
                    ..Default::default()
                };
                if list.len() < 96 {
                    list.push(r);
                    list.len() - 1
                } else {
                    let i = list
                        .iter()
                        .enumerate()
                        .min_by_key(|(_, r)| r.last)
                        .unwrap()
                        .0;
                    list[i] = r;
                    i
                }
            });
        let r = &mut list[i];
        r.count += 1;
        r.bytes += size.bytes as u64;
        r.us += elapsed;
        r.last = SEQ.fetch_add(1, Ordering::Relaxed);
        if matches!(&response,CallToolResponse::Complete(v) if v.is_error==Some(true)) {
            r.failed += 1;
        }
    }
    response
}

#[test]
fn efficiency_limits_and_scope() {
    let response = CallToolResult::structured(json!({"data":"a".repeat(8000)})).into();
    let CallToolResponse::Complete(r) = finish(55, "example", Instant::now(), 1024, response)
    else {
        panic!()
    };
    assert_eq!(r.structured_content.unwrap()["code"], "RESPONSE_LIMIT");
    let CallToolResponse::Complete(r) = report(55, false) else {
        panic!()
    };
    assert_eq!(r.structured_content.unwrap()["tools"][0]["calls"], 1);
    let CallToolResponse::Complete(r) = report(56, false) else {
        panic!()
    };
    assert_eq!(r.structured_content.unwrap()["tools"], json!([]));
}

#[test]
fn efficiency_catalog_bench() {
    for opts in [
        json!({}),
        json!({"catalog":"brief"}),
        json!({"only":"ui_tree"}),
    ] {
        let mut runs = vec![];
        for _ in 0..11 {
            let start = Instant::now();
            let mut list = crate::tools::TOOLS
                .iter()
                .filter(|t| select(&opts, t.name))
                .map(|t| {
                    Tool::new(
                        t.name,
                        t.description,
                        if brief(&opts) {
                            serde_json::Map::new()
                        } else {
                            t.schema()
                        },
                    )
                })
                .collect::<Vec<_>>();
            catalog(&mut list, &opts);
            let b = serde_json::to_vec(&list).unwrap();
            runs.push((start.elapsed().as_micros(), b.len()));
        }
        runs.sort();
        eprintln!("native discovery {opts} p50={:?} (us,bytes)", runs[5]);
    }
}

#[test]
fn efficiency_summary_measurement() {
    let start = Instant::now();
    for t in crate::tools::TOOLS.iter().take(24) {
        let value = CallToolResult::structured(json!({"count":2,"ok":true})).into();
        let _ = finish(717, t.name, start, 1024, value);
    }
    let activity = Activity::start(717, "wait_for");
    for summary in [false, true] {
        let mut samples = vec![];
        for _ in 0..11 {
            let t = Instant::now();
            let CallToolResponse::Complete(r) = report(717, summary) else {
                panic!()
            };
            let bytes = serde_json::to_vec(&r).unwrap();
            samples.push((t.elapsed().as_micros(), bytes.len()));
            if summary {
                assert!(
                    r.structured_content.unwrap()["summary"]
                        .as_str()
                        .unwrap()
                        .contains("1 running")
                );
            }
        }
        samples.sort();
        eprintln!("stats summary={summary} (us,bytes) {:?}", samples[5]);
    }
    drop(activity);
}
