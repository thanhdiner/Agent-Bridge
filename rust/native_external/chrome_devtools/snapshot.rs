use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    time::Duration,
};

use rmcp::model::{CallToolResult, ContentBlock};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio::time::{Instant, sleep, timeout};

use crate::{
    chrome::Connection,
    tools::{ToolError, ToolResult},
};

use super::{browser_error, navigation, output, page::Frame};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct SnapshotArgs {
    pub page_id: f64,
    #[serde(default)]
    pub verbose: bool,
    pub file_path: Option<PathBuf>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct WaitArgs {
    pub page_id: f64,
    text: Vec<String>,
    #[serde(default)]
    visible: bool,
    pub timeout: Option<i64>,
}

#[derive(Clone, Hash, PartialEq, Eq)]
struct NodeKey {
    frame: String,
    loader: String,
    backend: i64,
}

#[derive(Default)]
pub(super) struct Snapshots {
    version: u64,
    pages: HashMap<String, HashMap<NodeKey, String>>,
}

impl Snapshots {
    pub(super) fn frame_ids(&self, target: &str) -> impl Iterator<Item = (&str, &str)> {
        self.pages
            .get(target)
            .into_iter()
            .flatten()
            .map(|(node, uid)| (uid.as_str(), node.frame.as_str()))
    }

    pub(super) fn uid_for_node(&self, target: &str, frame: &Frame, backend: i64) -> Option<&str> {
        self.pages
            .get(target)?
            .get(&NodeKey {
                frame: frame.id.clone(),
                loader: frame.loader.clone(),
                backend,
            })
            .map(String::as_str)
    }

    pub(super) fn register(&mut self, target: &str, frame: &Frame, backend: i64) -> String {
        self.version += 1;
        let key = NodeKey {
            frame: frame.id.clone(),
            loader: frame.loader.clone(),
            backend,
        };
        let nodes = self.pages.entry(target.to_owned()).or_default();
        let candidate = format!("p{}_{}", self.version, backend);
        nodes.entry(key).or_insert(candidate).clone()
    }

    pub(super) fn retain(&mut self, mut is_open: impl FnMut(&str) -> bool) {
        self.pages.retain(|target, _| is_open(target));
    }

    pub(super) fn element<'a>(
        &self,
        target: &str,
        uid: &str,
        frames: &'a [Frame],
    ) -> ToolResult<(&'a Frame, i64)> {
        self.pages
            .get(target)
            .and_then(|nodes| {
                nodes.iter().find_map(|(key, current)| {
                    if current != uid {
                        return None;
                    }
                    frames
                        .iter()
                        .find(|frame| frame.id == key.frame && frame.loader == key.loader)
                        .map(|frame| (frame, key.backend))
                })
            })
            .ok_or_else(|| browser_error("Unknown or stale element UID. Call take_snapshot again."))
    }

    pub(super) async fn capture(
        &mut self,
        connection: &mut Connection,
        frames: &[Frame],
        target: &str,
        verbose: bool,
    ) -> ToolResult<Capture> {
        let trees = timeout(Duration::from_secs(10), Tree::read(connection, frames))
            .await
            .map_err(|_| browser_error("Timed out waiting for the Chrome accessibility tree"))??;
        let root = trees
            .first()
            .and_then(|tree| tree.nodes.first())
            .ok_or_else(|| browser_error("Chrome did not return an accessibility root"))?;
        self.version += 1;
        let mut format = Format {
            verbose,
            version: self.version,
            old: self.pages.get(target),
            ids: HashMap::new(),
            visited: HashSet::new(),
        };
        let node = format
            .visit(&trees, 0, root, false, 0)?
            .into_iter()
            .next()
            .ok_or_else(|| browser_error("The Chrome accessibility root is unavailable"))?;
        let mut text = String::new();
        write_node(&node, verbose, 0, &mut text);
        self.pages.insert(target.to_owned(), format.ids);
        Ok(Capture { node, text })
    }
}

pub(super) struct Capture {
    node: Value,
    text: String,
}

impl Capture {
    pub(super) fn into_tree(self) -> Value {
        self.node
    }

    pub(super) fn response(
        self,
        notice: Option<&str>,
        path: Option<PathBuf>,
    ) -> ToolResult<CallToolResult> {
        let (data, text) = if let Some(path) = path {
            let file = output::save(&path, "txt", self.text.as_bytes())?;
            (
                json!({"snapshotFilePath":file}),
                format!("Saved snapshot to {}.", file.display()),
            )
        } else {
            (
                json!({"snapshot":self.node}),
                format!("## Latest page snapshot\n{}", self.text),
            )
        };
        let text = match notice {
            Some(notice) => format!("{notice}\n{text}"),
            None => text,
        };
        let mut result = CallToolResult::structured(data);
        result.content = vec![ContentBlock::text(text)];
        Ok(result)
    }
}

struct Tree<'a> {
    frame: &'a Frame,
    nodes: Vec<Value>,
    by_id: HashMap<String, usize>,
    owner: Option<(usize, i64)>,
}

impl<'a> Tree<'a> {
    async fn read(connection: &mut Connection, frames: &'a [Frame]) -> ToolResult<Vec<Self>> {
        let mut trees = Vec::with_capacity(frames.len());
        for frame in frames {
            let mut result = connection
                .send(
                    "Accessibility.getFullAXTree",
                    json!({"frameId":frame.id}),
                    Some(&frame.session),
                )
                .await?;
            let Value::Array(nodes) = result["nodes"].take() else {
                return Err(browser_error("Chrome did not return an accessibility tree"));
            };
            let by_id = nodes
                .iter()
                .enumerate()
                .filter_map(|(i, node)| node["nodeId"].as_str().map(|id| (id.to_owned(), i)))
                .collect();
            let owner = if let Some((parent_index, parent)) = frames
                .iter()
                .enumerate()
                .find(|(_, parent)| Some(parent.id.as_str()) == frame.parent.as_deref())
            {
                let owner = connection
                    .send(
                        "DOM.getFrameOwner",
                        json!({"frameId":frame.id}),
                        Some(&parent.session),
                    )
                    .await?;
                owner["backendNodeId"].as_i64().map(|id| (parent_index, id))
            } else {
                None
            };
            trees.push(Self {
                frame,
                nodes,
                by_id,
                owner,
            });
        }
        Ok(trees)
    }
}

struct Format<'a> {
    version: u64,
    verbose: bool,
    old: Option<&'a HashMap<NodeKey, String>>,
    ids: HashMap<NodeKey, String>,
    visited: HashSet<(usize, String)>,
}

impl Format<'_> {
    fn visit(
        &mut self,
        trees: &[Tree<'_>],
        index: usize,
        raw: &Value,
        inside_control: bool,
        depth: usize,
    ) -> ToolResult<Vec<Value>> {
        let tree = &trees[index];
        let node_id = raw["nodeId"].as_str().unwrap_or_default();
        if depth > 120 || self.visited.len() >= 30_000 {
            return Err(browser_error(
                "The Chrome accessibility tree is too large to return",
            ));
        }
        if !self.visited.insert((index, node_id.to_owned())) {
            return Ok(Vec::new());
        }
        let role = raw["role"]["value"].as_str().unwrap_or("none");
        if role == "InlineTextBox" {
            return Ok(Vec::new());
        }
        let name = raw["name"]["value"].as_str().unwrap_or_default();
        let control = matches!(
            role,
            "button"
                | "checkbox"
                | "combobox"
                | "listbox"
                | "menuitem"
                | "menuitemcheckbox"
                | "menuitemradio"
                | "radio"
                | "scrollbar"
                | "searchbox"
                | "slider"
                | "spinbutton"
                | "switch"
                | "tab"
                | "textbox"
                | "treeitem"
        );
        let backend = raw["backendDOMNodeId"].as_i64();
        let child_frames: Vec<_> = trees
            .iter()
            .enumerate()
            .filter(|(_, child)| {
                child
                    .owner
                    .is_some_and(|(parent, owner)| parent == index && Some(owner) == backend)
            })
            .collect();
        let interesting = depth == 0
            || self.verbose
            || (raw["ignored"] != true
                && (control
                    || !child_frames.is_empty()
                    || property(raw, "focusable") == Some(&Value::Bool(true))
                    || (!inside_control
                        && !name.is_empty()
                        && matches!(
                            role,
                            "StaticText"
                                | "heading"
                                | "link"
                                | "image"
                                | "img"
                                | "option"
                                | "RootWebArea"
                                | "canvas"
                                | "meter"
                                | "progressbar"
                        ))));
        let mut node = Map::new();
        if interesting {
            if let Some(backend) = backend {
                let key = NodeKey {
                    frame: tree.frame.id.clone(),
                    loader: tree.frame.loader.clone(),
                    backend,
                };
                let uid = self
                    .old
                    .and_then(|old| old.get(&key))
                    .cloned()
                    .unwrap_or_else(|| format!("{}_{}", self.version, self.ids.len()));
                self.ids.insert(key, uid.clone());
                node.insert("id".into(), json!(uid));
            }
            node.insert("role".into(), json!(role));
            if !name.is_empty() {
                node.insert("name".into(), json!(name));
            }
            for key in ["description", "value"] {
                if let Some(value) = scalar(&raw[key]["value"]) {
                    node.insert(key.into(), value);
                }
            }
            if role == "option" && !name.is_empty() {
                node.insert("value".into(), json!(name));
            }
            if let Some(properties) = raw["properties"].as_array() {
                for entry in properties {
                    let Some(key) = entry["name"].as_str() else {
                        continue;
                    };
                    let flag = match key {
                        "disabled" => Some("disableable"),
                        "expanded" => Some("expandable"),
                        "focused" => Some("focusable"),
                        "selected" => Some("selectable"),
                        _ => None,
                    };
                    if entry["value"]["value"].is_boolean()
                        && let Some(flag) = flag
                    {
                        node.insert(flag.into(), json!(true));
                    }
                    if let Some(value) = scalar(&entry["value"]["value"]) {
                        node.insert(key.into(), value);
                    }
                }
            }
        }
        let mut children = Vec::new();
        if let Some(ids) = raw["childIds"].as_array() {
            for child_id in ids.iter().filter_map(Value::as_str) {
                if let Some(child) = tree.by_id.get(child_id) {
                    children.extend(self.visit(
                        trees,
                        index,
                        &tree.nodes[*child],
                        inside_control || control,
                        depth + 1,
                    )?);
                }
            }
        }
        for (child_index, child) in child_frames {
            if let Some(root) = child.nodes.first() {
                children.extend(self.visit(trees, child_index, root, false, depth + 1)?);
            }
        }
        if !interesting {
            return Ok(children);
        }
        if !children.is_empty() {
            node.insert("children".into(), Value::Array(children));
        }
        Ok(vec![Value::Object(node)])
    }
}

fn property<'a>(raw: &'a Value, name: &str) -> Option<&'a Value> {
    raw["properties"]
        .as_array()?
        .iter()
        .find(|entry| entry["name"] == name)
        .map(|entry| &entry["value"]["value"])
}

fn scalar(value: &Value) -> Option<Value> {
    (value.is_number() || value.is_string() || value == &Value::Bool(true)).then(|| value.clone())
}

fn write_node(node: &Value, verbose: bool, depth: usize, output: &mut String) {
    use std::fmt::Write;
    output.push_str(&" ".repeat(depth * 2));
    if let Some(id) = node["id"].as_str() {
        let _ = write!(output, "uid={id} ");
    }
    let role = node["role"].as_str().unwrap_or_default();
    if role != "StaticText" {
        output.push_str(if role == "none" { "ignored" } else { role });
        output.push(' ');
    }
    let name = node["name"].as_str().unwrap_or_default();
    if !name.is_empty() {
        let _ = write!(output, "{} ", json!(name));
    }
    if let Some(attributes) = node.as_object() {
        for (key, value) in attributes {
            if matches!(key.as_str(), "id" | "role" | "name" | "children")
                || (role == "option" && (key == "selectable" || (key == "value" && value == name)))
            {
                continue;
            }
            if value == &Value::Bool(true) {
                let _ = write!(output, "{key} ");
            } else {
                let _ = write!(
                    output,
                    "{key}={} ",
                    json!(
                        value
                            .as_str()
                            .map(ToOwned::to_owned)
                            .unwrap_or_else(|| value.to_string())
                    )
                );
            }
        }
    }
    if output.ends_with(' ') {
        output.pop();
    }
    output.push('\n');
    if let Some(children) = node["children"].as_array() {
        let redundant = !verbose
            && !name.is_empty()
            && children
                .iter()
                .all(|child| child["role"] == "StaticText" && child.get("children").is_none())
            && children
                .iter()
                .filter_map(|child| child["name"].as_str())
                .flat_map(str::chars)
                .filter(|ch| !ch.is_whitespace())
                .eq(name.chars().filter(|ch| !ch.is_whitespace()));
        if !redundant {
            for child in children {
                write_node(child, verbose, depth + 1, output);
            }
        }
    }
}

impl WaitArgs {
    pub(super) fn duration(&self) -> Duration {
        match self.timeout {
            Some(milliseconds) if milliseconds > 0 => navigation::wait_time(self.timeout),
            _ => Duration::from_secs(5),
        }
    }

    pub(super) async fn find(
        &self,
        connection: &mut Connection,
        target: &str,
    ) -> ToolResult<String> {
        if self.text.is_empty() {
            return Err(ToolError::invalid("Provide at least one text to match"));
        }
        let deadline = Instant::now() + self.duration();
        let expression = format!("({TEXT_MATCHER})({}, {})", json!(self.text), self.visible);
        loop {
            let matched = super::page::inspect_until(
                connection,
                target,
                deadline,
                async |connection, frames| {
                    for frame in frames {
                        if frame.evaluate(connection, &expression).await? == true {
                            return Ok(true);
                        }
                        let result = connection
                            .send(
                                "Accessibility.getFullAXTree",
                                json!({"frameId":frame.id}),
                                Some(&frame.session),
                            )
                            .await?;
                        if result["nodes"].as_array().is_some_and(|nodes| {
                            nodes.iter().any(|node| {
                                (!self.visible || node["ignored"] != true)
                                    && node["name"]["value"].as_str().is_some_and(|name| {
                                        self.text.iter().any(|text| name == text)
                                    })
                            })
                        }) {
                            return Ok(true);
                        }
                    }
                    Ok(false)
                },
            );
            match matched.await {
                Ok(true) => {
                    return Ok(format!(
                        "Element matching one of {} found.",
                        json!(self.text)
                    ));
                }
                Ok(false) if Instant::now() < deadline => sleep(Duration::from_millis(100)).await,
                Err(error) if error.code() != "COMMAND_TIMEOUT" => return Err(error),
                _ => {
                    return Err(ToolError::new(
                        "COMMAND_TIMEOUT",
                        "No matching page text appeared. Matching is case-sensitive and preserves DOM whitespace.",
                    ));
                }
            }
        }
    }
}

const TEXT_MATCHER: &str = r#"(texts, visible) => {
    let found = false;
    const walk = (node) => {
        if (found) return '';
        if (node.nodeType === Node.TEXT_NODE) return node.data;
        if (node.nodeType !== Node.ELEMENT_NODE && node.nodeType !== Node.DOCUMENT_FRAGMENT_NODE) return '';
        if (/^(HEAD|SCRIPT|STYLE|TEMPLATE|NOSCRIPT)$/.test(node.tagName)) return '';
        const style = visible && node.nodeType === Node.ELEMENT_NODE ? getComputedStyle(node) : null;
        if (style?.display === 'none') return '';
        let text = '';
        const assigned = node instanceof HTMLSlotElement ? node.assignedNodes({flatten:true}) : [];
        const children = assigned.length ? assigned : (node.shadowRoot ?? node).childNodes;
        for (const child of children) {
            if (child.nodeType !== Node.TEXT_NODE || !style || style.visibility === 'visible') text += walk(child);
        }
        if (!style || style.visibility === 'visible' && [...node.getClientRects()].some(rect => rect.width > 0 && rect.height > 0)) {
            if (text && texts.some(needle => text.includes(needle))) found = true;
        }
        return text;
    };
    if (document.body) walk(document.body);
    return found;
}"#;
