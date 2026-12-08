use std::{env, fmt::Write, sync::OnceLock, time::Duration};

use anyhow::{Result, anyhow, ensure};
use reqwest::{
    Client, StatusCode,
    header::{ACCEPT_ENCODING, RETRY_AFTER},
};
use rmcp::{
    ErrorData,
    model::{CallToolResult, ContentBlock, JsonObject},
};
use serde::Deserialize;
use url::Url;

const ORIGIN: &str = "https://context7.com/";
const MAX_RESPONSE_BYTES: usize = 2 * 1024 * 1024;

pub async fn call(tool: &str, args: JsonObject) -> Result<CallToolResult, ErrorData> {
    static API: OnceLock<Result<Api>> = OnceLock::new();
    let api = match API.get_or_init(|| Api::new(Url::parse(ORIGIN)?)) {
        Ok(api) => api,
        Err(_) => {
            return Ok(super::failure(
                "Could not initialize the Context7 HTTP client",
            ));
        }
    };
    let key = env::var("CONTEXT7_API_KEY").ok();
    api.call(tool, args, key.as_deref()).await
}

struct Api {
    client: Client,
    base: Url,
}

impl Api {
    fn new(base: Url) -> Result<Self> {
        let client = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(60))
            .user_agent(concat!("AgentBridge/", env!("CARGO_PKG_VERSION")))
            .build()?;
        Ok(Self { client, base })
    }

    async fn call(
        &self,
        tool: &str,
        mut args: JsonObject,
        key: Option<&str>,
    ) -> Result<CallToolResult, ErrorData> {
        alias(&mut args, "query", &["userQuery", "question"]);
        let key = key.map(str::trim).filter(|value| !value.is_empty());
        let response = match tool {
            "resolve-library-id" => {
                let args: Search = super::args(args)?;
                require_text(&args.library_name, "libraryName")?;
                require_text(&args.query, "query")?;
                self.search(args, key).await
            }
            "query-docs" => {
                alias(
                    &mut args,
                    "libraryId",
                    &["context7CompatibleLibraryID", "libraryID", "libraryName"],
                );
                let args: Query = super::args(args)?;
                require_text(&args.library_id, "libraryId")?;
                require_text(&args.query, "query")?;
                self.docs(args, key).await
            }
            _ => return Err(super::unknown_tool()),
        };
        Ok(match response {
            Ok(text) => CallToolResult::success(vec![ContentBlock::text(text)]),
            Err(error) => super::failure(error),
        })
    }

    async fn search(&self, args: Search, key: Option<&str>) -> Result<String> {
        let query = [
            ("libraryName", args.library_name.as_str()),
            ("query", args.query.as_str()),
        ];
        let body = self.get("/api/v2/libs/search", &query, key).await?;
        let result: Matches = serde_json::from_slice(&body)
            .map_err(|_| anyhow!("Context7 returned an invalid library listing"))?;
        Ok(result.format())
    }

    async fn docs(&self, args: Query, key: Option<&str>) -> Result<String> {
        let mut query = vec![
            ("libraryId", args.library_id.as_str()),
            ("query", args.query.as_str()),
            ("type", "txt"),
        ];
        for (name, value) in [
            ("language", args.language.as_deref()),
            ("version", args.version.as_deref()),
        ] {
            if let Some(value) = value.filter(|value| !value.trim().is_empty()) {
                query.push((name, value));
            }
        }
        let body = self.get("/api/v2/context", &query, key).await?;
        let text = String::from_utf8_lossy(&body);
        Ok(if text.trim().is_empty() {
            "Context7 found no documentation. Use resolve-library-id to check the library ID."
                .to_owned()
        } else {
            text.into_owned()
        })
    }

    async fn get(&self, path: &str, query: &[(&str, &str)], key: Option<&str>) -> Result<Vec<u8>> {
        let mut url = self.base.join(path)?;
        url.query_pairs_mut().extend_pairs(query.iter().copied());
        let mut request = self.client.get(url).header(ACCEPT_ENCODING, "identity");
        if let Some(key) = key {
            request = request.bearer_auth(key);
        }
        let mut response = request.send().await.map_err(|error| {
            if error.is_timeout() {
                anyhow!("The Context7 request timed out")
            } else if error.is_builder() {
                anyhow!("The Context7 request or API key format is invalid")
            } else {
                anyhow!("Could not connect to the Context7 API")
            }
        })?;
        let status = response.status();
        let retry_after = response
            .headers()
            .get(RETRY_AFTER)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<u64>().ok());
        // The request query and Authorization header can contain sensitive values.
        // Report status messages without echoing the URL or an upstream error body.
        ensure!(
            status.is_success(),
            "{}",
            http_error(status, key.is_some(), retry_after)
        );
        let mut content = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| anyhow!("Could not read the Context7 response"))?
        {
            ensure!(
                chunk.len() <= MAX_RESPONSE_BYTES - content.len(),
                "The Context7 response exceeded 2 MiB"
            );
            content.extend_from_slice(&chunk);
        }
        Ok(content)
    }
}

fn http_error(status: StatusCode, has_key: bool, retry_after: Option<u64>) -> String {
    match status {
        StatusCode::BAD_REQUEST => "Context7 rejected the library or query parameters.".to_owned(),
        StatusCode::UNAUTHORIZED if has_key => "Context7 rejected CONTEXT7_API_KEY. Check your key.".to_owned(),
        StatusCode::UNAUTHORIZED => "Context7 requires an API key for this request. Set CONTEXT7_API_KEY.".to_owned(),
        StatusCode::PAYMENT_REQUIRED => "Context7 rejected the request due to the team's usage or spending limit.".to_owned(),
        StatusCode::FORBIDDEN => "Context7 denied access. Check the library and the key's team settings.".to_owned(),
        StatusCode::NOT_FOUND => "Context7 found no matching library, version or documentation. Check the library ID and query.".to_owned(),
        StatusCode::TOO_MANY_REQUESTS => {
            let mut message = "Context7 rate limit or quota reached.".to_owned();
            if let Some(seconds) = retry_after {
                let _ = write!(message, " Retry after {seconds} seconds.");
            }
            if !has_key {
                message.push_str(" Set CONTEXT7_API_KEY to use your account's quota.");
            }
            message
        }
        _ => format!("Context7 returned HTTP {}.", status.as_u16()),
    }
}

fn alias(args: &mut JsonObject, name: &str, alternatives: &[&str]) {
    if !args.contains_key(name)
        && let Some(value) = alternatives
            .iter()
            .find_map(|alternative| args.remove(*alternative))
    {
        args.insert(name.to_owned(), value);
    }
}

fn require_text(value: &str, name: &str) -> Result<(), ErrorData> {
    if value.trim().is_empty() {
        return Err(ErrorData::invalid_params(
            format!("{name} must not be blank"),
            None,
        ));
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Search {
    library_name: String,
    query: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Query {
    library_id: String,
    query: String,
    language: Option<String>,
    version: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Matches {
    results: Vec<Library>,
    #[serde(default)]
    search_filter_applied: bool,
}

impl Matches {
    fn format(self) -> String {
        let mut output = if self.results.is_empty() {
            String::new()
        } else {
            "Available Libraries:\n\n".to_owned()
        };
        if self.search_filter_applied {
            output.push_str("Your teamspace's library filters were applied.\n\n");
        }
        if self.results.is_empty() {
            output.push_str("No documentation libraries found matching your query.");
        }
        for (index, library) in self.results.into_iter().enumerate() {
            if index > 0 {
                output.push_str("\n----------\n");
            }
            library.format(&mut output);
        }
        output
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Library {
    id: String,
    title: String,
    description: Option<String>,
    total_snippets: Option<i64>,
    trust_score: Option<f64>,
    benchmark_score: Option<f64>,
    source: Option<String>,
}

impl Library {
    fn format(self, output: &mut String) {
        let _ = write!(
            output,
            "- Title: {}\n- Context7-compatible library ID: {}",
            self.title, self.id
        );
        if let Some(description) = self.description.filter(|value| !value.is_empty()) {
            let _ = write!(output, "\n- Description: {description}");
        }
        if let Some(count) = self.total_snippets.filter(|value| *value >= 0) {
            let _ = write!(output, "\n- Code Snippets: {count}");
        }
        let reputation = match self.trust_score {
            Some(score) if score >= 7.0 => "High",
            Some(score) if score >= 4.0 => "Medium",
            Some(score) if score >= 0.0 => "Low",
            _ => "Unknown",
        };
        let _ = write!(output, "\n- Source Reputation: {reputation}");
        if let Some(score) = self.benchmark_score.filter(|value| *value > 0.0) {
            let _ = write!(output, "\n- Benchmark Score: {score}");
        }
        if let Some(source) = self.source.filter(|value| !value.is_empty()) {
            let _ = write!(output, "\n- Source: {source}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        Json, Router,
        extract::Query,
        http::{HeaderMap, header::AUTHORIZATION},
        response::{IntoResponse, Redirect, Response},
        routing::get,
    };
    use serde_json::json;
    use std::collections::HashMap;

    fn arguments(value: serde_json::Value) -> JsonObject {
        value.as_object().unwrap().clone()
    }

    fn text(reply: &CallToolResult) -> &str {
        &reply.content[0].as_text().unwrap().text
    }

    async fn test_api() -> Result<Api> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let router = Router::new()
            .route("/api/v2/libs/search", get(search_fixture))
            .route("/api/v2/context", get(docs_fixture))
            .route(
                "/unexpected",
                get(|| async { "Unexpected redirect target" }),
            );
        tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        Api::new(Url::parse(&format!("http://{address}/"))?)
    }

    async fn search_fixture(
        Query(query): Query<HashMap<String, String>>,
        headers: HeaderMap,
    ) -> Response {
        match query.get("libraryName").map(String::as_str) {
            Some("C++ & Rust") if query.get("query").is_some_and(|query| query == "Hàm bất đồng bộ?")
                && query.len() == 2 && !headers.contains_key(AUTHORIZATION) => Json(json!({
                    "searchFilterApplied":true,
                    "results":[{"id":"/example/library","title":"Library","description":"Fixture description",
                        "trustScore":9.5,"totalSnippets":14,"benchmarkScore":87.5}]
                })).into_response(),
            Some("empty") => Json(json!({"results":[]})).into_response(),
            Some("limited") => (StatusCode::TOO_MANY_REQUESTS, [(RETRY_AFTER, "24")], "Sensitive upstream body").into_response(),
            Some("invalid-key") => (StatusCode::UNAUTHORIZED, "Sensitive upstream body").into_response(),
            Some("redirect") => Redirect::temporary("/unexpected").into_response(),
            _ => (StatusCode::BAD_REQUEST, "Unexpected search fields").into_response(),
        }
    }

    async fn docs_fixture(
        Query(query): Query<HashMap<String, String>>,
        headers: HeaderMap,
    ) -> Response {
        if query
            .get("libraryId")
            .is_some_and(|id| id == "/example/library@1.2.3")
            && query
                .get("query")
                .is_some_and(|query| query == "Fetch & cache")
            && query
                .get("language")
                .is_some_and(|language| language == "C#")
            && query
                .get("version")
                .is_some_and(|version| version == "^1.2.3")
            && query.get("type").is_some_and(|format| format == "txt")
            && query.len() == 5
            && headers
                .get(AUTHORIZATION)
                .is_some_and(|value| value == "Bearer ctx7sk-fixture")
        {
            "# Fixture documentation\n\nUse the cached client.".into_response()
        } else {
            (StatusCode::BAD_REQUEST, "Unexpected docs fields").into_response()
        }
    }

    #[tokio::test]
    async fn calls_both_endpoints_with_encoded_arguments_and_optional_key() -> Result<()> {
        let api = test_api().await?;
        let search = api
            .call(
                "resolve-library-id",
                arguments(json!({
                    "libraryName":"C++ & Rust", "query":"Hàm bất đồng bộ?", "question":"ignored"
                })),
                None,
            )
            .await?;
        assert_ne!(search.is_error, Some(true), "{search:?}");
        assert!(
            text(&search).contains("/example/library")
                && text(&search).contains("Source Reputation: High")
        );
        assert!(text(&search).contains("filters were applied"));

        let docs = api.call("query-docs", arguments(json!({
            "context7CompatibleLibraryID":"/example/library@1.2.3", "userQuery":"Fetch & cache", "language":"C#", "version":"^1.2.3"
        })), Some("ctx7sk-fixture")).await?;
        assert_ne!(docs.is_error, Some(true), "{docs:?}");
        assert!(text(&docs).starts_with("# Fixture documentation"));
        Ok(())
    }

    #[tokio::test]
    async fn reports_empty_results_and_handles_auth_rate_limits_and_redirects() -> Result<()> {
        let api = test_api().await?;
        let search = |name: &str| arguments(json!({"libraryName":name,"query":"docs"}));
        let empty = api
            .call("resolve-library-id", search("empty"), None)
            .await?;
        assert_ne!(empty.is_error, Some(true));
        assert!(text(&empty).contains("No documentation libraries"));
        let limited = api
            .call("resolve-library-id", search("limited"), None)
            .await?;
        assert_eq!(limited.is_error, Some(true));
        assert!(
            text(&limited).contains("24 seconds") && text(&limited).contains("CONTEXT7_API_KEY")
        );
        let unauthorized = api
            .call(
                "resolve-library-id",
                search("invalid-key"),
                Some("ctx7sk-fixture"),
            )
            .await?;
        assert_eq!(unauthorized.is_error, Some(true));
        assert!(text(&unauthorized).contains("rejected CONTEXT7_API_KEY"));
        assert!(
            !text(&unauthorized).contains("ctx7sk-fixture")
                && !text(&unauthorized).contains("Sensitive upstream body")
        );
        let redirect = api
            .call(
                "resolve-library-id",
                search("redirect"),
                Some("ctx7sk-fixture"),
            )
            .await?;
        assert_eq!(redirect.is_error, Some(true));
        assert!(text(&redirect).contains("HTTP 307"));
        assert!(
            api.call("resolve-library-id", search("  "), None)
                .await
                .is_err()
        );
        assert!(
            api.call("unregistered", search("unused"), None)
                .await
                .is_err()
        );
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires network access and available Context7 quota"]
    async fn queries_public_context7_documentation() -> Result<()> {
        use rmcp::model::{CallToolRequestParams, CallToolResponse};

        let config = if let Some(profile) = env::var_os("AGENTBRIDGE_TEST_TARGET_PROFILE") {
            let config: crate::Config = serde_json::from_slice(&std::fs::read(profile)?)?;
            assert!(config.external_mcp.hybrid_browsers);
            for tool in ["context7.resolve-library-id", "context7.query-docs"] {
                assert!(config.gateway.external_tool_allowlist().contains(tool));
            }
            config.external_mcp
        } else {
            serde_json::from_value(json!({"enabled":["context7"]}))?
        };
        let root = tempfile::tempdir()?;
        let host = crate::external::Host::with_root(&config, &[], root.path());
        let cases = [
            (
                "context7.resolve-library-id",
                json!({"libraryName":"tokio","query":"runtime and time"}),
                "context7-compatible library id:",
            ),
            (
                "context7.query-docs",
                json!({"libraryId":"/tokio-rs/tokio","query":"How do I use tokio::time sleep?","language":"Rust"}),
                "sleep",
            ),
        ];
        for (tool, params, expected) in cases {
            let request = CallToolRequestParams::new(tool).with_arguments(arguments(params));
            let CallToolResponse::Complete(reply) = host.call(request).await? else {
                anyhow::bail!("{tool} did not complete");
            };
            assert_ne!(reply.is_error, Some(true), "{tool}: {reply:?}");
            assert!(
                text(&reply).to_ascii_lowercase().contains(expected),
                "{tool}"
            );
        }
        Ok(())
    }
}
