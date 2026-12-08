use std::{collections::HashMap, sync::OnceLock};

use regex::{Regex, RegexBuilder};

use serde_json::{Value, json};

use crate::{
    chrome::Connection,
    tools::{ToolError, ToolResult},
};

use super::{
    ChromeDevTools, browser_error, find_page,
    page::{self, Frame},
    required,
    snapshot::Snapshots,
};

impl ChromeDevTools {
    pub(in crate::native_external) async fn playwright_uid_at(
        &self,
        endpoint: &str,
        page_id: u64,
        selector: &str,
    ) -> ToolResult<String> {
        self.browser
            .with_targets(
                || Ok(endpoint.to_owned()),
                async |connection, targets| {
                    let mut tabs = self.tabs.lock().await;
                    let pages = tabs.refresh(connection.endpoint(), targets);
                    let page = find_page(&pages, page_id as f64)?;
                    tabs.require_unblocked(page)?;
                    page::inspect(connection, &page.target_id, async |connection, frames| {
                        let (frame, backend) = select_target(connection, frames, selector).await?;
                        Ok(tabs.snapshots.register(&page.target_id, frame, backend))
                    })
                    .await
                },
            )
            .await
    }

    pub(in crate::native_external) async fn playwright_snapshot_at(
        &self,
        endpoint: &str,
        page_id: u64,
        selector: Option<&str>,
        boxes: bool,
    ) -> ToolResult<Value> {
        self.browser.with_targets(|| Ok(endpoint.to_owned()), async |connection, targets| {
            let mut tabs = self.tabs.lock().await;
            let pages = tabs.refresh(connection.endpoint(), targets);
            let current = find_page(&pages, page_id as f64)?;
            tabs.require_unblocked(current)?;
            page::inspect(connection, &current.target_id, async |connection, frames| {
                let backend = if let Some(selector) = selector {
                    Some(select_target(connection, frames, selector).await?)
                } else {
                    None
                };
                let mut tree = tabs.snapshots.capture(connection, frames, &current.target_id, backend.is_some()).await?.into_tree();
                if let Some((frame, backend)) = backend {
                    let id = tabs.snapshots.uid_for_node(&current.target_id, frame, backend)
                        .ok_or_else(|| browser_error("The selector matched an element outside the accessible snapshot"))?;
                    tree = subtree(&tree, id).cloned().ok_or_else(|| browser_error("Chrome returned no matching accessible element"))?;
                }
                if let Some(main) = frames.first() {
                    let framed: HashMap<_, _> = tabs.snapshots.frame_ids(&current.target_id)
                        .filter(|(_, frame)| *frame != main.id).collect();
                    attach_frame_ids(&mut tree, &framed);
                }
                attach_details(connection, &tabs.snapshots, frames, &current.target_id, &mut tree, boxes).await?;
                Ok(tree)
            }).await
        }).await
    }
}

fn attach_frame_ids(tree: &mut Value, framed: &HashMap<&str, &str>) {
    let mut pending = vec![tree];
    while let Some(node) = pending.pop() {
        if let Some(frame) = node["id"].as_str().and_then(|id| framed.get(id)) {
            node["frame"] = json!(frame);
        }
        if let Some(children) = node["children"].as_array_mut() {
            pending.extend(children.iter_mut());
        }
    }
}

async fn select_target<'a>(
    connection: &mut Connection,
    frames: &'a [Frame],
    mut selector: &str,
) -> ToolResult<(&'a Frame, i64)> {
    static FRAME: OnceLock<Regex> = OnceLock::new();
    let frame_locator = FRAME.get_or_init(|| {
        Regex::new(r#"^(?:page\.)?frameLocator\(\s*(?:'([^'\\]*)'|"([^"\\]*)")\s*\)\s*\.\s*(.+)$"#)
            .expect("valid frame locator pattern")
    });
    let mut frame = frames
        .first()
        .ok_or_else(|| browser_error("Chrome returned no main frame"))?;
    while let Some(args) = frame_locator.captures(selector) {
        let scope = args
            .get(1)
            .or_else(|| args.get(2))
            .expect("quoted frame selector")
            .as_str();
        let owner = select_node(connection, frame, scope).await?;
        let node = connection
            .send(
                "DOM.describeNode",
                json!({"backendNodeId":owner}),
                Some(&frame.session),
            )
            .await?;
        frame = frames
            .iter()
            .find(|candidate| {
                candidate.parent.as_deref() == Some(frame.id.as_str())
                    && node["node"]["frameId"] == candidate.id
            })
            .ok_or_else(|| {
                ToolError::invalid("The frame locator did not identify an attached child frame")
            })?;
        selector = args.get(3).expect("selector inside frame").as_str();
    }
    Ok((frame, select_node(connection, frame, selector).await?))
}

async fn select_node(
    connection: &mut Connection,
    frame: &Frame,
    selector: &str,
) -> ToolResult<i64> {
    let context = frame.isolated_context(connection).await?;
    let scoped_role = selector
        .match_indices(".getByRole(")
        .last()
        .map(|(index, _)| (&selector[..index], &selector[index + 1..]));
    let role = RoleLocator::parse(selector)?;
    let (scope, role) = match (role, scoped_role) {
        (Some(role), _) => (None, Some(role)),
        (None, Some((scope, suffix))) => (Some(scope), RoleLocator::parse(suffix)?),
        _ => (None, None),
    };
    if let Some(locator) = role {
        let scope = match scope {
            Some(scope) => select_dom(connection, frame, context, scope).await?,
            None => {
                let document = connection
                    .send(
                        "Runtime.evaluate",
                        json!({"expression":"document","contextId":context}),
                        Some(&frame.session),
                    )
                    .await?;
                required(&document["result"], "objectId")?.to_owned()
            }
        };
        let result = connection
            .send(
                "Accessibility.queryAXTree",
                json!({
                    "objectId":scope,"role":locator.role,
                }),
                Some(&frame.session),
            )
            .await?;
        let mut matched = result["nodes"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|node| {
                node["ignored"] != true
                    && locator.matches(node["name"]["value"].as_str().unwrap_or_default())
            })
            .filter_map(|node| node["backendDOMNodeId"].as_i64());
        if let Some(index) = locator.index {
            let id = if index >= 0 {
                matched.nth(index as usize)
            } else {
                let matches: Vec<_> = matched.collect();
                matches
                    .len()
                    .checked_sub(index.unsigned_abs() as usize)
                    .map(|index| matches[index])
            };
            return id.ok_or_else(|| {
                ToolError::invalid("The role locator index did not match an element")
            });
        }
        return match (matched.next(), matched.next()) {
            (Some(id), None) => Ok(id),
            (None, _) => Err(ToolError::invalid("The role locator matched no elements")),
            _ => Err(ToolError::invalid(
                "The role locator matched more than one element",
            )),
        };
    }
    let object = select_dom(connection, frame, context, selector).await?;
    let node = connection
        .send(
            "DOM.describeNode",
            json!({"objectId":object}),
            Some(&frame.session),
        )
        .await?;
    node["node"]["backendNodeId"]
        .as_i64()
        .ok_or_else(|| browser_error("Chrome returned no DOM node for the selector"))
}

async fn select_dom(
    connection: &mut Connection,
    frame: &Frame,
    context: i64,
    selector: &str,
) -> ToolResult<String> {
    let expression = format!("({SELECT_DOM})({})", json!(selector));
    let result = connection
        .send(
            "Runtime.evaluate",
            json!({"contextId":context,"expression":expression}),
            Some(&frame.session),
        )
        .await?;
    if result.get("exceptionDetails").is_some() {
        return Err(ToolError::invalid(
            "Provide a valid CSS selector or a current snapshot reference",
        ));
    }
    if let Some(matches) = result["result"]["value"].as_u64() {
        return Err(ToolError::invalid(format!(
            "The selector matched {matches} elements. Select exactly one."
        )));
    }
    Ok(required(&result["result"], "objectId")?.to_owned())
}

// The locator is parsed as data. User-provided locator strings are never evaluated as code.
struct RoleLocator<'a> {
    role: &'a str,
    matcher: NameMatcher,
    index: Option<i32>,
}

enum NameMatcher {
    Any,
    Exact(String),
    Contains(String),
    Pattern(Regex),
}

impl<'a> RoleLocator<'a> {
    fn parse(selector: &'a str) -> ToolResult<Option<Self>> {
        static ROLE: OnceLock<Regex> = OnceLock::new();
        let role = ROLE.get_or_init(|| Regex::new(
            r#"(?x) ^(?:page\.)?getByRole\(\s*['"](?P<role>[a-z]+)['"]\s*
            (?:,\s*\{\s*name\s*:\s*
                (?:'(?P<single>[^'\\]*)'|"(?P<double>[^"\\]*)"|/(?P<pattern>(?:\\.|[^/\\])*)/(?P<flags>[a-z]*))
                \s*(?:,\s*exact\s*:\s*(?P<exact>true|false)\s*)?
            \})?\s*\)
            (?:\s*\.\s*(?:(?P<first>first)|(?P<last>last))\(\s*\)|\s*\.\s*nth\(\s*(?P<index>-?[0-9]+)\s*\))?\s*$"#
        ).expect("valid Playwright role locator pattern"));
        let Some(args) = role.captures(selector) else {
            return Ok(None);
        };
        let index = if args.name("first").is_some() {
            Some(0)
        } else if args.name("last").is_some() {
            Some(-1)
        } else {
            args.name("index")
                .map(|index| index.as_str().parse::<i32>())
                .transpose()
                .map_err(|_| ToolError::invalid("The role locator index is out of range"))?
        };
        let exact = args
            .name("exact")
            .is_some_and(|value| value.as_str() == "true");
        let matcher = if let Some(pat) = args.name("pattern") {
            let flags = args.name("flags").expect("regex flags group").as_str();
            let mut seen = 0_u8;
            for flag in flags.bytes() {
                let bit = match flag {
                    b'i' => 1,
                    b'm' => 2,
                    b's' => 4,
                    b'u' => 8,
                    _ => 0,
                };
                if bit == 0 || seen & bit != 0 {
                    return Err(ToolError::invalid(
                        "Unsupported flags in role locator regular expression",
                    ));
                }
                seen |= bit;
            }
            NameMatcher::Pattern(
                RegexBuilder::new(pat.as_str())
                    .case_insensitive(seen & 1 != 0)
                    .multi_line(seen & 2 != 0)
                    .dot_matches_new_line(seen & 4 != 0)
                    .size_limit(1024 * 1024)
                    .build()
                    .map_err(|error| {
                        ToolError::invalid(format!(
                            "Unsupported role locator regular expression: {error}"
                        ))
                    })?,
            )
        } else if let Some(name) = args.name("single").or_else(|| args.name("double")) {
            let name = normalize_name(name.as_str());
            if exact {
                NameMatcher::Exact(name)
            } else {
                NameMatcher::Contains(name.to_lowercase())
            }
        } else {
            NameMatcher::Any
        };
        Ok(Some(Self {
            role: args.name("role").expect("role capture").as_str(),
            matcher,
            index,
        }))
    }

    fn matches(&self, actual: &str) -> bool {
        match &self.matcher {
            NameMatcher::Any => true,
            NameMatcher::Exact(name) => normalize_name(actual) == *name,
            NameMatcher::Contains(name) => normalize_name(actual).to_lowercase().contains(name),
            NameMatcher::Pattern(pattern) => pattern.is_match(&normalize_name(actual)),
        }
    }
}

fn normalize_name(name: &str) -> String {
    name.split_whitespace().collect::<Vec<_>>().join(" ")
}

const SELECT_DOM: &str = r#"function(selector) {
    function query(scope, selector) {
        const roots = [scope];
        for (const root of roots)
            for (const el of root.querySelectorAll('*'))
                if (el.shadowRoot) roots.push(el.shadowRoot);
        const indexed = /^(.*)\s*\.\s*(?:nth\(\s*(-?\d+)\s*\)|(first|last)\(\s*\))$/.exec(selector);
        const base = indexed ? indexed[1].trimEnd() : selector;
        const locator = /^(?:page\.)?getBy(TestId|Text|Label|Placeholder|AltText|Title)\(\s*(?:'([^'\\]*)'|"([^"\\]*)"|\/((?:\\.|[^/\\])+)\/([imsu]*))\s*(?:,\s*\{\s*exact\s*:\s*(true|false)\s*\})?\s*\)$/.exec(base);
        const css = /^(?:page\.)?locator\(\s*(?:'([^'\\]*)'|"([^"\\]*)")\s*\)$/.exec(base);
        let nodes;
        if (locator || selector.startsWith('text=')) {
            const kind = locator?.[1] ?? 'Text';
            const literal = locator ? locator[2] ?? locator[3] ?? '' : selector.slice(5);
            const pattern = locator?.[4] === undefined ? null : new RegExp(locator[4], locator[5]);
            const quoted = !locator && /^(?:"(.*)"|'(.*)')$/.exec(literal);
            const expected = normalize(quoted ? quoted[1] ?? quoted[2] : literal);
            const exact = !!quoted || locator?.[6] === 'true';
            const match = value => value != null && (pattern ? pattern.test(value) : exact ? normalize(value) === expected :
                normalize(value).toLowerCase().includes(expected.toLowerCase()));
            const content = el => el.matches('input[type=button],input[type=submit]') ? el.value : el.textContent;
            nodes = roots.flatMap(root => [...root.querySelectorAll('*')]).filter(el => {
                if (kind === 'TestId') {
                    const id = el.getAttribute('data-testid');
                    return pattern ? id !== null && pattern.test(id) : id === literal;
                }
                if (kind === 'Placeholder') return match(el.getAttribute('placeholder'));
                if (kind === 'AltText') return match(el.getAttribute('alt'));
                if (kind === 'Title') return match(el.getAttribute('title'));
                if (kind === 'Label') {
                    const root = el.getRootNode();
                    const labels = (el.getAttribute('aria-labelledby') ?? '').trim().split(/\s+/)
                        .map(id => root.getElementById(id)).filter(Boolean);
                    if (labels.length) return labels.some(label => match(content(label)));
                    const aria = el.getAttribute('aria-label');
                    return aria?.trim() ? match(aria) : [...(el.labels ?? [])].some(label => match(content(label)));
                }
                return !el.matches('script, style, title, head, head *') && match(content(el)) &&
                    ![...el.children].some(child => match(content(child)));
            });
        } else {
            if (css) return resolve(css[1] ?? css[2], [scope]);
            if (selector.startsWith('css=')) selector = selector.slice(4);
            nodes = roots.flatMap(root => [...root.querySelectorAll(selector)]);
        }
        if (indexed && (locator || css)) {
            const node = nodes.at(indexed[2] === undefined ? (indexed[3] === 'first' ? 0 : -1) : Number(indexed[2]));
            return node ? [node] : [];
        }
        return nodes;
    }
    // Split only outside quoted values, regex literals, and nested locator arguments.
    function split(source, delimiter) {
        const tokens = /"(?:\\.|[^"\\])*"|'(?:\\.|[^'\\])*'|\/(?:\\.|\[(?:\\.|[^\]\\])*\]|[^/\\])+\/[a-z]*|\\.|>>|[().\[\]{}]/g;
        let depth = 0, start = 0;
        const parts = [];
        for (const match of source.matchAll(tokens)) {
            const token = match[0];
            if ('([{'.includes(token)) depth++;
            if (')]}'.includes(token)) depth--;
            if (!depth && token === delimiter) {
                parts.push(source.slice(start, match.index).trim());
                start = match.index + token.length;
            }
        }
        return [...parts, source.slice(start).trim()];
    }
    function resolve(source, initial) {
        const steps = split(source, '>>').flatMap(part =>
            /^(?:page\s*\.\s*)?(?:locator|getBy[A-Z]\w*)\(/.test(part)
                ? split(part.replace(/^page\s*\.\s*/, ''), '.')
                : [part]);
        let nodes = initial;
        for (const step of steps) {
            const index = /^(?:nth\(\s*(-?\d+)\s*\)|(first|last)\(\s*\)|nth=(-?\d+))$/.exec(step);
            if (index) {
                const node = nodes.at(index[2] ? (index[2] === 'first' ? 0 : -1) : Number(index[1] ?? index[3]));
                nodes = node ? [node] : [];
                continue;
            }
            const visible = /^filter\(\s*\{\s*visible\s*:\s*(true|false)\s*\}\s*\)$/.exec(step);
            if (visible) {
                nodes = nodes.filter(node => {
                    const box = node.getBoundingClientRect();
                    const style = getComputedStyle(node);
                    return (node.checkVisibility({visibilityProperty: true}) &&
                        style.visibility === 'visible' && box.width > 0 && box.height > 0) === (visible[1] === 'true');
                });
                continue;
            }
            const combination = /^(and|or)\(([\s\S]+)\)$/.exec(step);
            if (combination) {
                const other = new Set(resolve(combination[2], initial));
                nodes = combination[1] === 'and' ? nodes.filter(node => other.has(node)) :
                    [...new Set([...nodes, ...other])].sort((a, b) =>
                        a.compareDocumentPosition(b) & Node.DOCUMENT_POSITION_PRECEDING ? 1 : -1);
                continue;
            }
            const filter = /^filter\(\s*\{\s*(hasNotText|hasText|hasNot|has)\s*:\s*(.*?)\s*\}\s*\)$/.exec(step);
            if (filter) {
                const [, kind, value] = filter;
                const text = /^(?:"([^"]*)"|'([^']*)')$/.exec(value);
                const pattern = /^\/(.*)\/([imsu]*)$/.exec(value);
                if (kind.endsWith('Text') && !text && !pattern) throw new Error('Invalid filter text');
                const regex = pattern && new RegExp(pattern[1], pattern[2]);
                nodes = nodes.filter(node => {
                    const matched = kind.endsWith('Text')
                        ? (regex ? regex.test(node.textContent) : normalize(node.textContent).toLowerCase().includes(normalize(text[1] ?? text[2]).toLowerCase()))
                        : resolve(value.replace(/^page\s*\.\s*/, ''), [node]).length > 0;
                    return matched !== kind.startsWith('hasNot');
                });
                continue;
            }
            nodes = [...new Set(nodes.flatMap(node => query(node, step)))];
        }
        return nodes;
    }
    const normalize = text => text.replace(/\s+/g, ' ').trim();
    const nodes = resolve(selector, [document]);
    return nodes.length === 1 ? nodes[0] : nodes.length;
}"#;

fn subtree<'a>(tree: &'a Value, id: &str) -> Option<&'a Value> {
    if tree["id"] == id {
        return Some(tree);
    }
    tree["children"]
        .as_array()?
        .iter()
        .find_map(|child| subtree(child, id))
}

async fn attach_details(
    connection: &mut Connection,
    snapshots: &Snapshots,
    frames: &[Frame],
    target: &str,
    tree: &mut Value,
    boxes: bool,
) -> ToolResult<()> {
    let mut contexts = HashMap::new();
    let mut pending = vec![tree];
    while let Some(node) = pending.pop() {
        let link = node["role"] == "link";
        let input = matches!(
            node["role"].as_str(),
            Some("textbox" | "searchbox" | "combobox")
        );
        if let Some(id) = node["id"].as_str().filter(|_| boxes || link || input) {
            let (frame, backend) = snapshots.element(target, id, frames)?;
            let context = match contexts.entry(&frame.id) {
                std::collections::hash_map::Entry::Occupied(existing) => *existing.get(),
                std::collections::hash_map::Entry::Vacant(entry) => {
                    *entry.insert(frame.isolated_context(connection).await?)
                }
            };
            let resolved = connection
                .send(
                    "DOM.resolveNode",
                    json!({
                        "backendNodeId":backend,"executionContextId":context,
                    }),
                    Some(&frame.session),
                )
                .await;
            let resolved = if boxes {
                resolved?
            } else {
                resolved.unwrap_or(Value::Null)
            };
            let object = &resolved["object"];
            let object = if boxes {
                Some(required(object, "objectId")?)
            } else {
                object["objectId"].as_str()
            };
            // A link can disappear between capturing AX and resolving its DOM
            // node. Keep the snapshot when this optional annotation is missing.
            if let Some(object) = object {
                let measured = connection.send("Runtime.callFunctionOn", json!({
                "objectId":object,"returnByValue":true,
                "arguments":[{"value":boxes},{"value":link},{"value":input}],
                "functionDeclaration": "function(boxes, link, input) {const e=this.nodeType===3?this.parentElement:this; const r=boxes?e?.getBoundingClientRect?.():null; return {box:r?[r.x,r.y,r.width,r.height]:null, url:link?e?.getAttribute?.('href'):null, placeholder:input?e?.getAttribute?.('placeholder'):null};}",
                }), Some(&frame.session)).await;
                let measured = if boxes {
                    measured?
                } else {
                    measured.unwrap_or(Value::Null)
                };
                let details = &measured["result"]["value"];
                if details["box"].is_array() {
                    node["box"] = details["box"].clone();
                }
                if details["url"].is_string() {
                    node["url"] = details["url"].clone();
                }
                if let Some(placeholder) = details["placeholder"].as_str()
                    && !placeholder.is_empty()
                    && node["name"] != placeholder
                {
                    node["placeholder"] = json!(placeholder);
                }
            }
        }
        if let Some(children) = node["children"].as_array_mut() {
            pending.extend(children.iter_mut());
        }
    }
    Ok(())
}
