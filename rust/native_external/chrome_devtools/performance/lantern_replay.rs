//! Simulation of the optimistic first-paint graph used by DevTools Lantern.

use std::collections::{HashMap, HashSet, VecDeque};

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;

const MSS: f64 = 1460.0;
const MIN_BLOCKING_MS: f64 = 50.0;
const MAX_STEPS: usize = 100_000;

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Input {
    pub(super) root: String,
    pub(super) nodes: Vec<Node>,
    pub(super) blocked: Vec<String>,
    pub(super) image_lcp: bool,
    pub(super) options: Options,
}

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Node {
    pub(super) id: String,
    pub(super) start_micros: f64,
    pub(super) dependencies: Vec<String>,
    pub(super) dependents: Vec<String>,
    #[serde(default)]
    pub(super) evaluated_urls: Vec<String>,
    pub(super) work: Work,
}

#[derive(Clone, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub(super) enum Work {
    Cpu { duration_micros: f64, layout: bool },
    Request(Box<Request>),
}

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Request {
    pub(super) origin: String,
    pub(super) host: String,
    pub(super) scheme: String,
    #[serde(default)]
    pub(super) protocol: String,
    #[serde(default)]
    pub(super) priority: String,
    pub(super) transfer_size: f64,
    pub(super) resource_size: f64,
    pub(super) network_start: f64,
    pub(super) network_end: f64,
    pub(super) from_disk: bool,
    pub(super) non_network: bool,
    pub(super) raw_id: String,
    pub(super) redirects: Vec<String>,
    pub(super) redirect_destination: bool,
}

impl Request {
    fn multiplexed(&self) -> bool {
        self.protocol == "h2" || self.protocol.starts_with("h3")
    }

    fn connectionless(&self) -> bool {
        self.from_disk || self.non_network
    }
}

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Options {
    pub(super) rtt: f64,
    pub(super) throughput: f64,
    pub(super) maximum_concurrent_requests: usize,
    pub(super) cpu_slowdown_multiplier: f64,
    pub(super) layout_task_multiplier: f64,
    pub(super) additional_rtt_by_origin: HashMap<String, f64>,
    pub(super) server_response_time_by_origin: HashMap<String, f64>,
}

#[derive(Clone)]
struct Connection {
    rtt: f64,
    throughput: f64,
    latency: f64,
    tls: bool,
    multiplexed: bool,
    warm: bool,
    window: f64,
    overflow: f64,
    busy: bool,
}

struct Download {
    elapsed: f64,
    bytes: f64,
    window: f64,
    overflow: f64,
}

impl Connection {
    fn download(&self, remaining: f64, elapsed: f64, dns: f64, budget: f64) -> Result<Download> {
        let remaining = remaining - self.overflow;
        let half_rtt = self.rtt / 2.0;
        let first_byte = if self.warm && self.multiplexed {
            0.0
        } else if self.warm {
            half_rtt + self.latency + half_rtt
        } else {
            dns + 3.0 * half_rtt + if self.tls { self.rtt } else { 0.0 } + self.latency + half_rtt
        };
        let waiting = (first_byte - elapsed).max(0.0);
        let max_window = (self.throughput / 8.0 * (self.rtt / 1000.0) / MSS).floor();
        let mut window = self.window.min(max_window);
        let mut downloaded = if waiting > 0.0 { window * MSS } else { 0.0 };
        let mut network_time = 0.0;
        let mut rounds = 0;
        // Lantern advances one TCP round beyond the current simulation window
        // when necessary and carries that overshoot into the next iteration.
        while remaining > downloaded && network_time <= budget - waiting {
            ensure!(rounds < MAX_STEPS, "Lantern TCP round limit exceeded");
            window = (window * 2.0).min(max_window).max(1.0);
            network_time += self.rtt;
            downloaded += window * MSS;
            rounds += 1;
        }
        Ok(Download {
            elapsed: waiting + network_time,
            bytes: downloaded.min(remaining).max(0.0),
            window,
            overflow: if self.multiplexed {
                (downloaded - remaining).max(0.0)
            } else {
                0.0
            },
        })
    }
}

#[derive(Default, Clone)]
struct Timing {
    queued: f64,
    start: f64,
    end: Option<f64>,
    elapsed: f64,
    overshoot: f64,
    bytes: f64,
    connection: Option<usize>,
}

struct Run {
    total: f64,
    timings: Vec<Timing>,
}

#[derive(Debug, PartialEq)]
pub(super) struct Estimates {
    pub baseline_ms: f64,
    pub fcp_savings_ms: u64,
    pub lcp_savings_ms: u64,
}

impl Input {
    pub(super) fn counterfactual(&self, change: impl Fn(&mut Request)) -> Option<f64> {
        let baseline = self.replay().ok()?.baseline_ms;
        let mut variant = self.clone();
        for node in &mut variant.nodes {
            if let Work::Request(request) = &mut node.work {
                change(request);
            }
        }
        Some(baseline - variant.replay().ok()?.baseline_ms)
    }

    pub(super) fn replay(&self) -> Result<Estimates> {
        ensure!(
            self.options.rtt.is_finite() && self.options.rtt > 0.0,
            "Missing Lantern RTT"
        );
        ensure!(
            self.options.throughput.is_finite() && self.options.throughput > 0.0,
            "Missing Lantern throughput"
        );
        let indices: HashMap<_, _> = self
            .nodes
            .iter()
            .enumerate()
            .map(|(index, node)| (node.id.as_str(), index))
            .collect();
        let root = *indices
            .get(self.root.as_str())
            .context("Missing Lantern graph root")?;
        ensure!(
            indices.len() == self.nodes.len(),
            "Duplicate Lantern node IDs"
        );
        let edges = |name: fn(&Node) -> &Vec<String>| {
            self.nodes
                .iter()
                .map(|node| {
                    name(node)
                        .iter()
                        .map(|id| {
                            indices
                                .get(id.as_str())
                                .copied()
                                .context("Incomplete Lantern graph relationship")
                        })
                        .collect::<Result<Vec<_>>>()
                })
                .collect::<Result<Vec<_>>>()
        };
        let deps = edges(|node| &node.dependencies)?;
        let children = edges(|node| &node.dependents)?;
        let all = vec![true; self.nodes.len()];
        ensure!(
            walk(root, &children, &all).len() == self.nodes.len(),
            "Disconnected Lantern graph"
        );
        let before = self.simulate(root, &deps, &children, &all)?;
        let mut included = all.clone();
        let mut has_significant_blocking = false;
        for (index, node) in self.nodes.iter().enumerate() {
            let Work::Request(request) = &node.work else {
                continue;
            };
            if request.redirect_destination || !self.blocked.contains(&request.raw_id) {
                continue;
            }
            let duration = |index: usize| {
                let timing = &before.timings[index];
                timing.end.map_or(0.0, |end| end - timing.start)
            };
            let mut combined = duration(index);
            for redirect in &request.redirects {
                if let Some(redirect) = indices.get(redirect.as_str()) {
                    included[*redirect] = false;
                    combined += duration(*redirect);
                }
            }
            has_significant_blocking |= combined.round() >= MIN_BLOCKING_MS;
            for dependent in walk(index, &children, &all) {
                included[dependent] = false;
            }
        }
        let savings = if has_significant_blocking {
            // cloneWithRelationships restores dependencies of retained nodes.
            // A removed redirect can still be required by a retained branch.
            for index in 0..included.len() {
                if included[index] {
                    for dependency in walk(index, &deps, &all) {
                        included[dependency] = true;
                    }
                }
            }
            ensure!(
                included[root],
                "RenderBlocking simulation removed its root document"
            );
            let order = walk(root, &children, &all);
            let mut filtered = vec![Vec::new(); self.nodes.len()];
            for index in order.into_iter().filter(|&index| included[index]) {
                for &dependency in &deps[index] {
                    filtered[dependency].push(index);
                }
            }
            let after = self.simulate(root, &deps, &filtered, &included)?;
            (before.total - after.total).max(0.0).round() as u64
        } else {
            0
        };
        Ok(Estimates {
            baseline_ms: before.total,
            fcp_savings_ms: savings,
            lcp_savings_ms: if self.image_lcp { 0 } else { savings },
        })
    }

    fn connections(&self, order: &[usize]) -> Result<(Vec<Connection>, HashMap<&str, Vec<usize>>)> {
        let mut requests: HashMap<&str, Vec<&Request>> = HashMap::new();
        for &index in order {
            if let Work::Request(request) = &self.nodes[index].work
                && !request.origin.starts_with("chrome-extension:")
            {
                requests.entry(&request.origin).or_default().push(request);
            }
        }
        let mut connections = Vec::new();
        let mut pools = HashMap::new();
        for (origin, requests) in requests {
            let first = requests
                .iter()
                .min_by(|a, b| a.network_start.total_cmp(&b.network_start))
                .unwrap();
            let first_end = requests
                .iter()
                .map(|request| request.network_end)
                .fold(f64::INFINITY, f64::min);
            let mut pool = Vec::new();
            for request in requests.iter().filter(|request| {
                request.network_start < first_end && !request.multiplexed()
                    || std::ptr::eq(**request, *first)
            }) {
                pool.push(connections.len());
                connections.push(Connection {
                    rtt: self.options.rtt
                        + self
                            .options
                            .additional_rtt_by_origin
                            .get(origin)
                            .copied()
                            .unwrap_or_default(),
                    throughput: self.options.throughput,
                    latency: self
                        .options
                        .server_response_time_by_origin
                        .get(origin)
                        .copied()
                        .filter(|latency| *latency != 0.0)
                        .unwrap_or(30.0),
                    tls: matches!(request.scheme.as_str(), "https" | "wss"),
                    multiplexed: request.multiplexed(),
                    warm: false,
                    window: 10.0,
                    overflow: 0.0,
                    busy: false,
                });
            }
            let first = connections[*pool.first().context("Missing Lantern connection")?].clone();
            let limit = if first.multiplexed { 1 } else { 6 };
            while pool.len() < limit {
                pool.push(connections.len());
                connections.push(first.clone());
            }
            pools.insert(origin, pool);
        }
        Ok((connections, pools))
    }

    fn simulate(
        &self,
        root: usize,
        deps: &[Vec<usize>],
        children: &[Vec<usize>],
        included: &[bool],
    ) -> Result<Run> {
        let order = walk(root, children, included);
        let (mut connections, pools) = self.connections(&order)?;
        let concurrent = ((self.options.throughput / (1000.0 / self.options.rtt * MSS * 8.0))
            .floor() as usize)
            .min(self.options.maximum_concurrent_requests)
            .max(1);
        let mut dns = HashMap::<&str, f64>::new();
        let mut ready = vec![root];
        let mut active: Vec<usize> = Vec::new();
        let mut timings = vec![Timing::default(); self.nodes.len()];
        let mut total = 0.0;
        for _ in 0..MAX_STEPS {
            if ready.is_empty() && active.is_empty() {
                ensure!(
                    order.iter().all(|&index| timings[index].end.is_some()),
                    "Lantern graph did not complete"
                );
                return Ok(Run { total, timings });
            }
            ready.sort_by(|&a, &b| {
                start_order(&self.nodes[a]).total_cmp(&start_order(&self.nodes[b]))
            });
            ready.retain(|&index| {
                match &self.nodes[index].work {
                    Work::Cpu { .. } => {
                        if active
                            .iter()
                            .any(|&node| matches!(self.nodes[node].work, Work::Cpu { .. }))
                        {
                            return true;
                        }
                    }
                    Work::Request(request) if !request.connectionless() => {
                        if active
                            .iter()
                            .filter(|&&node| timings[node].connection.is_some())
                            .count()
                            >= concurrent
                        {
                            return true;
                        }
                        let available = pools
                            .get(request.origin.as_str())
                            .into_iter()
                            .flatten()
                            .rev()
                            .copied()
                            .filter(|&connection| !connections[connection].busy)
                            .max_by(|&a, &b| {
                                connections[a].window.total_cmp(&connections[b].window)
                            });
                        let Some(connection) = available else {
                            return true;
                        };
                        connections[connection].busy = true;
                        if timings[index].queued == total {
                            connections[connection].overflow = 0.0;
                        }
                        timings[index].connection = Some(connection);
                    }
                    Work::Request(_) => {}
                }
                timings[index].start = total;
                active.push(index);
                false
            });
            if active.is_empty() {
                bail!("Lantern graph cannot start pending nodes");
            }
            let in_use = active
                .iter()
                .filter(|&&index| timings[index].connection.is_some())
                .count();
            for connection in connections.iter_mut().filter(|connection| connection.busy) {
                connection.throughput = self.options.throughput / in_use as f64;
            }
            let mut next = f64::INFINITY;
            let mut remaining = Vec::with_capacity(active.len());
            for &index in &active {
                let timing = &timings[index];
                let left = match &self.nodes[index].work {
                    Work::Cpu {
                        duration_micros,
                        layout,
                    } => {
                        let multiplier = self.options.cpu_slowdown_multiplier
                            * if *layout {
                                self.options.layout_task_multiplier
                            } else {
                                1.0
                            };
                        (duration_micros / 1000.0 * multiplier)
                            .round()
                            .min(10_000.0)
                            - timing.elapsed
                    }
                    Work::Request(request) if request.from_disk => {
                        8.0 + 20.0 * request.resource_size / (1024.0 * 1024.0) - timing.elapsed
                    }
                    Work::Request(request) if request.non_network => {
                        2.0 + 10.0 * request.resource_size / (1024.0 * 1024.0) - timing.elapsed
                    }
                    Work::Request(request) => {
                        let connection = timing
                            .connection
                            .context("Lantern request has no connection")?;
                        let dns_time =
                            dns_resolution(&mut dns, &request.host, timing.start, self.options.rtt);
                        connections[connection]
                            .download(
                                request.transfer_size - timing.bytes,
                                timing.elapsed,
                                dns_time,
                                f64::INFINITY,
                            )?
                            .elapsed
                            + timing.overshoot
                    }
                };
                next = next.min(left);
                remaining.push(left);
            }
            ensure!(
                next.is_finite() && next >= 0.0,
                "Invalid Lantern completion time"
            );
            total += next;
            let mut completed = Vec::new();
            for (&index, left) in active.iter().zip(remaining) {
                let timing = &mut timings[index];
                let done = left == next;
                if let Some(connection) = timing.connection
                    && let Work::Request(request) = &self.nodes[index].work
                {
                    let connection = &mut connections[connection];
                    let dns_time =
                        dns_resolution(&mut dns, &request.host, timing.start, self.options.rtt);
                    let wanted = request.transfer_size - timing.bytes;
                    let overflow = if connection.multiplexed {
                        wanted.min(connection.overflow)
                    } else {
                        0.0
                    };
                    let download = connection.download(
                        wanted,
                        timing.elapsed,
                        dns_time,
                        next - timing.overshoot,
                    )?;
                    connection.window = download.window;
                    connection.overflow = download.overflow;
                    if done {
                        connection.warm = true;
                        connection.busy = false;
                    } else {
                        timing.elapsed += download.elapsed;
                        timing.overshoot += download.elapsed - next;
                        timing.bytes += download.bytes + overflow;
                    }
                } else if !done {
                    timing.elapsed += next;
                }
                if done {
                    timing.end = Some(total);
                    completed.push(index);
                    for &child in &children[index] {
                        if included[child]
                            && deps[child].iter().all(|&dep| timings[dep].end.is_some())
                        {
                            timings[child].queued = total;
                            ready.push(child);
                        }
                    }
                }
            }
            active.retain(|index| !completed.contains(index));
        }
        bail!("Lantern simulation step limit exceeded")
    }
}

fn walk(root: usize, edges: &[Vec<usize>], included: &[bool]) -> Vec<usize> {
    let mut seen = HashSet::from([root]);
    let mut queue = VecDeque::from([root]);
    let mut result = Vec::new();
    while let Some(index) = queue.pop_front() {
        result.push(index);
        queue.extend(
            edges[index]
                .iter()
                .copied()
                .filter(|&next| included[next] && seen.insert(next)),
        );
    }
    result
}

fn start_order(node: &Node) -> f64 {
    let priority = match &node.work {
        Work::Request(request) => match request.priority.as_str() {
            "High" => 250_000.0,
            "Medium" => 500_000.0,
            "Low" => 1_000_000.0,
            "VeryLow" => 2_000_000.0,
            _ => 0.0,
        },
        Work::Cpu { .. } => 0.0,
    };
    node.start_micros + priority
}

fn dns_resolution<'a>(
    cache: &mut HashMap<&'a str, f64>,
    host: &'a str,
    start: f64,
    rtt: f64,
) -> f64 {
    let resolved = cache.entry(host).or_insert(start + 2.0 * rtt);
    let estimate = (*resolved - start).clamp(0.0, 2.0 * rtt);
    *resolved = resolved.min(start + estimate);
    estimate
}

#[test]
fn missing_dependencies_are_not_a_zero_savings_result() {
    let input: Input = serde_json::from_value(serde_json::json!({
        "root":"document",
        "nodes":[{
            "id":"document", "startMicros":0, "dependencies":[], "dependents":["missing"],
            "work":{"kind":"cpu","durationMicros":100,"layout":false}
        }],
        "blocked":[], "imageLcp":false,
        "options":{
            "rtt":10, "throughput":1_000_000, "maximumConcurrentRequests":10,
            "cpuSlowdownMultiplier":1, "layoutTaskMultiplier":1,
            "additionalRttByOrigin":{}, "serverResponseTimeByOrigin":{}
        }
    }))
    .unwrap();
    assert!(
        input
            .replay()
            .unwrap_err()
            .to_string()
            .contains("Incomplete Lantern graph")
    );
}

#[test]
fn replays_cold_tcp_and_removes_the_blocking_branch() {
    let request = |origin: &str, host: &str, scheme: &str, id: &str, non_network| {
        serde_json::json!({
            "kind":"request", "origin":origin, "host":host, "scheme":scheme,
            "protocol":"http/1.1", "priority":"VeryHigh", "transferSize":1, "resourceSize":0,
            "networkStart":0, "networkEnd":10, "fromDisk":false, "nonNetwork":non_network,
            "rawId":id, "redirects":[], "redirectDestination":false
        })
    };
    let mut input: Input = serde_json::from_value(serde_json::json!({
        "root":"document",
        "nodes":[
            {"id":"document","startMicros":0,"dependencies":[],"dependents":["css","cpu"],
             "work":request("data:","","data","document",true)},
            {"id":"css","startMicros":500,"dependencies":["document"],"dependents":[],
             "work":request("http://asset.test","asset.test","http","css",false)},
            {"id":"cpu","startMicros":1000,"dependencies":["document"],"dependents":[],
             "work":{"kind":"cpu","durationMicros":30000,"layout":false}}
        ],
        "blocked":["css"], "imageLcp":false,
        "options":{
            "rtt":10, "throughput":4_000_000, "maximumConcurrentRequests":10,
            "cpuSlowdownMultiplier":1, "layoutTaskMultiplier":1,
            "additionalRttByOrigin":{}, "serverResponseTimeByOrigin":{}
        }
    }))
    .unwrap();
    assert_eq!(
        input.replay().unwrap(),
        Estimates {
            baseline_ms: 72.0,
            fcp_savings_ms: 40,
            lcp_savings_ms: 40,
        }
    );
    input.image_lcp = true;
    assert_eq!(input.replay().unwrap().lcp_savings_ms, 0);
}

#[test]
fn replays_the_saved_chrome_graph() -> Result<()> {
    let data: serde_json::Value =
        serde_json::from_str(include_str!("../tests/lantern_render_blocking_graph.json"))?;
    let graph = data.get("lanternGraph").unwrap_or(&data);
    let actual = serde_json::from_value::<Input>(graph.clone())?.replay()?;
    let baseline = graph["baseline"]
        .as_f64()
        .context("Pinned replay baseline")?;
    let fcp = graph["savings"]["FCP"]
        .as_u64()
        .context("Pinned replay FCP")?;
    let lcp = graph["savings"]["LCP"]
        .as_u64()
        .context("Pinned replay LCP")?;
    assert!(
        (actual.baseline_ms - baseline).abs() < 1e-7,
        "{actual:?} != {baseline}"
    );
    assert_eq!((actual.fcp_savings_ms, actual.lcp_savings_ms), (fcp, lcp));
    eprintln!(
        "Rust matched the saved Lantern graph: baseline {baseline:.4} ms; FCP/LCP savings {fcp}/{lcp} ms"
    );
    Ok(())
}
