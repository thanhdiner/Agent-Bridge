use std::{
    collections::{HashMap, HashSet},
    fmt::Write,
    sync::LazyLock,
};

use serde_json::Value;

use super::super::lantern_replay::{Estimates, Input};
use super::{Bounds, Event, Network};

pub(super) fn insight(
    title: &str,
    summary: &str,
    detail: &str,
    savings: &str,
    links: &[&str],
) -> String {
    let links = links
        .iter()
        .map(|url| format!("- {url}"))
        .collect::<Vec<_>>()
        .join("\n");
    format!(
        "## Insight Title: {title}\n\n## Insight Summary:\n{summary}\n\n## Detailed analysis:\n{detail}\n\n## Estimated savings: {savings}\n\n## External resources:\n{links}"
    )
}

fn units(value: f64, digits: usize, unit: &str) -> String {
    let multiplier = 10f64.powi(digits as i32);
    let value = (value * multiplier).round() / multiplier;
    let number = format!("{:.*}", digits, value.abs());
    let (integer, fraction) = number.split_once('.').unwrap_or((&number, ""));
    let mut output = String::new();
    if value < 0.0 {
        output.push('-');
    }
    for (i, digit) in integer.chars().enumerate() {
        if i > 0 && (integer.len() - i).is_multiple_of(3) {
            output.push(',');
        }
        output.push(digit);
    }
    if !fraction.is_empty() && fraction != "0" {
        output.push('.');
        output.push_str(fraction);
    }
    format!("{output}\u{a0}{unit}")
}

fn millis(value: f64) -> String {
    if !value.is_finite() {
        return "-".into();
    }
    units(value, usize::from(value.abs() < 1.0), "ms")
}

fn timing(value: f64) -> String {
    if value.abs() < 100.0 {
        units(value, 0, "μs")
    } else {
        millis(value / 1000.0)
    }
}

fn bytes(value: f64) -> String {
    if value < 1000.0 {
        units(value, 0, "B")
    } else if value < 1_000_000.0 {
        units(value / 1000.0, 1, "kB")
    } else {
        units(value / 1_000_000.0, 1, "MB")
    }
}

pub(super) struct Request<'a> {
    pub id: &'a str,
    pub url: &'a str,
    pub sent: &'a Event,
    pub start: f64,
    pub requested: f64,
    pub headers_end: f64,
    pub finish: f64,
    pub processed: f64,
    pub response: &'a Value,
    pub decoded: f64,
    pub encoded: f64,
    pub priority: &'a str,
    pub initial_priority: &'a str,
    pub render_blocking: &'a str,
    pub redirects: Vec<(&'a str, f64, f64)>,
}

impl<'a> Request<'a> {
    pub(super) fn new(id: &'a str, request: &Network<'a>) -> Option<Self> {
        let sent = *request.sends.last()?;
        let url = sent.data()["url"].as_str()?;
        if !["blob:", "file:", "filesystem:", "http:", "https:"]
            .iter()
            .any(|scheme| url.starts_with(scheme))
        {
            return None;
        }
        let start = request
            .will_send
            .first()
            .copied()
            .or_else(|| request.sends.first().copied())?
            .ts;
        let end_start = request.will_send.last().map_or(sent.ts, |event| event.ts);
        let response = request.response.map_or(&Value::Null, Event::data);
        let measured = (!request.memory_cached).then_some(&response["timing"]);
        let clock = measured
            .and_then(|value| value["requestTime"].as_f64())
            .map(|value| value * 1_000_000.0);
        let stamp = |field| {
            clock
                .zip(measured.and_then(|value| value[field].as_f64()))
                .map_or(start, |(clock, delay)| clock + delay * 1000.0)
        };
        let processed = request.finish.map_or(end_start, |event| event.ts);
        let finish_data = request.finish.map_or(&Value::Null, Event::data);
        let finish = finish_data["finishTime"]
            .as_f64()
            .filter(|v| *v != 0.0)
            .map_or(processed, |value| value * 1_000_000.0);
        let initial_priority = sent.data()["priority"].as_str().unwrap_or("undefined");
        let priority = request
            .priority
            .and_then(|event| event.data()["priority"].as_str())
            .unwrap_or(initial_priority);
        let render_blocking = request
            .blocking
            .and_then(|event| event.data()["renderBlocking"].as_str())
            .or_else(|| sent.data()["renderBlocking"].as_str())
            .unwrap_or("non_blocking");
        let redirects = request
            .sends
            .windows(2)
            .enumerate()
            .map(|(i, pair)| {
                let (a, b) = request
                    .will_send
                    .get(i)
                    .zip(request.will_send.get(i + 1))
                    .map_or((pair[0].ts, pair[1].ts), |(a, b)| (a.ts, b.ts));
                (pair[0].data()["url"].as_str().unwrap_or_default(), a, b - a)
            })
            .collect();
        Some(Self {
            id,
            url,
            sent,
            start,
            requested: stamp("sendStart"),
            headers_end: stamp("receiveHeadersEnd"),
            finish,
            processed,
            response,
            decoded: finish_data["decodedBodyLength"]
                .as_f64()
                .unwrap_or_default(),
            encoded: finish_data["encodedDataLength"]
                .as_f64()
                .unwrap_or_default(),
            priority,
            initial_priority,
            render_blocking,
            redirects,
        })
    }

    pub(super) fn overlaps(&self, span: Bounds) -> bool {
        self.start <= span.end && self.processed > span.start
    }

    pub(super) fn reference(&self) -> String {
        format!(
            "{} (eventKey: s-{}, ts: {})",
            self.url, self.sent.raw_index, self.start
        )
    }

    pub(super) fn blocking(&self) -> bool {
        !matches!(
            self.render_blocking,
            "non_blocking" | "dynamically_injected_non_blocking" | "potentially_blocking"
        )
    }

    fn kind(&self) -> &str {
        self.sent.data()["resourceType"].as_str().unwrap_or("Other")
    }
    fn protocol(&self) -> &str {
        self.response["protocol"].as_str().unwrap_or("unknown")
    }
    fn status(&self) -> u64 {
        self.response["statusCode"].as_u64().unwrap_or_default()
    }
    fn mime(&self) -> &str {
        self.response["mimeType"].as_str().unwrap_or("")
    }
    fn headers(&self) -> impl Iterator<Item = (&str, &str)> {
        self.response["headers"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|value| value["name"].as_str().zip(value["value"].as_str()))
    }
}

pub(super) fn requests<'a>(raw: &HashMap<&'a str, Network<'a>>) -> Vec<Request<'a>> {
    let mut items = raw
        .iter()
        .filter_map(|(&id, trace)| Request::new(id, trace))
        .collect::<Vec<_>>();
    items.sort_by_key(|request| request.sent.raw_index);
    items
}

const PUBLIC_HEADERS: &str = include_str!("trace_public_headers.txt");

fn header_value<'a>(key: &str, value: &'a str) -> &'a str {
    let key = key.trim().to_ascii_lowercase();
    if PUBLIC_HEADERS.lines().any(|name| name == key) {
        value
    } else {
        "<redacted>"
    }
}

fn initiators<'a>(request: &Request<'_>, candidates: &'a [Request<'a>]) -> Vec<&'a str> {
    fn url<'a>(request: &Request<'a>) -> Option<&'a str> {
        request.sent.data()["initiator"]["url"]
            .as_str()
            .or_else(|| request.sent.data()["stackTrace"][0]["url"].as_str())
    }
    let mut urls = Vec::new();
    let mut next = url(request);
    let mut start = request.start;
    while let Some(parent_url) = next {
        if urls.contains(&parent_url) {
            return Vec::new();
        }
        let Some(parent) = candidates
            .iter()
            .rev()
            .find(|r| r.url == parent_url && r.start <= start)
        else {
            break;
        };
        urls.push(parent.url);
        start = parent.start;
        next = url(parent);
    }
    urls.reverse();
    urls
}

pub(super) fn format_requests(list: &[&Request<'_>], all: &[Request<'_>], span: Bounds) -> String {
    if let [r] = list {
        let origin = span.start;
        let mut output = format!(
            "## Network request: {}\neventKey: s-{}\nTimings:",
            r.url, r.sent.raw_index
        );
        for (label, value) in [
            ("Queued at", r.start),
            ("Request sent at", r.requested),
            ("Download complete at", r.finish),
            ("Main thread processing completed at", r.processed),
        ] {
            let _ = write!(output, "\n- {label}: {}", timing(value - origin));
        }
        let _ = write!(
            output,
            "\nDurations:\n- Download time: {}\n- Main thread processing time: {}\n- Total duration: {}",
            timing(r.finish - r.headers_end),
            timing(r.processed - r.finish),
            timing(r.processed - r.start)
        );
        let chain = initiators(r, all);
        if let Some(parent) = chain.last() {
            let _ = write!(output, "\nInitiator: {parent}");
        }
        output.push_str("\nRedirects:");
        if r.redirects.is_empty() {
            output.push_str(" no redirects");
        }
        for (index, (url, start, duration)) in r.redirects.iter().enumerate() {
            let _ = write!(
                output,
                "\n#### Redirect {}: {url}\n- Start time: {}\n- Duration: {}",
                index + 1,
                timing(start - origin),
                timing(*duration)
            );
        }
        let _ = write!(
            output,
            "\nStatus code: {}\nMIME Type: {}\nProtocol: {}",
            r.status(),
            r.mime(),
            r.protocol()
        );
        if r.initial_priority == r.priority {
            let _ = write!(output, "\nPriority: {}", r.priority);
        } else {
            let _ = write!(
                output,
                "\nInitial priority: {}\nFinal priority: {}",
                r.initial_priority, r.priority
            );
        }
        let yes_no = |state| if state { "Yes" } else { "No" };
        let chain = if chain.is_empty() {
            "none".into()
        } else {
            chain.join(", ")
        };
        let _ = write!(
            output,
            "\nRender-blocking: {}\nFrom a service worker: {}\nInitiators (root request to the request that directly loaded this one): {chain}\n",
            yes_no(r.blocking()),
            yes_no(r.response["fromServiceWorker"] == true)
        );
        let mut headers = String::new();
        for (key, value) in r.headers() {
            let line = format!("- {key}: {}\n", header_value(key, value));
            if headers.encode_utf16().count() + line.encode_utf16().count() > 1000 {
                break;
            }
            headers.push_str(&line);
        }
        if !headers.is_empty() {
            output.push_str("Response headers\n");
            output.push_str(headers.trim());
        }
        return output;
    }
    if list.is_empty() {
        return String::new();
    }
    let mut urls = Vec::new();
    let mut rows = Vec::new();
    for r in list {
        let mut index = |url| {
            if let Some(i) = urls.iter().position(|&existing| existing == url) {
                return i;
            }
            urls.push(url);
            urls.len() - 1
        };
        let id = index(r.url);
        let redirects = r
            .redirects
            .iter()
            .map(|&(url, start, duration)| {
                format!(
                    "[{}|{}|{}]",
                    index(url),
                    timing(start - span.start),
                    timing(duration)
                )
            })
            .collect::<Vec<_>>()
            .join(",");
        let chain = initiators(r, all)
            .into_iter()
            .map(|url| index(url).to_string())
            .collect::<Vec<_>>()
            .join(",");
        let headers = r
            .headers()
            .map(|(key, value)| format!("{key}: {}", header_value(key, value)))
            .collect::<Vec<_>>()
            .join("|");
        let flag = |yes| if yes { "t" } else { "f" };
        rows.push(
            [
                id.to_string(),
                format!("s-{}", r.sent.raw_index),
                timing(r.start - span.start),
                timing(r.requested - span.start),
                timing(r.finish - span.start),
                timing(r.processed - span.start),
                timing(r.processed - r.start),
                timing(r.finish - r.headers_end),
                timing(r.processed - r.finish),
                r.status().to_string(),
                r.mime().into(),
                r.priority.into(),
                r.initial_priority.into(),
                r.priority.into(),
                flag(r.blocking()).into(),
                r.protocol().into(),
                flag(r.response["fromServiceWorker"] == true).into(),
                chain,
                format!("[{redirects}]"),
                format!("[{headers}]"),
            ]
            .join(";"),
        );
    }
    let urls = urls
        .into_iter()
        .enumerate()
        .map(|(i, url)| format!("{i}: {url}"))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "\nNetwork requests data:\n\n\n\nallUrls = [{urls}]\n\n{}",
        rows.join("\n")
    )
}

pub(super) fn font_display(events: &[Event], requests: &[Request<'_>], span: Bounds) -> String {
    const DESCRIPTION: &str = "Consider setting [`font-display`](https://developer.chrome.com/docs/performance/insights/font-display) to `swap` or `optional` to ensure text is consistently visible. `swap` can be further optimized to mitigate layout shifts with [font metric overrides](https://developer.chrome.com/blog/font-fallbacks).";
    let mut fonts = events
        .iter()
        .filter_map(|event| {
            if event.name != "BeginRemoteFontLoad"
                || event.ts > span.end
                || event.ts + event.dur <= span.start
            {
                return None;
            }
            let display = event.args["display"].as_str()?;
            if !matches!(display, "block" | "fallback" | "auto") {
                return None;
            }
            let id = &event.args["id"];
            let id = id
                .as_str()
                .map(str::to_owned)
                .or_else(|| id.as_u64().map(|id| id.to_string()))?;
            let id = format!("{}.{id}", event.pid);
            let request = requests.iter().find(|request| request.id == id)?;
            let wasted = ((request.finish - request.requested) / 5000.0).floor() * 5.0;
            if wasted == 0.0 {
                return None;
            }
            let name = events
                .iter()
                .rev()
                .find(|loaded| {
                    loaded.name == "RemoteFontLoaded" && loaded.args["url"] == event.args["url"]
                })
                .and_then(|loaded| loaded.args["name"].as_str())
                .filter(|name| !name.is_empty())
                .unwrap_or_else(|| request.url.rsplit('/').next().unwrap_or("(not available)"));
            Some((wasted.min(3000.0), name, display, request))
        })
        .collect::<Vec<_>>();
    fonts.sort_by(|a, b| b.0.total_cmp(&a.0));
    let (detail, savings) = if let Some((max, ..)) = fonts.first() {
        let mut detail = String::from("The following font display issues were found:\n");
        for (wasted, name, display, request) in &fonts {
            let _ = write!(
                detail,
                "\n - Font name: {name}, URL: {}, Property 'font-display' set to: '{display}', Wasted time: {}.",
                request.reference(),
                millis(*wasted)
            );
        }
        let _ = write!(detail, "\n\n{DESCRIPTION}");
        (detail, format!("FCP {} ms", max.round()))
    } else {
        (
            "No font display issues were detected.".into(),
            "FCP -Infinity ms".into(),
        )
    };
    insight(
        "Font display",
        "This insight identifies font issues when a webpage uses custom fonts, for example when font-display is not set to `swap`, `fallback` or `optional`, causing the \"Flash of Invisible Text\" problem (FOIT).",
        &detail,
        &savings,
        &[
            "https://developer.chrome.com/docs/performance/insights/font-display",
            "https://web.dev/articles/preload-optional-fonts",
            "https://fonts.google.com/knowledge/glossary/foit",
            "https://developer.chrome.com/blog/font-fallbacks",
        ],
    )
}

pub(super) fn blocking_requests<'a>(
    all: &'a [Request<'a>],
    frame: &str,
    span: Bounds,
    paint: f64,
) -> Vec<&'a Request<'a>> {
    let mut list = all
        .iter()
        .filter(|request| {
            request.sent.frame() == Some(frame)
                && span.contains(request.start)
                && request.finish <= paint
                && request.finish >= request.start
                && request.blocking()
                && (request.render_blocking != "in_body_parser_blocking"
                    || request.priority == "VeryHigh"
                    || request.priority == "High" && request.kind() == "Script")
        })
        .collect::<Vec<_>>();
    list.sort_by(|a, b| (b.processed - b.start).total_cmp(&(a.processed - a.start)));
    list
}

pub(super) fn render_blocking(
    list: &[&Request<'_>],
    all: &[Request<'_>],
    span: Bounds,
    estimates: Option<Estimates>,
    has_paint: bool,
) -> String {
    let detail = if list.is_empty() {
        "There are no network requests that are render-blocking.".into()
    } else {
        format!(
            "Here is a list of the network requests that were render-blocking on this page and their duration:\n\n{}",
            format_requests(list, all, span)
        )
    };
    let savings = estimates.map_or_else(
        || {
            if list.is_empty() && has_paint && !all.is_empty() {
                "none"
            } else {
                "unavailable in the native trace backend"
            }
            .into()
        },
        |value| {
            format!(
                "FCP {} ms, LCP {} ms",
                value.fcp_savings_ms, value.lcp_savings_ms
            )
        },
    );
    insight(
        "Render-blocking requests",
        "This insight identifies network requests that were render-blocking. Render-blocking requests are impactful because they are deemed critical to the page and therefore the browser stops rendering the page until it has dealt with these resources. For this insight make sure you fully inspect the details of each render-blocking network request and prioritize your suggestions to the user based on the impact of each render-blocking request.",
        &detail,
        &savings,
        &[
            "https://developer.chrome.com/docs/performance/insights/render-blocking",
            "https://web.dev/articles/lcp",
            "https://web.dev/articles/optimize-lcp",
        ],
    )
}

pub(super) fn byte_savings(
    waste: &HashMap<&str, f64>,
    fcp: Option<&Input>,
    lcp: Option<&Input>,
) -> String {
    let estimate = |graph: &Input| {
        if waste.is_empty() {
            return Some(0.0);
        }
        graph
            .counterfactual(|request| {
                if !request.redirect_destination
                    && let Some(bytes) = waste.get(request.raw_id.as_str())
                {
                    request.transfer_size = (request.transfer_size - bytes).max(0.0);
                }
            })
            .map(|change| ((change / 50.0 + 0.5).floor() * 50.0) + 0.0)
    };
    fcp.and_then(estimate)
        .zip(lcp.and_then(estimate))
        .map_or_else(
            || "none".into(),
            |(fcp, lcp)| format!("FCP {fcp} ms, LCP {lcp} ms"),
        )
}

fn is_static(request: &Request<'_>) -> bool {
    matches!(
        request.kind(),
        "Font" | "Image" | "Media" | "Script" | "Stylesheet"
    )
}

fn cache_lifetime(request: &Request<'_>, now: std::time::SystemTime) -> Option<f64> {
    if !request.response["headers"].is_array()
        || !matches!(request.status(), 200 | 203 | 206)
        || matches!(
            request.protocol(),
            "blob" | "data" | "intent" | "file" | "filesystem" | "chrome-extension"
        )
        || !is_static(request)
    {
        return None;
    }
    let controls = request
        .headers()
        .filter(|(key, _)| key.eq_ignore_ascii_case("cache-control"))
        .map(|(_, value)| value)
        .filter(|value| !value.is_empty())
        .collect::<Vec<_>>();
    if controls.is_empty()
        && request
            .headers()
            .any(|(key, value)| key.eq_ignore_ascii_case("pragma") && value.contains("no-cache"))
    {
        return None;
    }
    let mut ttl = None;
    for directive in controls.iter().flat_map(|value| value.split(',')) {
        let (key, value) = directive
            .trim()
            .split_once('=')
            .unwrap_or((directive.trim(), ""));
        match key.trim() {
            "no-cache" | "no-store" | "must-revalidate" | "private" => return None,
            "max-age" => {
                let value = value.trim();
                let sign = usize::from(value.starts_with(['-', '+']));
                let digits = value[sign..].bytes().take_while(u8::is_ascii_digit).count();
                if digits > 0 {
                    ttl = value[..sign + digits].parse::<f64>().ok();
                }
            }
            _ => {}
        }
    }
    if ttl.is_none()
        && let Some(expires) = request
            .headers()
            .find_map(|(name, value)| (name == "expires").then_some(value))
    {
        let current: chrono::DateTime<chrono::Utc> = now.into();
        ttl = Some(
            chrono::DateTime::parse_from_rfc2822(expires)
                .ok()
                .map_or(0.0, |expires| {
                    ((expires.timestamp_millis() - current.timestamp_millis()) as f64 / 1000.0)
                        .ceil()
                }),
        );
    }
    if ttl.is_some_and(|value| !value.is_finite() || value <= 0.0) {
        return None;
    }
    let ttl = ttl.unwrap_or_default();
    (ttl < 30.0 * 86400.0).then_some(ttl)
}

fn cache_waste(ttl: f64, encoded: f64) -> f64 {
    const HOURS: [f64; 12] = [
        0.0,
        0.2,
        1.0,
        3.0,
        8.0,
        12.0,
        24.0,
        48.0,
        72.0,
        168.0,
        8760.0,
        f64::INFINITY,
    ];
    let hours = ttl / 3600.0;
    let upper = HOURS
        .iter()
        .position(|&limit| limit >= hours)
        .unwrap_or(HOURS.len() - 1);
    let hit = match upper {
        0 => 0.0,
        11 => 1.0,
        index => {
            ((index - 1) as f64 + (hours - HOURS[index - 1]) / (HOURS[index] - HOURS[index - 1]))
                / 10.0
        }
    };
    (1.0 - hit) * encoded
}

pub(super) fn cache(
    requests: &[Request<'_>],
    span: Bounds,
    fcp: Option<&Input>,
    lcp: Option<&Input>,
) -> String {
    let now = std::time::SystemTime::now();
    let mut misses = requests
        .iter()
        .filter(|request| request.overlaps(span))
        .filter_map(|request| Some((request, cache_lifetime(request, now)?)))
        .collect::<Vec<_>>();
    misses.sort_by(|(a, ttl_a), (b, ttl_b)| {
        b.decoded.total_cmp(&a.decoded).then(ttl_a.total_cmp(ttl_b))
    });
    let mut waste = HashMap::new();
    let detail = if misses.is_empty() {
        "No requests with inefficient cache policies.".into()
    } else {
        let mut detail = String::from(
            "The following resources were associated with ineffficient cache policies:\n",
        );
        for (request, ttl) in misses {
            let wasted = cache_waste(ttl, request.encoded);
            waste.insert(request.id, wasted);
            let _ = write!(
                detail,
                "\n- {}\n  - Cache Time to Live (TTL): {ttl} seconds\n  - Wasted bytes: {}",
                request.reference(),
                bytes(wasted)
            );
        }
        detail.push_str("\n\nA long cache lifetime can speed up repeat visits to your page. [Learn more about caching](https://developer.chrome.com/docs/performance/insights/cache).");
        detail
    };
    insight(
        "Use efficient cache lifetimes",
        "This insight identifies static resources that are not cached effectively by the browser.",
        &detail,
        &byte_savings(&waste, fcp, lcp),
        &[
            "https://developer.chrome.com/docs/performance/insights/cache",
            "https://web.dev/uses-long-cache-ttl/",
        ],
    )
}

pub(super) fn image_delivery(
    events: &[Event],
    requests: &[Request<'_>],
    span: Bounds,
    fcp: Option<&Input>,
    lcp: Option<&Input>,
    scale: f64,
) -> String {
    let mut paints: HashMap<&str, Vec<&Value>> = HashMap::new();
    for event in events.iter().filter(|event| {
        event.name == "PaintImage" && event.ts <= span.end && event.ts + event.dur > span.start
    }) {
        let data = event.data();
        if let Some(url) = data["url"].as_str() {
            paints.entry(url).or_default().push(data);
        }
    }
    let mut results = Vec::new();
    for request in requests.iter().filter(|request| {
        request.overlaps(span) && request.kind() == "Image" && request.mime() != "image/svg+xml"
    }) {
        let url = request.redirects.first().map_or(request.url, |hop| hop.0);
        let dimensions = |data: &Value| {
            data["width"]
                .as_f64()
                .zip(data["height"].as_f64())
                .map(|(width, height)| (width * scale, height * scale))
        };
        let Some((paint, (width, height))) = paints
            .get(url)
            .into_iter()
            .flatten()
            .filter_map(|&paint| Some((paint, dimensions(paint)?)))
            .max_by(|(_, (a, b)), (_, (c, d))| (a * b).total_cmp(&(c * d)))
        else {
            continue;
        };
        let Some((src_width, src_height)) =
            paint["srcWidth"].as_f64().zip(paint["srcHeight"].as_f64())
        else {
            continue;
        };
        let pixels = src_width * src_height;
        if pixels <= 0.0 {
            continue;
        }
        let size = request.decoded.min(request.encoded);
        let mut optimizations = Vec::new();
        if request.mime() == "image/gif" {
            if size > 100.0 * 1024.0 {
                let fraction = (29.1 * request.decoded.log10() - 100.7).round() / 100.0;
                optimizations.push(((size*fraction).round(),"Using video formats instead of GIFs can improve the download size of animated content".to_owned()));
            }
        } else if size / pixels > 2.0 / 12.0 {
            let waste = size - (pixels * 2.0 / 12.0).round();
            let message = if matches!(request.mime(), "image/webp" | "image/avif") {
                "Increasing the image compression factor could improve this image’s download size"
            } else {
                "Using a modern image format (WebP, AVIF) or increasing the image compression could improve this image’s download size"
            };
            optimizations.push((waste, message.into()));
        }
        let compressed = optimizations
            .iter()
            .map(|(bytes, _)| *bytes)
            .fold(0.0, f64::max);
        let mut waste = compressed;
        let excess = 1.0 - width * height / pixels;
        if excess > 0.0 && paint["isCSS"] != true {
            let resized = (size * excess).round();
            let responsive = paint["isPicture"] == true
                || paint["srcsetAttribute"]
                    .as_str()
                    .is_some_and(|v| !v.is_empty());
            if !responsive || resized > 12288.0 {
                waste += ((size - compressed) * excess).round();
                optimizations.push((resized, format!("This image file is larger than it needs to be ({}x{}) for its displayed dimensions ({}x{}). Use responsive images to reduce the image download size.",
                    src_width.round(),src_height.round(),width.round(),height.round())));
            }
        }
        optimizations.retain(|(bytes, _)| *bytes > 4096.0);
        if !optimizations.is_empty() {
            results.push((request, waste, optimizations));
        }
    }
    results.sort_by(|(a, x, _), (b, y, _)| y.total_cmp(x).then(b.decoded.total_cmp(&a.decoded)));
    let mut wasted = HashMap::new();
    let detail = if results.is_empty() {
        "There are no unoptimized images on this page.".into()
    } else {
        let total = results.iter().map(|(_, waste, _)| waste).sum();
        let mut detail = format!(
            "Total potential savings: {}\n\nThe following images could be optimized:",
            bytes(total)
        );
        for (request, waste, messages) in results {
            wasted.insert(request.id, waste);
            let _ = write!(
                detail,
                "\n\n### {}\n- Potential savings: {}\n- Optimizations:",
                request.reference(),
                bytes(waste)
            );
            for (amount, message) in messages {
                let _ = write!(detail, "\n{message} (Est {})", bytes(amount));
            }
        }
        detail
    };
    insight(
        "Improve image delivery",
        "This insight identifies unoptimized images that are downloaded at a much higher resolution than they are displayed. Properly sizing and compressing these assets will decrease their download time, directly improving the perceived page load time and LCP",
        &detail,
        &byte_savings(&wasted, fcp, lcp),
        &[
            "https://developer.chrome.com/docs/performance/insights/image-delivery",
            "https://developer.chrome.com/docs/lighthouse/performance/uses-optimized-images/",
        ],
    )
}

// The identity data is the name/domain projection of the dataset embedded in
// the pinned DevTools 1.14.0 bundle. Keep the exact and wildcard tables separate.
fn entity(url: &str) -> Option<(String, bool)> {
    static ENTITIES: LazyLock<HashMap<&'static str, &'static str>> = LazyLock::new(|| {
        serde_json::from_str::<Vec<(&str, Vec<&str>)>>(include_str!("trace_entities.json"))
            .expect("embedded DevTools entity data")
            .into_iter()
            .flat_map(|(name, domains)| domains.into_iter().map(move |domain| (domain, name)))
            .collect()
    });
    let url = url::Url::parse(url).ok()?;
    let host = url.host_str()?;
    if url.scheme() == "chrome-extension" {
        return Some((host.into(), true));
    }
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    let mut scope = host;
    let mut root = host;
    if host.parse::<std::net::IpAddr>().is_err()
        && let Some((suffix, tld)) = host.rsplit_once('.')
    {
        let labels = if tld.len() == 2
            && matches!(suffix.rsplit('.').next(), Some("gov" | "com" | "co" | "ne"))
        {
            3
        } else {
            2
        };
        root = host
            .rmatch_indices('.')
            .nth(labels - 1)
            .map_or(host, |(dot, _)| &host[dot + 1..]);
    }
    if let Some(name) = ENTITIES.get(host) {
        return Some(((*name).into(), true));
    }
    while let Some((_, parent)) = scope.split_once('.') {
        if parent.len() < root.len() {
            break;
        }
        if let Some(name) = ENTITIES.get(format!("*.{parent}").as_str()) {
            return Some(((*name).into(), true));
        }
        scope = parent;
    }
    ENTITIES.get(format!("*.{root}").as_str()).map_or_else(
        || Some((root.into(), false)),
        |name| Some(((*name).into(), true)),
    )
}

pub(super) fn modern_http(
    requests: &[Request<'_>],
    url: &str,
    span: Bounds,
    fcp: Option<&Input>,
    lcp: Option<&Input>,
) -> String {
    static HTTP1: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"(?i)HTTP/[01][.\d]?").unwrap());
    let first_party = entity(url).map(|(name, _)| name);
    let origins = requests
        .iter()
        .filter(|r| r.overlaps(span))
        .filter_map(|r| {
            let url = url::Url::parse(r.url).ok()?;
            Some((r, url))
        })
        .collect::<Vec<_>>();
    let mut counts = HashMap::new();
    for (request, url) in &origins {
        if !is_static(request)
            || url.host_str().is_some_and(|host| {
                matches!(host, "localhost" | "127.0.0.1") || host.ends_with(".localhost")
            })
        {
            continue;
        }
        if request.decoded < 100.0
            && entity(request.url)
                .is_some_and(|(name, known)| known && first_party.as_ref() != Some(&name))
        {
            continue;
        }
        *counts.entry(url.origin()).or_insert(0usize) += 1;
    }
    let mut seen = HashSet::new();
    let list = origins
        .into_iter()
        .filter_map(|(request, url)| {
            (request.response["fromServiceWorker"] != true
                && HTTP1.is_match(request.protocol())
                && counts.get(&url.origin()).is_some_and(|count| *count >= 6)
                && seen.insert(request.url))
            .then_some(request)
        })
        .collect::<Vec<_>>();
    let estimate = |graph: &Input| {
        if list.is_empty() {
            return Some(0.0);
        }
        let ids = list.iter().map(|r| r.id).collect::<HashSet<_>>();
        graph
            .counterfactual(|request| {
                if ids.contains(request.raw_id.as_str()) {
                    request.protocol = "h2".into();
                }
            })
            .map(|value| (value / 10.0).floor() * 10.0 + 0.0)
    };
    let savings = fcp
        .and_then(estimate)
        .zip(lcp.and_then(estimate))
        .map_or_else(
            || "none".into(),
            |(fcp, lcp)| format!("FCP {fcp} ms, LCP {lcp} ms"),
        );
    let detail = if list.is_empty() {
        "There are no requests that were served over a legacy HTTP protocol.".into()
    } else {
        format!(
            "Here is a list of the network requests that were served over a legacy HTTP protocol:\n{}",
            format_requests(&list, requests, span)
        )
    };
    insight(
        "Modern HTTP",
        "Modern HTTP protocols, such as HTTP/2, are more efficient than older versions like HTTP/1.1 because they allow for multiple requests and responses to be sent over a single network connection, significantly improving page load performance by reducing latency and overhead. This insight identifies requests that can be upgraded to a modern HTTP protocol.\n\nWe apply a conservative approach when flagging HTTP/1.1 usage. This insight will only flag requests that meet all of the following criteria:\n1.  Were served over HTTP/1.1 or an earlier protocol.\n2.  Originate from an origin that serves at least 6 static asset requests, as the benefits of multiplexing are less significant with fewer requests.\n3.  Are not served from 'localhost' or coming from a third-party source, where developers have no control over the server's protocol.\n\nTo pass this insight, ensure your server supports and prioritizes a modern HTTP protocol (like HTTP/2) for static assets, especially when serving a substantial number of them.",
        &detail,
        &savings,
        &[
            "https://developer.chrome.com/docs/performance/insights/modern-http",
            "https://developer.chrome.com/docs/lighthouse/best-practices/uses-http2",
        ],
    )
}

fn invokes_js(name: &str) -> bool {
    matches!(
        name,
        "RunMicrotasks"
            | "FunctionCall"
            | "EvaluateScript"
            | "EventDispatch"
            | "V8.Execute"
            | "V8Console::runTask"
    ) || name.starts_with("v8")
        || name.starts_with("V8")
}

fn visible_entry(name: &str) -> bool {
    static VISIBLE: LazyLock<HashSet<&str>> =
        LazyLock::new(|| include_str!("trace_visible_events.txt").lines().collect());
    VISIBLE.contains(name)
}

pub(super) fn keeps(event: &Event) -> bool {
    invokes_js(&event.name)
        || visible_entry(&event.name)
        || (event.ph == "X"
            && event.dur > 0.0
            && event
                .category
                .split(',')
                .any(|cat| matches!(cat, "devtools.timeline" | "toplevel")))
}

pub(super) fn forced_reflow(events: &[Event], frame: &str, span: Bounds) -> String {
    const DESCRIPTION: &str = "A forced reflow occurs when JavaScript queries geometric properties (such as `offsetWidth`) after styles have been invalidated by a change to the DOM state. This can result in poor performance. Learn more about [forced reflows](https://developer.chrome.com/docs/performance/insights/forced-reflow) and possible mitigations.";
    #[derive(Default)]
    struct Stack<'a> {
        complete: Vec<&'a Event>,
        js: Vec<&'a Event>,
        pending: Vec<(&'a Event, Option<&'a Value>)>,
    }
    let mut stacks: HashMap<(u64, u64), Stack<'_>> = HashMap::new();
    let mut findings = Vec::new();
    for event in events
        .iter()
        .filter(|event| event.ts <= span.end && event.ph == "X" && event.dur > 0.0)
    {
        let stack = stacks.entry((event.pid, event.tid)).or_default();
        for list in [&mut stack.complete, &mut stack.js] {
            while list
                .last()
                .is_some_and(|previous| event.ts > previous.ts + previous.dur)
            {
                list.pop();
            }
        }
        if invokes_js(&event.name) {
            stack.js.push(event);
        }
        let parent = stack
            .complete
            .last()
            .filter(|parent| parent.name == "FunctionCall")
            .map(|parent| parent.data())
            .filter(|data| data["scriptId"] != Value::Null && data["functionName"].is_string());
        stack.complete.push(event);
        if !stack.js.is_empty() && matches!(event.name.as_str(), "Layout" | "UpdateLayoutTree") {
            stack.pending.push((event, parent));
        } else if stack.complete.len() == 1 {
            if stack
                .pending
                .iter()
                .map(|(event, _)| event.dur)
                .sum::<f64>()
                >= 30_000.0
            {
                findings.append(&mut stack.pending);
            } else {
                stack.pending.clear();
            }
        }
    }
    findings.sort_by_key(|(event, _)| event.raw_index);
    let mut causes = Vec::new();
    let mut functions = Vec::new();
    let add = |rows: &mut Vec<(String, String, f64)>, call: Option<&Value>, duration, adjust| {
        let field = |call: &Value, key| {
            let value = &call[key];
            value.as_str().map(str::to_owned).unwrap_or_else(|| {
                if value.is_null() {
                    "undefined".into()
                } else {
                    value.to_string()
                }
            })
        };
        let (key, label) = call.map_or_else(
            || ("UNATTRIBUTED".into(), "[unattributed]".into()),
            |call| {
                let loc = |key| {
                    call[key].as_i64().map_or("undefined".into(), |pos| {
                        if adjust && pos != 0 {
                            (pos - 1).to_string()
                        } else {
                            pos.to_string()
                        }
                    })
                };
                let (line, column) = (loc("lineNumber"), loc("columnNumber"));
                let key = format!("{}:{line}:{column}", field(call, "scriptId"));
                let name = call["functionName"]
                    .as_str()
                    .filter(|name| !name.is_empty())
                    .unwrap_or("(anonymous)");
                let label = call["url"]
                    .as_str()
                    .filter(|url| !url.is_empty())
                    .map_or_else(
                        || format!("{name} @ unknown location"),
                        |url| format!("{name} @ {url}:{line}:{column}"),
                    );
                (key, label)
            },
        );
        if let Some((_, _, total)) = rows.iter_mut().find(|(id, _, _)| *id == key) {
            *total += duration;
        } else {
            rows.push((key, label, duration));
        }
    };
    for (event, parent) in findings {
        if event.args["beginData"]["frame"]
            .as_str()
            .or_else(|| event.frame())
            != Some(frame)
            || event.ts + event.dur <= span.start
        {
            continue;
        }
        let call = [
            &event.data()["stackTrace"],
            &event.args["stackTrace"],
            &event.args["beginData"]["stackTrace"],
        ]
        .into_iter()
        .find_map(|list| list.as_array().and_then(|list| list.first()));
        add(&mut causes, call, event.dur, true);
        if let Some(parent) = parent {
            add(&mut functions, Some(parent), event.dur, false);
        }
    }
    let mut detail = format!("{DESCRIPTION}\n\n");
    if causes.is_empty() {
        detail.push_str("The forced reflow checks revealed no problems.");
    } else {
        detail.push_str("The forced reflow checks revealed one or more problems.\n\n");
        if let Some((_, label, sum)) = functions.iter().rev().max_by(|a, b| a.2.total_cmp(&b.2)) {
            let _ = write!(
                detail,
                "The following is the top function call that caused forced reflow(s):\n\n - {label}\n\nTotal reflow time: {}\n",
                millis(sum / 1000.0)
            );
        } else {
            detail.push_str("No top-level functions causing forced reflows were identified.\n");
        }
        detail.push_str("\nCall frames that trigger reflow (including total time):\n");
        for (_, label, duration) in causes {
            let _ = write!(detail, "\n - {} in {label}", millis(duration / 1000.0));
        }
    }
    insight(
        "Forced reflow",
        "This insight identifies forced synchronous layouts (also known as forced reflows) and layout thrashing caused by JavaScript accessing layout properties at suboptimal points in time.",
        &detail,
        "none",
        &[
            "https://developer.chrome.com/docs/performance/insights/forced-reflow",
            "https://developers.google.com/web/fundamentals/performance/rendering/avoid-large-complex-layouts-and-layout-thrashing#avoid-forced-synchronous-layouts",
        ],
    )
}

pub(super) fn third_parties(
    events: &[Event],
    requests: &[Request<'_>],
    nav: &Event,
    url: &str,
    span: Bounds,
) -> String {
    let first_party = entity(url).map(|(name, _)| name);
    let thread = events
        .iter()
        .find(|event| {
            event.pid == nav.pid
                && event.name == "thread_name"
                && event.args["name"] == "CrRendererMain"
        })
        .map(|event| event.tid);
    let mut totals = Vec::<(String, f64, f64)>::new();
    let mut record = |source: &str, transfer: f64, duration: f64| {
        let Some((name, _)) = entity(source).filter(|(name, _)| first_party.as_ref() != Some(name))
        else {
            return;
        };
        if let Some((_, bytes, cpu)) = totals.iter_mut().find(|(key, _, _)| *key == name) {
            *bytes += transfer;
            *cpu += duration;
        } else {
            totals.push((name, transfer, duration));
        }
    };
    if let Some(thread) = thread {
        for request in requests
            .iter()
            .filter(|r| r.sent.pid == nav.pid && r.sent.tid == thread && r.overlaps(span))
        {
            record(request.url, request.encoded, 0.0);
        }
        let mut stack = Vec::<(&Event, f64, f64)>::new();
        for event in events.iter().filter(|e| {
            e.pid == nav.pid
                && e.tid == thread
                && e.dur > 0.0
                && e.ts < span.end
                && e.ts + e.dur > span.start
                && visible_entry(&e.name)
        }) {
            let end = (event.ts + event.dur).min(span.end);
            let start = event.ts.max(span.start);
            while stack
                .last()
                .is_some_and(|(_, limit, _)| start >= *limit || end > *limit)
            {
                let (completed, _, own) = stack.pop().expect("nonempty trace stack");
                if let Some(url) = event_url(completed) {
                    record(url, 0.0, own / 1000.0);
                }
            }
            if let Some((_, _, self_time)) = stack.last_mut() {
                *self_time = (0.0f64).max(*self_time - (end - start));
            }
            stack.push((event, end, end - start));
        }
        for (event, _, own) in stack.into_iter().rev() {
            if let Some(url) = event_url(event) {
                record(url, 0.0, own / 1000.0);
            }
        }
    }
    let mut detail = String::new();
    if totals.is_empty() {
        detail.push_str("No 3rd party scripts were found on this page.");
    } else {
        totals.sort_by(|a, b| b.1.total_cmp(&a.1));
        detail.push_str(
            "The following list contains the largest transfer sizes by a 3rd party script:\n\n",
        );
        for (name, transfer, _) in &totals {
            if *transfer > 0.0 {
                let _ = writeln!(detail, "- {name}: {}", bytes(*transfer));
            }
        }
        totals.sort_by(|a, b| b.2.total_cmp(&a.2));
        detail.push_str("\nThe following list contains the largest amount spent by a 3rd party script on the main thread:\n\n");
        for (name, _, duration) in totals {
            if duration > 0.0 {
                let _ = writeln!(detail, "- {name}: {}", millis(duration));
            }
        }
        detail.push_str("\n3rd party code can significantly impact load performance. [Reduce and defer loading of 3rd party code](https://developer.chrome.com/docs/performance/insights/third-parties) to prioritize your page’s content.");
    }
    insight(
        "3rd parties",
        "This insight analyzes the performance impact of resources loaded from third-party servers and aggregates the performance cost, in terms of download transfer sizes and total amount of time that third party scripts spent executing on the main thread.",
        &detail,
        "none",
        &[
            "https://developer.chrome.com/docs/performance/insights/third-parties",
            "https://web.dev/articles/optimizing-content-efficiency-loading-third-party-javascript/",
        ],
    )
}

fn event_url(event: &Event) -> Option<&str> {
    let data = event.data();
    match event.name.as_str() {
        "ParseAuthorStyleSheet" => data["styleSheetUrl"].as_str(),
        "ParseHTML" => event.args["beginData"]["url"].as_str(),
        _ => data["stackTrace"][0]["url"]
            .as_str()
            .or_else(|| data["url"].as_str()),
    }
}

pub(super) fn network_dependency_tree(
    events: &[Event],
    requests: &[Request<'_>],
    nav: &Event,
    span: Bounds,
    input: Option<&Input>,
    pessimistic: Option<&Input>,
) -> String {
    use super::super::lantern_replay::Work;
    use std::collections::VecDeque;
    #[derive(Default)]
    struct Branch<'a> {
        request: Option<&'a Request<'a>>,
        latency: f64,
        children: Vec<Branch<'a>>,
    }

    impl<'a> Branch<'a> {
        fn add_path(&mut self, requests: &[&'a Request<'a>], origin: f64) {
            let mut branch = self;
            for &request in requests {
                let index = branch
                    .children
                    .iter()
                    .position(|entry| entry.request.is_some_and(|r| r.id == request.id))
                    .unwrap_or_else(|| {
                        branch.children.push(Branch {
                            request: Some(request),
                            latency: request.processed - origin,
                            children: Vec::new(),
                        });
                        branch.children.len() - 1
                    });
                branch = &mut branch.children[index];
            }
        }

        fn sort(&mut self) -> f64 {
            let mut branches = std::mem::take(&mut self.children)
                .into_iter()
                .map(|mut branch| {
                    let duration = branch.sort();
                    (duration, branch)
                })
                .collect::<Vec<_>>();
            branches.sort_by(|a, b| b.0.total_cmp(&a.0));
            let max = branches
                .first()
                .map_or(self.latency, |(duration, _)| *duration);
            self.children = branches.into_iter().map(|(_, branch)| branch).collect();
            max
        }

        fn write(&self, output: &mut String, depth: usize, longest: &[&str]) {
            for child in &self.children {
                let Some(request) = child.request else {
                    continue;
                };
                let on_path = longest.first() == Some(&request.id);
                let marker = if on_path { " (longest chain)" } else { "" };
                let _ = writeln!(
                    output,
                    "{}- {} ({}){marker}",
                    "  ".repeat(depth),
                    request.reference(),
                    millis(child.latency / 1000.0)
                );
                child.write(output, depth + 1, if on_path { &longest[1..] } else { &[] });
            }
        }
    }

    let nav_id = nav.data()["navigationId"].as_str().unwrap_or_default();
    let map = requests
        .iter()
        .map(|r| (r.id, r))
        .collect::<HashMap<_, _>>();
    let critical = |r: &&Request<'_>| {
        r.id == nav_id
            || (r.sent.data()["isLinkPreload"] != true
                && !matches!(r.kind(), "Image" | "XHR" | "Fetch" | "EventSource")
                && !r.mime().starts_with("image/")
                && (r.kind() != "Document" || r.sent.frame() == nav.frame())
                && (r.sent.data()["initiator"]["url"].is_string()
                    || r.sent.data()["stackTrace"][0]["url"].is_string())
                && (r.blocking() || matches!(r.priority, "VeryHigh" | "High" | "Medium")))
    };
    let mut root = Branch::default();
    let mut max = 0.0;
    let mut longest = Vec::new();
    let mut has_chain = false;
    if let Some(input) = input {
        let nodes = input
            .nodes
            .iter()
            .map(|node| (node.id.as_str(), node))
            .collect::<HashMap<_, _>>();
        let initial = input.root.as_str();
        let mut enqueued = HashSet::from([initial]);
        let mut visited = HashSet::new();
        let mut queue = VecDeque::from([(initial, Some(Vec::new()))]);
        while let Some((id, mut path)) = queue.pop_front() {
            let Some(node) = nodes.get(id) else {
                continue;
            };
            visited.insert(id);
            if let Work::Request(request) = &node.work
                && let Some(ancestors) = &mut path
            {
                if let Some(raw) = map
                    .get(request.raw_id.as_str())
                    .copied()
                    .filter(critical)
                    .filter(|_| !request.non_network)
                {
                    ancestors.push(raw);
                    if ancestors.len() >= 2 {
                        has_chain = true;
                    }
                    let first = ancestors[0].start;
                    let duration = raw.processed - first;
                    if duration > max {
                        max = duration;
                        longest = ancestors.iter().map(|r| r.id).collect();
                    }
                    root.add_path(ancestors, first);
                } else {
                    path = None;
                }
            }
            for dependent in &node.dependents {
                let dependent = dependent.as_str();
                if nodes.get(dependent).is_some_and(|child| {
                    child
                        .dependencies
                        .iter()
                        .all(|parent| visited.contains(parent.as_str()))
                }) && enqueued.insert(dependent)
                {
                    queue.push_back((dependent, path.clone()));
                }
            }
        }
    }
    root.sort();
    let mut detail = if has_chain {
        "The network dependency tree checks found one or more problems.\n\n".to_owned()
    } else {
        "The network dependency tree checks revealed no problems, but optimization suggestions may be available.\n\n".to_owned()
    };
    if root.children.is_empty() {
        detail.push_str("No rendering tasks impacted by network dependencies.\n\n");
    } else {
        let _ = write!(
            detail,
            "Max critical path latency is {}\n\nThe following is the critical request chain:\n",
            millis(max / 1000.0)
        );
        root.write(&mut detail, 0, &longest);
        detail.push('\n');
    }
    let documentation =
        "https://developer.chrome.com/docs/lighthouse/performance/uses-rel-preconnect/";
    let mut candidates = Vec::new();
    if let Some(graph) = pessimistic
        && let Some(document) = map.get(nav_id)
        && let Ok(document_url) = url::Url::parse(document.url)
    {
        let ids = graph
            .nodes
            .iter()
            .filter_map(|node| match &node.work {
                Work::Request(request) => Some(request.raw_id.as_str()),
                Work::Cpu { .. } => None,
            })
            .collect::<HashSet<_>>();
        let mut origins = HashSet::new();
        for request in requests
            .iter()
            .filter(|r| r.overlaps(span) && ids.contains(r.id))
        {
            let Ok(url) = url::Url::parse(request.url) else {
                continue;
            };
            let origin = url.origin();
            if !matches!(origin, url::Origin::Tuple(..))
                || origin == document_url.origin()
                || (request.requested - document.finish).max(0.0) >= 15_000_000.0
                || initiators(request, requests).last() == Some(&document.url)
            {
                continue;
            }
            let timing = &request.response["timing"];
            let Some((connect_start, connect_end)) = timing["connectStart"]
                .as_f64()
                .zip(timing["connectEnd"].as_f64())
                .filter(|&(start, end)| start >= 0.0 && end >= 0.0)
            else {
                continue;
            };
            let (Some(dns_start), Some(dns_end)) =
                (timing["dnsStart"].as_f64(), timing["dnsEnd"].as_f64())
            else {
                continue;
            };
            if dns_end == dns_start && connect_end == connect_start
                || !origins.insert(origin.clone())
            {
                continue;
            }
            let origin = origin.ascii_serialization();
            let baseline = graph.options.rtt
                + graph
                    .options
                    .additional_rtt_by_origin
                    .get(&origin)
                    .copied()
                    .unwrap_or_default();
            let handshake = if url.scheme() == "https" {
                baseline * 2.0
            } else {
                baseline
            };
            let savings = handshake.min((request.requested - document.finish) / 1000.0 + dns_start);
            if savings >= 50.0 {
                candidates.push((origin, savings));
            }
        }
        candidates.sort_by(|a, b| b.1.total_cmp(&a.1));
        candidates.truncate(4);
    }
    let mut preconnects = events
        .iter()
        .filter(|event| event.name == "LinkPreconnect")
        .filter_map(|event| Some((event.data()["url"].as_str()?, "DOM", None)))
        .collect::<Vec<_>>();
    if let Some(document) = map.get(nav_id) {
        for (_, value) in document
            .headers()
            .filter(|(name, _)| name.eq_ignore_ascii_case("link"))
        {
            let mut cursor = value;
            while let Some(close) = cursor.find('>') {
                let next = cursor[close..]
                    .find(',')
                    .map_or(cursor.len(), |index| close + index);
                let tag = cursor[..next].trim();
                if let Some((url, options)) =
                    tag.strip_prefix('<').and_then(|tag| tag.split_once('>'))
                    && options
                        .split(';')
                        .filter_map(|item| item.split_once('='))
                        .any(|(key, value)| {
                            key.trim().eq_ignore_ascii_case("rel")
                                && value.trim().trim_matches('"') == "preconnect"
                        })
                {
                    preconnects.push((url.trim(), "ResponseHeader", Some(tag)));
                }
                if next == cursor.len() {
                    break;
                }
                cursor = &cursor[next + 1..];
            }
        }
    }
    if preconnects.is_empty() {
        detail.push_str("No origins were preconnected.");
    } else {
        let _ = write!(
            detail,
            "Preconnected origins:\n[preconnect]({documentation}) hints help the browser establish a connection earlier in the page load, saving time when the first request for that origin is made. The following are the origins that the page preconnected to.\n"
        );
        for (url, source, header) in &preconnects {
            let _ = write!(detail, "\n  - {url}\n    - Source: '{source}'");
            if let Some(header) = header {
                let _ = write!(detail, "\n   - Header: '{header}'");
            }
            let origin = url::Url::parse(url).ok().map(|url| url.origin());
            if !requests
                .iter()
                .filter(|r| r.overlaps(span))
                .filter_map(|r| url::Url::parse(r.url).ok())
                .any(|url| Some(url.origin()) == origin)
            {
                detail.push_str("\n   - Warning: Unused preconnect. Only use `preconnect` for origins that the page is likely to request.");
            }
            if origin.is_some_and(|origin| {
                candidates
                    .iter()
                    .any(|(key, _)| *key == origin.ascii_serialization())
            }) {
                detail.push_str("\n   - Warning: Unused preconnect. Check that the `crossorigin` attribute is used properly.");
            }
        }
        if preconnects.len() > 4 {
            detail.push_str("\n\n**Warning**: More than 4 `preconnect` connections were found. These should be used sparingly and only to the most important origins.");
        }
    }
    if preconnects.len() < 4 && !candidates.is_empty() {
        let _ = write!(
            detail,
            "\n\nPreconnect candidates:\nAdd [preconnect]({documentation}) hints to your most important origins, but try to use no more than 4\n"
        );
        for (origin, savings) in candidates {
            let _ = write!(
                detail,
                "\nAdding [preconnect] to origin '{origin}' would save {}.",
                millis(savings)
            );
        }
    }
    insight(
        "Network dependency tree",
        "This insight analyzes the network dependency tree to identify:\n- The maximum critical path latency (the longest chain of network requests that the browser must download before it can render the page).\n- Whether current [preconnect] tags are appropriate, according to the following rules:\n   1. They should all be in use (no unnecessary preconnects).\n   2. All preconnects should specify cross-origin correctly.\n   3. The maximum of 4 preconnects should be respected.\n- Opportunities to add [preconnect] for a faster loading experience.",
        &detail,
        "none",
        &[
            "https://developer.chrome.com/docs/performance/insights/network-dependency-tree",
            "https://web.dev/learn/performance/understanding-the-critical-path",
            documentation,
        ],
    )
}
