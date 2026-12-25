mod apps;
mod chrome;
mod chrome_workflows;
mod compat;
mod control_center;
mod desktop;
mod efficiency;
mod http_limits;
mod dev_sessions;
#[cfg(feature = "dev-execution")]
mod execution;
mod external;
mod files;
mod gateway;
mod git;
mod gui;
mod gui_data;
mod gui_handoff;
mod gui_pages;
mod lifecycle;
mod mcp;
mod native_external;
mod powershell;
mod process_supervisor;
mod project;
mod setup;
mod setup_pack;
mod shared;
mod shared_agents;
mod shared_auth;
mod shared_profile;
mod shared_store;
mod tools;
mod uia;
mod visual_compare;

use std::{env, io::IsTerminal, path::PathBuf, sync::Arc};

use anyhow::{Context, Result, bail};

use crate::{files::Workspaces, tools::Agent};

const HELP: &str = "\
AgentBridge Rust

Usage:
  agentbridge mcp [--config PATH]
  agentbridge stdio [--config PATH] [--root PATH | --write-root PATH] [--desktop]
  agentbridge gateway [--config PATH] [--root PATH | --write-root PATH] [--desktop]
  agentbridge shared-server
  agentbridge pair --gateway-url HTTPS_URL
  agentbridge setup [--pair HTTPS_URL]
  agentbridge compat [--config PATH] [--gateway-url URL]
  agentbridge catalog [--config PATH] [--gateway-url URL]
  agentbridge gui [--config PATH] [--gateway-url URL] [--hidden] [--host-shared]
  agentbridge --version

gui       Open the Windows control center (default in an interactive console).
mcp       Start the saved MCP profile from the control center.
stdio     Start a local MCP server over standard input and output.
gateway   Register this Rust worker with the existing Gateway over SignalR.
shared-server   Run the Rust MCP Gateway with Auth0 and device pairing.
pair      Pair this Windows account to a Shared Gateway.
setup     Open the Windows self-host Setup Wizard.
compat    Serve all enabled Gateway tools to a stdio MCP client.
catalog   Count the tools exported by the Gateway A, B, and Android shards.
--gateway-url  Base URL of the existing Gateway (default http://127.0.0.1:5227).
--config  Load a JSON configuration file. See agentbridge.example.json.
--root    Add a read-only workspace named 'main'.
--write-root  Add a readable and writable workspace named 'main'.
--desktop     Enable access to the interactive Windows session.
--hidden      Start the Windows control center in the notification area.
--host-shared Start the local Gateway and ngrok using shared-host.json.
";

fn main() -> Result<()> {
    let supervised_gateway = env::var_os(lifecycle::PARENT_PIPE_ENV).is_some()
        && env::args_os().nth(1).is_some_and(|mode| mode == "gateway");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let result = runtime.block_on(run());
    if supervised_gateway {
        // Finished or disconnected agents should not outlive the GUI because
        // an already-started synchronous tool call is blocked in the OS.
        runtime.shutdown_timeout(std::time::Duration::from_secs(2));
    }
    result
}

async fn run() -> Result<()> {
    let mut args = env::args_os().peekable();
    args.next();
    let interactive =
        args.peek().is_none() && std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    let mut mode = if interactive { "gui" } else { "stdio" }.to_owned();
    if let Some(first) = args.peek().and_then(|arg| arg.to_str()) {
        match first {
            #[cfg(feature = "dev-capture")]
            "capture-fixture" => return desktop::feedback::fixture_worker().await,
            "--help" | "-h" => {
                print!("{HELP}");
                return Ok(());
            }
            "--version" | "-V" => {
                println!("AgentBridge Rust {}", env!("CARGO_PKG_VERSION"));
                return Ok(());
            }
            "shared-server" => {
                args.next();
                if args.next().is_some() {
                    bail!("shared-server is configured through environment variables");
                }
                return shared::run().await;
            }
            "setup" => {
                args.next();
                let Some(flag) = args.next() else {
                    return setup::run(None);
                };
                let endpoint = args.next().and_then(|arg| arg.into_string().ok());
                anyhow::ensure!(
                    flag == "--pair" && endpoint.is_some() && args.next().is_none(),
                    "Use setup or setup --pair HTTPS_URL"
                );
                return setup::run(endpoint.as_deref());
            }
            "mcp" | "stdio" | "gateway" | "compat" | "catalog" | "gui" | "pair" => {
                mode = first.to_owned();
                args.next();
            }
            _ => {}
        }
    }

    let mut config_path = None;
    let mut gateway_url = None;
    let mut root = None;
    let mut desktop = false;
    let mut hidden = false;
    let mut host_shared = false;
    while let Some(argument) = args.next() {
        let value = |args: &mut std::iter::Peekable<_>| {
            args.next()
                .with_context(|| format!("Missing value for {}", argument.to_string_lossy()))
        };
        match argument.to_str() {
            Some("--config") => {
                if config_path.is_some() {
                    bail!("Use --config once");
                }
                config_path = Some(PathBuf::from(value(&mut args)?));
            }
            Some("--root" | "--write-root") => {
                if root.is_some() {
                    bail!("Use either --root or --write-root once");
                }
                root = Some((PathBuf::from(value(&mut args)?), argument == "--write-root"));
            }
            Some("--gateway-url") => {
                if gateway_url.is_some() {
                    bail!("Use --gateway-url once");
                }
                gateway_url = Some(
                    value(&mut args)?
                        .into_string()
                        .map_err(|_| anyhow::anyhow!("Gateway URL must be UTF-8"))?,
                );
            }
            Some("--desktop") => desktop = true,
            Some("--hidden") if mode == "gui" => hidden = true,
            Some("--host-shared") if mode == "gui" => host_shared = true,
            Some("--help" | "-h") => {
                print!("{HELP}");
                return Ok(());
            }
            _ => bail!("Unknown argument {}", argument.to_string_lossy()),
        }
    }

    if mode == "pair" {
        if config_path.is_some() || root.is_some() || desktop {
            bail!("Use pair with --gateway-url only");
        }
        return shared_profile::pair(&gateway_url.context("Specify the Shared Gateway HTTPS URL")?)
            .await;
    }
    if mode == "mcp" && (root.is_some() || desktop || gateway_url.is_some()) {
        bail!(
            "Save MCP settings in the control center or use stdio / compat with explicit options"
        );
    }
    let default_path = control_center::default_config_path();
    let implicit_path =
        matches!(mode.as_str(), "gui" | "mcp" | "gateway").then_some(default_path.as_path());
    let mut config = read_config(config_path.as_deref(), implicit_path)?;
    let from_profile = mode == "mcp";
    if from_profile {
        mode = config.mcp_mode.unwrap_or_default().as_str().to_owned();
    }
    if mode == "stdio" && gateway_url.is_some() {
        bail!("Use --gateway-url with gui, compat, catalog, or gateway");
    }
    if matches!(mode.as_str(), "compat" | "catalog" | "gui") {
        if desktop || root.is_some() {
            bail!(
                "Use filesystem and desktop options with stdio or gateway. The Gateway catalog uses Gateway permissions."
            );
        }
        let managed_host = if mode == "gui"
            && config_path.is_none()
            && gateway_url.is_none()
        {
            setup::load_host()?.filter(|h| h.pin_device.is_some() || !config.gateway.has_configured_url())
        } else {
            None
        };
        let gateway_url = if let Some(host) = managed_host {
            host_shared = true;
            host.public_origin
        } else if from_profile {
            config.gateway.resolve_profile_url()
        } else if mode == "gui" && gateway_url.is_none() && !config.gateway.has_configured_url() {
            let paired = shared_profile::Profile::load()?;
            config
                .gateway
                .resolve_url(paired.as_ref().map(|p| p.gateway_url.clone()))
        } else {
            config.gateway.resolve_url(gateway_url)
        };
        return match mode.as_str() {
            "gui" => {
                let path = std::path::absolute(config_path.unwrap_or(default_path))?;
                gui::run(
                    gateway_url,
                    path,
                    config.mcp_mode.unwrap_or(McpMode::Compat),
                    config.desktop,
                    hidden,
                    host_shared,
                )
            }
            "compat" => compat::run(&gateway_url).await,
            _ => compat::print_catalog(&gateway_url).await,
        };
    }
    if let Some((path, writable)) = root {
        config.workspaces.push(files::WorkspaceConfig {
            alias: "main".into(),
            path,
            writable,
            description: None,
        });
    }
    let desktop = desktop || config.desktop;
    if desktop {
        desktop::enable_physical_coordinates();
    }
    let workspaces = Workspaces::new(config.workspaces)?;
    let external = Arc::new(external::Host::new(
        &config.external_mcp,
        workspaces.entries(),
    ));
    let mut agent = Agent::new(workspaces, desktop)
        .with_app_config(config.app_launch)
        .with_external(external.clone());
    if mode == "gateway" {
        agent.restrict_external(config.gateway.external_tool_allowlist().clone());
        return gateway::run(agent, external, config.gateway, gateway_url).await;
    }
    mcp::run(Arc::new(agent), external).await
}

fn read_config(
    explicit: Option<&std::path::Path>,
    implicit: Option<&std::path::Path>,
) -> Result<Config> {
    let Some(path) = explicit.or(implicit) else {
        return Ok(Config::default());
    };
    let data = match std::fs::read(path) {
        Ok(data) => data,
        Err(error) if explicit.is_none() && error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Config::default());
        }
        Err(error) => return Err(error).with_context(|| format!("Reading {}", path.display())),
    };
    serde_json::from_slice(&data).with_context(|| format!("Parsing {}", path.display()))
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "lowercase")]
enum McpMode {
    #[default]
    Stdio,
    Compat,
}

impl McpMode {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Stdio => "stdio",
            Self::Compat => "compat",
        }
    }
}

#[derive(Default, serde::Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
struct Config {
    mcp_mode: Option<McpMode>,
    desktop: bool,
    workspaces: Vec<files::WorkspaceConfig>,
    external_mcp: external::Config,
    gateway: gateway::Config,
    app_launch: apps::Config,
}
