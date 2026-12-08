use std::{collections::HashMap, fmt::Write, sync::LazyLock};

#[cfg(test)]
use std::collections::BTreeMap;

#[cfg(test)]
use base64::{Engine, engine::general_purpose::STANDARD};
use regex::Regex;
#[cfg(test)]
use serde::Deserialize;
use serde_json::Value;
#[cfg(test)]
use url::Url;

use super::super::lantern_replay::Input;
use super::{Bounds, Event, Network, extended, polyfills};

pub(super) const LEGACY: &str = "LegacyJavaScript";
pub(super) const DUPLICATES: &str = "DuplicatedJavaScript";
const RUNDOWN: &str = "disabled-by-default-devtools.v8-source-rundown";
const SOURCES: &str = "disabled-by-default-devtools.v8-source-rundown-sources";
const TARGET: &str = "disabled-by-default-devtools.target-rundown";
const MAX_SOURCE: usize = 2 * 1024 * 1024;
#[cfg(test)]
const MAX_MAP: usize = 512 * 1024;

pub(super) struct Insights {
    pub legacy: Option<String>,
    #[cfg(test)]
    pub inline_duplicate_findings: Vec<(String, usize)>,
}

#[derive(Default)]
struct Script<'a> {
    frame: Option<&'a str>,
    url: Option<&'a str>,
    #[cfg(test)]
    source_map: Option<&'a str>,
    timestamp: f64,
    content: String,
    incomplete: bool,
}

pub(super) struct Catalog<'a> {
    scripts: HashMap<(&'a str, String), Script<'a>>,
    isolate_frames: HashMap<&'a str, &'a str>,
}

pub(super) fn keeps(event: &Event) -> bool {
    matches!(
        (event.category.as_str(), event.name.as_str()),
        (RUNDOWN, "ScriptCatchup") | (SOURCES, "ScriptCatchup" | "LargeScriptCatchup")
    ) || (event.category == TARGET && event.data()["scriptId"] != Value::Null)
        || (event.name == "FunctionCall"
            && event.data()["isolate"].is_string()
            && event.data()["frame"].is_string())
}

impl<'a> Catalog<'a> {
    pub(super) fn read(events: &'a [Event]) -> Self {
        let mut scripts: HashMap<(&str, String), Script<'_>> = HashMap::new();
        let mut isolate_frames = HashMap::new();
        for event in events.iter().filter(|event| keeps(event)) {
            let data = event.data();
            let Some(isolate) = data["isolate"].as_str() else {
                continue;
            };
            if event.name == "FunctionCall" {
                if let Some(frame) = data["frame"].as_str() {
                    isolate_frames.insert(isolate, frame);
                }
                continue;
            }
            let id = &data["scriptId"];
            let Some(id) = id
                .as_str()
                .map(str::to_owned)
                .or_else(|| id.as_u64().map(|id| id.to_string()))
            else {
                continue;
            };
            let script = scripts.entry((isolate, id)).or_default();
            match event.category.as_str() {
                TARGET => {
                    script.frame = data["frame"].as_str().filter(|frame| !frame.is_empty());
                    script.timestamp = event.ts;
                }
                RUNDOWN => {
                    script.url = data["url"].as_str();
                    #[cfg(test)]
                    {
                        script.source_map = data["sourceMapUrl"].as_str();
                    }
                    script.timestamp = event.ts;
                }
                SOURCES => {
                    if let Some(part) = data["sourceText"].as_str() {
                        if event.name == "ScriptCatchup" {
                            script.content.clear();
                            script.incomplete = false;
                        }
                        if script.content.len() + part.len() > MAX_SOURCE {
                            script.incomplete = true;
                            script.content.clear();
                        } else if !script.incomplete {
                            script.content.push_str(part);
                        }
                    }
                }
                _ => {}
            }
        }
        Self {
            scripts,
            isolate_frames,
        }
    }

    pub(super) fn insights(
        &self,
        requests: &HashMap<&str, Network<'_>>,
        frame: &str,
        span: Bounds,
        fcp: Option<&Input>,
        lcp: Option<&Input>,
    ) -> Insights {
        let mut requests_by_url = HashMap::new();
        for (url, timestamp, request) in requests.values().filter_map(|request| {
            let event = request.sends.last()?;
            let url = event.data()["url"].as_str()?;
            (event.frame() == Some(frame) && span.contains(event.ts))
                .then_some((url, event.ts, request))
        }) {
            let selected = requests_by_url.entry(url).or_insert((timestamp, request));
            if timestamp < selected.0 {
                *selected = (timestamp, request);
            }
        }
        let scripts: Vec<_> = self
            .scripts
            .iter()
            .filter_map(|((isolate, _), script)| {
                let url = script.url?;
                let request = requests_by_url.get(url).map(|entry| entry.1);
                let belongs = script
                    .frame
                    .or_else(|| self.isolate_frames.get(isolate).copied())
                    == Some(frame);
                (belongs
                    && !script.incomplete
                    && !script.content.is_empty()
                    && !url.starts_with("chrome-extension:")
                    && (span.contains(script.timestamp) || request.is_some()))
                .then_some((script, url, request.and_then(transfer_ratio)))
            })
            .collect();
        Insights {
            legacy: Some(legacy(&scripts, requests, fcp, lcp)),
            #[cfg(test)]
            inline_duplicate_findings: duplicates(&scripts),
        }
    }
}

fn transfer_ratio(request: &Network<'_>) -> Option<f64> {
    let response = request.response?;
    let encoded = |name: &str, value: &str| {
        [
            "content-encoding",
            "x-content-encoding-over-network",
            "x-original-content-encoding",
        ]
        .iter()
        .any(|key| name.eq_ignore_ascii_case(key))
            && value.split(',').any(|item| {
                matches!(
                    item.trim().to_ascii_lowercase().as_str(),
                    "gzip" | "br" | "deflate" | "zstd"
                )
            })
    };
    let encoding = response.data()["responseHeaders"]
        .as_array()
        .is_some_and(|headers| {
            headers.iter().any(|header| {
                header["name"]
                    .as_str()
                    .zip(header["value"].as_str())
                    .is_some_and(|(name, value)| encoded(name, value))
            })
        })
        || response.data()["headers"]
            .as_object()
            .is_some_and(|headers| {
                headers
                    .iter()
                    .any(|(name, value)| value.as_str().is_some_and(|value| encoded(name, value)))
            });
    let raw_headers = response.data()["headers"].as_array();
    let encoding = encoding
        || raw_headers.is_some_and(|headers| {
            headers.iter().any(|header| {
                header["name"]
                    .as_str()
                    .zip(header["value"].as_str())
                    .is_some_and(|(key, value)| encoded(key, value))
            })
        });
    let finish = request.finish?.data();
    let decoded = finish["decodedBodyLength"].as_f64()?;
    let size = finish["encodedDataLength"].as_f64()?;
    let cached = raw_headers.is_some()
        && finish["didFail"] != true
        && (response.data()["statusCode"] == 304 || size / decoded < 0.01);
    if decoded <= 0.0 {
        return Some(1.0);
    }
    Some(if cached {
        (decoded * 0.33).round() / decoded
    } else if encoding && size > 0.0 {
        size / decoded
    } else {
        1.0
    })
}

type ScriptInputs<'a> = [(&'a Script<'a>, &'a str, Option<f64>)];

fn legacy_matches(content: &str) -> (Vec<(&'static str, usize)>, usize) {
    static HELPERS: LazyLock<[Regex; 2]> = LazyLock::new(|| {
        [
            Regex::new(r"regeneratorRuntime\(?\)?\.a?wrap").expect("static Babel pattern"),
            Regex::new(r"\.apply\(void 0,\s?_toConsumableArray").expect("static Babel pattern"),
        ]
    });
    let matches = [
        (
            "@babel/plugin-transform-classes",
            content.find("Cannot call a class as a function"),
            983 + content.matches("_classCallCheck").count() * 17,
        ),
        (
            "@babel/plugin-transform-regenerator",
            content
                .find("Generator is already running")
                .into_iter()
                .chain(content.find("regeneratorRuntime"))
                .min(),
            HELPERS[0].find_iter(content).count() * 80,
        ),
        (
            "@babel/plugin-transform-spread",
            content.find("Invalid attempt to spread non-iterable instance"),
            1169 + HELPERS[1].find_iter(content).count() * 20,
        ),
    ];
    let (mut details, mut wasted) = polyfills::matches(content);
    for (name, position, bytes) in matches {
        if let Some(position) = position {
            details.push((name, position));
            wasted += bytes;
        }
    }
    details.sort_by_key(|&(name, _)| name);
    (details, wasted)
}

#[test]
fn legacy_transforms_and_polyfills_match_the_pinned_detector() {
    let source = format!(
        "\"Generator is already running\";{};\"Invalid attempt to spread non-iterable instance\";{};Array.from = function(){{}};require(\"es.promise.any\");",
        "regeneratorRuntime.wrap(1);".repeat(74),
        ".apply(void 0,_toConsumableArray".repeat(210),
    );
    let (matches, bytes) = legacy_matches(&source);
    assert_eq!(
        matches,
        [
            ("@babel/plugin-transform-regenerator", 1),
            ("@babel/plugin-transform-spread", 2031),
            ("Array.from", 8801),
            ("Promise.any", 8836),
        ]
    );
    assert_eq!(bytes, 54_192);
    assert_eq!(legacy_matches("Array.from(items)"), (Vec::new(), 0));
}

fn legacy(
    scripts: &ScriptInputs<'_>,
    raw: &HashMap<&str, Network<'_>>,
    fcp: Option<&Input>,
    lcp: Option<&Input>,
) -> String {
    let mut findings = Vec::new();
    for (script, url, ratio) in scripts {
        let content = script.content.as_str();
        if content.encode_utf16().count() < 5000 {
            continue;
        }
        let (details, wasted) = legacy_matches(content);
        if wasted >= 5000 {
            findings.push((
                url,
                script.timestamp,
                content,
                (wasted as f64 * ratio.unwrap_or(1.0)).round() as usize,
                details,
            ));
        }
    }
    findings.sort_by(|(a, ta, _, size_a, _), (b, tb, _, size_b, _)| {
        size_b.cmp(size_a).then(ta.total_cmp(tb)).then(a.cmp(b))
    });
    let requests = extended::requests(raw);
    let request_by_url = requests
        .iter()
        .rev()
        .map(|request| (request.url, request))
        .collect::<HashMap<_, _>>();
    let mut waste = HashMap::new();
    let detail = if findings.is_empty() {
        "There is no significant amount of legacy JavaScript on the page.".to_owned()
    } else {
        let count = findings.len();
        let rows = findings
            .into_iter()
            .map(|(url, _, content, size, details)| {
                let reference = request_by_url.get(url).map_or_else(
                    || url.to_string(),
                    |request| {
                        waste.insert(request.id, size as f64);
                        request.reference()
                    },
                );
                let mut row =
                    format!("\n- Script: {reference} - Wasted bytes: {size} bytes\nMatches:");
                for (name, position) in details {
                    let prefix = &content[..position];
                    let line = prefix.bytes().filter(|&byte| byte == b'\n').count();
                    let column = prefix
                        .rsplit('\n')
                        .next()
                        .unwrap_or_default()
                        .encode_utf16()
                        .count();
                    let _ = write!(row, "\nLine: {line}, Column: {column}, Name: {name}");
                }
                row
            })
            .collect::<Vec<_>>()
            .join("\n");
        format!("Total legacy JavaScript: {count} files.\n\nLegacy JavaScript by file:\n{rows}")
    };
    extended::insight(
        "Legacy JavaScript",
        "This insight identified legacy JavaScript in your application's modules that may be creating unnecessary code.\n\nPolyfills and transforms enable older browsers to use new JavaScript features. However, many are not necessary for modern browsers. Consider modifying your JavaScript build process to not transpile Baseline features, unless you know you must support older browsers.",
        &detail,
        &extended::byte_savings(&waste, fcp, lcp),
        &[
            "https://developer.chrome.com/docs/performance/insights/legacy-javascript",
            "https://web.dev/articles/baseline-and-polyfills",
            "https://philipwalton.com/articles/the-state-of-es5-on-the-web/",
        ],
    )
}

pub(super) const DUPLICATES_SUMMARY: &str = "This insight identifies large, duplicated JavaScript modules that are present in your application and create redundant code.\n  This wastes network bandwidth and slows down your page, as the user's browser must download and process the same code multiple times.";
pub(super) const DUPLICATES_NO_FINDINGS: &str =
    "There is no duplicated JavaScript in the page modules";

pub(super) fn public_duplicates() -> String {
    // Chrome DevTools MCP 1.14.0 does not supply a source map resolver to
    // its public trace parser, even when the raw trace carries inline maps.
    format!(
        "## Insight Title: Duplicated JavaScript\n\n## Insight Summary:\n{DUPLICATES_SUMMARY}\n\n## Detailed analysis:\n{DUPLICATES_NO_FINDINGS}\n\n## Estimated savings: FCP 0 ms, LCP 0 ms\n\n## External resources:\n- https://developer.chrome.com/docs/performance/insights/duplicated-javascript"
    )
}

#[cfg(test)]
#[derive(Deserialize)]
struct SourceMap {
    version: u8,
    #[serde(default, rename = "sourceRoot")]
    source_root: String,
    sources: Vec<String>,
    mappings: String,
}

#[cfg(test)]
fn inline_sizes(map: &str, script_url: &str, content: &str) -> Option<BTreeMap<String, usize>> {
    let (media, encoded) = map.split_once(',')?;
    if encoded.len() > MAX_MAP
        || media.split(';').next() != Some("data:application/json")
        || !media.ends_with(";base64")
    {
        return None;
    }
    let map: SourceMap = serde_json::from_slice(&STANDARD.decode(encoded).ok()?).ok()?;
    if map.version != 3 {
        return None;
    }
    let script = Url::parse(script_url).ok()?;
    let base = if map.source_root.is_empty() {
        script
    } else {
        script
            .join(&format!("{}/", map.source_root.trim_end_matches('/')))
            .ok()?
    };
    let mut source_index = 0i64;
    let mut sizes = BTreeMap::<usize, usize>::new();
    let mut content_lines = content.split('\n');
    for line in map.mappings.split(';') {
        let line_length = content_lines.next()?.encode_utf16().count();
        let mut column = 0usize;
        let mut previous: Option<(usize, Option<usize>)> = None;
        for segment in line.split(',').filter(|segment| !segment.is_empty()) {
            let mut values = segment.bytes();
            column = column.checked_add(usize::try_from(decode_vlq(&mut values)?).ok()?)?;
            if column > line_length {
                return None;
            }
            if let Some((start, Some(source))) = previous {
                *sizes.entry(source).or_default() += column - start;
            }
            let source = if values.len() == 0 {
                None
            } else {
                source_index = source_index.checked_add(decode_vlq(&mut values)?)?;
                decode_vlq(&mut values)?; // Original line.
                decode_vlq(&mut values)?; // Original column.
                if values.len() != 0 {
                    decode_vlq(&mut values)?; // Optional name.
                }
                if values.len() != 0 {
                    return None;
                }
                let source = usize::try_from(source_index).ok()?;
                map.sources.get(source)?;
                Some(source)
            };
            previous = Some((column, source));
        }
        if let Some((start, Some(source))) = previous {
            *sizes.entry(source).or_default() += line_length - start + 1;
        }
    }
    let mut resolved = BTreeMap::new();
    for (source, size) in sizes {
        let source = &map.sources[source];
        if source.contains("webpack/bootstrap")
            || source.contains("(webpack)/buildin")
            || source.contains("external ")
        {
            continue;
        }
        let absolute = base.join(source.trim_end_matches('?')).ok()?;
        let source = absolute.as_str();
        let source = source
            .rfind("node_modules/")
            .map_or(source, |index| &source[index..]);
        *resolved.entry(source.to_owned()).or_default() += size;
    }
    Some(resolved)
}

#[cfg(test)]
fn decode_vlq(bytes: &mut std::str::Bytes<'_>) -> Option<i64> {
    let mut value = 0u32;
    for offset in (0..30).step_by(5) {
        let digit = match bytes.next()? {
            byte @ b'A'..=b'Z' => byte - b'A',
            byte @ b'a'..=b'z' => byte - b'a' + 26,
            byte @ b'0'..=b'9' => byte - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        value |= u32::from(digit & 31) << offset;
        if digit & 32 == 0 {
            let amount = i64::from(value >> 1);
            return Some(if value & 1 == 0 { amount } else { -amount });
        }
    }
    None
}

#[cfg(test)]
fn duplicate_sizes(sources: BTreeMap<String, Vec<usize>>) -> Vec<(String, usize)> {
    let mut result = Vec::new();
    for (source, mut sizes) in sources {
        sizes.sort_unstable_by(|a, b| b.cmp(a));
        let largest = sizes[0];
        let waste = sizes
            .into_iter()
            .skip(1)
            .filter(|size| *size >= 512 && *size as f64 >= largest as f64 * 0.1)
            .sum::<usize>();
        if waste != 0 {
            result.push((source, waste));
        }
    }
    result.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    result
}

#[cfg(test)]
fn duplicates(scripts: &ScriptInputs<'_>) -> Vec<(String, usize)> {
    let mut source_sizes: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (script, url, ratio) in scripts {
        let Some((sizes, ratio)) = script
            .source_map
            .and_then(|map| inline_sizes(map, url, &script.content))
            .zip(*ratio)
        else {
            continue;
        };
        for (source, size) in sizes {
            source_sizes
                .entry(source)
                .or_default()
                .push((size as f64 * ratio).round() as usize);
        }
    }
    duplicate_sizes(source_sizes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn inline_map_attributes_generated_utf16_spans_and_ignores_unmapped_segments() {
        let map = json!({
            "version":3,
            "sources":["/src/module-a.js", "/src/module-b.js"],
            "mappings":"AAAA,K,KAAC;ACAD"
        });
        let uri = format!(
            "data:application/json;base64,{}",
            STANDARD.encode(map.to_string())
        );
        let mapped = inline_sizes(
            &uri,
            "https://fixture.test/bundle.js",
            "abcde🦀hijka\n12345",
        )
        .unwrap();
        assert_eq!(mapped["https://fixture.test/src/module-a.js"], 8);
        assert_eq!(mapped["https://fixture.test/src/module-b.js"], 6);
        assert!(
            inline_sizes(
                "https://fixture.test/bundle.js.map",
                "https://fixture.test/bundle.js",
                "abc"
            )
            .is_none()
        );
        assert!(inline_sizes(&uri, "https://fixture.test/bundle.js", "short").is_none());
    }

    #[test]
    fn duplicate_waste_excludes_the_largest_copy_and_applies_both_thresholds() {
        let results = duplicate_sizes(BTreeMap::from([
            ("small".into(), vec![511, 511]),
            ("shared".into(), vec![6000, 599, 600, 512, 1000]),
        ]));
        assert_eq!(results, vec![("shared".into(), 1600)]);
    }
}
