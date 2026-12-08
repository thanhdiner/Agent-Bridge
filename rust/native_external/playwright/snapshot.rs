use std::{
    collections::{HashMap, HashSet},
    fmt::Write,
    path::{Path, PathBuf},
};

use serde::Deserialize;
use serde_json::{Value, json};

use crate::tools::ToolResult;

use super::error;

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Args {
    pub(super) target: Option<String>,
    pub(super) filename: Option<PathBuf>,
    depth: Option<f64>,
    #[serde(default)]
    pub(super) boxes: bool,
}

#[derive(Default)]
pub(super) struct References {
    by_uid: HashMap<String, String>,
    exposed: HashSet<String>,
    next_id: u64,
    frames: HashMap<String, FrameReferences>,
}

struct FrameReferences {
    id: usize,
    last_element: u64,
}

pub(super) enum Rendered {
    Inline(String),
    File(PathBuf),
}

impl Rendered {
    pub(super) fn markdown(self) -> String {
        match self {
            Self::Inline(text) => format!("```yaml\n{text}```"),
            Self::File(path) => format!("- [Snapshot]({})", path.display()),
        }
    }
}

impl References {
    pub(super) fn resolve_ref(&self, reference: &str) -> Option<&str> {
        let reference = reference.strip_prefix("ref=").unwrap_or(reference);
        self.by_uid
            .iter()
            .find(|(uid, id)| id.as_str() == reference && self.exposed.contains(uid.as_str()))
            .map(|(uid, _)| uid.as_str())
    }

    pub(super) fn render(&mut self, root: &Value, args: Args, scoped: bool) -> ToolResult<String> {
        let depth = args
            .depth
            .map_or(usize::MAX, |depth| depth.max(0.0) as usize);
        let root = if let Some(target) = args.target.as_deref().filter(|target| !target.is_empty())
        {
            let uid = self.resolve_ref(target).and_then(|uid| find(root, uid));
            uid.ok_or_else(|| {
                error("Snapshot target is unavailable. Use a current element reference.")
            })?
        } else {
            root
        };
        let full =
            !scoped && args.target.as_deref().is_none_or(str::is_empty) && depth == usize::MAX;
        self.exposed.clear();
        let mut yaml = String::new();
        self.visit(root, 0, depth, &mut yaml);
        if full {
            self.by_uid.retain(|uid, _| self.exposed.contains(uid));
        }
        if yaml.is_empty() {
            yaml.push_str("- generic\n");
        }
        Ok(yaml)
    }

    fn visit(&mut self, node: &Value, level: usize, max_depth: usize, out: &mut String) {
        if level > max_depth {
            return;
        }
        let kind = node["role"].as_str().unwrap_or("generic");
        let children = node["children"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        if matches!(kind, "RootWebArea" | "none" | "InlineTextBox") {
            for child in children {
                self.visit(child, level, max_depth, out);
            }
            return;
        }
        let name = node["name"].as_str().unwrap_or_default();
        let indent = "  ".repeat(level);
        if kind == "StaticText" {
            if !name.is_empty() {
                let _ = writeln!(out, "{indent}- text: {}", yaml_scalar(name));
            }
            return;
        }
        let role = if kind == "image" { "img" } else { kind };
        let mut key = role.to_owned();
        if !name.is_empty() && name.encode_utf16().count() <= 900 {
            let _ = write!(key, " {}", json!(name));
        }
        if node["checked"] == "mixed" {
            key.push_str(" [checked=mixed]");
        }
        for flag in ["checked", "disabled", "expanded"] {
            if node[flag] == true {
                let _ = write!(key, " [{flag}]");
            }
        }
        if node["focused"] == true {
            key.push_str(" [active]");
        }
        match node["invalid"].as_str() {
            Some(reason @ ("grammar" | "spelling")) => {
                let _ = write!(key, " [invalid={reason}]");
            }
            Some("true") => key.push_str(" [invalid]"),
            _ if node["invalid"] == true => key.push_str(" [invalid]"),
            _ => {}
        }
        if let Some(level) = node["level"].as_i64().filter(|level| *level > 0) {
            let _ = write!(key, " [level={level}]");
        }
        if node["pressed"] == "mixed" {
            key.push_str(" [pressed=mixed]");
        }
        for flag in ["pressed", "selected"] {
            if node[flag] == true {
                let _ = write!(key, " [{flag}]");
            }
        }
        if let Some(uid) = node["id"].as_str() {
            self.exposed.insert(uid.to_owned());
            let reference = self.by_uid.entry(uid.into()).or_insert_with(|| {
                if let Some(frame) = node["frame"].as_str() {
                    let id = self.frames.len() + 1;
                    let frame = self.frames.entry(frame.into()).or_insert(FrameReferences {
                        id,
                        last_element: 0,
                    });
                    frame.last_element += 1;
                    format!("f{}e{}", frame.id, frame.last_element)
                } else {
                    self.next_id += 1;
                    format!("e{}", self.next_id)
                }
            });
            let _ = write!(key, " [ref={reference}]");
        }
        if let Some(rect) = node["box"].as_array() {
            let values = rect
                .iter()
                .filter_map(Value::as_f64)
                .map(|value| format!("{value:.0}"))
                .collect::<Vec<_>>();
            if values.len() == 4 {
                let _ = write!(key, " [box={}]", values.join(","));
            }
        }
        if yaml_needs_quotes(&key) {
            let _ = write!(out, "{indent}- '{}'", key.replace('\'', "''"));
        } else {
            let _ = write!(out, "{indent}- {key}");
        }
        let value = node["value"]
            .as_str()
            .filter(|value| !value.is_empty() && *value != name);
        let visible = |child: &&Value| child["role"] != "StaticText" || child["name"] != name;
        let properties = ["url", "placeholder"]
            .into_iter()
            .filter_map(|key| node[key].as_str().map(|value| (key, value)));
        let has_properties = properties.clone().next().is_some();
        let has_children = level < max_depth && children.iter().any(|child| visible(&child));
        if has_children || has_properties {
            out.push(':');
        } else if let Some(value) = value {
            let _ = write!(out, ": {}", yaml_scalar(value));
        }
        out.push('\n');
        if has_children || has_properties {
            for (key, property) in properties {
                let _ = writeln!(out, "{indent}  - /{key}: {}", yaml_scalar(property));
            }
            if let Some(value) = value.filter(|_| !has_children) {
                let _ = writeln!(out, "{indent}  - text: {}", yaml_scalar(value));
            }
            if has_children {
                for child in children.iter().filter(visible) {
                    self.visit(child, level + 1, max_depth, out);
                }
            }
        }
    }
}

fn yaml_scalar(value: &str) -> String {
    if yaml_needs_quotes(value) {
        json!(value).to_string()
    } else {
        value.to_owned()
    }
}

fn yaml_needs_quotes(value: &str) -> bool {
    value.is_empty()
        || value.trim() != value
        || value.starts_with([
            '-', '&', '*', ']', ',', '?', '!', '>', '|', '@', '"', '\'', '#', '%', '[',
        ])
        || value.contains(['\n', '\r', '{', '}', '\u{60}'])
        || value.chars().any(|ch| ch.is_control() && ch != '\t')
        || value.ends_with(':')
        || value.as_bytes().windows(2).any(|pair| {
            (pair[0] == b':' && pair[1].is_ascii_whitespace())
                || (pair[1] == b'#' && pair[0].is_ascii_whitespace())
        })
        || value.parse::<f64>().is_ok()
        || matches!(
            value.to_ascii_lowercase().as_str(),
            "y" | "n"
                | "yes"
                | "no"
                | "on"
                | "off"
                | "true"
                | "false"
                | "null"
                | "~"
                | ".inf"
                | "+.inf"
                | "-.inf"
                | ".nan"
                | "+.nan"
                | "-.nan"
        )
}

pub(super) fn output_path(directory: &Path, filename: &Path) -> ToolResult<PathBuf> {
    let path =
        std::path::absolute(directory.join(filename)).map_err(crate::tools::ToolError::io)?;
    if !path.starts_with(directory)
        || path
            .components()
            .any(|part| part == std::path::Component::ParentDir)
    {
        return Err(error(
            "Files must be saved inside the Playwright output directory",
        ));
    }
    Ok(path)
}

pub(super) fn is_reference(target: &str) -> bool {
    let digits = |id: &str| !id.is_empty() && id.bytes().all(|digit| digit.is_ascii_digit());
    target.starts_with("ref=")
        || target.strip_prefix('e').is_some_and(digits)
        || target
            .strip_prefix('f')
            .and_then(|target| target.split_once('e'))
            .is_some_and(|(frame, element)| digits(frame) && digits(element))
}

fn find<'a>(tree: &'a Value, uid: &str) -> Option<&'a Value> {
    if tree["id"] == uid {
        return Some(tree);
    }
    tree["children"]
        .as_array()?
        .iter()
        .find_map(|child| find(child, uid))
}
