use std::{collections::BTreeMap, time::Duration};

use anyhow::{Context, Result};
use serde::Deserialize;

use crate::{compat, external, shared, shared_profile::Profile, tools::TOOLS};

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
    pub shared: bool,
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

    #[tokio::test]
    async fn shared_health_loads_a_catalog_without_legacy_a_b_endpoints() -> Result<()> {
        use axum::{Json, Router, routing::get};
        use serde_json::json;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let endpoint = format!("http://{}", listener.local_addr()?);
        let app = Router::new().route(
            "/healthz",
            get(|| async {
                Json(json!({"service":"AgentBridge.Gateway","runtime":"rust","mode":"shared"}))
            }),
        );
        let server = tokio::spawn(async { axum::serve(listener, app).await });
        let result = gateway(&endpoint, None).await;
        server.abort();

        let catalog = result?;
        assert!(catalog.shared && catalog.ready);
        assert!(catalog.assignments.is_none());
        assert!(catalog.tools.iter().any(|row| row.name == "device_pair"));
        assert!(catalog.tools.iter().any(|row| row.name == "fs_read"));
        assert!(catalog.tools.iter().all(|row| row.shard == "Shared"));
        Ok(())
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
    let health = http
        .get(base.join("healthz")?)
        .timeout(Duration::from_secs(3))
        .send()
        .await;
    if let Ok(response) = health
        && let Ok(value) = response.json::<serde_json::Value>().await
        && value["service"] == "AgentBridge.Gateway"
        && value["runtime"] == "rust"
        && value["mode"] == "shared"
    {
        return Ok(shared_gateway(&http, &base).await);
    }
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
        shared: false,
    })
}

async fn shared_gateway(http: &reqwest::Client, base: &url::Url) -> Catalog {
    if base.scheme() != "https" {
        return shared_catalog(
            shared::built_in_tool_names().map(str::to_owned),
            [],
            "Gateway Shared · Dùng địa chỉ HTTPS đã ghép để xem tool external",
        );
    }
    let status = match Profile::load() {
        Ok(Some(profile)) if profile.matches(base) => match profile.catalog(http, base).await {
            Ok(snapshot) => {
                return shared_catalog(
                    snapshot.built_in,
                    snapshot.external,
                    if snapshot.online {
                        "Gateway Shared · Danh mục của máy Windows đã ghép"
                    } else {
                        "Gateway Shared · Máy đã ghép đang offline"
                    },
                );
            }
            Err(error) => match error
                .downcast_ref::<reqwest::Error>()
                .and_then(|e| e.status())
            {
                Some(reqwest::StatusCode::NOT_FOUND) => {
                    "Gateway Shared · Cần cập nhật Gateway để xem tool external"
                }
                Some(reqwest::StatusCode::UNAUTHORIZED) => {
                    "Gateway Shared · Mã thiết bị không còn hợp lệ"
                }
                _ => "Gateway Shared · Chưa đọc được danh mục của máy đã ghép",
            },
        },
        Ok(_) => "Gateway Shared · Ghép máy này để xem tool external",
        Err(_) => "Gateway Shared · Không đọc được cấu hình ghép máy",
    };
    shared_catalog(shared::built_in_tool_names().map(str::to_owned), [], status)
}

fn shared_catalog(
    built_in: impl IntoIterator<Item = String>,
    external: impl IntoIterator<Item = String>,
    status: &str,
) -> Catalog {
    let mut tools: Vec<_> = built_in
        .into_iter()
        .map(|name| (name, false))
        .chain(external.into_iter().map(|name| (name, true)))
        .map(|(name, external)| Row {
            group: ToolGroup::for_tool(&name, external, ""),
            source: if external {
                name.split_once('.')
                    .map_or("External MCP", |(provider, _)| provider)
            } else {
                "Gateway Shared"
            }
            .into(),
            name,
            shard: "Shared".into(),
            enabled: true,
            state: "Đang bật",
        })
        .collect();
    tools.sort_by(|a, b| a.name.cmp(&b.name));
    Catalog {
        tools,
        status: status.into(),
        ready: true,
        shared: true,
        ..Default::default()
    }
}
