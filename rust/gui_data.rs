use std::{collections::BTreeMap, time::Duration};

use anyhow::{Context, Result};
use serde::Deserialize;

use crate::{compat, external, tools::TOOLS};

#[derive(Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum Source {
    #[default]
    Gateway,
    Native,
}

#[derive(Default)]
pub struct Catalog {
    pub tools: Vec<Row>,
    pub status: String,
    pub ready: bool,
    pub assignments: Option<BTreeMap<String, String>>,
    pub limit: usize,
}

pub struct Row {
    pub name: String,
    pub source: String,
    pub group: ToolGroup,
    pub shard: String,
    pub enabled: bool,
    pub state: &'static str,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ToolGroup {
    BuiltIn(String),
    External(String),
}

impl ToolGroup {
    pub fn title(&self) -> &str {
        match self {
            Self::BuiltIn(title) | Self::External(title) => title,
        }
    }

    fn for_tool(name: &str, external: bool, catalog_group: &str) -> Self {
        if external {
            let provider = name
                .split_once('.')
                .map_or(catalog_group, |(provider, _)| provider);
            return Self::External(
                if provider.is_empty() {
                    "External MCP"
                } else {
                    provider
                }
                .into(),
            );
        }
        let title = if catalog_group == "Developer Workflows" {
            "Quy trình phát triển"
        } else {
            match name.split('_').next().unwrap_or(name) {
                "android" => "Android",
                "app" | "process" => "Ứng dụng & tiến trình",
                "chrome" | "browser" => "Trình duyệt",
                "clipboard" | "screen" | "window" => "Cửa sổ, màn hình & clipboard",
                "device" | "workspace" => "Thiết bị & workspace",
                "file" | "fs" => "Tệp & thư mục",
                "git" => "Git",
                "powershell" | "shell" => "PowerShell",
                "project" => "Quy trình phát triển",
                "ui" => "UI Automation",
                _ => match catalog_group {
                    "Files" => "Tệp & thư mục",
                    "System" => "Hệ thống",
                    "Windows UI" => "UI Automation",
                    "" | "Other" => "Công cụ khác",
                    title => title,
                },
            }
        };
        Self::BuiltIn(title.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_groups_stay_distinct_and_native_groups_are_searchable() {
        let devtools = ToolGroup::for_tool("chrome-devtools.click", true, "Browser");
        assert_eq!(devtools.title(), "chrome-devtools");
        assert_ne!(
            devtools,
            ToolGroup::for_tool("playwright.click", true, "Browser")
        );
        assert_eq!(
            ToolGroup::for_tool("chrome_target_list", false, "Browser").title(),
            "Trình duyệt"
        );
        assert_eq!(
            ToolGroup::for_tool("android_list_devices", false, "AgentBridge").title(),
            "Android"
        );

        let catalog = Catalog::native();
        let read = catalog
            .tools
            .iter()
            .find(|row| row.name == "fs_read")
            .unwrap();
        assert!(read.matches_search("tệp & thư mục"));
        assert!(read.matches_search("fs_read"));
        assert!(!read.matches_search("ui automation"));
    }
}

impl Row {
    pub fn matches_search(&self, search: &str) -> bool {
        search.is_empty()
            || self.name.to_lowercase().contains(search)
            || self.source.to_lowercase().contains(search)
            || self.group.title().to_lowercase().contains(search)
    }
}

#[derive(Deserialize)]
struct Visibility {
    groups: Vec<VisibilityGroup>,
    #[serde(rename = "toolAssignments", default)]
    tool_assignments: serde_json::Value,
    #[serde(rename = "maxEnabledToolsPerConnection", default = "default_limit")]
    limit: usize,
}

fn default_limit() -> usize {
    150
}

#[derive(Deserialize)]
struct VisibilityGroup {
    #[serde(default)]
    name: String,
    tools: Vec<GatewayTool>,
}

#[derive(Deserialize)]
struct GatewayTool {
    name: String,
    source: String,
    enabled: bool,
    shard: Option<String>,
}

impl Catalog {
    pub fn native() -> Self {
        let tools = TOOLS
            .iter()
            .map(|tool| Row {
                name: tool.name.into(),
                group: ToolGroup::for_tool(tool.name, false, ""),
                source: if tool.access.desktop() {
                    "Desktop"
                } else {
                    "Tệp & workspace"
                }
                .into(),
                shard: "—".into(),
                enabled: true,
                state: if tool.access.desktop() {
                    "Cần --desktop"
                } else {
                    "Có sẵn"
                },
            })
            .collect();
        Self {
            tools,
            status: "MCP stdio cục bộ · Dùng --root để cấp quyền đọc tệp".into(),
            ready: true,
            ..Default::default()
        }
    }

    pub fn add_external<'a>(&mut self, providers: impl Iterator<Item = &'a external::Catalog>) {
        for catalog in providers {
            let provider = &catalog.provider;
            self.tools.extend(catalog.tools.iter().map(|tool| Row {
                name: tool.name.to_string(),
                group: ToolGroup::External(provider.clone()),
                source: provider.clone(),
                shard: "Cục bộ".into(),
                enabled: true,
                state: "Đã dò",
            }));
        }
    }
}

pub async fn gateway(endpoint: &str, token: Option<String>) -> Result<Catalog> {
    let base = compat::validate_url(endpoint)?;
    let http = compat::http_client(&base)?;
    let visibility = base.join("api/tools/visibility")?;
    let management = async {
        http.get(visibility)
            .timeout(Duration::from_secs(5))
            .send()
            .await?
            .error_for_status()?
            .json::<Visibility>()
            .await
    };
    let discovery = tokio::time::timeout(
        Duration::from_secs(8),
        compat::discover_catalog(endpoint, token),
    );
    let (management, discovery) = tokio::join!(management, discovery);
    let mut rows = BTreeMap::new();
    if let Ok(snapshot) = &management {
        for (group_name, tool) in snapshot
            .groups
            .iter()
            .flat_map(|group| group.tools.iter().map(|tool| (group.name.as_str(), tool)))
        {
            let external = !tool.source.eq_ignore_ascii_case("local");
            rows.insert(
                tool.name.clone(),
                Row {
                    name: tool.name.clone(),
                    group: ToolGroup::for_tool(&tool.name, external, group_name),
                    source: if !external {
                        "Gateway".into()
                    } else {
                        tool.name
                            .split_once('.')
                            .map_or(tool.source.as_str(), |(namespace, _)| namespace)
                            .to_owned()
                    },
                    shard: tool
                        .shard
                        .as_deref()
                        .filter(|value| !value.is_empty() && *value != "None")
                        .map(|value| match value {
                            name if name.eq_ignore_ascii_case("a") => "A",
                            name if name.eq_ignore_ascii_case("b") => "B",
                            name if name.eq_ignore_ascii_case("android") => "Android",
                            name => name,
                        })
                        .unwrap_or("—")
                        .to_owned(),
                    enabled: tool.enabled,
                    state: if tool.enabled {
                        "Đang bật"
                    } else {
                        "Đang tắt"
                    },
                },
            );
        }
    }
    let status = match discovery {
        Ok(Ok(exported)) => {
            // The management API supplies disabled tools. MCP supplies the actual exports.
            for row in rows.values_mut() {
                row.enabled = false;
                row.state = "Đang tắt";
                row.shard = "—".into();
            }
            for (name, shard) in exported {
                let row = rows.entry(name.clone()).or_insert_with(|| Row {
                    group: ToolGroup::for_tool(&name, name.contains('.'), ""),
                    source: name
                        .split_once('.')
                        .map_or("Gateway", |(namespace, _)| namespace)
                        .to_owned(),
                    name,
                    shard: shard.into(),
                    enabled: true,
                    state: "Đang bật",
                });
                row.shard = shard.into();
                row.enabled = true;
                row.state = "Đang bật";
            }
            "Gateway đang chạy · Đã đọc catalog MCP A, B và Android"
        }
        Ok(Err(error)) if management.is_ok() => {
            if error.to_string().contains("Auth required") {
                "Gateway đang chạy · Endpoint MCP yêu cầu OAuth"
            } else {
                "Gateway đang chạy · Đang xem catalog quản lý desktop"
            }
        }
        _ if management.is_ok() => "Gateway đang chạy · Đang xem catalog quản lý desktop",
        Ok(Err(error)) => return Err(error).context("Không đọc được catalog Gateway"),
        Err(error) => return Err(error).context("Gateway không phản hồi"),
    };
    let tools = rows.into_values().collect();
    let limit = management.as_ref().map_or(150, |data| data.limit);
    let assignments = management
        .ok()
        .map(|data| crate::control_center::assignment_map(data.tool_assignments));
    Ok(Catalog {
        assignments,
        limit,
        tools,
        status: status.into(),
        ready: true,
    })
}
