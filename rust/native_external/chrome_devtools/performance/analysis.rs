use std::{
    collections::{BTreeMap, HashMap},
    fmt,
    io::Read,
};

use serde::{
    Deserialize,
    de::{self, DeserializeSeed, IgnoredAny, MapAccess, SeqAccess, Visitor},
};
use serde_json::{Value, json};

use crate::tools::ToolResult;

use super::browser_error;

mod extended;
mod lantern_trace;
mod polyfills;
mod scripts;

const DOCUMENT: &str = "DocumentLatency";
const LCP: &str = "LCPBreakdown";
const LCP_DISCOVERY: &str = "LCPDiscovery";
const INP: &str = "INPBreakdown";
const CLS: &str = "CLSCulprits";
const VIEWPORT: &str = "Viewport";
const CHARACTER_SET: &str = "CharacterSet";
const DOM_SIZE: &str = "DOMSize";
const SLOW_CSS: &str = "SlowCSSSelector";
const RENDER_BLOCKING: &str = "RenderBlocking";

pub(super) struct Report {
    url: String,
    bounds: Bounds,
    truncated: bool,
    pages: Vec<InsightSet>,
}

#[derive(Clone, Copy)]
struct Bounds {
    start: f64,
    end: f64,
}

struct InsightSet {
    id: String,
    url: String,
    bounds: Bounds,
    document: Option<DocumentTiming>,
    lcp: Option<Paint>,
    discovery: Option<ImageDiscovery>,
    inp: Option<Interaction>,
    cls: Option<LayoutScore>,
    viewport: Option<Viewport>,
    character_set: Option<CharacterSet>,
    dom_size: Option<String>,
    slow_css: Option<String>,
    legacy_javascript: Option<String>,
    #[cfg(test)]
    inline_duplicate_findings: Vec<(String, usize)>,
    extended: BTreeMap<&'static str, String>,
    field_metrics: Vec<String>,
    pinned: BTreeMap<String, String>,
}

struct Viewport {
    mobile_optimized: bool,
    content: Option<String>,
}

struct CharacterSet {
    http: bool,
    meta: Option<String>,
}

struct DocumentTiming {
    server_ms: Option<f64>,
    first_byte: Option<f64>,
    redirects: usize,
    redirect_ms: Option<f64>,
    content_encoding: Option<String>,
    body_size: Option<u64>,
}

struct Paint {
    timestamp: f64,
    node_id: Option<u64>,
    parts: Vec<(&'static str, Bounds)>,
}

struct ImageDiscovery {
    url: String,
    preload: bool,
    priority: bool,
    discoverable: bool,
    eager: bool,
    delay_ms: Option<f64>,
}

#[derive(Clone, Copy)]
struct Interaction {
    bounds: Bounds,
    processing_start: f64,
    processing_end: f64,
}

struct LayoutScore {
    score: f64,
    worst: Vec<(f64, f64)>,
}

#[derive(Deserialize)]
struct Event {
    #[serde(skip)]
    raw_index: usize,
    #[serde(default)]
    name: String,
    #[serde(default, rename = "cat")]
    category: String,
    #[serde(default)]
    ts: f64,
    #[serde(default)]
    dur: f64,
    #[serde(default)]
    pid: u64,
    #[serde(default)]
    tid: u64,
    #[serde(default)]
    ph: String,
    #[serde(default)]
    id: Value,
    #[serde(default)]
    args: Value,
}

impl Event {
    fn data(&self) -> &Value {
        &self.args["data"]
    }

    fn frame(&self) -> Option<&str> {
        self.args["frame"]
            .as_str()
            .or_else(|| self.data()["frame"].as_str())
    }
}

struct Events {
    kept: Vec<Event>,
    min: f64,
    max: f64,
    host_dpr: Option<f64>,
}

#[derive(Default)]
struct Network<'a> {
    sends: Vec<&'a Event>,
    will_send: Vec<&'a Event>,
    memory_cached: bool,
    response: Option<&'a Event>,
    finish: Option<&'a Event>,
    priority: Option<&'a Event>,
    blocking: Option<&'a Event>,
}

impl Report {
    pub(super) fn read(
        reader: impl Read,
        frame: &str,
        url: &str,
        truncated: bool,
    ) -> ToolResult<Self> {
        let mut events = Events {
            kept: Vec::new(),
            min: f64::INFINITY,
            max: f64::NEG_INFINITY,
            host_dpr: None,
        };
        let mut decoder = serde_json::Deserializer::from_reader(reader);
        let input = TraceReader(&mut events)
            .deserialize(&mut decoder)
            .and_then(|()| decoder.end());
        input.map_err(|error| {
            browser_error(&format!(
                "There was an unexpected error parsing the trace: {error}"
            ))
        })?;
        if !events.min.is_finite() || !events.max.is_finite() {
            return Err(browser_error(
                "No trace events were found in the trace buffer.",
            ));
        }
        events.kept.sort_by(|a, b| a.ts.total_cmp(&b.ts));
        let bounds = Bounds {
            start: events.min,
            end: events.max,
        };
        let mut report = Self {
            url: url.into(),
            bounds,
            truncated,
            pages: Vec::new(),
        };
        if truncated {
            return Ok(report);
        }
        let mut requests: HashMap<&str, Network<'_>> = HashMap::new();
        let mut navigations = Vec::new();
        for event in &events.kept {
            if let Some(id) = event.data()["requestId"].as_str() {
                match event.name.as_str() {
                    "ResourceSendRequest" => requests.entry(id).or_default().sends.push(event),
                    "ResourceWillSendRequest" => {
                        requests.entry(id).or_default().will_send.push(event)
                    }
                    "ResourceMarkAsCached" => requests.entry(id).or_default().memory_cached = true,
                    "ResourceReceiveResponse" => {
                        requests.entry(id).or_default().response = Some(event)
                    }
                    "ResourceFinish" => requests.entry(id).or_default().finish = Some(event),
                    "ResourceChangePriority" => {
                        requests.entry(id).or_default().priority = Some(event)
                    }
                    "PreloadRenderBlockingStatusChange" => {
                        requests.entry(id).or_default().blocking = Some(event)
                    }
                    _ => {}
                }
            }
            if event.name == "navigationStart"
                && event.frame() == Some(frame)
                && event.data()["navigationId"].is_string()
                && event.data()["documentLoaderURL"]
                    .as_str()
                    .is_some_and(|url| !url.is_empty() && url != "about:blank")
            {
                navigations.push(event);
            }
        }
        let scripts = scripts::Catalog::read(&events.kept);
        let network = extended::requests(&requests);
        let scale = events
            .host_dpr
            .filter(|&dpr| dpr > 0.0)
            .zip(
                events
                    .kept
                    .iter()
                    .find(|event| event.name == "MainFrameViewport")
                    .and_then(|event| event.data()["dpr"].as_f64())
                    .filter(|&dpr| dpr > 0.0),
            )
            .map_or(1.0, |(host, device)| device / host);
        for (index, nav) in navigations.iter().enumerate() {
            let id = nav.data()["navigationId"]
                .as_str()
                .expect("validated navigation id");
            let url = nav.data()["documentLoaderURL"]
                .as_str()
                .expect("validated navigation URL");
            let end = navigations.get(index + 1).map_or(bounds.end, |nav| nav.ts);
            let span = Bounds { start: nav.ts, end };
            let events_for_page = || {
                events.kept.iter().filter(|event| {
                    span.contains(event.ts)
                        && (event.frame() == Some(frame)
                            || event.frame().is_none() && nav.pid == event.pid)
                })
            };
            let mut candidate = None;
            for event in events_for_page() {
                if !matches!(
                    event.name.as_str(),
                    "largestContentfulPaint::Candidate" | "largestContentfulPaint::Invalidate"
                ) {
                    continue;
                }
                if event.data()["navigationId"]
                    .as_str()
                    .is_some_and(|id_seen| id_seen != id)
                {
                    continue;
                }
                if event.name == "largestContentfulPaint::Invalidate" {
                    candidate = None;
                } else {
                    candidate = Some(event);
                }
            }
            let document_request = requests.get(id);
            let document = document_request.and_then(Network::document);
            let image = candidate.and_then(|candidate| {
                let node = candidate.data()["nodeId"].as_u64()?;
                let painted = events_for_page()
                    .filter(|event| {
                        event.name == "LargestImagePaint::Candidate"
                            && event.pid == candidate.pid
                            && event.data()["DOMNodeId"].as_u64() == Some(node)
                    })
                    .last()?;
                image_request(painted, span, &requests)
            });
            let first_paint = events_for_page()
                .find(|event| event.name == "firstPaint" && event.frame() == Some(frame));
            let fcp = events_for_page()
                .find(|event| event.name == "firstContentfulPaint" && event.frame() == Some(frame));
            let blocking = first_paint
                .map(|paint| extended::blocking_requests(&network, frame, span, paint.ts))
                .unwrap_or_default();
            let ids = blocking
                .iter()
                .map(|request| request.id)
                .collect::<Vec<_>>();
            let image_lcp =
                candidate.is_some_and(|event| event.data()["type"] == "image") && image.is_some();
            let graph = fcp.zip(candidate).and_then(|(fcp, _)| {
                lantern_trace::graph(
                    &events.kept,
                    &requests,
                    nav,
                    frame,
                    span,
                    fcp.ts,
                    &ids,
                    image_lcp,
                    lantern_trace::GraphMode::FirstPaint,
                )
            });
            let later_lcp = fcp
                .zip(candidate)
                .filter(|(fcp, candidate)| {
                    candidate.data()["type"] == "image" || (candidate.ts - fcp.ts).abs() > 10.0
                })
                .and_then(|(_, candidate)| {
                    lantern_trace::graph(
                        &events.kept,
                        &requests,
                        nav,
                        frame,
                        span,
                        candidate.ts,
                        &ids,
                        false,
                        lantern_trace::GraphMode::TextLcp,
                    )
                });
            let same_lcp = fcp.zip(candidate).is_some_and(|(fcp, candidate)| {
                candidate.data()["type"] != "image" && (candidate.ts - fcp.ts).abs() <= 10.0
            });
            let full_graph = graph.as_ref().and_then(|_| {
                lantern_trace::graph(
                    &events.kept,
                    &requests,
                    nav,
                    frame,
                    span,
                    span.end,
                    &ids,
                    image_lcp,
                    lantern_trace::GraphMode::Full,
                )
            });
            let image_graph = full_graph
                .as_ref()
                .zip(graph.as_ref())
                .and_then(|(full, fcp)| {
                    let image_id = image?.sends.last()?.data()["requestId"].as_str()?;
                    lantern_trace::image_graph(full, fcp, image_id, &requests)
                });
            let lcp_graph = if same_lcp {
                graph.as_ref()
            } else {
                image_graph.as_ref().or(later_lcp.as_ref())
            };
            let script_insights =
                scripts.insights(&requests, frame, span, graph.as_ref(), lcp_graph);
            let pessimistic = full_graph.as_ref().and_then(|_| {
                let candidate = candidate?;
                let (cutoff, mode) = if same_lcp {
                    (fcp?.ts, lantern_trace::GraphMode::PessimisticFcp)
                } else {
                    (candidate.ts, lantern_trace::GraphMode::PessimisticLcp)
                };
                lantern_trace::graph(
                    &events.kept,
                    &requests,
                    nav,
                    frame,
                    span,
                    cutoff,
                    &ids,
                    image_lcp,
                    mode,
                )
            });
            let extra = BTreeMap::from([
                (
                    "NetworkDependencyTree",
                    extended::network_dependency_tree(
                        &events.kept,
                        &network,
                        nav,
                        span,
                        full_graph.as_ref(),
                        pessimistic.as_ref(),
                    ),
                ),
                (
                    "ThirdParties",
                    extended::third_parties(&events.kept, &network, nav, url, span),
                ),
                (
                    "ForcedReflow",
                    extended::forced_reflow(&events.kept, frame, span),
                ),
                (
                    "ModernHTTP",
                    extended::modern_http(&network, url, span, graph.as_ref(), lcp_graph),
                ),
                (
                    "FontDisplay",
                    extended::font_display(&events.kept, &network, span),
                ),
                (
                    "Cache",
                    extended::cache(&network, span, graph.as_ref(), lcp_graph),
                ),
                (
                    "ImageDelivery",
                    extended::image_delivery(
                        &events.kept,
                        &network,
                        span,
                        graph.as_ref(),
                        lcp_graph,
                        scale,
                    ),
                ),
                (
                    RENDER_BLOCKING,
                    extended::render_blocking(
                        &blocking,
                        &network,
                        span,
                        graph.as_ref().and_then(|graph| graph.replay().ok()),
                        first_paint.is_some(),
                    ),
                ),
            ]);
            report.pages.push(InsightSet {
                id: format!("NAVIGATION_{index}"),
                url: url.into(),
                bounds: span,
                lcp: candidate
                    .map(|candidate| paint(candidate, span, document.as_ref(), &requests)),
                discovery: candidate.zip(image).zip(document_request).and_then(
                    |((candidate, image), request)| {
                        ImageDiscovery::measure(candidate, image, request, document.as_ref())
                    },
                ),
                inp: interaction(events_for_page(), &events.kept),
                cls: Some(layout_score(events_for_page())),
                viewport: Viewport::measure(frame, events_for_page()),
                character_set: document_request.and_then(|request| {
                    let meta = events_for_page()
                        .filter(|event| event.name == "MetaCharsetCheck")
                        .filter_map(|event| event.data()["disposition"].as_str())
                        .last();
                    CharacterSet::measure(request, meta)
                }),
                dom_size: Some(dom_size(&events.kept, frame, nav, span)),
                slow_css: Some(slow_css(&events.kept, frame, span)),
                legacy_javascript: script_insights.legacy,
                #[cfg(test)]
                inline_duplicate_findings: script_insights.inline_duplicate_findings,
                extended: extra,
                field_metrics: Vec::new(),
                pinned: BTreeMap::new(),
                document,
            });
        }
        if report.pages.is_empty() {
            let page_events = || {
                events
                    .kept
                    .iter()
                    .filter(|event| event.frame() == Some(frame))
            };
            let inp = interaction(page_events(), &events.kept);
            let has_shifts = page_events().any(|event| event.name == "LayoutShift");
            if inp.is_some() || has_shifts {
                report.pages.push(InsightSet {
                    id: "NO_NAVIGATION".into(),
                    url: url.into(),
                    bounds,
                    lcp: None,
                    discovery: None,
                    inp,
                    cls: has_shifts.then(|| layout_score(page_events())),
                    viewport: Viewport::measure(frame, page_events()),
                    character_set: None,
                    dom_size: None,
                    slow_css: None,
                    legacy_javascript: None,
                    #[cfg(test)]
                    inline_duplicate_findings: Vec::new(),
                    extended: BTreeMap::new(),
                    field_metrics: Vec::new(),
                    pinned: BTreeMap::new(),
                    document: None,
                });
            }
        }
        Ok(report)
    }

    pub(super) fn add_pinned(&mut self, sets: Vec<super::pinned::Set>) {
        for set in sets {
            let matching = self.pages.iter_mut().find(|page| match set.start {
                Some(start) => page.id != "NO_NAVIGATION" && page.bounds.start == start,
                None => page.id == "NO_NAVIGATION",
            });
            if let Some(page) = matching {
                page.pinned.extend(set.insights);
            }
        }
    }

    pub(super) async fn load_crux(&mut self) {
        let Some(crux) = super::crux::Crux::configured() else {
            return;
        };
        let mut records = HashMap::<String, Vec<String>>::new();
        let _ = tokio::time::timeout(std::time::Duration::from_secs(8), async {
            for page in &mut self.pages {
                if let Some(lines) = records.get(&page.url) {
                    page.field_metrics.clone_from(lines);
                } else {
                    page.field_metrics = crux.field_lines(&page.url).await;
                    records.insert(page.url.clone(), page.field_metrics.clone());
                }
            }
        })
        .await;
    }

    pub(super) fn available_insights(&self) -> Vec<Value> {
        self.pages
            .iter()
            .flat_map(|set| set.names())
            .map(|name| {
                json!({
                    "insightName":name, "insightKey":name
                })
            })
            .collect()
    }

    pub(super) fn summary(&self) -> String {
        let mut lines = vec![
            "## Summary of Performance trace findings:".into(),
            format!("URL: {}", self.url),
            format!("Trace bounds: {}", self.bounds.render()),
            "\n# Available insight sets".into(),
        ];
        if self.truncated {
            lines.push("Chrome reported lost trace events. Metrics are unavailable for this incomplete recording.".into());
        } else if self.pages.is_empty() {
            lines.push("No navigation or timed interaction was found for the traced page.".into());
        }
        for set in &self.pages {
            lines.push(format!("\n## insight set id: {}", set.id));
            lines.push(format!("URL: {}", set.url));
            lines.push(format!("Bounds: {}", set.bounds.render()));
            lines.push("Metrics (lab / observed):".into());
            if let Some(paint) = &set.lcp {
                let node = paint
                    .node_id
                    .map(|node| format!(", nodeId: {node}"))
                    .unwrap_or_default();
                lines.push(format!(
                    "  - LCP: {:.0} ms, event: {:.0}{node}",
                    (paint.timestamp - set.bounds.start) / 1000.0,
                    paint.timestamp
                ));
                lines.extend(paint.parts.iter().map(|(name, part)| {
                    format!(
                        "    - {name}: {:.1} ms, bounds: {}",
                        part.ms(),
                        part.render()
                    )
                }));
            }
            if let Some(interaction) = set.inp {
                lines.push(format!(
                    "  - INP: {:.0} ms, event: {:.0}",
                    interaction.bounds.ms(),
                    interaction.bounds.start
                ));
            }
            if let Some(layout) = &set.cls {
                lines.push(format!("  - CLS: {:.2}", layout.score));
            }
            lines.extend(set.field_metrics.iter().cloned());
            lines.push("Available insights:".into());
            lines.extend(set.names().map(|name| format!("  - {name}")));
        }
        lines.join("\n")
    }

    pub(super) fn insight(&self, id: &str, name: &str) -> Result<String, String> {
        let set = self.pages.iter().find(|set| set.id == id).ok_or_else(|| {
            "No Performance Insights for the given insight set id. Only use ids given in the \"Available insight sets\" list.".to_owned()
        })?;
        if let Some(detail) = set.pinned.get(name) {
            return Ok(detail.clone());
        }
        if name == LCP_DISCOVERY
            && let Some(discovery) = &set.discovery
        {
            return Ok(discovery.insight());
        }
        if name == VIEWPORT
            && let Some(viewport) = &set.viewport
        {
            return Ok(viewport.insight());
        }
        if name == CHARACTER_SET
            && let Some(character_set) = &set.character_set
        {
            return Ok(character_set.insight());
        }
        if name == DOM_SIZE
            && let Some(dom_size) = &set.dom_size
        {
            return Ok(dom_size.clone());
        }
        if name == SLOW_CSS
            && let Some(slow_css) = &set.slow_css
        {
            return Ok(slow_css.clone());
        }
        if name == scripts::LEGACY
            && let Some(detail) = &set.legacy_javascript
        {
            return Ok(detail.clone());
        }
        if name == scripts::DUPLICATES && set.id != "NO_NAVIGATION" {
            return Ok(scripts::public_duplicates());
        }
        if let Some(detail) = set.extended.get(name) {
            return Ok(detail.clone());
        }
        match (name, &set.document, &set.lcp, set.inp, &set.cls) {
            (DOCUMENT, Some(timing), _, _, _) => Ok(timing.insight(&set.url)),
            (LCP, _, Some(paint), _, _) => {
                let mut output = format!(
                    "## Insight: LCP breakdown\nLCP: {:.0} ms",
                    (paint.timestamp - set.bounds.start) / 1000.0
                );
                if paint.parts.is_empty() {
                    output.push_str("\nThe trace does not contain all resource timing needed for the breakdown.");
                }
                for (label, bounds) in &paint.parts {
                    output.push_str(&format!("\n- {label}: {:.1} ms", bounds.ms()));
                }
                if let Some(node) = paint.node_id {
                    output.push_str(&format!("\nLCP element nodeId: {node}"));
                }
                Ok(output)
            }
            (INP, _, _, Some(interaction), _) => Ok(format!(
                "## Insight: INP breakdown\nINP: {:.0} ms\n- Input delay: {:.1} ms\n- Processing duration: {:.1} ms\n- Presentation delay: {:.1} ms",
                interaction.bounds.ms(),
                (interaction.processing_start - interaction.bounds.start) / 1000.0,
                (interaction.processing_end - interaction.processing_start) / 1000.0,
                (interaction.bounds.end - interaction.processing_end) / 1000.0
            )),
            (CLS, _, _, _, Some(layout)) => {
                let mut output = format!(
                    "## Insight: Layout shift culprits\nCLS: {:.2}",
                    layout.score
                );
                for (timestamp, score) in &layout.worst {
                    output.push_str(&format!(
                        "\n- Layout shift at {:.1} ms, score: {:.4}",
                        (timestamp - set.bounds.start) / 1000.0,
                        score
                    ));
                }
                Ok(output)
            }
            _ => Err(format!(
                "No Insight with the name {name} found. Double check the name you provided is accurate and try again."
            )),
        }
    }
}

impl InsightSet {
    fn names(&self) -> impl Iterator<Item = &str> {
        [
            (self.document.is_some(), DOCUMENT),
            (self.lcp.is_some(), LCP),
            (self.discovery.is_some(), LCP_DISCOVERY),
            (self.inp.is_some(), INP),
            (self.cls.is_some(), CLS),
            (self.viewport.is_some(), VIEWPORT),
            (self.character_set.is_some(), CHARACTER_SET),
            (
                self.dom_size.is_some() && !self.pinned.contains_key(DOM_SIZE),
                DOM_SIZE,
            ),
            (
                self.slow_css.is_some() && !self.pinned.contains_key(SLOW_CSS),
                SLOW_CSS,
            ),
            (
                self.legacy_javascript.is_some() && !self.pinned.contains_key(scripts::LEGACY),
                scripts::LEGACY,
            ),
            (
                self.id != "NO_NAVIGATION" && !self.pinned.contains_key(scripts::DUPLICATES),
                scripts::DUPLICATES,
            ),
        ]
        .into_iter()
        .filter_map(|(has_data, key)| has_data.then_some(key))
        .chain(
            self.extended
                .keys()
                .copied()
                .filter(|name| !self.pinned.contains_key(*name)),
        )
        .chain(self.pinned.keys().map(String::as_str))
    }
}

#[cfg(test)]
impl Report {
    pub(super) fn inline_duplicate_findings(&self, set: &str) -> Vec<(String, usize)> {
        self.pages
            .iter()
            .find(|page| page.id == set)
            .map(|page| page.inline_duplicate_findings.clone())
            .unwrap_or_default()
    }
}

fn dom_size(events: &[Event], frame: &str, nav: &Event, span: Bounds) -> String {
    // Match the trace model's main renderer thread, 40 ms threshold,
    // and strict dirty-object / style-element count thresholds.
    let main_thread = events.iter().filter(|event| {
        event.pid == nav.pid
            && event.tid == nav.tid
            && event.ts >= span.start
            && event.ts + event.dur <= span.end
    });
    let layout: Vec<_> = main_thread
        .clone()
        .filter_map(|event| {
            let data = &event.args["beginData"];
            let dirty = data["dirtyObjects"].as_u64()?;
            let total = data["totalObjects"].as_u64()?;
            (event.name == "Layout" && event.dur >= 40_000.0 && dirty > 100)
                .then_some((event.dur, dirty, total))
        })
        .collect();
    let style: Vec<_> = main_thread
        .filter_map(|event| {
            let count = event.args["elementCount"].as_u64()?;
            (event.name == "UpdateLayoutTree" && event.dur >= 40_000.0 && count > 300)
                .then_some((event.dur, count))
        })
        .collect();
    let mut text = String::from(
        "## Insight Title: Optimize DOM size\n\n## Insight Summary:\n\
         This insight evaluates some key metrics about the Document Object Model (DOM) and identifies excess in the DOM tree, for example:\n\
         - The maximum number of elements within the DOM.\n\
         - The maximum number of children for any given element.\n\
         - Excessive depth of the DOM structure.\n\
         - The largest layout and style recalculation events.\n\n## Detailed analysis:\n",
    );
    const FOOTER: &str = "\n\n## Estimated savings: none\n\n## External resources:\n\
        - https://developer.chrome.com/docs/performance/insights/dom-size\n\
        - https://developer.chrome.com/docs/lighthouse/performance/dom-size/";
    if layout.is_empty() && style.is_empty() {
        text.push_str("No DOM size issues were detected.");
        text.push_str(FOOTER);
        return text;
    }
    text.push_str("A large DOM can increase the duration of style calculations and layout reflows, impacting page responsiveness. A large DOM will also increase memory usage. [Learn how to avoid an excessive DOM size](https://developer.chrome.com/docs/performance/insights/dom-size).\n");
    if let Some((count, data)) = events
        .iter()
        .rev()
        .filter(|event| {
            event.name == "DOMStats"
                && event.frame() == Some(frame)
                && event.pid == nav.pid
                && span.contains(event.ts)
        })
        .filter_map(|event| Some((event.data()["totalElements"].as_u64()?, event.data())))
        .max_by_key(|(count, _)| *count)
    {
        text.push_str(&format!("\nStatistic:\n\nTotal elements: {count}.\n"));
        for (key, label, count, description) in [
            (
                "maxDepth",
                "DOM depth",
                "depth",
                " nodes, starting with element",
            ),
            (
                "maxChildren",
                "Most children",
                "numChildren",
                ", for parent",
            ),
        ] {
            let entry = &data[key];
            if let (Some(count), Some(name), Some(id)) = (
                entry[count].as_u64(),
                entry["nodeName"].as_str(),
                entry["nodeId"].as_u64(),
            ) {
                text.push_str(&format!(
                    "{label}: {count}{description} '{name}' (node id: {id}).\n"
                ));
            }
        }
    }
    text.push_str("\nLarge layout updates/style calculations:\n");
    for (duration, dirty, total) in layout {
        let ms = grouped_millis(duration);
        text.push_str(&format!("\n  - Layout update: Duration: {ms}\u{00a0}ms, with {dirty} of {total} nodes needing layout."));
    }
    for (duration, count) in style {
        let ms = grouped_millis(duration);
        text.push_str(&format!(
            "\n  - Style recalculation: Duration: {ms}\u{00a0}ms, with {count} elements affected."
        ));
    }
    text.push_str(FOOTER);
    text
}

fn slow_css(events: &[Event], frame: &str, span: Bounds) -> String {
    #[derive(Default)]
    struct Timing<'a> {
        selector: &'a str,
        microseconds: f64,
        attempts: u64,
        matches: u64,
    }

    let mut last_style = HashMap::new();
    let mut timing_entries = BTreeMap::new();
    for event in events {
        let thread = (event.pid, event.tid);
        if event.name == "UpdateLayoutTree" {
            last_style.insert(thread, event);
        } else if event.name == "SelectorStats"
            && let Some(style) = last_style.get(&thread)
            && style.args["beginData"]["frame"].as_str() == Some(frame)
            && style.ts >= span.start
            && style.ts + style.dur <= span.end
            && let Some(rows) = event.args["selector_stats"]["selector_timings"].as_array()
        {
            // The trace model uses the last stats packet for each recalculation.
            timing_entries.insert((style.ts.to_bits(), thread), rows);
        }
    }
    let mut timings: Vec<Timing<'_>> = Vec::new();
    let mut indices = HashMap::new();
    for row in timing_entries.values().flat_map(|rows| rows.iter()) {
        let Some(selector) = row["selector"].as_str() else {
            continue;
        };
        let sheet = row["style_sheet_id"].as_str();
        let index = *indices.entry((selector, sheet)).or_insert_with(|| {
            timings.push(Timing {
                selector,
                ..Timing::default()
            });
            timings.len() - 1
        });
        let timing = &mut timings[index];
        timing.microseconds += row["elapsed (us)"].as_f64().unwrap_or_default();
        timing.attempts += row["match_attempts"].as_u64().unwrap_or_default();
        timing.matches += row["match_count"].as_u64().unwrap_or_default();
    }
    let mut output = String::from(
        "## Insight Title: CSS selector costs\n\n## Insight Summary:\n\
         This insight identifies CSS selectors that are slowing down your page's rendering performance.\n\n## Detailed analysis:\n",
    );
    if timings.is_empty() {
        output.push_str("No CSS selector data was found. CSS selector stats need to be enabled in the Performance panel settings.");
    } else {
        output.push_str("One or more slow CSS selectors were identified as negatively affecting page performance:\n\n");
        if let Some(costliest) = timings
            .iter()
            .max_by(|a, b| a.microseconds.total_cmp(&b.microseconds))
            && costliest.microseconds >= 500.0
        {
            output.push_str(&format!(
                "Top selector elapsed time (as ranked by elapsed time in ms):\n{}: {}\n\n",
                display_trace_time(costliest.microseconds),
                costliest.selector
            ));
        }
        if let Some(most_attempted) = timings.iter().max_by_key(|timing| timing.attempts) {
            output.push_str(&format!(
                "Top selector match attempt:\n{} attempts for selector: '{}'\n\n",
                most_attempted.attempts, most_attempted.selector
            ));
        }
        let ms = timings
            .iter()
            .map(|timing| timing.microseconds)
            .sum::<f64>()
            / 1000.0;
        let attempts = timings.iter().map(|timing| timing.attempts).sum::<u64>();
        let matches = timings.iter().map(|timing| timing.matches).sum::<u64>();
        // DevTools 1.14.0 passes the total (already in ms) to its microsecond formatter.
        output.push_str(&format!(
            "Total:\nElapsed time: {}\nMatch attempts: {attempts}\nMatch count: {matches}\n\n",
            display_trace_time(ms)
        ));
        output.push_str("If recalculate style costs remain high, selector optimization can reduce them. [Optimize the selectors](https://developer.chrome.com/docs/performance/insights/slow-css-selector) with both high elapsed time and high slow-path %. Simpler selectors, fewer selectors, a smaller DOM, and a shallower DOM will all reduce matching costs.");
    }
    output.push_str(
        "\n\n## Estimated savings: none\n\n## External resources:\n\
        - https://developer.chrome.com/docs/performance/insights/slow-css-selector\n\
        - https://developer.chrome.com/docs/devtools/performance/selector-stats",
    );
    output
}

fn display_trace_time(microseconds: f64) -> String {
    if microseconds < 1000.0 {
        let ms = format!("{:.1}", (microseconds / 100.0).round() / 10.0);
        format!(
            "{}\u{00a0}ms",
            ms.trim_end_matches('0').trim_end_matches('.')
        )
    } else {
        format!("{}\u{00a0}ms", grouped_millis(microseconds))
    }
}

fn grouped_millis(microseconds: f64) -> String {
    let digits = (microseconds / 1000.0).round().to_string();
    let mut formatted = String::new();
    for (index, digit) in digits.bytes().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            formatted.push(',');
        }
        formatted.push(char::from(digit));
    }
    formatted
}

#[cfg(test)]
#[test]
fn render_blocking_reconstructs_lantern_from_chrome_events() {
    let raw = include_bytes!("../tests/lantern_render_blocking_trace.json");
    let report = Report::read(
        raw.as_slice(),
        "427D39BA4E786483B7A312A6BC8EDD31",
        "http://insight.agentbridge.test:3433/positive-insights",
        false,
    )
    .unwrap();
    let detail = report.insight("NAVIGATION_0", RENDER_BLOCKING).unwrap();
    assert!(
        detail.contains("Estimated savings: FCP 307 ms, LCP 307 ms"),
        "{detail}"
    );
    let mut partial: Value = serde_json::from_slice(raw).unwrap();
    let response = partial["traceEvents"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|event| {
            event["name"] == "ResourceReceiveResponse"
                && event["args"]["data"]["requestId"] == "3228.2"
        })
        .unwrap();
    response["args"]["data"]["timing"] = Value::Null;
    let partial = serde_json::to_vec(&partial).unwrap();
    let report = Report::read(
        partial.as_slice(),
        "427D39BA4E786483B7A312A6BC8EDD31",
        "http://insight.agentbridge.test:3433/positive-insights",
        false,
    )
    .unwrap();
    let detail = report.insight("NAVIGATION_0", RENDER_BLOCKING).unwrap();
    assert!(detail.contains("positive-blocking.css"));
    assert!(detail.contains("Estimated savings: unavailable"));
}

#[test]
fn extended_insights_match_the_pinned_chrome_recording() {
    use flate2::read::GzDecoder;
    let oracle: Value = serde_json::from_str(include_str!(
        "../tests/extended_insights_chrome_oracle.json"
    ))
    .unwrap();
    let trace = GzDecoder::new(
        include_bytes!("../tests/extended_insights_chrome_trace.json.gz").as_slice(),
    );
    let report = Report::read(
        trace,
        oracle["frame"].as_str().unwrap(),
        oracle["url"].as_str().unwrap(),
        false,
    )
    .unwrap();
    let mut mismatches = Vec::new();
    for (name, expected) in oracle["outputs"].as_object().unwrap() {
        let expected = expected.as_str().unwrap();
        let actual = report.insight("NAVIGATION_0", name).unwrap();
        if actual != expected {
            let difference = actual
                .split('\n')
                .zip(expected.split('\n'))
                .find(|(actual, expected)| actual != expected);
            eprintln!("{name} difference: {difference:?}");
            if std::env::var_os("AGENTBRIDGE_TEST_INSIGHT_DETAILS").is_some() {
                eprintln!("Pinned {name}: {expected}\nNative {name}: {actual}");
            }
            mismatches.push(name);
        }
    }
    assert!(
        mismatches.is_empty(),
        "Same-trace formatted differences: {mismatches:?}"
    );
}

#[test]
fn extended_insights_match_the_pinned_negative_and_missing_data_cases() {
    let raw = include_bytes!("../tests/extended_insights_chrome_trace.json.gz");
    let mut data = String::new();
    flate2::read::GzDecoder::new(raw.as_slice())
        .read_to_string(&mut data)
        .unwrap();
    let oracle: Value = serde_json::from_str(include_str!(
        "../tests/extended_insights_chrome_oracle.json"
    ))
    .unwrap();
    let cases: Value = serde_json::from_str(include_str!(
        "../tests/extended_insights_chrome_edge_cases.json"
    ))
    .unwrap();
    let mut mismatches = Vec::new();
    for (case, outputs) in cases.as_object().unwrap() {
        let modified = if case == "negative" {
            data.replace(
                "script.agentbridge-fixture.test",
                "insight.agentbridge.test",
            )
        } else {
            data.clone()
        };
        let mut trace: Value = serde_json::from_str(&modified).unwrap();
        for event in trace["traceEvents"].as_array_mut().unwrap() {
            let name = event["name"].as_str().unwrap_or_default();
            if case == "negative" {
                match name {
                    "BeginRemoteFontLoad" => event["args"]["display"] = json!("swap"),
                    "PaintImage" => event["args"]["data"] = json!({}),
                    "Layout" | "UpdateLayoutTree" => event["dur"] = json!(1),
                    "ResourceReceiveResponse" => {
                        event["args"]["data"]["protocol"] = json!("h2");
                        if !event["args"]["data"]["headers"].is_null() {
                            event["args"]["data"]["headers"] =
                                json!([{"name":"cache-control","value":"max-age=2592000"}]);
                        }
                    }
                    _ => {}
                }
            } else if matches!(
                name,
                "firstContentfulPaint"
                    | "firstPaint"
                    | "largestContentfulPaint::Candidate"
                    | "BeginRemoteFontLoad"
                    | "PaintImage"
                    | "ResourceReceiveResponse"
            ) {
                event["name"] = json!("UnrecordedEvent");
            }
        }
        let report = Report::read(
            serde_json::to_vec(&trace).unwrap().as_slice(),
            oracle["frame"].as_str().unwrap(),
            oracle["url"].as_str().unwrap(),
            false,
        )
        .unwrap();
        for (name, expected) in outputs.as_object().unwrap() {
            let actual = report.insight("NAVIGATION_0", name).unwrap();
            if Some(actual.as_str()) != expected.as_str() {
                let difference = actual
                    .lines()
                    .zip(expected.as_str().unwrap().lines())
                    .find(|(a, b)| a != b);
                mismatches.push(format!("{case}/{name}: {difference:?}"));
            }
        }
    }
    assert!(mismatches.is_empty(), "{mismatches:?}");
}

#[test]
fn render_blocking_formats_redirects_without_estimating_an_incomplete_graph() {
    let mut raw: Value = serde_json::from_slice(include_bytes!(
        "../tests/lantern_render_blocking_trace.json"
    ))
    .unwrap();
    let events = raw["traceEvents"].as_array_mut().unwrap();
    let offset = events
        .iter()
        .position(|event| {
            event["name"] == "ResourceSendRequest" && event["args"]["data"]["requestId"] == "3228.2"
        })
        .unwrap();
    let end = events[offset]["ts"].as_u64().unwrap();
    let mut first = events[offset].clone();
    first["ts"] = json!(end - 2_000);
    first["args"]["data"]["url"] = json!("http://script.agentbridge-fixture.test:3433/redirect-a");
    let mut second = first.clone();
    second["ts"] = json!(end - 1_000);
    second["args"]["data"]["url"] = json!("http://script.agentbridge-fixture.test:3433/redirect-b");
    events.splice(offset..offset, [first, second]);
    let raw = serde_json::to_vec(&raw).unwrap();
    let report = Report::read(
        raw.as_slice(),
        "427D39BA4E786483B7A312A6BC8EDD31",
        "http://insight.agentbridge.test:3433/positive-insights",
        false,
    )
    .unwrap();
    let detail = report.insight("NAVIGATION_0", RENDER_BLOCKING).unwrap();
    assert!(
        detail.contains("#### Redirect 1: http://script.agentbridge-fixture.test:3433/redirect-a")
    );
    assert!(
        detail.contains("#### Redirect 2: http://script.agentbridge-fixture.test:3433/redirect-b")
    );
    assert!(detail.contains("Estimated savings: unavailable"));
}

#[cfg(test)]
#[test]
fn render_blocking_does_not_report_savings_from_partial_trace() {
    let raw = serde_json::json!({"traceEvents": [
        {"name":"navigationStart","ts":10,"pid":1,"args":{"data":{"frame":"f","navigationId":"nav","documentLoaderURL":"https://fixture.test/"}}},
        {"name":"firstPaint","ts":50,"pid":1,"args":{"data":{"frame":"f"}}}
    ]});
    let raw = serde_json::to_vec(&raw).unwrap();
    let report = Report::read(raw.as_slice(), "f", "https://fixture.test/", false).unwrap();
    let insight = report.insight("NAVIGATION_0", RENDER_BLOCKING).unwrap();
    assert!(insight.contains("Estimated savings: unavailable"));
    let truncated = Report::read(raw.as_slice(), "f", "https://fixture.test/", true).unwrap();
    assert!(truncated.insight("NAVIGATION_0", RENDER_BLOCKING).is_err());
}

impl Viewport {
    fn measure<'a>(frame: &str, events: impl Iterator<Item = &'a Event> + Clone) -> Option<Self> {
        let meta = events
            .clone()
            .find(|event| event.name == "ParseMetaViewport" && event.frame() == Some(frame));
        let mut commits = events.filter(|event| {
            event.name == "BeginCommitCompositorFrame"
                && event.frame() == Some(frame)
                && meta.is_none_or(|meta| event.ts >= meta.ts)
        });
        let first = commits.next()?;
        let mobile_optimized = first.args["is_mobile_optimized"] == true
            && commits.all(|event| event.args["is_mobile_optimized"] == true);
        Some(Self {
            mobile_optimized,
            content: meta
                .and_then(|event| event.data()["content"].as_str())
                .map(str::to_owned),
        })
    }

    fn insight(&self) -> String {
        let status = if self.mobile_optimized {
            "already"
        } else {
            "not"
        };
        let meta = self.content.as_ref().map_or_else(
            || "The viewport meta tag is missing.".to_owned(),
            |content| format!("The viewport meta tag was found: `{content}`."),
        );
        format!(
            "## Insight: Optimize viewport for mobile\nThe webpage is {status} optimized for mobile viewing.\n{meta}"
        )
    }
}

impl CharacterSet {
    fn measure(request: &Network<'_>, meta: Option<&str>) -> Option<Self> {
        let response = request.response?.data();
        let http = response["headers"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|header| {
                header["name"]
                    .as_str()
                    .is_some_and(|name| name.eq_ignore_ascii_case("content-type"))
            })
            .and_then(|header| header["value"].as_str())
            .is_some_and(|header| {
                header.split(';').skip(1).any(|part| {
                    part.split_once('=').is_some_and(|(name, value)| {
                        name.trim().eq_ignore_ascii_case("charset")
                            && value.trim().trim_matches(['"', '\'']).len() >= 2
                    })
                })
            });
        Some(Self {
            http,
            meta: meta.map(str::to_owned),
        })
    }

    fn insight(&self) -> String {
        let header = if self.http { "present" } else { "missing" };
        let meta = self.meta.as_deref().unwrap_or("unknown");
        let mut output = format!(
            "## Insight: Character encoding\nHTTP Content-Type header charset: {header}.\nHTML meta charset disposition: {meta}."
        );
        if !self.http && meta != "found-in-first-1024-bytes" {
            output.push_str("\nThe page does not declare character encoding via HTTP header or a meta charset tag in the first 1024 bytes.");
        }
        output
    }
}

fn image_request<'a>(
    painted: &Event,
    bounds: Bounds,
    requests: &'a HashMap<&str, Network<'_>>,
) -> Option<&'a Network<'a>> {
    let image_url = painted.data()["imageUrl"].as_str()?;
    requests
        .values()
        .filter_map(|request| {
            let first = request.sends.first()?;
            (bounds.contains(first.ts)
                && first.ts < painted.ts
                && request
                    .sends
                    .iter()
                    .any(|event| event.data()["url"] == image_url))
            .then_some((first.ts, request))
        })
        .min_by(|left, right| left.0.total_cmp(&right.0))
        .map(|(_, request)| request)
}

impl ImageDiscovery {
    fn measure(
        candidate: &Event,
        request: &Network<'_>,
        document_request: &Network<'_>,
        document: Option<&DocumentTiming>,
    ) -> Option<Self> {
        let first = request.sends.first()?;
        let image = request.sends.last()?.data();
        let document_data = document_request.sends.last()?.data();
        let doc_url = document_data["url"].as_str()?;
        let initiator = &image["initiator"];
        let preload = image["isLinkPreload"] == true;
        Some(Self {
            url: image["url"].as_str()?.to_owned(),
            preload,
            priority: image["fetchPriorityHint"] == "high",
            discoverable: preload || (initiator["type"] == "parser" && initiator["url"] == doc_url),
            eager: preload || candidate.data()["loadingAttr"] != "lazy",
            delay_ms: document
                .and_then(|document| document.first_byte)
                .map(|ts| (first.ts - ts) / 1000.0),
        })
    }

    fn insight(&self) -> String {
        let mut lines = vec![
            "## Insight: LCP request discovery".to_owned(),
            format!("URL: {}", self.url),
        ];
        if let Some(delay) = self.delay_ms {
            lines.push(format!("- Discovery delay: {delay:.1} ms"));
        }
        let priority_label = if self.preload {
            "High fetch priority on image preload"
        } else {
            "High fetch priority on image"
        };
        for (label, pass) in [
            (priority_label, self.priority),
            (
                "Request discoverable in initial HTML or preload",
                self.discoverable,
            ),
            ("Lazy loading not applied", self.eager),
        ] {
            let state = if pass { "passed" } else { "failed" };
            lines.push(format!("- {label}: {state}"));
        }
        lines.join("\n")
    }
}

impl Bounds {
    fn contains(self, ts: f64) -> bool {
        self.start <= ts && ts <= self.end
    }
    fn ms(self) -> f64 {
        (self.end - self.start) / 1000.0
    }
    fn render(self) -> String {
        format!("{:.0}–{:.0} µs", self.start, self.end)
    }
}

impl Network<'_> {
    fn document(&self) -> Option<DocumentTiming> {
        let response = self.response?.data();
        let timing = &response["timing"];
        let sent = timing["sendEnd"].as_f64().filter(|time| *time >= 0.0);
        let received = timing["receiveHeadersStart"]
            .as_f64()
            .or_else(|| timing["receiveHeadersEnd"].as_f64())
            .filter(|time| *time >= 0.0);
        let headers = response["headers"].as_array();
        let content_encoding = headers.map(|headers| {
            headers
                .iter()
                .find(|header| {
                    header["name"]
                        .as_str()
                        .is_some_and(|name| name.eq_ignore_ascii_case("content-encoding"))
                })
                .and_then(|header| header["value"].as_str())
                .unwrap_or_default()
                .to_owned()
        });
        let redirect_ms = self
            .sends
            .first()
            .zip(self.sends.last())
            .map(|(first, last)| (last.ts - first.ts) / 1000.0);
        Some(DocumentTiming {
            server_ms: received
                .zip(sent)
                .map(|(received, sent)| (received - sent).max(0.0)),
            first_byte: timing["requestTime"]
                .as_f64()
                .zip(received)
                .map(|(time, received)| time * 1_000_000.0 + received * 1000.0),
            redirects: self.sends.len().saturating_sub(1),
            redirect_ms,
            content_encoding,
            body_size: self
                .finish
                .and_then(|event| event.data()["decodedBodyLength"].as_u64()),
        })
    }
}

impl DocumentTiming {
    fn insight(&self, url: &str) -> String {
        let mut output = format!("## Insight: Document request latency\nURL: {url}");
        if self.redirects == 0 {
            output.push_str("\n- Avoids redirects");
        } else if let Some(duration) = self.redirect_ms {
            output.push_str(&format!(
                "\n- Had redirects ({} redirects, +{duration:.0} ms)",
                self.redirects
            ));
        }
        if let Some(server) = self.server_ms {
            let status = if server <= 600.0 {
                "Server responds quickly"
            } else {
                "Server responded slowly"
            };
            output.push_str(&format!("\n- {status} (observed {server:.0} ms)"));
        }
        if let Some(encoding) = &self.content_encoding {
            if !encoding.is_empty() && !encoding.eq_ignore_ascii_case("identity") {
                output.push_str(&format!("\n- Applies text compression ({encoding})"));
            } else if self.body_size.is_some_and(|size| size > 1400) {
                output.push_str("\n- No compression applied");
            }
        }
        output
    }
}

fn paint(
    candidate: &Event,
    nav: Bounds,
    document: Option<&DocumentTiming>,
    requests: &HashMap<&str, Network<'_>>,
) -> Paint {
    let mut result = Paint {
        timestamp: candidate.ts,
        node_id: candidate.data()["nodeId"].as_u64(),
        parts: Vec::new(),
    };
    if let Some(first_byte) = document
        .and_then(|doc| doc.first_byte)
        .filter(|first| *first >= nav.start && *first <= candidate.ts)
    {
        let mut phases = vec![(
            "TTFB",
            Bounds {
                start: nav.start,
                end: first_byte,
            },
        )];
        let kind = candidate.data()["type"].as_str().unwrap_or_default();
        if kind == "text" {
            phases.push((
                "Render delay",
                Bounds {
                    start: first_byte,
                    end: candidate.ts,
                },
            ));
        } else if let Some(url) = candidate.data()["imageUrl"].as_str()
            && let Some((sent, done)) = requests
                .values()
                .filter_map(|request| {
                    let sent = request.sends.last()?;
                    let done = request.finish?;
                    (sent.data()["url"] == url
                        && nav.contains(sent.ts)
                        && nav.contains(done.ts)
                        && first_byte <= sent.ts
                        && sent.ts <= done.ts
                        && done.ts <= candidate.ts)
                        .then_some((sent.ts, done.ts))
                })
                .max_by(|left, right| left.1.total_cmp(&right.1))
        {
            phases.push((
                "Load delay",
                Bounds {
                    start: first_byte,
                    end: sent,
                },
            ));
            phases.push((
                "Load duration",
                Bounds {
                    start: sent,
                    end: done,
                },
            ));
            phases.push((
                "Render delay",
                Bounds {
                    start: done,
                    end: candidate.ts,
                },
            ));
        }
        result.parts = phases;
    }
    result
}

fn interaction<'a>(
    page_events: impl Iterator<Item = &'a Event>,
    all: &[Event],
) -> Option<Interaction> {
    let ends: HashMap<_, _> = all
        .iter()
        .filter(|event| event.name == "EventTiming" && event.ph == "e")
        .map(|event| ((event.pid, event.id.to_string()), event.ts))
        .collect();
    let timings = page_events.filter_map(|event| {
        if event.name != "EventTiming"
            || event.ph != "b"
            || event.data()["interactionId"].as_u64().unwrap_or(0) == 0
            || event.data()["duration"]
                .as_f64()
                .is_none_or(|duration| duration < 1.0)
            || event.id.is_null()
        {
            return None;
        }
        let end = *ends.get(&(event.pid, event.id.to_string()))?;
        if end <= event.ts {
            return None;
        }
        let base = event.data()["timeStamp"].as_f64()?;
        let processing_start = (event.ts
            + (event.data()["processingStart"].as_f64()? - base) * 1000.0)
            .clamp(event.ts, end);
        let processing_end = (event.ts + (event.data()["processingEnd"].as_f64()? - base) * 1000.0)
            .clamp(processing_start, end);
        let category = match event.data()["type"].as_str()? {
            "pointerdown" | "touchstart" | "pointerup" | "touchend" | "mousedown" | "mouseup"
            | "click" => 1,
            "keydown" | "keypress" | "keyup" => 2,
            _ => 3,
        };
        Some((
            (category, end.to_bits()),
            Interaction {
                bounds: Bounds {
                    start: event.ts,
                    end,
                },
                processing_start,
                processing_end,
            },
        ))
    });
    let mut grouped = HashMap::<_, Interaction>::new();
    for (key, timing) in timings {
        grouped
            .entry(key)
            .and_modify(|longest| {
                longest.bounds.start = longest.bounds.start.min(timing.bounds.start);
                longest.processing_start = longest.processing_start.min(timing.processing_start);
                longest.processing_end = longest.processing_end.max(timing.processing_end);
            })
            .or_insert(timing);
    }
    grouped.into_values().max_by(|a, b| {
        a.bounds
            .ms()
            .total_cmp(&b.bounds.ms())
            .then_with(|| b.bounds.start.total_cmp(&a.bounds.start))
    })
}

fn layout_score<'a>(events: impl Iterator<Item = &'a Event>) -> LayoutScore {
    let mut score = LayoutScore {
        score: 0.0,
        worst: Vec::new(),
    };
    let mut start = f64::NEG_INFINITY;
    let mut previous = f64::NEG_INFINITY;
    let mut window = Vec::new();
    let mut sum = 0.0;
    for event in events {
        if event.name != "LayoutShift" || event.data()["had_recent_input"] == true {
            continue;
        }
        let Some(delta) = event.data()["weighted_score_delta"]
            .as_f64()
            .filter(|delta| *delta > 0.0)
        else {
            continue;
        };
        if event.ts - start > 5_000_000.0 || event.ts - previous > 1_000_000.0 {
            if sum > score.score {
                score = LayoutScore {
                    score: sum,
                    worst: std::mem::take(&mut window),
                };
            }
            sum = 0.0;
            start = event.ts;
            window.clear();
        }
        previous = event.ts;
        sum += delta;
        window.push((event.ts, delta));
    }
    if sum > score.score {
        score = LayoutScore {
            score: sum,
            worst: window,
        };
    }
    score.worst.sort_by(|a, b| b.1.total_cmp(&a.1));
    score.worst.truncate(5);
    score
}

struct TraceReader<'a>(&'a mut Events);

impl<'de> DeserializeSeed<'de> for TraceReader<'_> {
    type Value = ();

    fn deserialize<D: de::Deserializer<'de>>(self, decoder: D) -> Result<(), D::Error> {
        decoder.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for TraceReader<'_> {
    type Value = ();

    fn expecting(&self, fmt: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt.write_str("Chrome trace events")
    }

    fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<(), M::Error> {
        while let Some(key) = map.next_key::<String>()? {
            if key == "traceEvents" {
                map.next_value_seed(TraceReader(self.0))?;
            } else if key == "metadata" {
                let metadata: Value = map.next_value()?;
                self.0.host_dpr = metadata["hostDPR"].as_f64();
            } else {
                map.next_value::<IgnoredAny>()?;
            }
        }
        Ok(())
    }

    fn visit_seq<S: SeqAccess<'de>>(self, mut sequence: S) -> Result<(), S::Error> {
        let mut index = 0;
        while let Some(mut event) = sequence.next_element::<Event>()? {
            event.raw_index = index;
            index += 1;
            if event.ts > 0.0 && event.ph != "M" {
                self.0.min = self.0.min.min(event.ts);
                self.0.max = self.0.max.max(event.ts + event.dur);
            }
            if matches!(
                event.name.as_str(),
                "navigationStart"
                    | "largestContentfulPaint::Candidate"
                    | "largestContentfulPaint::Invalidate"
                    | "LargestImagePaint::Candidate"
                    | "EventTiming"
                    | "LayoutShift"
                    | "ResourceSendRequest"
                    | "ResourceReceiveResponse"
                    | "ResourceFinish"
                    | "ResourceChangePriority"
                    | "PreloadRenderBlockingStatusChange"
                    | "firstPaint"
                    | "BeginRemoteFontLoad"
                    | "RemoteFontLoaded"
                    | "PaintImage"
                    | "MainFrameViewport"
                    | "LinkPreconnect"
                    | "ParseMetaViewport"
                    | "BeginCommitCompositorFrame"
                    | "MetaCharsetCheck"
                    | "DOMStats"
                    | "Layout"
                    | "UpdateLayoutTree"
                    | "SelectorStats"
            ) || scripts::keeps(&event)
                || lantern_trace::keeps(&event)
                || extended::keeps(&event)
            {
                self.0.kept.push(event);
            }
        }
        Ok(())
    }
}
