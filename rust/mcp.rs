use std::sync::Arc;

use anyhow::{Result, bail};
use rmcp::{
    ErrorData, ServerHandler, ServiceExt,
    model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Implementation,
        ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool,
        ToolAnnotations,
    },
    service::{RequestContext, RoleServer},
    transport::stdio,
};
use serde_json::{Value, json};

use crate::{
    external,
    tools::{Agent, TOOLS},
};

struct Bridge {
    agent: Arc<Agent>,
    external: Arc<external::Host>,
}

impl ServerHandler for Bridge {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build()).with_server_info(
            Implementation::new("AgentBridge Rust", env!("CARGO_PKG_VERSION")),
        )
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let opts = crate::efficiency::options(&context.meta);
        let mut tools: Vec<_> = TOOLS
            .iter()
            .filter(|tool| self.agent.desktop || !tool.access.desktop())
            .filter(|tool| crate::efficiency::select(opts, tool.name))
            .map(|tool| {
                Tool::new(
                    tool.name,
                    tool.description,
                    if crate::efficiency::brief(opts) {
                        serde_json::Map::new()
                    } else {
                        tool.schema()
                    },
                )
                .with_annotations(
                    ToolAnnotations::new()
                        .read_only(tool.access.read_only())
                        .destructive(!tool.access.read_only())
                        .open_world(tool.open_world()),
                )
            })
            .collect();
        let skip_external = opts["only"].as_str().is_some_and(|n| !n.contains('.'));
        let catalogs = if skip_external {
            Vec::new()
        } else {
            tokio::select! {
                _ = context.ct.cancelled() => {
                    return Err(ErrorData::internal_error("MCP client cancelled tool discovery", None));
                }
                catalogs = self.external.catalogs() => catalogs,
            }
        };
        for catalog in catalogs {
            if let Some(error) = catalog.error {
                eprintln!("AgentBridge external {}: {error}", catalog.provider);
            }
            tools.extend(catalog.tools);
        }
        #[cfg(feature = "dev-execution")]
        tools.push(crate::execution::definition(false));
        crate::efficiency::catalog(&mut tools, opts);
        Ok(ListToolsResult::with_all_items(tools))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let started = std::time::Instant::now();
        let name = request.name.clone();
        let max = crate::efficiency::limit(crate::efficiency::options(&context.meta))?;
        let key = Some(crate::efficiency::owner(&format!(
            "stdio:{:p}",
            Arc::as_ptr(&self.agent)
        )));
        let _active=crate::efficiency::Activity::start(key.unwrap_or_default(),&name);
        let result = if name == "agent_stats" && key.is_some() {
            crate::efficiency::report(
                key.unwrap(),
                request
                    .arguments
                    .as_ref()
                    .and_then(|a| a.get("summary"))
                    .is_some_and(|v| v == true),
            )
        } else {
            self.dispatch_call(request, context).await?
        };
        Ok(crate::efficiency::finish(
            key.unwrap_or_default(),
            &name,
            started,
            max,
            result,
        ))
    }
}

impl Bridge {
    async fn dispatch_call(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        #[cfg(feature = "dev-execution")]
        if request.name == crate::execution::NAME {
            return Ok(crate::execution::stdio(&self.agent, request, &context).await);
        }
        let Some(tool) = TOOLS.iter().find(|tool| {
            tool.name == request.name && (self.agent.desktop || !tool.access.desktop())
        }) else {
            return tokio::select! {
                _ = context.ct.cancelled() => Ok(cancelled()),
                result = self.external.call(request) => result,
            };
        };
        let mut args = request.arguments.unwrap_or_default();
        if let Err(error) = tool.validate_local(&args) {
            return Ok(CallToolResult::structured_error(json!(error)).into());
        }
        tool.apply_alias(&mut args);
        #[cfg(feature = "dev-execution")]
        let _lane = if tool.access == crate::tools::Access::DesktopWrite {
            tokio::select! {
                _ = context.ct.cancelled() => return Ok(cancelled()),
                lane = crate::execution::lane("stdio") => Some(lane),
            }
        } else {
            None
        };
        let owner = self.agent.input.owner();
        let outcome = tokio::select! {
            biased;
            _ = context.ct.cancelled() => {
                if tool.access.desktop() { owner.cancel() }
                return Ok(cancelled())
            },
            outcome = self.agent.execute_granted(tool, Value::Object(args),owner.clone(),self.agent.desktop.then_some(crate::desktop::feedback::Permit{expiry:u64::MAX,screen:true})) => outcome,
        };
        match outcome {
            Ok(mut data) => {
                let image = data
                    .as_object_mut()
                    .and_then(|object| object.remove("pngBase64"));
                let mut result = CallToolResult::structured(data);
                if let Some(Value::String(png)) = image {
                    result.content.push(ContentBlock::image(png, "image/png"));
                }
                Ok(result.into())
            }
            Err(error) => Ok(CallToolResult::structured_error(json!(error)).into()),
        }
    }
}

fn cancelled() -> CallToolResponse {
    CallToolResult::structured_error(json!({
        "code":"COMMAND_CANCELLED","message":"MCP client cancelled the call"
    }))
    .into()
}

pub async fn run(agent: Arc<Agent>, external: Arc<external::Host>) -> Result<()> {
    let result = tokio::select! {
        r=serve(Bridge { agent:agent.clone(), external })=>r,
        r=tokio::signal::ctrl_c()=>r.map_err(Into::into),
    };
    agent.input.cancel();
    agent.sessions.shutdown();
    result
}

pub async fn serve(server: impl ServerHandler) -> Result<()> {
    let reason = server.serve(stdio()).await?.waiting().await?;
    if matches!(reason, rmcp::service::QuitReason::JoinError(_)) {
        bail!("AgentBridge MCP service stopped unexpectedly: {reason:?}");
    }
    Ok(())
}
