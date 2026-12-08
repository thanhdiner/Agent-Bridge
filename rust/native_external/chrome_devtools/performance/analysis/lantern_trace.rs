// Trace-derived inputs used by the pinned DevTools Lantern NetworkAnalyzer
// and optimistic FirstContentfulPaint graph (chrome-devtools-mcp 1.14.0).
use std::collections::{HashMap, HashSet};

use serde_json::Value;
use url::Url;

use super::{Bounds, Event, Network};
use crate::native_external::chrome_devtools::performance::lantern_replay::{
    Input, Node, Options, Request, Work,
};

const SUMMARY: &str = "__SUMMARY__";

pub(super) fn keeps(event: &Event) -> bool {
    is_task(event)
        || matches!(
            event.name.as_str(),
            "thread_name"
                | "TracingSessionIdForWorker"
                | "ResourceWillSendRequest"
                | "ResourceMarkAsCached"
                | "firstContentfulPaint"
                | "Paint"
                | "ParseHTML"
                | "TimerInstall"
                | "TimerFire"
                | "InvalidateLayout"
                | "ScheduleStyleRecalculation"
                | "EvaluateScript"
                | "v8.evaluateModule"
                | "ModuleEvaluated"
                | "XHRReadyStateChange"
                | "FunctionCall"
                | "v8.compile"
                | "v8.compileModule"
                | "ParseAuthorStyleSheet"
        )
}

fn is_task(event: &Event) -> bool {
    matches!(
        event.name.as_str(),
        "RunTask"
            | "ThreadControllerImpl::RunTask"
            | "ThreadControllerImpl::DoWork"
            | "TaskQueueManager::ProcessTaskFromWorkQueue"
    ) && event.dur > 0.0
}

struct Resource<'a> {
    id: &'a str,
    sent: &'a Event,
    url: String,
    start: f64,
    network_start: f64,
    headers_end: f64,
    end: f64,
    size: f64,
    decoded_size: f64,
    timing: Option<&'a Value>,
    origin: String,
    host: String,
    scheme: String,
    protocol: &'a str,
    priority: &'a str,
    kind: &'a str,
    blocking: Option<&'a str>,
    disk: bool,
    memory: bool,
    connection: Option<u64>,
    reused: bool,
    finished: bool,
    failed: bool,
    status: u64,
    worker: bool,
}

impl<'a> Resource<'a> {
    fn read(id: &'a str, trace: &Network<'a>, workers: &HashSet<u64>) -> Option<Self> {
        let sent = *trace.sends.last()?;
        let initial = *trace.sends.first()?;
        let start = trace.will_send.first().unwrap_or(&initial).ts;
        let final_start = trace.will_send.last().unwrap_or(&sent).ts;
        let mut url = Url::parse(sent.data()["url"].as_str()?).ok()?;
        if !matches!(
            url.scheme(),
            "http" | "https" | "blob" | "file" | "filesystem"
        ) {
            return None;
        }
        url.set_fragment(None);
        let response = trace.response.map(Event::data).unwrap_or(&Value::Null);
        let finish = trace.finish.map(Event::data).unwrap_or(&Value::Null);
        let memory = trace.memory_cached;
        let timing = (!memory && response["timing"].is_object()).then_some(&response["timing"]);
        let network_start = timing
            .and_then(|timing| timing["requestTime"].as_f64())
            .map_or(start / 1000.0, |time| time * 1000.0);
        let headers_end = timing.map_or(start / 1000.0, |timing| {
            network_start + timing["receiveHeadersEnd"].as_f64().unwrap_or(-1.0)
        });
        let end = finish["finishTime"]
            .as_f64()
            .filter(|time| *time > 0.0)
            .map_or_else(
                || trace.finish.map_or(final_start, |end| end.ts) / 1000.0,
                |time| time * 1000.0,
            );
        let size = finish["encodedDataLength"].as_f64().unwrap_or_default();
        let kind = match sent.data()["initiator"]["fetchType"].as_str() {
            Some("xmlhttprequest") => "XHR",
            Some("fetch") => "Fetch",
            _ => sent.data()["resourceType"].as_str().unwrap_or("Other"),
        };
        let blocking = trace
            .blocking
            .and_then(|event| event.data()["renderBlocking"].as_str())
            .or_else(|| sent.data()["renderBlocking"].as_str());
        Some(Self {
            id,
            sent,
            url: url.to_string(),
            start,
            network_start,
            headers_end,
            end,
            size,
            decoded_size: finish["decodedBodyLength"].as_f64().unwrap_or_default(),
            timing,
            origin: url.origin().ascii_serialization(),
            host: url.host_str().unwrap_or_default().to_owned(),
            scheme: url.scheme().to_owned(),
            protocol: response["protocol"].as_str().unwrap_or("unknown"),
            priority: trace
                .priority
                .and_then(|event| event.data()["priority"].as_str())
                .or_else(|| sent.data()["priority"].as_str())
                .unwrap_or_default(),
            kind,
            blocking,
            disk: size == 0.0
                && response["fromCache"] == true
                && response["fromServiceWorker"] != true,
            memory,
            connection: response["connectionId"].as_u64(),
            reused: response["connectionReused"] == true,
            finished: trace.finish.is_some(),
            failed: finish["didFail"] == true,
            status: response["statusCode"].as_u64().unwrap_or_default(),
            worker: workers.contains(&sent.tid),
        })
    }

    fn initiators(&self) -> Vec<&str> {
        let data = self.sent.data();
        if let Some(url) = data["initiator"]["url"]
            .as_str()
            .filter(|url| !url.is_empty())
        {
            return vec![url];
        }
        if data["initiator"]["type"] != "script" {
            return Vec::new();
        }
        let mut urls = stack_urls(&data["stackTrace"]).collect::<Vec<_>>();
        if urls.is_empty() {
            let mut stack = &data["initiator"]["stack"];
            while stack.is_object() {
                urls.extend(stack_urls(&stack["callFrames"]));
                stack = &stack["parent"];
            }
        }
        urls
    }

    fn blocking_priority(&self) -> bool {
        match self.blocking {
            Some("non_blocking" | "dynamically_injected_non_blocking" | "potentially_blocking") => {
                false
            }
            Some("blocking") => true,
            _ => {
                self.priority == "VeryHigh"
                    || self.priority == "High" && matches!(self.kind, "Script" | "Document")
            }
        }
    }

    fn node(&self) -> Node {
        Node {
            id: self.id.into(),
            start_micros: self.start,
            dependencies: Vec::new(),
            dependents: Vec::new(),
            evaluated_urls: Vec::new(),
            work: Work::Request(Box::new(Request {
                origin: self.origin.clone(),
                host: self.host.clone(),
                scheme: self.scheme.clone(),
                protocol: self.protocol.into(),
                priority: self.priority.into(),
                transfer_size: self.size,
                resource_size: self.decoded_size,
                network_start: self.network_start,
                network_end: self.end,
                from_disk: self.disk,
                non_network: matches!(self.scheme.as_str(), "blob" | "file" | "filesystem"),
                raw_id: self.id.into(),
                redirects: Vec::new(),
                redirect_destination: false,
            })),
        }
    }
}

fn stack_urls(value: &Value) -> impl Iterator<Item = &str> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|frame| frame["url"].as_str().filter(|url| !url.is_empty()))
}

fn observations(resources: &[Resource<'_>]) -> Option<Options> {
    let mut origins: HashMap<&str, Vec<&Resource<'_>>> = HashMap::new();
    let mut connections = HashMap::new();
    let mut transfer = 0.0;
    let mut downloads = Vec::new();
    for request in resources {
        origins.entry(&request.origin).or_default().push(request);
        *connections
            .entry(request.connection.unwrap_or_default())
            .or_insert(false) |= !request.reused;
        if request.finished
            && !request.failed
            && !request.disk
            && !request.memory
            && request.status <= 300
            && request.size > 0.0
        {
            transfer += request.size;
            downloads.push((request.headers_end / 1000.0, true));
            downloads.push((request.end / 1000.0, false));
        }
    }
    downloads.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut active = 0;
    let mut begin = 0.0;
    let mut seconds = 0.0;
    for (time, start) in downloads {
        if start {
            if active == 0 {
                begin = time;
            }
            active += 1;
        } else {
            active -= 1;
            if active == 0 {
                seconds += time - begin;
            }
        }
        if active < 0 {
            return None;
        }
    }
    if seconds <= 0.0 {
        return None;
    }
    let trusted = connections.len() > 1 && connections.into_values().all(|fresh| fresh);
    let mut rtts = HashMap::new();
    for (&origin, group) in &origins {
        let first_end = group.iter().map(|r| r.end).reduce(f64::min)?;
        let first = group.iter().map(|r| r.network_start).reduce(f64::min)?;
        let timings = group
            .iter()
            .filter_map(|r| {
                let timing = r.timing?;
                (r.size > 0.0).then_some((r, timing))
            })
            .collect::<Vec<_>>();
        let reused = |r: &Resource<'_>| {
            if trusted {
                return r.reused;
            }
            r.network_start != first
                && (r.network_start >= first_end
                    || r.protocol == "h2"
                    || r.protocol.starts_with("h3"))
        };
        let ms = |timing: &Value, key| timing[key].as_f64().unwrap_or(-1.0);
        let mut samples = Vec::new();
        for (r, t) in &timings {
            if reused(r) {
                continue;
            }
            let start = ms(t, "connectStart");
            let end = ms(t, "connectEnd");
            let ssl_start = ms(t, "sslStart");
            let ssl_end = ms(t, "sslEnd");
            if end >= 0.0 && start >= 0.0 && r.protocol.starts_with("h3") {
                samples.push(end - start);
            } else if ssl_start >= 0.0 && ssl_end >= 0.0 && ssl_start != start {
                samples.extend([end - ssl_start, ssl_start - start]);
            } else if start >= 0.0 && end >= 0.0 {
                samples.push(end - start);
            }
        }
        if samples.is_empty() {
            for (r, t) in timings {
                let headers = ms(t, "receiveHeadersEnd");
                let sent = ms(t, "sendStart");
                let h3 = r.protocol.starts_with("h3");
                let tls = usize::from(r.scheme == "https");
                if !reused(r) {
                    if r.size > 14336.0 && headers >= 0.0 {
                        let rounds = (r.size / 14336.0).log2();
                        if rounds <= 5.0 {
                            samples.push(0.3 * (r.end - r.network_start - headers) / rounds);
                        }
                    }
                    if sent >= 0.0 {
                        samples.push(0.3 * sent / (1 + usize::from(!h3) + tls) as f64);
                    }
                }
                if headers >= 0.0 {
                    let server = if matches!(r.kind, "Document" | "XHR" | "Fetch") {
                        0.9
                    } else {
                        0.4
                    };
                    let divisor = if reused(r) {
                        1
                    } else {
                        2 + usize::from(!h3) + tls
                    };
                    samples.push(0.3 * ((headers - headers * server) / divisor as f64).max(3.0));
                }
            }
        }
        if let Some(min) = samples.into_iter().reduce(f64::min) {
            rtts.insert(origin, min);
        }
    }
    let rtt = rtts.values().copied().reduce(f64::min)?;
    let mut response_times = HashMap::new();
    let mut all_times = Vec::new();
    for (origin, group) in origins {
        let latency = rtts
            .get(origin)
            .copied()
            .filter(|x| *x != 0.0)
            .unwrap_or(rtt);
        let mut times = group
            .iter()
            .filter_map(|r| {
                let timing = r.timing?;
                let end = timing["receiveHeadersEnd"].as_f64()?;
                let sent = timing["sendEnd"].as_f64()?;
                (end >= 0.0 && sent >= 0.0).then(|| (end - sent - latency).max(0.0))
            })
            .collect::<Vec<_>>();
        all_times.extend(&times);
        if let Some(time) = median(&mut times) {
            response_times.insert(origin.to_owned(), time);
        }
    }
    if let Some(time) = median(&mut all_times) {
        response_times.insert(SUMMARY.into(), time);
    }
    let mut additional_rtt_by_origin = rtts
        .into_iter()
        .map(|(origin, delay)| (origin.to_owned(), delay - rtt))
        .collect::<HashMap<_, _>>();
    additional_rtt_by_origin.insert(SUMMARY.into(), 0.0);
    Some(Options {
        rtt,
        throughput: transfer * 8.0 / seconds,
        maximum_concurrent_requests: 10,
        cpu_slowdown_multiplier: 1.0,
        layout_task_multiplier: 1.0,
        additional_rtt_by_origin,
        server_response_time_by_origin: response_times,
    })
}

fn median(samples: &mut [f64]) -> Option<f64> {
    if samples.is_empty() {
        return None;
    }
    samples.sort_by(f64::total_cmp);
    Some((samples[(samples.len() - 1) / 2] + samples[samples.len() / 2]) / 2.0)
}

struct Task<'a> {
    start: &'a Event,
    end: f64,
    children: &'a [&'a Event],
}

fn tasks<'a>(thread: &'a [&'a Event]) -> Vec<Task<'a>> {
    let mut cursor = 0;
    let mut result = Vec::new();
    while let Some(&start) = thread.get(cursor) {
        cursor += 1;
        if !is_task(start) {
            continue;
        }
        let first_child = cursor;
        let mut end = start.ts + start.dur;
        while let Some(&child) = thread.get(cursor).filter(|event| event.ts < end) {
            if is_task(child) {
                end = (child.ts - 1.0).max(start.ts);
                break;
            }
            cursor += 1;
        }
        result.push(Task {
            start,
            end,
            children: &thread[first_child..cursor],
        });
    }
    result
}

fn depends_on(edges: &[Vec<usize>], node: usize, dependency: usize) -> bool {
    let mut queue = vec![node];
    let mut seen = HashSet::new();
    while let Some(index) = queue.pop() {
        if index == dependency {
            return true;
        }
        if seen.insert(index) {
            queue.extend(&edges[index]);
        }
    }
    false
}

fn link(edges: &mut [Vec<usize>], node: usize, dependency: usize) {
    if node != dependency && !edges[node].contains(&dependency) {
        edges[node].push(dependency);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum GraphMode {
    FirstPaint,
    TextLcp,
    PessimisticFcp,
    PessimisticLcp,
    Full,
}

pub(super) fn graph(
    events: &[Event],
    raw: &HashMap<&str, Network<'_>>,
    nav: &Event,
    frame: &str,
    span: Bounds,
    fcp: f64,
    blocked: &[&str],
    image_lcp: bool,
    mode: GraphMode,
) -> Option<Input> {
    let mut workers = HashSet::new();
    let mut renderer = None;
    let mut browser = None;
    for event in events {
        match (event.name.as_str(), event.args["name"].as_str()) {
            ("thread_name", Some("CrRendererMain")) if event.pid == nav.pid => {
                renderer = Some(event.tid)
            }
            ("thread_name", Some("CrBrowserMain")) if event.pid == nav.pid => {
                browser = Some(event.tid)
            }
            ("thread_name", Some("ServiceWorker thread" | "DedicatedWorker thread")) => {
                workers.insert(event.tid);
            }
            ("TracingSessionIdForWorker", _) => {
                if let Some(thread) = event.data()["workerThreadId"].as_u64() {
                    workers.insert(thread);
                }
            }
            _ => {}
        }
    }
    let tid = renderer.or(browser)?;
    let thread = events
        .iter()
        .filter(|event| event.pid == nav.pid && event.tid == tid && span.contains(event.ts))
        .collect::<Vec<_>>();
    let tasks = tasks(&thread);
    if tasks.is_empty() {
        return None;
    }

    let mut resources = Vec::new();
    for (&id, trace) in raw {
        if let Some(resource) =
            Resource::read(id, trace, &workers).filter(|r| span.contains(r.start))
        {
            // Redirect expansion requires per-hop timing and IDs. Do not publish
            // a first-paint estimate from a graph with an omitted redirect.
            if trace.sends.len() != 1 || trace.response.is_some() && resource.connection.is_none() {
                return None;
            }
            resources.push(resource);
        }
    }
    resources.sort_by(|a, b| a.start.total_cmp(&b.start).then_with(|| a.id.cmp(b.id)));
    if blocked.iter().any(|id| {
        !resources.iter().any(|r| {
            r.id == *id
                && r.finished
                && !r.failed
                && (r.disk
                    || r.memory
                    || r.timing.is_some_and(|timing| {
                        ["requestTime", "receiveHeadersEnd", "sendEnd"]
                            .iter()
                            .all(|key| timing[key].as_f64().is_some_and(|value| value >= 0.0))
                    }))
        })
    }) {
        return None;
    }
    let options = observations(&resources)?;
    resources.retain(|resource| {
        !resource.worker
            && raw[resource.id].response.is_none_or(|event| {
                !event.data()["mimeType"]
                    .as_str()
                    .is_some_and(|mime| mime.starts_with("video"))
            })
    });
    let root = resources
        .iter()
        .position(|r| r.kind == "Document" && r.sent.frame() == Some(frame))?;
    let main = resources
        .iter()
        .rposition(|r| r.kind == "Document" && r.sent.frame() == Some(frame))?;
    let mut nodes = resources.iter().map(Resource::node).collect::<Vec<_>>();
    nodes.extend(tasks.iter().map(|task| Node {
        id: format!("{}.{}", task.start.tid, task.start.ts),
        start_micros: task.start.ts,
        dependencies: Vec::new(),
        dependents: Vec::new(),
        evaluated_urls: Vec::new(),
        work: Work::Cpu {
            duration_micros: task.end - task.start.ts,
            layout: task.children.iter().any(|child| child.name == "Layout"),
        },
    }));
    let mut edges = vec![Vec::new(); nodes.len()];
    let mut urls: HashMap<&str, Vec<usize>> = HashMap::new();
    let mut ids = HashMap::new();
    let mut frames = HashMap::new();
    for (index, r) in resources.iter().enumerate() {
        urls.entry(&r.url).or_default().push(index);
        ids.insert(r.id, index);
        if r.kind == "Document" {
            if let Some(frame) = r.sent.frame() {
                frames
                    .entry(frame)
                    .and_modify(|entry| *entry = None)
                    .or_insert(Some(index));
            }
        }
    }
    for (index, r) in resources.iter().enumerate() {
        if index == root {
            continue;
        }
        let initiators = r.initiators();
        let fallback = initiators
            .first()
            .and_then(|url| urls.get(url))
            .and_then(|candidates| {
                let mut found = candidates.iter().copied().filter(|&candidate| {
                    let before = &resources[candidate];
                    before.headers_end * 1000.0 <= r.start && before.finished && !before.failed
                });
                let first = found.next()?;
                found.next().is_none().then_some(first)
            })
            .unwrap_or(root);
        for url in initiators {
            let candidate = match urls.get(url).map(Vec::as_slice) {
                Some(&[only])
                    if resources[only].start <= r.start && !depends_on(&edges, only, index) =>
                {
                    only
                }
                _ => fallback,
            };
            if resources[candidate].start <= r.start && !depends_on(&edges, candidate, index) {
                link(&mut edges, index, candidate);
            }
        }
        if edges[index].is_empty() && resources[root].start <= r.start {
            link(&mut edges, index, root);
        }
    }

    let mut timers = HashMap::new();
    let mut module_urls = HashMap::new();
    for child in tasks.iter().flat_map(|task| task.children) {
        if child.name == "v8.compileModule" {
            if let (Some(id), Some(url)) = (
                child.data()["scriptId"].as_u64(),
                child.data()["url"].as_str(),
            ) {
                module_urls.insert(id, url);
            }
        }
    }
    let mut evaluated = HashMap::new();
    let mut keep = vec![false; nodes.len()];
    keep[root] = true;
    let mut first_of_kind = HashSet::new();
    for (offset, task) in tasks.iter().enumerate() {
        let index = resources.len() + offset;
        for child in task.children {
            let data = child.data();
            let name = child.name.as_str();
            let url = match name {
                "ParseAuthorStyleSheet" => data["styleSheetUrl"].as_str(),
                "ModuleEvaluated" => data["scriptId"]
                    .as_u64()
                    .and_then(|id| module_urls.get(&id).copied()),
                "EvaluateScript" | "v8.evaluateModule" | "FunctionCall" | "v8.compile"
                | "v8.compileModule" => data["url"].as_str(),
                "XHRReadyStateChange" if data["readyState"] == 4 => data["url"].as_str(),
                _ => None,
            };
            if matches!(
                name,
                "EvaluateScript" | "v8.evaluateModule" | "ModuleEvaluated"
            ) {
                if let Some(url) = url {
                    evaluated.entry(url).or_insert(index);
                    nodes[index].evaluated_urls.push(url.to_owned());
                }
            }
            if matches!(
                name,
                "InvalidateLayout"
                    | "ScheduleStyleRecalculation"
                    | "EvaluateScript"
                    | "v8.evaluateModule"
                    | "ModuleEvaluated"
                    | "FunctionCall"
                    | "v8.compile"
                    | "v8.compileModule"
                    | "ParseAuthorStyleSheet"
                    | "ResourceSendRequest"
            ) {
                if let Some(dependency) = child
                    .frame()
                    .and_then(|frame| frames.get(frame).copied().flatten())
                    .filter(|&dependency| resources[dependency].start < task.start.ts)
                {
                    link(&mut edges, index, dependency);
                }
            }
            let use_stack = matches!(
                name,
                "TimerInstall"
                    | "InvalidateLayout"
                    | "ScheduleStyleRecalculation"
                    | "EvaluateScript"
                    | "v8.evaluateModule"
                    | "ResourceSendRequest"
            ) || name == "XHRReadyStateChange" && data["readyState"] == 4;
            for url in url
                .into_iter()
                .chain(stack_urls(&data["stackTrace"]).filter(|_| use_stack))
            {
                let candidate = urls
                    .get(url)
                    .into_iter()
                    .flatten()
                    .copied()
                    .filter(|&other| {
                        resources[other].start < task.start.ts
                            && task.start.ts - resources[other].end * 1000.0 >= -100_000.0
                    })
                    .max_by(|&a, &b| resources[a].end.total_cmp(&resources[b].end));
                if let Some(dependency) = candidate {
                    link(&mut edges, index, dependency);
                }
            }
            if name == "ResourceSendRequest" {
                if let Some(&request) = data["requestId"]
                    .as_str()
                    .and_then(|id| ids.get(id))
                    .filter(|&&request| {
                        resources[request].start > task.start.ts
                            && matches!(resources[request].kind, "XHR" | "Fetch" | "Script")
                    })
                {
                    link(&mut edges, request, index);
                }
            }
            if let Some(timer) = data["timerId"].as_u64() {
                match name {
                    "TimerInstall" => {
                        timers.insert(timer, offset);
                    }
                    "TimerFire" => {
                        if let Some(&previous) = timers
                            .get(&timer)
                            .filter(|&&prev| tasks[prev].end <= task.start.ts)
                        {
                            link(&mut edges, index, resources.len() + previous);
                        }
                    }
                    _ => {}
                }
            }
            if (task.start.ts <= fcp || mode == GraphMode::Full)
                && matches!(name, "Layout" | "Paint" | "ParseHTML")
                && (first_of_kind.insert(name)
                    || mode == GraphMode::PessimisticLcp && name == "Layout")
            {
                keep[index] = true;
            }
        }
        if edges[index].is_empty() && resources[root].start <= task.start.ts {
            link(&mut edges, index, root);
        }
    }

    for (index, r) in resources.iter().enumerate() {
        if mode == GraphMode::Full {
            continue;
        }
        let same_frame = r.sent.frame().is_none() || r.sent.frame() == Some(frame);
        let blocking = match mode {
            GraphMode::FirstPaint => {
                same_frame
                    && r.blocking_priority()
                    && r.sent.data()["initiator"]["type"] != "script"
            }
            GraphMode::PessimisticFcp => same_frame && r.blocking_priority(),
            GraphMode::TextLcp => r.kind != "Image" || !matches!(r.priority, "Low" | "VeryLow"),
            GraphMode::Full | GraphMode::PessimisticLcp => true,
        };
        if !blocking || index != main && (r.end * 1000.0 > fcp || r.start > fcp) {
            continue;
        }
        if let Some(&task) = evaluated
            .get(r.url.as_str())
            .filter(|_| r.kind == "Script" && r.end * 1000.0 <= fcp)
        {
            if nodes[task].start_micros > fcp {
                continue;
            }
            keep[task] = true;
        }
        keep[index] = true;
    }

    // DevTools prunes short CPU tasks with simple edges before cloning the
    // optimistic graph, retaining the first Layout, Paint and ParseHTML.
    for (offset, task) in tasks.iter().enumerate() {
        let index = resources.len() + offset;
        if keep[index] || task.end - task.start.ts >= 10_000.0 {
            continue;
        }
        let dependents = edges
            .iter()
            .enumerate()
            .filter(|(_, deps)| deps.contains(&index))
            .map(|(index, _)| index)
            .collect::<Vec<_>>();
        if edges[index].len() != 1 && dependents.len() > 1 {
            continue;
        }
        let deps = std::mem::take(&mut edges[index]);
        for dependent in dependents {
            for &dependency in &deps {
                link(&mut edges, dependent, dependency);
            }
            edges[dependent].retain(|&entry| entry != index);
        }
    }

    let mut reachable = vec![false; nodes.len()];
    let mut stack = vec![root];
    let mut dependents = vec![Vec::new(); nodes.len()];
    for (index, deps) in edges.iter().enumerate() {
        for &dependency in deps {
            dependents[dependency].push(index);
        }
    }
    while let Some(index) = stack.pop() {
        if !reachable[index] {
            reachable[index] = true;
            stack.extend(&dependents[index]);
        }
    }
    let mut stack = keep
        .iter()
        .enumerate()
        .filter(|&(index, &selected)| (selected || mode == GraphMode::Full) && reachable[index])
        .map(|(index, _)| index)
        .collect::<Vec<_>>();
    let mut included = vec![false; nodes.len()];
    while let Some(index) = stack.pop() {
        if !included[index] {
            included[index] = true;
            stack.extend(&edges[index]);
        }
    }
    if included
        .iter()
        .enumerate()
        .any(|(index, &selected)| selected && !reachable[index])
    {
        return None;
    }
    let node_ids = nodes.iter().map(|node| node.id.clone()).collect::<Vec<_>>();
    let selected = |entries: &[usize]| {
        entries
            .iter()
            .filter(|&&index| included[index])
            .map(|&index| node_ids[index].clone())
            .collect()
    };
    let root = node_ids[root].clone();
    Some(Input {
        root,
        nodes: nodes
            .into_iter()
            .enumerate()
            .filter(|&(index, _)| included[index])
            .map(|(index, mut node)| {
                node.dependencies = selected(&edges[index]);
                node.dependents = selected(&dependents[index]);
                node
            })
            .collect(),
        blocked: blocked.iter().map(|id| (*id).to_owned()).collect(),
        image_lcp,
        options,
    })
}

pub(super) fn image_graph(
    full: &Input,
    fcp: &Input,
    image: &str,
    requests: &HashMap<&str, Network<'_>>,
) -> Option<Input> {
    let index = full
        .nodes
        .iter()
        .map(|node| (node.id.as_str(), node))
        .collect::<HashMap<_, _>>();
    let target = full.nodes.iter().find(|node| {
        matches!(&node.work,Work::Request(request)
        if request.raw_id==image && !request.redirect_destination)
    })?;
    let mut ancestors = HashSet::new();
    let mut pending = vec![target.id.as_str()];
    while let Some(id) = pending.pop() {
        if ancestors.insert(id) {
            pending.extend(index.get(id)?.dependencies.iter().map(String::as_str));
        }
    }
    let scripts = ancestors
        .iter()
        .filter_map(|id| {
            let Work::Request(request) = &index.get(id)?.work else {
                return None;
            };
            let event = requests.get(request.raw_id.as_str())?.sends.last()?;
            (event.data()["resourceType"] == "Script")
                .then(|| event.data()["url"].as_str())
                .flatten()
        })
        .collect::<HashSet<_>>();
    let mut kept = HashSet::new();
    let mut pending = fcp
        .nodes
        .iter()
        .map(|node| node.id.as_str())
        .collect::<Vec<_>>();
    pending.extend(ancestors);
    pending.extend(
        full.nodes
            .iter()
            .filter(|node| {
                node.start_micros <= target.start_micros
                    && node
                        .evaluated_urls
                        .iter()
                        .any(|url| scripts.contains(url.as_str()))
            })
            .map(|node| node.id.as_str()),
    );
    while let Some(id) = pending.pop() {
        if kept.insert(id) {
            pending.extend(index.get(id)?.dependencies.iter().map(String::as_str));
        }
    }
    let nodes = full
        .nodes
        .iter()
        .filter(|node| kept.contains(node.id.as_str()))
        .map(|node| {
            let mut node = node.clone();
            node.dependents
                .retain(|child| kept.contains(child.as_str()));
            node
        })
        .collect();
    Some(Input {
        nodes,
        root: full.root.clone(),
        blocked: Vec::new(),
        image_lcp: true,
        options: full.options.clone(),
    })
}
