use std::{collections::BTreeMap, env, sync::Arc, time::Duration};

use anyhow::{Context, Result, anyhow, bail, ensure};
use futures_util::future::try_join_all;
use reqwest::{Client, redirect};
use rmcp::{
    ErrorData, ServerHandler, ServiceExt,
    model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, ClientCapabilities, ClientConfig,
        Implementation, ListToolsResult, PaginatedRequestParams, ProtocolVersion,
        ServerCapabilities, ServerConfig, Tool,
    },
    service::{RequestContext, RoleClient, RoleServer, RunningService, ServiceError},
    transport::streamable_http_client::{
        StreamableHttpClientTransport, StreamableHttpClientTransportConfig,
    },
};
use serde_json::json;
use tokio::{
    sync::{Mutex, RwLock},
    time::timeout,
};
use url::{Host, Url};

use crate::mcp;

pub const TOKEN_ENV: &str = "AGENTBRIDGE_MCP_ACCESS_TOKEN";
const SHARDS: [(&str, &str); 3] = [("A", "mcp/a"), ("B", "mcp/b"), ("Android", "mcp/android/a")];

type McpSession = RunningService<RoleClient, ClientConfig>;

struct Endpoint {
    label: &'static str,
    url: Url,
    http: Client,
    token: Option<Arc<str>>,
    connection: Mutex<Option<Arc<McpSession>>>,
}

impl Endpoint {
    async fn connect(&self) -> Result<Arc<McpSession>> {
        let mut connection = self.connection.lock().await;
        if let Some(active) = connection.as_ref().filter(|session| !session.is_closed()) {
            return Ok(active.clone());
        }
        let mut config = StreamableHttpClientTransportConfig::with_uri(self.url.as_str())
            .reinit_on_expired_session(false)
            .max_error_response_size(1024);
        if let Some(token) = &self.token {
            config.auth_header = Some(token.to_string());
        }
        let client = ClientConfig::new(ClientCapabilities::default(), implementation())
            .with_protocol_version(ProtocolVersion::V_2025_11_25);
        let transport = StreamableHttpClientTransport::with_client(self.http.clone(), config);
        let running = timeout(Duration::from_secs(15), client.serve(transport))
            .await
            .context("MCP initialization timed out")??;
        let running = Arc::new(running);
        *connection = Some(running.clone());
        Ok(running)
    }

    async fn invalidate(&self, previous: &Arc<McpSession>) {
        let mut connection = self.connection.lock().await;
        if connection
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, previous))
        {
            *connection = None;
        }
    }

    async fn list(&self) -> Result<Vec<Tool>> {
        let session = self.connect().await?;
        match timeout(
            Duration::from_secs(20),
            session.peer().list_all_tools_with_max_pages(32),
        )
        .await
        {
            Ok(Ok(result)) => Ok(result.items),
            Ok(Err(error)) => {
                self.invalidate(&session).await;
                Err(error.into())
            }
            Err(error) => {
                self.invalidate(&session).await;
                Err(error).context("tools/list timed out")
            }
        }
    }

    async fn call(&self, request: CallToolRequestParams) -> Result<CallToolResponse, ErrorData> {
        let session = self
            .connect()
            .await
            .map_err(|error| self.unavailable(error))?;
        match timeout(
            Duration::from_secs(300),
            session.peer().call_tool_once(request),
        )
        .await
        {
            Ok(Ok(response)) => Ok(response),
            Ok(Err(ServiceError::McpError(error))) => Err(error),
            Ok(Err(error)) => {
                // A later client request can reconnect. The current call is never replayed.
                self.invalidate(&session).await;
                Err(self.unavailable(error))
            }
            Err(_) => Err(ErrorData::internal_error(
                format!(
                    "Gateway shard {} did not finish this call in time",
                    self.label
                ),
                None,
            )),
        }
    }

    fn unavailable(&self, error: impl std::fmt::Display) -> ErrorData {
        ErrorData::internal_error(
            format!("Gateway shard {} at {}: {error:#}", self.label, self.url),
            None,
        )
    }
}

struct Catalog {
    entries: BTreeMap<String, (usize, Tool)>,
    counts: Vec<usize>,
}

struct Bridge {
    endpoints: Vec<Endpoint>,
    catalog: RwLock<Option<Catalog>>,
    refresh: Mutex<()>,
}

impl Bridge {
    async fn new(base: &str) -> Result<Self> {
        Self::with_token(base, env::var(TOKEN_ENV).ok()).await
    }

    async fn with_token(base: &str, token: Option<String>) -> Result<Self> {
        let base = validate_url(base)?;
        let token = match token {
            Some(value) if !value.is_empty() => {
                let header = format!("Bearer {value}");
                reqwest::header::HeaderValue::from_str(&header)
                    .ok()
                    .context("MCP access token is invalid")?;
                Some(Arc::<str>::from(value))
            }
            _ => None,
        };
        let http = http_client(&base)?;
        let paths = if is_shared(&http, &base).await {
            &[("Shared", "mcp")][..]
        } else {
            &SHARDS[..]
        };
        let endpoints = paths
            .iter()
            .map(|&(label, path)| {
                let url = base.join(path).context("Creating Gateway shard URL")?;
                Ok(Endpoint {
                    label,
                    url,
                    http: http.clone(),
                    token: token.clone(),
                    connection: Mutex::new(None),
                })
            })
            .collect::<Result<_>>()?;
        Ok(Self {
            endpoints,
            catalog: RwLock::new(None),
            refresh: Mutex::new(()),
        })
    }

    async fn refresh_catalog(&self) -> Result<(), ErrorData> {
        let _refresh = self.refresh.lock().await;
        let lists = try_join_all(self.endpoints.iter().map(|endpoint| async {
            endpoint
                .list()
                .await
                .map_err(|error| endpoint.unavailable(error))
        }))
        .await?;
        let mut entries = BTreeMap::new();
        let mut counts = Vec::new();
        for (index, tools) in lists.into_iter().enumerate() {
            counts.push(tools.len());
            for tool in tools {
                entries
                    .entry(tool.name.to_string())
                    .or_insert((index, tool));
            }
        }
        *self.catalog.write().await = Some(Catalog { entries, counts });
        Ok(())
    }

    async fn route(&self, name: &str) -> Option<usize> {
        self.catalog
            .read()
            .await
            .as_ref()?
            .entries
            .get(name)
            .map(|(index, _)| *index)
    }
}

async fn is_shared(http: &Client, base: &Url) -> bool {
    let Ok(url) = base.join(".well-known/oauth-protected-resource/mcp") else {
        return false;
    };
    let Ok(response) = http.get(url).timeout(Duration::from_secs(3)).send().await else {
        return false;
    };
    let Ok(response) = response.error_for_status() else {
        return false;
    };
    response
        .json::<serde_json::Value>()
        .await
        .ok()
        .and_then(|metadata| Url::parse(metadata["resource"].as_str()?).ok())
        .is_some_and(|resource| resource.path().ends_with("/mcp"))
}

impl ServerHandler for Bridge {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(implementation())
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        self.refresh_catalog().await?;
        let mut tools = self
            .catalog
            .read()
            .await
            .as_ref()
            .map(|catalog| {
                catalog
                    .entries
                    .values()
                    .map(|(_, tool)| tool.clone())
                    .collect()
            })
            .unwrap_or_default();
        crate::efficiency::catalog(&mut tools, crate::efficiency::options(&context.meta));
        Ok(ListToolsResult::with_all_items(tools))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let start = std::time::Instant::now();
        let key = crate::efficiency::owner(&format!("compat:{:p}", self));
        let name = request.name.clone();
        let max = crate::efficiency::limit(crate::efficiency::options(&context.meta))?;
        let _active = crate::efficiency::Activity::start(key, &name);
        let call = async {
            if name == "agent_stats" {
                return Ok(crate::efficiency::report(
                    key,
                    request
                        .arguments
                        .as_ref()
                        .and_then(|a| a.get("summary"))
                        .is_some_and(|v| v == true),
                ));
            }
            let index = match self.route(&request.name).await {
                Some(index) => index,
                None => {
                    self.refresh_catalog().await?;
                    self.route(&request.name).await.ok_or_else(|| {
                        ErrorData::invalid_params(
                            format!("Unknown Gateway tool '{}'", request.name),
                            None,
                        )
                    })?
                }
            };
            self.endpoints[index].call(request).await
        };
        tokio::select! {
            biased;
            _ = context.ct.cancelled() => Ok(CallToolResult::structured_error(json!({
                "code":"COMMAND_CANCELLED","message":"MCP client cancelled the call"
            })).into()),
            result = call => result.map(|r|crate::efficiency::finish(key,&name,start,max,r)),
        }
    }
}

fn implementation() -> Implementation {
    Implementation::new("AgentBridge Rust Compatibility", env!("CARGO_PKG_VERSION"))
}

fn loopback(url: &Url) -> bool {
    match url.host() {
        Some(Host::Ipv4(address)) => address.is_loopback(),
        Some(Host::Ipv6(address)) => address.is_loopback(),
        Some(Host::Domain("localhost")) => true,
        _ => false,
    }
}

pub fn http_client(base: &Url) -> Result<Client> {
    let mut http = Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .redirect(redirect::Policy::none());
    if std::env::var("AGENTBRIDGE_HTTP_LIMITS").as_deref() == Ok("1") {
        http = http
            .pool_idle_timeout(Duration::from_secs(300))
            .pool_max_idle_per_host(8)
            .tcp_nodelay(true)
            .tcp_keepalive(Duration::from_secs(30))
            .tcp_keepalive_interval(Duration::from_secs(30));
    }
    if loopback(base) {
        http = http.no_proxy();
    }
    http.build().context("Creating the Gateway HTTP client")
}

pub fn validate_url(text: &str) -> Result<Url> {
    let mut url = Url::parse(text).context("Invalid Gateway base URL")?;
    ensure!(
        url.host().is_some()
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none(),
        "Gateway base URL cannot contain credentials, a query, or a fragment"
    );
    match url.scheme() {
        "http" if loopback(&url) => {}
        "https" => {}
        _ => bail!("Gateway requires HTTPS outside the local machine"),
    }
    let path = url.path().trim_end_matches('/');
    ensure!(
        !SHARDS
            .iter()
            .any(|(_, shard)| path.ends_with(&format!("/{shard}")))
            && !path.ends_with("/mcp"),
        "Use the Gateway base URL without an MCP endpoint path"
    );
    url.set_path(&format!("{path}/"));
    Ok(url)
}

pub async fn discover_catalog(
    base: &str,
    token: Option<String>,
) -> Result<Vec<(String, &'static str)>> {
    let bridge = Bridge::with_token(base, token).await?;
    bridge
        .refresh_catalog()
        .await
        .map_err(|error| anyhow!("{error}"))?;
    let catalog = bridge
        .catalog
        .into_inner()
        .context("Gateway catalog is unavailable")?;
    Ok(catalog
        .entries
        .into_iter()
        .map(|(name, (index, _))| (name, bridge.endpoints[index].label))
        .collect())
}

pub async fn run(base: &str) -> Result<()> {
    mcp::serve(Bridge::new(base).await?).await
}

pub async fn print_catalog(base: &str) -> Result<()> {
    let bridge = Bridge::new(base).await?;
    bridge
        .refresh_catalog()
        .await
        .map_err(|error| anyhow!("{error}"))?;
    let catalog = bridge
        .catalog
        .into_inner()
        .context("Gateway catalog is unavailable")?;
    for (endpoint, count) in bridge.endpoints.iter().zip(catalog.counts) {
        println!("{}: {count}", endpoint.label);
    }
    println!("Unique tools: {}", catalog.entries.len());
    Ok(())
}
