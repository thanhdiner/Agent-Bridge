use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use tokio::process::Command;

use crate::{Config, control_center as data, external, shared_profile};

const PACK: &str = include_str!("../scripts/installer/rust-shared-external.json");

fn root() -> PathBuf {
    data::rust_data().join("external-mcp")
}

pub fn revision() -> Option<String> {
    let stamp = std::fs::read_to_string(root().join("revision")).ok()?;
    crate::shared_store::valid_hex(&stamp, 32).then_some(stamp)
}

pub fn progress() -> Option<String> {
    let text = std::fs::read_to_string(root().join("install-progress.txt")).ok()?;
    (!text.is_empty() && text.len() <= 512).then_some(text)
}

fn script_at(directory: &Path) -> Option<PathBuf> {
    [directory.to_owned(), directory.join("scripts/installer")]
        .into_iter()
        .map(|directory| directory.join("install-external-mcp.ps1"))
        .find(|script| script.is_file())
}

pub async fn install() -> Result<()> {
    let executable = std::env::current_exe()?;
    let script = executable
        .parent()
        .into_iter()
        .flat_map(Path::ancestors)
        .find_map(script_at)
        .context("Thiếu trình cài Full Pack. Chạy lại AgentBridge Setup.")?;
    let powershell =
        PathBuf::from(std::env::var_os("SystemRoot").context("Không tìm được thư mục Windows")?)
            .join("System32/WindowsPowerShell/v1.0/powershell.exe");
    let mut command = Command::new(powershell);
    command
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-File",
        ])
        .arg(script)
        .arg("-RustShared")
        .arg("-DataDirectory")
        .arg(data::rust_data())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut child = external::managed_command(command)
        .spawn()
        .context("Không chạy được trình cài Full Pack")?;
    let status = tokio::time::timeout(Duration::from_secs(900), child.wait())
        .await
        .context(
            "Cài Full Pack quá 15 phút. Kiểm tra mạng và chọn Sửa/Cài Full Pack để tiếp tục.",
        )??;
    ensure!(
        status.success(),
        "Full Pack chưa cài xong ({status}). Kiểm tra mạng và chọn Sửa/Cài Full Pack để thử lại."
    );
    Ok(())
}

pub struct Report {
    pub summary: String,
    pub providers: String,
}

pub async fn inspect() -> Result<Report> {
    let expected: Config = serde_json::from_str(PACK)?;
    let expected = expected.gateway.external_tool_allowlist();
    let built_in = crate::shared::built_in_tool_names().count();
    if let Some(profile) = shared_profile::Profile::load()?
        && profile.setup_workspace.is_some()
        && super::setup::full_access_device(&super::setup::access_path()).as_deref()
            == Some(&profile.device_id)
    {
        let base = super::setup::origin(&profile.gateway_url)?;
        if let Ok(catalog) = profile
            .catalog(&crate::compat::http_client(&base)?, &base)
            .await
            && catalog.online
        {
            let names: BTreeSet<_> = catalog.external.into_iter().collect();
            let count = names.intersection(expected).count();
            return Ok(Report {
                summary: format!(
                    "Gateway đang quảng bá {} tool tích hợp + {count}/{} tool external chuẩn. Làm mới tool list trong ChatGPT sau khi thay đổi.",
                    catalog.built_in.len(),
                    expected.len()
                ),
                providers: summarize(expected, &names, &BTreeMap::new()),
            });
        }
    }
    let path = data::default_config_path();
    let settings = crate::read_config(None, Some(&path))?;
    let workspaces = crate::files::Workspaces::new(settings.workspaces)?;
    let host = external::Host::new(&settings.external_mcp, workspaces.entries());
    let mut names = BTreeSet::new();
    let mut errors = BTreeMap::new();
    for catalog in host.catalogs().await {
        if catalog.error.is_some() {
            errors.insert(catalog.provider, "cần sửa");
        }
        names.extend(
            catalog
                .tools
                .into_iter()
                .filter(|tool| {
                    external::shared_schema_compatible(tool)
                        && settings
                            .gateway
                            .external_tool_allowlist()
                            .contains(tool.name.as_ref())
                })
                .map(|tool| tool.name.into_owned()),
        );
    }
    let count = names.intersection(expected).count();
    Ok(Report {
        summary: format!(
            "Trên máy này: {built_in} tool tích hợp định nghĩa, {count}/{} tool external chuẩn đã dò được. Ghép máy và bật Full Access để kiểm tra catalog Gateway.",
            expected.len()
        ),
        providers: summarize(expected, &names, &errors),
    })
}

fn summarize(
    expected: &BTreeSet<String>,
    names: &BTreeSet<String>,
    errors: &BTreeMap<String, &str>,
) -> String {
    let mut providers = BTreeMap::<&str, (usize, usize)>::new();
    for tool in expected {
        if let Some((provider, _)) = tool.split_once('.') {
            let count = providers.entry(provider).or_default();
            count.0 += usize::from(names.contains(tool));
            count.1 += 1;
        }
    }
    let items: Vec<_> = providers
        .iter()
        .map(|(name, (found, total))| {
            let note = errors.get(*name).map_or("", |_| " (cần sửa)");
            format!("{name} {found}/{total}{note}")
        })
        .collect();
    items
        .chunks(3)
        .map(|line| line.join("  ·  "))
        .collect::<Vec<_>>()
        .join("\r\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn core_has_no_external_providers_and_missing_browsers_are_not_advertised() -> Result<()>
    {
        let temporary = tempfile::tempdir()?;
        let root = temporary.path();
        let pack: Config = serde_json::from_str(PACK)?;
        let expected: BTreeSet<_> = crate::shared::built_in_tool_names()
            .map(str::to_owned)
            .chain(pack.gateway.external_tool_allowlist().iter().cloned())
            .collect();
        assert_eq!(
            expected,
            include_str!("../tests/rust-shared-baseline.txt")
                .lines()
                .map(str::to_owned)
                .collect()
        );
        let core = external::Host::with_root(&Config::default().external_mcp, &[], root);
        assert!(core.catalogs().await.is_empty());
        std::fs::write(root.join("revision"), "a".repeat(32))?;
        let host = external::Host::with_root(&pack.external_mcp, &[], root);
        let catalogs = host.catalogs().await;
        for name in ["chrome-devtools", "playwright"] {
            let browser = catalogs
                .iter()
                .find(|catalog| catalog.provider == name)
                .unwrap();
            assert!(
                browser.error.is_some() && browser.tools.is_empty(),
                "{name}"
            );
        }
        assert!(
            !crate::gateway::external_tools(&host, pack.gateway.external_tool_allowlist())
                .await
                .iter()
                .any(|tool| tool.name.starts_with("chrome-devtools.")
                    || tool.name.starts_with("playwright."))
        );
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires network access to public third-party provider endpoints"]
    async fn full_pack_public_provider_read_only_smoke() -> Result<()> {
        use rmcp::model::{CallToolRequestParams, CallToolResponse};
        use serde_json::json;
        let temp = tempfile::tempdir()?;
        let config: Config = serde_json::from_str(PACK)?;
        let host = external::Host::with_root(&config.external_mcp, &[], temp.path());
        let results = futures_util::future::join_all(
            [
                (
                    "fetch-mcp.fetch",
                    json!({"url":"https://example.com/","max_length":1024}),
                ),
                (
                    "context7.resolve-library-id",
                    json!({"libraryName":"react","query":"React useState documentation"}),
                ),
                (
                    "github-mcp.list_commits",
                    json!({"owner":"microsoft","repo":"playwright","perPage":1}),
                ),
            ]
            .into_iter()
            .map(|(name, args)| {
                let host = &host;
                async move {
                    let request = CallToolRequestParams::new(name)
                        .with_arguments(args.as_object().unwrap().clone());
                    let result = host.call(request).await;
                    match result {
                        Ok(CallToolResponse::Complete(reply)) if reply.is_error != Some(true) => {
                            eprintln!("{name}: OK");
                            true
                        }
                        other => {
                            eprintln!("{name}: {other:?}");
                            false
                        }
                    }
                }
            }),
        )
        .await;
        assert!(results.into_iter().all(|passed| passed));
        Ok(())
    }
}
