use std::{collections::HashSet, env, fmt, sync::OnceLock, time::Duration};

use anyhow::{Context, Result, anyhow, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use reqwest::{
    Client, Method, StatusCode,
    header::{ACCEPT, ACCEPT_ENCODING, AUTHORIZATION, HeaderValue, RETRY_AFTER},
};
use rmcp::{
    ErrorData,
    model::{CallToolResult, ContentBlock, JsonObject},
};
use serde_json::{Value, json};
use url::Url;
use zeroize::Zeroizing;

const ORIGIN: &str = "https://api.github.com/";
const API_VERSION: &str = "2022-11-28";
const MAX_RESPONSE_BYTES: usize = 6 * 1024 * 1024;

pub async fn call(tool: &str, args: JsonObject) -> Result<CallToolResult, ErrorData> {
    #[cfg(test)]
    if let Ok((api, token)) = HTTP_TEST_FIXTURE.try_with(Clone::clone) {
        return api.call(tool, args, Some(token)).await;
    }
    static API: OnceLock<Result<Api>> = OnceLock::new();
    let api = match API.get_or_init(|| Api::new(Url::parse(ORIGIN)?)) {
        Ok(api) => api,
        Err(_) => {
            return Ok(super::failure(
                "Could not initialize the GitHub HTTP client",
            ));
        }
    };
    let key = env::var("GITHUB_PERSONAL_ACCESS_TOKEN")
        .ok()
        .map(Zeroizing::new);
    api.call(tool, args, key.as_ref().map(|value| value.as_str()))
        .await
}

#[cfg(test)]
tokio::task_local! {
    static HTTP_TEST_FIXTURE: (Api, &'static str);
}

#[cfg_attr(test, derive(Clone))]
struct Api {
    client: Client,
    base: Url,
}

impl Api {
    fn new(base: Url) -> Result<Self> {
        Ok(Self {
            client: Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(35))
                .user_agent(concat!("AgentBridge/", env!("CARGO_PKG_VERSION")))
                .build()?,
            base,
        })
    }

    async fn call(
        &self,
        tool: &str,
        args: JsonObject,
        token: Option<&str>,
    ) -> Result<CallToolResult, ErrorData> {
        let schema = super::catalog()
            .iter()
            .find(|entry| entry.name.strip_prefix("github-mcp.") == Some(tool))
            .ok_or_else(super::unknown_tool)?;
        validate_args(&schema.input_schema, &args)?;
        let token = token.map(str::trim).filter(|value| !value.is_empty());
        let session = match Session::new(self, token) {
            Ok(session) => session,
            Err(error) => return Ok(super::failure(error)),
        };
        if session.authorization.is_none() && requires_token(tool) {
            return Ok(super::failure(
                "Set GITHUB_PERSONAL_ACCESS_TOKEN in the Windows Agent or MCP process to use this tool.",
            ));
        }
        let result = session.run(tool, &args).await;
        Ok(match result {
            Ok(_) if tool == "update_pull_request_branch" => {
                CallToolResult::success(vec![ContentBlock::text(format!(
                    "Successfully updated pull request branch for PR #{}",
                    args["pull_number"]
                ))])
            }
            Ok(mut data) => {
                redact_clone_tokens(&mut data);
                CallToolResult::success(vec![ContentBlock::text(
                    serde_json::to_string_pretty(&data).expect("serializable JSON"),
                )])
            }
            Err(error) => super::failure(format!("{error:#}")),
        })
    }
}

struct Session<'a> {
    api: &'a Api,
    authorization: Option<HeaderValue>,
}

impl<'a> Session<'a> {
    fn new(api: &'a Api, token: Option<&str>) -> Result<Self> {
        let authorization = token
            .map(|value| {
                let encoded = Zeroizing::new(format!("Bearer {value}"));
                let mut header = HeaderValue::from_str(&encoded).map_err(|_| {
                    anyhow!("GITHUB_PERSONAL_ACCESS_TOKEN is not a valid HTTP credential.")
                })?;
                header.set_sensitive(true);
                Ok::<_, anyhow::Error>(header)
            })
            .transpose()?;
        Ok(Self { api, authorization })
    }

    async fn run(&self, tool: &str, args: &JsonObject) -> Result<Value> {
        match tool {
            "search_repositories" => {
                let params = vec![
                    ("q", string(args, "query")?.to_owned()),
                    (
                        "page",
                        args.get("page").map(scalar).unwrap_or_else(|| "1".into()),
                    ),
                    (
                        "per_page",
                        args.get("perPage")
                            .map(scalar)
                            .unwrap_or_else(|| "30".into()),
                    ),
                ];
                self.get(&["search", "repositories"], &params).await
            }
            "search_code" | "search_issues" | "search_users" => {
                let endpoint = tool.strip_prefix("search_").expect("search operation");
                let search = query(args, &["q", "sort", "order", "page", "per_page"]);
                self.get(&["search", endpoint], &search).await
            }
            "create_repository" => {
                let mut body = fields(args, &["name", "description", "private"]);
                if let Some(init) = args.get("autoInit") {
                    body.insert("auto_init".into(), init.clone());
                }
                self.send(Method::POST, &["user", "repos"], body).await
            }
            _ => {
                let owner = string(args, "owner")?;
                let repo = string(args, "repo")?;
                validate_segment(owner, "owner")?;
                validate_segment(repo, "repo")?;
                self.repo_tool(tool, &["repos", owner, repo], args).await
            }
        }
    }

    async fn repo_tool(&self, tool: &str, repo: &[&str], args: &JsonObject) -> Result<Value> {
        match tool {
            "fork_repository" => {
                self.send(
                    Method::POST,
                    &under(repo, &["forks"]),
                    fields(args, &["organization"]),
                )
                .await
            }
            "create_branch" => self.create_branch(repo, args).await,
            "get_file_contents" => {
                self.file_contents(repo, string(args, "path")?, optional(args, "branch"), true)
                    .await
            }
            "create_or_update_file" => self.write_file(repo, args).await,
            "push_files" => self.push_files(repo, args).await,
            "list_commits" => {
                let mut params = query(args, &["sha", "page"]);
                if let Some(per_page) = args.get("perPage") {
                    params.push(("per_page", scalar(per_page)));
                }
                self.get(&under(repo, &["commits"]), &params).await
            }
            "create_issue" => {
                self.send(
                    Method::POST,
                    &under(repo, &["issues"]),
                    fields(args, &["title", "body", "assignees", "milestone", "labels"]),
                )
                .await
            }
            "list_issues" => {
                let mut params = query(
                    args,
                    &["direction", "page", "per_page", "since", "sort", "state"],
                );
                if let Some(labels) = args.get("labels").and_then(Value::as_array) {
                    params.push((
                        "labels",
                        labels
                            .iter()
                            .filter_map(Value::as_str)
                            .collect::<Vec<_>>()
                            .join(","),
                    ));
                }
                self.get(&under(repo, &["issues"]), &params).await
            }
            "get_issue" | "update_issue" | "add_issue_comment" => {
                self.issue_tool(tool, repo, args).await
            }
            "create_pull_request" => {
                self.send(
                    Method::POST,
                    &under(repo, &["pulls"]),
                    fields(
                        args,
                        &[
                            "title",
                            "body",
                            "head",
                            "base",
                            "draft",
                            "maintainer_can_modify",
                        ],
                    ),
                )
                .await
            }
            "list_pull_requests" => {
                let params = query(
                    args,
                    &[
                        "state",
                        "head",
                        "base",
                        "sort",
                        "direction",
                        "page",
                        "per_page",
                    ],
                );
                self.get(&under(repo, &["pulls"]), &params).await
            }
            "get_pull_request"
            | "create_pull_request_review"
            | "merge_pull_request"
            | "get_pull_request_files"
            | "get_pull_request_status"
            | "update_pull_request_branch"
            | "get_pull_request_comments"
            | "get_pull_request_reviews" => self.pull_tool(tool, repo, args).await,
            _ => bail!("Unknown GitHub tool"),
        }
    }

    async fn issue_tool(&self, tool: &str, repo: &[&str], args: &JsonObject) -> Result<Value> {
        let number = number(args, "issue_number")?;
        let issue = under(repo, &["issues", &number]);
        match tool {
            "get_issue" => self.get(&issue, &[]).await,
            "update_issue" => {
                self.send(
                    Method::PATCH,
                    &issue,
                    fields(
                        args,
                        &["title", "body", "assignees", "milestone", "labels", "state"],
                    ),
                )
                .await
            }
            "add_issue_comment" => {
                self.send(
                    Method::POST,
                    &under(&issue, &["comments"]),
                    fields(args, &["body"]),
                )
                .await
            }
            _ => bail!("Unknown GitHub issue tool"),
        }
    }

    async fn pull_tool(&self, tool: &str, repo: &[&str], args: &JsonObject) -> Result<Value> {
        let number = number(args, "pull_number")?;
        let pull = under(repo, &["pulls", &number]);
        match tool {
            "get_pull_request" => self.get(&pull, &[]).await,
            "get_pull_request_files" => self.get(&under(&pull, &["files"]), &[]).await,
            "get_pull_request_comments" => self.get(&under(&pull, &["comments"]), &[]).await,
            "get_pull_request_reviews" => self.get(&under(&pull, &["reviews"]), &[]).await,
            "get_pull_request_status" => {
                let request = self.get(&pull, &[]).await?;
                let sha = response_string(&request["head"], "sha")?;
                self.get(&under(repo, &["commits", sha, "status"]), &[])
                    .await
            }
            "merge_pull_request" => {
                self.send(
                    Method::PUT,
                    &under(&pull, &["merge"]),
                    fields(args, &["commit_title", "commit_message", "merge_method"]),
                )
                .await
            }
            "update_pull_request_branch" => {
                self.send(
                    Method::PUT,
                    &under(&pull, &["update-branch"]),
                    fields(args, &["expected_head_sha"]),
                )
                .await
            }
            "create_pull_request_review" => {
                self.send(Method::POST, &under(&pull, &["reviews"]), review_body(args))
                    .await
            }
            _ => bail!("Unknown GitHub pull request tool"),
        }
    }

    async fn create_branch(&self, repo: &[&str], args: &JsonObject) -> Result<Value> {
        let branch = string(args, "branch")?;
        split_path(branch, "branch", false)?;
        let default;
        let from = match optional(args, "from_branch") {
            Some(value) => value,
            None => {
                default = self.get(repo, &[]).await?;
                response_string(&default, "default_branch")?
            }
        };
        let head = self.branch_ref(repo, from).await?;
        let sha = response_string(&head["object"], "sha")?;
        self.send(
            Method::POST,
            &under(repo, &["git", "refs"]),
            json_object(json!({"ref":format!("refs/heads/{branch}"),"sha":sha})),
        )
        .await
    }

    async fn branch_ref(&self, repo: &[&str], branch: &str) -> Result<Value> {
        let path = under(
            &under(repo, &["git", "ref", "heads"]),
            &split_path(branch, "branch", false)?,
        );
        self.get(&path, &[]).await
    }

    async fn file_contents(
        &self,
        repo: &[&str],
        file: &str,
        branch: Option<&str>,
        decode: bool,
    ) -> Result<Value> {
        let path = file_path(repo, file, true)?;
        let params = branch
            .map(|value| ("ref", value.to_owned()))
            .into_iter()
            .collect::<Vec<_>>();
        let mut result = self.get(&path, &params).await?;
        if decode
            && result["encoding"] == "base64"
            && let Some(content) = result.get_mut("content")
            && let Some(encoded) = content.as_str()
        {
            let bytes: Vec<_> = encoded
                .bytes()
                .filter(|byte| !byte.is_ascii_whitespace())
                .collect();
            let decoded = STANDARD
                .decode(bytes)
                .context("GitHub returned invalid base64 file content")?;
            *content = String::from_utf8_lossy(&decoded).into_owned().into();
        }
        Ok(result)
    }

    async fn write_file(&self, repo: &[&str], args: &JsonObject) -> Result<Value> {
        let file = string(args, "path")?;
        let branch = string(args, "branch")?;
        split_path(branch, "branch", false)?;
        let path = file_path(repo, file, false)?;
        let mut body = fields(args, &["message", "branch"]);
        body.insert(
            "content".into(),
            STANDARD.encode(string(args, "content")?).into(),
        );
        if let Some(sha) = optional(args, "sha") {
            body.insert("sha".into(), sha.into());
        } else {
            match self.file_contents(repo, file, Some(branch), false).await {
                Ok(existing) => {
                    ensure!(
                        !existing.is_array(),
                        "The GitHub path points to a directory"
                    );
                    let sha = response_string(&existing, "sha")?;
                    body.insert("sha".into(), sha.into());
                }
                Err(error)
                    if error
                        .downcast_ref::<HttpFailure>()
                        .is_some_and(|error| error.status == StatusCode::NOT_FOUND) => {}
                Err(error) => return Err(error),
            }
        }
        self.send(Method::PUT, &path, body).await
    }

    async fn push_files(&self, repo: &[&str], args: &JsonObject) -> Result<Value> {
        let branch = string(args, "branch")?;
        let branch_parts = split_path(branch, "branch", false)?;
        let files = args["files"].as_array().context("files must be an array")?;
        ensure!(!files.is_empty(), "Provide at least one file to commit");
        let mut paths = HashSet::new();
        let mut entries = Vec::with_capacity(files.len());
        for item in files {
            let path = response_string(item, "path")?;
            split_path(path, "file path", false)?;
            ensure!(
                paths.insert(path),
                "A file path appears more than once in this commit"
            );
            entries.push(
                json!({"path":path, "mode":"100644", "type":"blob", "content":item["content"]}),
            );
        }

        let head = self.branch_ref(repo, branch).await?;
        let parent = response_string(&head["object"], "sha")?;
        let parent_commit = self
            .get(&under(repo, &["git", "commits", parent]), &[])
            .await?;
        let base_tree = response_string(&parent_commit["tree"], "sha")?;
        let tree = self
            .send(
                Method::POST,
                &under(repo, &["git", "trees"]),
                json_object(json!({"base_tree":base_tree,"tree":entries})),
            )
            .await?;
        let tree = response_string(&tree, "sha")?;
        let commit = self
            .send(
                Method::POST,
                &under(repo, &["git", "commits"]),
                json_object(json!({"tree":tree,"message":args["message"],"parents":[parent]})),
            )
            .await?;
        let sha = response_string(&commit, "sha")?;
        let reference = under(&under(repo, &["git", "refs", "heads"]), &branch_parts);
        // GitHub rejects a non-fast-forward update if another writer advanced the branch.
        self.send(
            Method::PATCH,
            &reference,
            json_object(json!({"sha":sha,"force":false})),
        )
        .await
    }

    async fn get(&self, path: &[&str], params: &[(&str, String)]) -> Result<Value> {
        self.request(Method::GET, path, params, None).await
    }

    async fn send(&self, method: Method, path: &[&str], body: JsonObject) -> Result<Value> {
        self.request(method, path, &[], Some(body)).await
    }

    async fn request(
        &self,
        method: Method,
        path: &[&str],
        params: &[(&str, String)],
        body: Option<JsonObject>,
    ) -> Result<Value> {
        let mut url = self.api.base.clone();
        let mut segments = url
            .path_segments_mut()
            .map_err(|_| anyhow!("Invalid GitHub API origin"))?;
        segments.clear().extend(path.iter().copied());
        drop(segments);
        if !params.is_empty() {
            url.query_pairs_mut().extend_pairs(params);
        }

        let mut request = self
            .api
            .client
            .request(method, url)
            .header(ACCEPT, "application/vnd.github+json")
            .header(ACCEPT_ENCODING, "identity")
            .header("X-GitHub-Api-Version", API_VERSION);
        if let Some(auth) = &self.authorization {
            request = request.header(AUTHORIZATION, auth.clone());
        }
        if let Some(body) = body {
            request = request.json(&body);
        }
        let mut response = request.send().await.map_err(|error| {
            if error.is_timeout() {
                anyhow!("The GitHub request timed out")
            } else {
                anyhow!("Could not connect to the GitHub API")
            }
        })?;
        let status = response.status();
        if !status.is_success() {
            let headers = response.headers();
            let wait = headers
                .get(RETRY_AFTER)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.parse::<u64>().ok());
            let limited = wait.is_some()
                || headers
                    .get("x-ratelimit-remaining")
                    .is_some_and(|value| value == "0");
            return Err(HttpFailure {
                status,
                wait,
                limited,
            }
            .into());
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| anyhow!("Could not read the GitHub response"))?
        {
            ensure!(
                chunk.len() <= MAX_RESPONSE_BYTES - bytes.len(),
                "The GitHub response exceeded 6 MiB"
            );
            bytes.extend_from_slice(&chunk);
        }
        if bytes.is_empty() {
            Ok(Value::Null)
        } else {
            serde_json::from_slice(&bytes).map_err(|_| anyhow!("GitHub returned invalid JSON"))
        }
    }
}

#[derive(Debug)]
struct HttpFailure {
    status: StatusCode,
    wait: Option<u64>,
    limited: bool,
}

impl fmt::Display for HttpFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "GitHub HTTP {}. ", self.status.as_u16())?;
        match self.status {
            StatusCode::TOO_MANY_REQUESTS | StatusCode::FORBIDDEN
                if self.limited || self.status == StatusCode::TOO_MANY_REQUESTS =>
            {
                write!(f, "Rate limit reached.")?;
                if let Some(wait) = self.wait {
                    write!(f, " Retry after {wait} seconds.")?;
                }
                Ok(())
            }
            StatusCode::UNAUTHORIZED => write!(f, "Check GITHUB_PERSONAL_ACCESS_TOKEN."),
            StatusCode::FORBIDDEN => write!(f, "Check token permissions and repository access."),
            StatusCode::NOT_FOUND => {
                write!(f, "Check the repository, ref, path and access permissions.")
            }
            StatusCode::CONFLICT | StatusCode::UNPROCESSABLE_ENTITY => write!(
                f,
                "GitHub rejected the action. Check the inputs and fetch the current repository state before retrying."
            ),
            _ => write!(f, "The request did not complete successfully."),
        }
    }
}

impl std::error::Error for HttpFailure {}

fn requires_token(tool: &str) -> bool {
    matches!(
        tool,
        "search_code"
            | "create_repository"
            | "fork_repository"
            | "create_branch"
            | "create_or_update_file"
            | "push_files"
            | "create_issue"
            | "update_issue"
            | "add_issue_comment"
            | "create_pull_request"
            | "create_pull_request_review"
            | "update_pull_request_branch"
            | "merge_pull_request"
    )
}

fn under<'a>(repo: &[&'a str], tail: &[&'a str]) -> Vec<&'a str> {
    repo.iter().chain(tail).copied().collect()
}

fn validate_segment(value: &str, field: &str) -> Result<()> {
    ensure!(
        !value.trim().is_empty()
            && value != "."
            && value != ".."
            && !value.contains(['/', '\\'])
            && !value.chars().any(char::is_control),
        "Invalid {field}"
    );
    Ok(())
}

fn split_path<'a>(path: &'a str, field: &str, allow_empty: bool) -> Result<Vec<&'a str>> {
    if path.is_empty() && allow_empty {
        return Ok(Vec::new());
    }
    let segments: Vec<_> = path.split('/').collect();
    for value in &segments {
        validate_segment(value, field)?;
    }
    Ok(segments)
}

fn file_path<'a>(repo: &[&'a str], file: &'a str, allow_empty: bool) -> Result<Vec<&'a str>> {
    let file = file.trim_matches('/');
    Ok(under(
        &under(repo, &["contents"]),
        &split_path(file, "file path", allow_empty)?,
    ))
}

fn string<'a>(args: &'a JsonObject, name: &str) -> Result<&'a str> {
    args.get(name)
        .and_then(Value::as_str)
        .with_context(|| format!("Missing {name}"))
}

fn optional<'a>(args: &'a JsonObject, name: &str) -> Option<&'a str> {
    args.get(name)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
}

fn number(args: &JsonObject, name: &str) -> Result<String> {
    let value = args
        .get(name)
        .and_then(Value::as_f64)
        .with_context(|| format!("Missing {name}"))?;
    ensure!(
        value >= 1.0 && value <= super::JS_MAX_INTEGER as f64 && value.fract() == 0.0,
        "{name} must be a positive integer"
    );
    Ok((value as u64).to_string())
}

fn response_string<'a>(data: &'a Value, field: &str) -> Result<&'a str> {
    data.get(field)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .with_context(|| format!("GitHub response is missing {field}"))
}

fn fields(args: &JsonObject, names: &[&str]) -> JsonObject {
    names
        .iter()
        .filter_map(|&name| args.get(name).map(|value| (name.to_owned(), value.clone())))
        .collect()
}

fn scalar(value: &Value) -> String {
    if let Some(text) = value.as_str() {
        return text.to_owned();
    }
    if let Some(number) = value.as_f64() {
        return number.to_string();
    }
    value.to_string()
}

fn query(args: &JsonObject, names: &[&'static str]) -> Vec<(&'static str, String)> {
    names
        .iter()
        .filter_map(|&name| args.get(name).map(|value| (name, scalar(value))))
        .collect()
}

fn json_object(value: Value) -> JsonObject {
    match value {
        Value::Object(object) => object,
        _ => unreachable!("JSON body object"),
    }
}

fn review_body(args: &JsonObject) -> JsonObject {
    let mut body = fields(args, &["commit_id", "body", "event"]);
    if let Some(comments) = args.get("comments").and_then(Value::as_array) {
        let comments = comments
            .iter()
            .filter_map(Value::as_object)
            .map(|comment| {
                let coordinate = if comment.get("position").is_some_and(Value::is_number) {
                    "position"
                } else {
                    "line"
                };
                fields(comment, &["path", "body", coordinate])
            })
            .collect::<Vec<_>>();
        body.insert("comments".into(), json!(comments));
    }
    body
}

fn redact_clone_tokens(value: &mut Value) {
    match value {
        Value::Object(fields) => {
            fields.remove("temp_clone_token");
            fields.values_mut().for_each(redact_clone_tokens);
        }
        Value::Array(items) => items.iter_mut().for_each(redact_clone_tokens),
        _ => {}
    }
}

fn validate_args(schema: &JsonObject, args: &JsonObject) -> Result<(), ErrorData> {
    if let Some(name) = required(schema).find(|name| !args.contains_key(*name)) {
        return Err(ErrorData::invalid_params(format!("Missing {name}"), None));
    }
    if let Some(fields) = schema.get("properties").and_then(Value::as_object) {
        for (name, field) in fields {
            if args.get(name).is_some_and(|input| !accepts(field, input)) {
                return Err(ErrorData::invalid_params(format!("Invalid {name}"), None));
            }
        }
    }
    Ok(())
}

fn required(schema: &JsonObject) -> impl Iterator<Item = &str> {
    schema
        .get("required")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
}

fn accepts(schema: &Value, data: &Value) -> bool {
    let Some(schema) = schema.as_object() else {
        return false;
    };
    if let Some(options) = schema.get("anyOf").and_then(Value::as_array) {
        return options.iter().any(|option| accepts(option, data));
    }
    if let Some(options) = schema.get("enum").and_then(Value::as_array)
        && !options.contains(data)
    {
        return false;
    }
    match schema.get("type").and_then(Value::as_str) {
        Some("string") => data.is_string(),
        Some("boolean") => data.is_boolean(),
        Some("number") => data.as_f64().is_some_and(|number| {
            schema
                .get("minimum")
                .and_then(Value::as_f64)
                .is_none_or(|min| number >= min)
                && schema
                    .get("maximum")
                    .and_then(Value::as_f64)
                    .is_none_or(|max| number <= max)
        }),
        Some("array") => data.as_array().is_some_and(|items| {
            schema
                .get("items")
                .is_some_and(|item| items.iter().all(|value| accepts(item, value)))
        }),
        Some("object") => data
            .as_object()
            .is_some_and(|object| validate_args(schema, object).is_ok()),
        _ => false,
    }
}

#[cfg(test)]
#[path = "github_tests.rs"]
mod tests;
