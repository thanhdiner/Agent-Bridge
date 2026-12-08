//! Native audit rules exercised independently of the Shared Lighthouse tool.
//! Rule coverage is reported explicitly until the full Lighthouse contract can be exposed.

use std::{
    collections::{BTreeMap, HashMap},
    fmt::Write,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{chrome::Connection, tools::ToolResult};

use super::{browser_error, navigation, output, page};

#[derive(Clone, Copy, Default, Serialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Mode {
    #[default]
    Snapshot,
    Navigation,
}

#[derive(Clone, Copy, Default, Serialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Device {
    #[default]
    Desktop,
    Mobile,
}

#[derive(Clone, Copy, Default)]
pub(super) struct Options {
    pub mode: Mode,
    pub device: Device,
}

impl Device {
    async fn apply(self, connection: &mut Connection, session: &str) -> ToolResult<()> {
        let (mobile, width, height, scale, user_agent, platform) = match self {
            Self::Desktop => (
                false,
                1350,
                940,
                1.0,
                "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/136.0.0.0 Safari/537.36",
                "MacIntel",
            ),
            Self::Mobile => (
                true,
                412,
                823,
                1.75,
                "Mozilla/5.0 (Linux; Android 11; moto g power (2022)) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/136.0.0.0 Mobile Safari/537.36",
                "Linux armv8l",
            ),
        };
        connection
            .send(
                "Emulation.setDeviceMetricsOverride",
                json!({
                    "width":width,"height":height,"mobile":mobile,"deviceScaleFactor":scale,
                    "screenWidth":width,"screenHeight":height
                }),
                Some(session),
            )
            .await?;
        connection
            .send(
                "Emulation.setUserAgentOverride",
                json!({
                    "userAgent":user_agent,"platform":platform
                }),
                Some(session),
            )
            .await?;
        connection
            .send(
                "Emulation.setTouchEmulationEnabled",
                json!({"enabled":mobile}),
                Some(session),
            )
            .await?;
        Ok(())
    }
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct PageState {
    viewport_width: u32,
    viewport_height: u32,
    device_pixel_ratio: f64,
    user_agent: String,
    doctype: bool,
    compat_mode: String,
    response_status: Option<u16>,
}

const PAGE_STATE: &str = r#"({
    viewportWidth: innerWidth, viewportHeight: innerHeight, devicePixelRatio,
    userAgent: navigator.userAgent, doctype: document.doctype !== null,
    compatMode: document.compatMode,
    responseStatus: performance.getEntriesByType('navigation')[0]?.responseStatus || null
})"#;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DomSnapshot {
    strings: Vec<String>,
    documents: Vec<Document>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Document {
    #[serde(rename = "documentURL")]
    document_url: i64,
    frame_id: i64,
    title: i64,
    nodes: DomNodes,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DomNodes {
    node_type: Vec<u8>,
    node_name: Vec<i64>,
    backend_node_id: Vec<i64>,
    parent_index: Vec<i64>,
    attributes: Vec<Vec<i64>>,
}

#[derive(Clone, Copy)]
enum Rule {
    DocumentTitle,
    HtmlHasLang,
    ImageAlt,
    Label,
    ButtonName,
    MetaDescription,
    AriaHiddenBody,
    FrameTitle,
    InputImageAlt,
    Doctype,
    HttpStatus,
    LlmsTxt,
}

const RULES: [Rule; 12] = [
    Rule::DocumentTitle,
    Rule::HtmlHasLang,
    Rule::ImageAlt,
    Rule::Label,
    Rule::ButtonName,
    Rule::MetaDescription,
    Rule::AriaHiddenBody,
    Rule::FrameTitle,
    Rule::InputImageAlt,
    Rule::Doctype,
    Rule::HttpStatus,
    Rule::LlmsTxt,
];

impl Rule {
    fn id(self) -> &'static str {
        match self {
            Self::DocumentTitle => "document-title",
            Self::HtmlHasLang => "html-has-lang",
            Self::ImageAlt => "image-alt",
            Self::Label => "label",
            Self::ButtonName => "button-name",
            Self::MetaDescription => "meta-description",
            Self::AriaHiddenBody => "aria-hidden-body",
            Self::FrameTitle => "frame-title",
            Self::InputImageAlt => "input-image-alt",
            Self::Doctype => "doctype",
            Self::HttpStatus => "http-status-code",
            Self::LlmsTxt => "llms-txt",
        }
    }

    fn weights(self) -> Weights {
        let (accessibility, seo, best_practices) = match self {
            Self::DocumentTitle => (7, 1, 0),
            Self::HtmlHasLang | Self::FrameTitle => (7, 0, 0),
            Self::ImageAlt => (10, 1, 0),
            Self::Label | Self::ButtonName | Self::AriaHiddenBody | Self::InputImageAlt => {
                (10, 0, 0)
            }
            Self::MetaDescription | Self::HttpStatus => (0, 1, 0),
            Self::Doctype => (0, 0, 1),
            Self::LlmsTxt => (0, 0, 0),
        };
        Weights {
            accessibility,
            seo,
            best_practices,
            agentic_browsing: u8::from(matches!(self, Self::LlmsTxt)),
        }
    }

    fn failure(self) -> &'static str {
        match self {
            Self::DocumentTitle => "The document is missing a non-empty title.",
            Self::HtmlHasLang => "The document element is missing a non-empty language attribute.",
            Self::ImageAlt => {
                "The image has neither an alternative text attribute nor a computed accessible name."
            }
            Self::Label => "The form control has no computed accessible name.",
            Self::ButtonName => "The button has no computed accessible name.",
            Self::MetaDescription => "The page is missing a non-empty meta description.",
            Self::AriaHiddenBody => "The body element has aria-hidden set to true.",
            Self::FrameTitle => "The frame has no accessible title.",
            Self::InputImageAlt => "The image button has no alternative text.",
            Self::Doctype => "The page has no doctype or is in quirks mode.",
            Self::HttpStatus => "The main document responded with an HTTP error.",
            Self::LlmsTxt => "The site does not provide a usable llms.txt document.",
        }
    }

    fn includes_frames(self) -> bool {
        matches!(
            self,
            Self::ImageAlt
                | Self::Label
                | Self::ButtonName
                | Self::AriaHiddenBody
                | Self::FrameTitle
                | Self::InputImageAlt
        )
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Node {
    backend_node_id: i64,
    frame_id: String,
    frame_url: String,
    selector: String,
    snippet: String,
    explanation: &'static str,
}

#[derive(Serialize)]
struct Weights {
    accessibility: u8,
    seo: u8,
    #[serde(rename = "best-practices")]
    best_practices: u8,
    #[serde(rename = "agentic-browsing")]
    agentic_browsing: u8,
}

#[derive(Serialize)]
struct Audit {
    id: &'static str,
    score: Option<u8>,
    weights: Weights,
    findings: Vec<Node>,
    #[serde(skip_serializing_if = "Option::is_none")]
    display_value: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    messages: Vec<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Report {
    url: String,
    mode: Mode,
    device: Device,
    duration_ms: u128,
    observed: PageState,
    scope: &'static str,
    audits: Vec<Audit>,
    covered_rule_scores: HashMap<&'static str, Option<f64>>,
    frames_audited: Vec<String>,
    frame_findings: Vec<FrameFinding>,
}

#[derive(Serialize)]
struct FrameFinding {
    rule: &'static str,
    node: Node,
}

pub(super) async fn capture(
    connection: &mut Connection,
    target: &str,
    options: Options,
) -> ToolResult<Report> {
    let started = Instant::now();
    let emulation = connection.attach(target).await?;
    let result = tokio::time::timeout(Duration::from_secs(45), async {
        options.device.apply(connection, &emulation).await?;
        if matches!(options.mode, Mode::Navigation) {
            let tree = connection
                .send("Page.getFrameTree", json!({}), Some(&emulation))
                .await?;
            let url = super::required(&tree["frameTree"]["frame"], "url")?;
            if !url::Url::parse(url).is_ok_and(|url| {
                matches!(
                    url.scheme(),
                    "http" | "https" | "chrome" | "chrome-extension"
                )
            }) {
                return Err(browser_error(
                    "Audit navigation requires an HTTP, HTTPS or Chrome page",
                ));
            }
            let completion =
                navigation::navigate(connection, target, &navigation::NavigateArgs::reload())
                    .await?;
            match completion {
                navigation::Completion::Loaded | navigation::Completion::BeforeUnloadAccepted => {}
                navigation::Completion::Blocked(dialog) => {
                    dialog
                        .handle(
                            connection,
                            serde_json::from_value(json!({"pageId":0,"action":"dismiss"}))
                                .map_err(|error| browser_error(&error.to_string()))?,
                        )
                        .await?;
                    return Err(browser_error(
                        "A JavaScript dialog interrupted audit navigation",
                    ));
                }
                navigation::Completion::BeforeUnloadDismissed => {
                    return Err(browser_error("Audit navigation was dismissed"));
                }
            }
        }
        collect(connection, target, options, started).await
    })
    .await
    .unwrap_or_else(|_| Err(browser_error("Chrome audit timed out")));
    // Chromium may keep the overridden layout through the first read after detaching.
    // Clear the metrics on the owning session before releasing its remaining overrides.
    let reset = tokio::time::timeout(
        Duration::from_secs(3),
        connection.send(
            "Emulation.clearDeviceMetricsOverride",
            json!({}),
            Some(&emulation),
        ),
    )
    .await;
    let cleanup = connection.detach(&emulation).await;
    let report = result?;
    reset.map_err(|_| browser_error("Chrome did not clear audit metrics"))??;
    cleanup?;
    Ok(report)
}

async fn collect(
    connection: &mut Connection,
    target: &str,
    options: Options,
    started: Instant,
) -> ToolResult<Report> {
    page::inspect(connection, target, async |connection, frames| {
        let frame = frames
            .first()
            .ok_or_else(|| browser_error("Chrome returned no audit frame"))?;
        let state = frame.evaluate(connection, PAGE_STATE).await?;
        let observed: PageState = serde_json::from_value(state)
            .map_err(|error| browser_error(&format!("Invalid Chrome audit page state: {error}")))?;
        let mut snapshots = HashMap::new();
        let mut audit_sets = Vec::new();
        let mut urls = Vec::new();
        for frame in frames {
            let dom = match snapshots.entry(frame.session.as_str()) {
                std::collections::hash_map::Entry::Occupied(existing) => existing.into_mut(),
                std::collections::hash_map::Entry::Vacant(entry) => {
                    let snapshot = connection
                        .send(
                            "DOMSnapshot.captureSnapshot",
                            json!({"computedStyles":[]}),
                            Some(&frame.session),
                        )
                        .await?;
                    let parsed: DomSnapshot =
                        serde_json::from_value(snapshot).map_err(|error| {
                            browser_error(&format!("Invalid DOM audit snapshot: {error}"))
                        })?;
                    entry.insert(parsed)
                }
            };
            let index = |index: i64| dom.strings.get(index as usize).map(String::as_str);
            let document = dom
                .documents
                .iter()
                .find(|document| index(document.frame_id) == Some(frame.id.as_str()))
                .ok_or_else(|| {
                    browser_error("Chrome returned no DOM audit snapshot for an attached frame")
                })?;
            let accessibility = connection
                .send(
                    "Accessibility.getFullAXTree",
                    json!({"frameId":frame.id}),
                    Some(&frame.session),
                )
                .await?;
            let names = accessibility["nodes"]
                .as_array()
                .filter(|nodes| !nodes.is_empty())
                .ok_or_else(|| browser_error("Chrome returned no accessibility audit nodes"))?
                .iter()
                .filter_map(|node| Some((node["backendDOMNodeId"].as_i64()?, node)))
                .collect();
            let evidence = Evidence {
                strings: &dom.strings,
                document,
                names,
                frame_id: &frame.id,
            };
            urls.push(evidence.text(document.document_url).to_owned());
            audit_sets.push(evidence.evaluate(frame.parent.is_none())?);
        }
        let mut sets = audit_sets.into_iter();
        let mut audits = sets.next().expect("main frame audited");
        let url = urls.first().expect("audited URL").clone();
        // The pinned accessibility gatherer omits findings inside both our
        // same-origin and cross-origin fixtures. Preserve child findings
        // separately from the main-document scores used for comparison.
        let frame_findings = sets
            .flatten()
            .flat_map(|audit| {
                audit.findings.into_iter().map(move |node| FrameFinding {
                    rule: audit.id,
                    node,
                })
            })
            .collect();
        record_page_audits(&mut audits, options, &observed);
        let llms = audits
            .iter_mut()
            .find(|audit| audit.id == Rule::LlmsTxt.id())
            .expect("llms rule");
        record_llms_txt(connection, frame, &url, llms).await?;
        let covered_rule_scores = weights(&audits);
        Ok(Report {
            url,
            mode: options.mode,
            device: options.device,
            duration_ms: started.elapsed().as_millis(),
            observed,
            scope: "Covered rules only, including accessible child frames",
            audits,
            covered_rule_scores,
            frames_audited: urls,
            frame_findings,
        })
    })
    .await
}

struct Evidence<'a> {
    strings: &'a [String],
    document: &'a Document,
    names: HashMap<i64, &'a Value>,
    frame_id: &'a str,
}

impl Evidence<'_> {
    fn text(&self, id: i64) -> &str {
        self.strings
            .get(id as usize)
            .map(String::as_str)
            .unwrap_or_default()
    }

    fn tag(&self, index: usize) -> String {
        self.text(self.document.nodes.node_name[index])
            .to_ascii_lowercase()
    }

    fn attributes(&self, index: usize) -> impl Iterator<Item = (&str, &str)> {
        self.document.nodes.attributes[index]
            .chunks_exact(2)
            .map(|pair| (self.text(pair[0]), self.text(pair[1])))
    }

    fn attribute(&self, index: usize, attr: &str) -> Option<&str> {
        self.attributes(index)
            .find_map(|(name, value)| (name == attr).then_some(value))
    }

    fn identity(&self, index: usize, markers: &[u32]) -> String {
        let mut selector = Vec::new();
        let mut node = Some(index);
        while let Some(index) = node {
            if self.document.nodes.node_type[index] != 1 {
                break;
            }
            let tag = self.tag(index);
            let part = if tag == "html" {
                tag
            } else {
                format!("{tag}:nth-of-type({})", markers[index])
            };
            selector.push(part);
            let parent = self.document.nodes.parent_index[index];
            node = (parent >= 0 && (parent as usize) < index).then_some(parent as usize);
        }
        selector.reverse();
        selector.join(" > ")
    }

    fn finding(&self, rule: Rule, index: usize, markers: &[u32]) -> Node {
        let mut snippet = format!("<{}", self.tag(index));
        for (name, value) in self.attributes(index).filter(|(name, _)| {
            matches!(
                *name,
                "id" | "role" | "lang" | "type" | "alt" | "title" | "aria-label" | "aria-hidden"
            )
        }) {
            let display: String = value.chars().take(100).collect();
            let _ = write!(snippet, " {name}=\"{}\"", html_escape(&display));
        }
        snippet.push('>');
        Node {
            backend_node_id: self.document.nodes.backend_node_id[index],
            frame_id: self.frame_id.to_owned(),
            frame_url: self.text(self.document.document_url).to_owned(),
            selector: self.identity(index, markers),
            snippet,
            explanation: rule.failure(),
        }
    }

    fn evaluate(&self, is_main: bool) -> ToolResult<Vec<Audit>> {
        let nodes = &self.document.nodes;
        let len = nodes.node_type.len();
        if [
            nodes.node_name.len(),
            nodes.attributes.len(),
            nodes.backend_node_id.len(),
            nodes.parent_index.len(),
        ]
        .into_iter()
        .any(|size| size != len)
        {
            return Err(browser_error(
                "Chrome returned inconsistent DOM audit columns",
            ));
        }
        let mut markers = vec![0; len];
        let mut counts = HashMap::new();
        let mut audits: Vec<_> = RULES
            .iter()
            .map(|rule| Audit {
                id: rule.id(),
                score: None,
                weights: rule.weights(),
                findings: Vec::new(),
                display_value: None,
                messages: Vec::new(),
            })
            .collect();
        let mut description_found = false;
        for (index, node_type) in nodes.node_type.iter().enumerate() {
            if *node_type != 1 {
                continue;
            }
            let tag = self.tag(index);
            let sibling = counts
                .entry((nodes.parent_index[index], nodes.node_name[index]))
                .or_insert(0);
            *sibling += 1;
            markers[index] = *sibling;
            let tree_node = self.names.get(&nodes.backend_node_id[index]);
            let exposed = tree_node.is_some_and(|node| node["ignored"] != true);
            let has_name = tree_node
                .and_then(|node| node["name"]["value"].as_str())
                .is_some_and(|name| !name.trim().is_empty());
            let attr = |name| self.attribute(index, name);
            let nonempty = |name| attr(name).is_some_and(|value| !value.trim().is_empty());
            for (rule, audit) in RULES.into_iter().zip(&mut audits) {
                if !is_main && !rule.includes_frames() {
                    continue;
                }
                let pass = match rule {
                    Rule::DocumentTitle if tag == "html" => {
                        !self.text(self.document.title).trim().is_empty()
                    }
                    Rule::HtmlHasLang if tag == "html" => nonempty("lang"),
                    Rule::ImageAlt if tag == "img" && exposed => attr("alt").is_some() || has_name,
                    Rule::Label if exposed && is_form_field(&tag, attr("type")) => has_name,
                    Rule::ButtonName
                        if exposed && (tag == "button" || attr("role") == Some("button")) =>
                    {
                        has_name
                    }
                    Rule::AriaHiddenBody if tag == "body" => attr("aria-hidden") != Some("true"),
                    Rule::FrameTitle if exposed && matches!(tag.as_str(), "iframe" | "frame") => {
                        if attr("tabindex")
                            .and_then(|value| value.parse::<i32>().ok())
                            .is_some_and(|value| value < 0)
                        {
                            continue;
                        }
                        nonempty("title")
                            || nonempty("aria-label")
                            || (nonempty("aria-labelledby") && has_name)
                            || matches!(attr("role"), Some("presentation" | "none"))
                    }
                    Rule::InputImageAlt
                        if exposed
                            && tag == "input"
                            && attr("type")
                                .is_some_and(|value| value.eq_ignore_ascii_case("image")) =>
                    {
                        nonempty("alt")
                            || nonempty("title")
                            || nonempty("aria-label")
                            || (nonempty("aria-labelledby") && has_name)
                            || tree_node.is_some_and(|node| {
                                node["name"]["sources"]
                                    .as_array()
                                    .into_iter()
                                    .flatten()
                                    .any(|source| {
                                        source["type"] == "relatedElement"
                                            && source["nativeSource"] == "label"
                                            && source["value"]["value"]
                                                .as_str()
                                                .is_some_and(|text| !text.trim().is_empty())
                                    })
                            })
                    }
                    Rule::MetaDescription
                        if tag == "meta"
                            && !description_found
                            && attr("name")
                                .is_some_and(|name| name.eq_ignore_ascii_case("description")) =>
                    {
                        description_found = true;
                        audit.score = Some(u8::from(nonempty("content")));
                        continue;
                    }
                    _ => continue,
                };
                if pass {
                    audit.score.get_or_insert(1);
                } else {
                    audit.score = Some(0);
                    audit.findings.push(self.finding(rule, index, &markers));
                }
            }
        }
        if is_main && !description_found {
            audits
                .iter_mut()
                .find(|audit| audit.id == Rule::MetaDescription.id())
                .expect("description audit")
                .score = Some(0);
        }
        Ok(audits)
    }
}

fn record_page_audits(audits: &mut [Audit], options: Options, observed: &PageState) {
    for (rule, audit) in RULES.into_iter().zip(audits) {
        match rule {
            Rule::Doctype => {
                audit.score = Some(u8::from(
                    observed.doctype && observed.compat_mode == "CSS1Compat",
                ));
            }
            Rule::HttpStatus if matches!(options.mode, Mode::Navigation) => {
                if let Some(status) = observed.response_status {
                    let failed = (400..=599).contains(&status);
                    audit.score = Some(u8::from(!failed));
                    if failed {
                        audit.display_value = Some(status.to_string());
                    }
                }
            }
            _ => {}
        }
    }
}

fn weights(audits: &[Audit]) -> HashMap<&'static str, Option<f64>> {
    HashMap::from([
        ("accessibility", weighted_score(audits, |w| w.accessibility)),
        ("seo", weighted_score(audits, |w| w.seo)),
        (
            "best-practices",
            weighted_score(audits, |w| w.best_practices),
        ),
        (
            "agentic-browsing",
            weighted_score(audits, |w| w.agentic_browsing),
        ),
    ])
}

#[derive(Deserialize)]
struct LlmsEvidence {
    status: Option<u16>,
    content: Option<String>,
}

async fn record_llms_txt(
    connection: &mut Connection,
    frame: &page::Frame,
    page_url: &str,
    audit: &mut Audit,
) -> ToolResult<()> {
    if !url::Url::parse(page_url).is_ok_and(|url| matches!(url.scheme(), "http" | "https")) {
        return Ok(());
    }
    let context = frame.isolated_context(connection).await?;
    let result = connection.send("Runtime.evaluate", json!({
        "contextId":context, "expression":READ_LLMS, "awaitPromise":true, "returnByValue":true
    }), Some(&frame.session)).await?;
    let data: LlmsEvidence = serde_json::from_value(result["result"]["value"].clone())
        .map_err(|error| browser_error(&format!("Invalid Chrome llms.txt evidence: {error}")))?;
    let Some(status) = data.status else {
        audit.score = Some(0);
        audit
            .messages
            .push("Chrome could not retrieve the same-origin llms.txt file".to_owned());
        return Ok(());
    };
    if status == 429 || status >= 500 {
        audit.score = Some(0);
        audit.display_value = Some(status.to_string());
        return Ok(());
    }
    if status >= 400 {
        return Ok(());
    }
    let Some(content) = data.content else {
        audit.score = Some(0);
        audit
            .messages
            .push("The llms.txt response is unavailable or exceeds the audit cap".to_owned());
        return Ok(());
    };
    static CHECKS: std::sync::OnceLock<[regex::Regex; 2]> = std::sync::OnceLock::new();
    let [heading, link] = CHECKS.get_or_init(|| {
        [
            regex::Regex::new(r"(?m)^\s*#\s+.+").expect("valid heading regex"),
            regex::Regex::new(r"\[.+\]\(.+\)").expect("valid link regex"),
        ]
    });
    for (failed, message) in [
        (!heading.is_match(&content), "An H1 heading is missing"),
        (!link.is_match(&content), "A Markdown link is missing"),
        (
            content.encode_utf16().count() < 50,
            "The document contains fewer than 50 characters",
        ),
    ] {
        if failed {
            audit.messages.push(message.to_owned());
        }
    }
    audit.score = Some(u8::from(audit.messages.is_empty()));
    Ok(())
}

const READ_LLMS: &str = r#"(async () => {
    let status = null;
    const abort = new AbortController();
    const timer = setTimeout(() => abort.abort(), 3000);
    try {
        const response = await fetch('/llms.txt', {
            signal: abort.signal,
            mode: 'same-origin',
            redirect: 'error',
            credentials: 'omit',
        });
        status = response.status;
        if (!response.ok || !response.body) return {status, content: null};
        const reader = response.body.getReader();
        const decoder = new TextDecoder();
        let content = '', size = 0;
        for (;;) {
            const chunk = await reader.read();
            if (chunk.done) return {status, content: content + decoder.decode()};
            size += chunk.value.byteLength;
            if (size > 131072) {
                abort.abort();
                return {status, content: null};
            }
            content += decoder.decode(chunk.value, {stream: true});
        }
    } catch {
        return {status, content: null};
    } finally {
        clearTimeout(timer);
    }
})()"#;

fn is_form_field(tag: &str, input_type: Option<&str>) -> bool {
    matches!(tag, "select" | "textarea")
        || (tag == "input"
            && !matches!(
                input_type.unwrap_or_default().to_ascii_lowercase().as_str(),
                "hidden" | "button" | "submit" | "reset" | "image"
            ))
}

fn weighted_score(audits: &[Audit], select_weight: impl Fn(&Weights) -> u8) -> Option<f64> {
    let (points, weight) = audits
        .iter()
        .filter_map(|audit| Some((audit.score?, select_weight(&audit.weights))))
        .fold((0_u32, 0_u32), |(points, total), (score, weight)| {
            (
                points + u32::from(score) * u32::from(weight),
                total + u32::from(weight),
            )
        });
    (weight != 0).then(|| ((f64::from(points) / f64::from(weight)) * 100.0).round() / 100.0)
}

impl Report {
    fn json_report(&self) -> Value {
        let audits: BTreeMap<_, _> = self.audits.iter().map(|audit| {
            let mut result = json!({
                "id":audit.id, "title":audit.id, "score":audit.score, "weights":audit.weights,
                "scoreDisplayMode": if audit.score.is_some() { "binary" } else { "notApplicable" }
            });
            if let Some(value) = &audit.display_value { result["displayValue"] = json!(value); }
            if !audit.findings.is_empty() || !audit.messages.is_empty() {
                let items: Vec<_> = audit.findings.iter().map(|node| {
                    let mut node = json!(node);
                    node["type"] = json!("node");
                    json!({"node":node})
                }).chain(audit.messages.iter().map(|message| json!({"message":message}))).collect();
                let headings = if audit.findings.is_empty() {
                    json!([{"key":"message","valueType":"text","label":"Issue"}])
                } else {
                    json!([{"key":"node","valueType":"node","label":"Element"}])
                };
                result["details"] = json!({"type":"table","headings":headings,"items":items});
            }
            (audit.id, result)
        }).collect();
        let categories: BTreeMap<_, _> = [
            ("accessibility", "Accessibility", self.audits.iter().map(|audit| audit.weights.accessibility).collect::<Vec<_>>()),
            ("seo", "SEO", self.audits.iter().map(|audit| audit.weights.seo).collect()),
            ("best-practices", "Best Practices", self.audits.iter().map(|audit| audit.weights.best_practices).collect()),
            ("agentic-browsing", "Agentic Browsing", self.audits.iter().map(|audit| audit.weights.agentic_browsing).collect()),
        ].into_iter().map(|(id,title,weights)| {
            let refs: Vec<_> = self.audits.iter().zip(weights).filter(|(_, weight)| *weight > 0)
                .map(|(audit, weight)| json!({"id":audit.id,"weight":if audit.score.is_some() { weight } else { 0 }})).collect();
            (id, json!({"id":id,"title":title,"score":null,"auditRefs":refs}))
        }).collect();
        json!({
            "reportVersion":1,"finalDisplayedUrl":self.url,"gatherMode":self.mode,
            "configSettings":{"formFactor":self.device},"timing":{"total":self.duration_ms},
            "observed":self.observed,"audits":audits,"categories":categories,
            "coveredRuleScores":self.covered_rule_scores,
            "agentBridgeCoverage":{"scope":self.scope,"frames":self.frames_audited,"frameFindings":self.frame_findings},
            "runWarnings":["Partial Lighthouse coverage. Covered-rule scores are reported separately from full category scores."]
        })
    }

    pub(super) fn save(&self, directory: &Path) -> ToolResult<[PathBuf; 2]> {
        let json = serde_json::to_vec_pretty(&self.json_report())
            .map_err(|error| browser_error(&error.to_string()))?;
        let mut html = format!(
            "<!doctype html><html lang=en><meta charset=utf-8><title>Native audit comparison</title><main><h1>Native audit comparison</h1><p>{}</p><p>{}</p><ul>",
            html_escape(&self.url),
            html_escape(self.scope)
        );
        let _ = write!(
            html,
            "<li>Observed viewport: {} × {} CSS px at {:.2} DPR</li>",
            self.observed.viewport_width,
            self.observed.viewport_height,
            self.observed.device_pixel_ratio
        );
        if let Some(status) = self
            .observed
            .response_status
            .filter(|_| matches!(self.mode, Mode::Navigation))
        {
            let _ = write!(html, "<li>Main document HTTP status: {status}</li>");
        }
        for category in ["accessibility", "seo", "best-practices", "agentic-browsing"] {
            if let Some(score) = self.covered_rule_scores[category] {
                let _ = write!(
                    html,
                    "<li>{category} covered rules: {:.0}%</li>",
                    score * 100.0
                );
            }
        }
        html.push_str("</ul>");
        for audit in &self.audits {
            let status = match audit.score {
                Some(1) => "Passed",
                Some(_) => "Failed",
                None => "Not applicable",
            };
            let _ = write!(html, "<section><h2>{}</h2><p>{status}</p>", audit.id);
            for node in &audit.findings {
                let _ = write!(
                    html,
                    "<p>{}</p><p>Frame: {}</p><pre>{}\n{}</pre>",
                    html_escape(node.explanation),
                    html_escape(&node.frame_url),
                    html_escape(&node.selector),
                    html_escape(&node.snippet)
                );
            }
            for message in &audit.messages {
                let _ = write!(html, "<p>{}</p>", html_escape(message));
            }
            html.push_str("</section>");
        }
        if !self.frame_findings.is_empty() {
            html.push_str("<section><h2>Supplemental child frame findings</h2>");
            for finding in &self.frame_findings {
                let _ = write!(
                    html,
                    "<h3>{}</h3><p>{}</p><pre>{}\n{}</pre>",
                    finding.rule,
                    html_escape(&finding.node.frame_url),
                    html_escape(&finding.node.selector),
                    html_escape(&finding.node.snippet)
                );
            }
            html.push_str("</section>");
        }
        html.push_str("</main></html>");
        Ok([
            output::save(&directory.join("native-audit.json"), "json", &json)?,
            output::save(
                &directory.join("native-audit.html"),
                "html",
                html.as_bytes(),
            )?,
        ])
    }
}

fn html_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}
