use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex},
};

use axum::{
    Json, Router,
    body::to_bytes,
    extract::{Request, State},
    response::{IntoResponse, Response},
};
use tokio::{net::TcpListener, task::JoinHandle};

use super::*;

const TOKEN: &str = "github-token-test-fixture";

struct Exchange {
    method: Method,
    path: &'static str,
    params: Value,
    body: Value,
    reply: Value,
    status: StatusCode,
    token: Option<&'static str>,
    retry_after: Option<&'static str>,
}

impl Exchange {
    fn new(method: Method, path: &'static str) -> Self {
        Self {
            method,
            path,
            params: json!({}),
            body: Value::Null,
            reply: json!({"id":1}),
            status: StatusCode::OK,
            token: Some(TOKEN),
            retry_after: None,
        }
    }

    fn params(mut self, value: Value) -> Self {
        self.params = value;
        self
    }
    fn body(mut self, value: Value) -> Self {
        self.body = value;
        self
    }
    fn reply(mut self, value: Value) -> Self {
        self.reply = value;
        self
    }
    fn status(mut self, value: StatusCode) -> Self {
        self.status = value;
        self
    }
    fn anonymous(mut self) -> Self {
        self.token = None;
        self
    }
}

type Exchanges = Arc<Mutex<VecDeque<Exchange>>>;

struct Fixture {
    api: Api,
    exchanges: Exchanges,
    task: JoinHandle<()>,
}

impl Fixture {
    async fn new(exchanges: Vec<Exchange>) -> Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let exchanges = Arc::new(Mutex::new(VecDeque::from(exchanges)));
        let router = Router::new()
            .fallback(check_request)
            .with_state(exchanges.clone());
        let task = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        Ok(Self {
            api: Api::new(Url::parse(&format!("http://{address}/"))?)?,
            exchanges,
            task,
        })
    }

    async fn run(&self, name: &str, mut args: Value) -> String {
        if !name.starts_with("search_") && name != "create_repository" {
            args["owner"] = json!("owner");
            args["repo"] = json!("repo");
        }
        let config: crate::external::Config =
            serde_json::from_value(json!({"enabled":["github-mcp"]})).unwrap();
        let root = tempfile::tempdir().unwrap();
        let host = crate::external::Host::with_root(&config, &[], root.path());
        let request = rmcp::model::CallToolRequestParams::new(format!("github-mcp.{name}"))
            .with_arguments(json_object(args));
        let rmcp::model::CallToolResponse::Complete(result) = HTTP_TEST_FIXTURE
            .scope((self.api.clone(), TOKEN), host.call(request))
            .await
            .unwrap()
        else {
            panic!("{name} did not return a completed GitHub tool result");
        };
        assert_ne!(result.is_error, Some(true), "{name}: {result:?}");
        text(&result).to_owned()
    }

    fn completed(&self) {
        let remaining = self.exchanges.lock().unwrap();
        assert!(
            remaining.is_empty(),
            "Unused exchanges: {}",
            remaining.len()
        );
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn check_request(State(exchanges): State<Exchanges>, request: Request) -> Response {
    let expected = exchanges
        .lock()
        .unwrap()
        .pop_front()
        .expect("Unexpected GitHub request");
    assert_eq!(request.method(), expected.method);
    assert_eq!(request.uri().path(), expected.path);
    let params: HashMap<_, _> =
        url::form_urlencoded::parse(request.uri().query().unwrap_or_default().as_bytes())
            .into_owned()
            .collect();
    assert_eq!(json!(params), expected.params);
    assert_eq!(request.headers()["x-github-api-version"], API_VERSION);
    assert_eq!(request.headers()[ACCEPT], "application/vnd.github+json");
    let expected_auth = expected.token.map(|token| format!("Bearer {token}"));
    assert_eq!(
        request
            .headers()
            .get(AUTHORIZATION)
            .and_then(|header| header.to_str().ok()),
        expected_auth.as_deref()
    );
    let body = to_bytes(request.into_body(), 1024 * 1024).await.unwrap();
    if body.is_empty() {
        assert!(expected.body.is_null());
    } else {
        assert_eq!(
            serde_json::from_slice::<Value>(&body).unwrap(),
            expected.body
        );
    }
    let mut response = (expected.status, Json(expected.reply)).into_response();
    if let Some(wait) = expected.retry_after {
        response
            .headers_mut()
            .insert(RETRY_AFTER, HeaderValue::from_static(wait));
    }
    response
}

fn text(result: &CallToolResult) -> &str {
    &result.content[0].as_text().unwrap().text
}

#[tokio::test]
async fn read_tools_send_the_expected_routes_queries_and_payloads() -> Result<()> {
    let get = Method::GET;
    let fixture = Fixture::new(vec![
        Exchange::new(get.clone(), "/search/repositories").params(json!({"q":"C++ stars:>2","page":"1","per_page":"2"})),
        Exchange::new(get.clone(), "/search/code").params(json!({"q":"fn main repo:owner/repo","per_page":"10"})),
        Exchange::new(get.clone(), "/search/issues").params(json!({"q":"is:issue","sort":"reactions-+1","order":"asc"})),
        Exchange::new(get.clone(), "/search/users").params(json!({"q":"Alice & Bob","sort":"followers"})),
        Exchange::new(get.clone(), "/repos/owner/repo/commits").params(json!({"sha":"feature/test","page":"2","per_page":"3"})),
        Exchange::new(get.clone(), "/repos/owner/repo/issues").params(json!({"state":"open","labels":"bug,needs review","since":"2026-03-01T01:00:00Z","per_page":"12"})),
        Exchange::new(get.clone(), "/repos/owner/repo/issues/9"),
        Exchange::new(get.clone(), "/repos/owner/repo/pulls").params(json!({"head":"owner:topic","base":"main","page":"2","per_page":"5","state":"closed"})),
        Exchange::new(get.clone(), "/repos/owner/repo/pulls/8").reply(json!({"number":8,"head":{"repo":{"temp_clone_token":"private-short-lived","id":33}}})),
        Exchange::new(get.clone(), "/repos/owner/repo/pulls/8").reply(json!({"head":{"sha":"head-id"}})),
        Exchange::new(get.clone(), "/repos/owner/repo/commits/head-id/status").reply(json!({"state":"success"})),
        Exchange::new(get.clone(), "/repos/owner/repo/pulls/8/files"),
        Exchange::new(get.clone(), "/repos/owner/repo/pulls/8/comments"),
        Exchange::new(get.clone(), "/repos/owner/repo/pulls/8/reviews"),
        Exchange::new(get.clone(), "/repos/owner/repo/contents/docs/a%20%23%20b.txt").params(json!({"ref":"topic/Đà Nẵng"}))
            .reply(json!({"content":"Y2Fmw6k=\n","encoding":"base64","sha":"blob"})),
        Exchange::new(get, "/repos/owner/repo/contents").reply(json!([{"name":"README.md"}])),
    ]).await?;
    fixture
        .run(
            "search_repositories",
            json!({"query":"C++ stars:>2","perPage":2}),
        )
        .await;
    fixture
        .run(
            "search_code",
            json!({"q":"fn main repo:owner/repo","per_page":10}),
        )
        .await;
    fixture
        .run(
            "search_issues",
            json!({"q":"is:issue","sort":"reactions-+1","order":"asc"}),
        )
        .await;
    fixture
        .run(
            "search_users",
            json!({"q":"Alice & Bob","sort":"followers"}),
        )
        .await;
    fixture
        .run(
            "list_commits",
            json!({"sha":"feature/test","page":2,"perPage":3}),
        )
        .await;
    fixture.run("list_issues", json!({"state":"open","labels":["bug","needs review"],"since":"2026-03-01T01:00:00Z","per_page":12})).await;
    fixture.run("get_issue", json!({"issue_number":9.0})).await;
    fixture
        .run(
            "list_pull_requests",
            json!({"head":"owner:topic","base":"main","page":2,"per_page":5,"state":"closed"}),
        )
        .await;
    let pr = fixture
        .run("get_pull_request", json!({"pull_number":8}))
        .await;
    assert!(!pr.contains("private-short-lived"));
    assert_eq!(
        serde_json::from_str::<Value>(&pr)?["head"]["repo"]["id"],
        33
    );
    let status = fixture
        .run("get_pull_request_status", json!({"pull_number":8}))
        .await;
    assert_eq!(serde_json::from_str::<Value>(&status)?["state"], "success");
    fixture
        .run("get_pull_request_files", json!({"pull_number":8}))
        .await;
    fixture
        .run("get_pull_request_comments", json!({"pull_number":8}))
        .await;
    fixture
        .run("get_pull_request_reviews", json!({"pull_number":8}))
        .await;
    let file = fixture
        .run(
            "get_file_contents",
            json!({"path":"docs/a # b.txt","branch":"topic/Đà Nẵng"}),
        )
        .await;
    assert_eq!(serde_json::from_str::<Value>(&file)?["content"], "café");
    let folder = fixture.run("get_file_contents", json!({"path":""})).await;
    assert_eq!(
        serde_json::from_str::<Value>(&folder)?[0]["name"],
        "README.md"
    );
    fixture.completed();
    Ok(())
}

#[tokio::test]
async fn write_tools_use_documented_bodies_and_the_checked_repository() -> Result<()> {
    for (name, field, required) in [
        ("create_repository", "description", false),
        ("create_issue", "title", true),
        ("create_pull_request", "title", true),
        ("update_issue", "title", false),
    ] {
        let name = format!("github-mcp.{name}");
        let tool = super::super::catalog()
            .iter()
            .find(|tool| tool.name == name)
            .with_context(|| format!("published schema for {name}"))?;
        let schema = &tool.input_schema;
        assert_eq!(
            schema["properties"][field],
            json!({"type":"string"}),
            "{name}"
        );
        let required_fields = schema["required"].as_array().context("required fields")?;
        assert_eq!(
            required_fields.iter().any(|item| item == field),
            required,
            "{name}"
        );
        assert!(
            required_fields.iter().all(|item| item
                .as_str()
                .is_some_and(|key| schema["properties"].get(key).is_some())),
            "{name}"
        );
        assert_eq!(schema["additionalProperties"], false, "{name}");
    }
    let post = Method::POST;
    let fixture = Fixture::new(vec![
        Exchange::new(post.clone(), "/user/repos").body(json!({"name":"new","description":"Local fixture","auto_init":true,"private":true})),
        Exchange::new(post.clone(), "/user/repos").body(json!({"name":"legacy"})),
        Exchange::new(post.clone(), "/repos/owner/repo/forks").body(json!({"organization":"sample-org"})),
        Exchange::new(Method::GET, "/repos/owner/repo").reply(json!({"default_branch":"release/stable"})),
        Exchange::new(Method::GET, "/repos/owner/repo/git/ref/heads/release/stable").reply(json!({"object":{"sha":"base"}})),
        Exchange::new(post.clone(), "/repos/owner/repo/git/refs").body(json!({"ref":"refs/heads/feature/new","sha":"base"})),
        Exchange::new(post.clone(), "/repos/owner/repo/issues").body(json!({"title":"Open issue","body":"Example","assignees":["dev"],"labels":["bug"]})),
        Exchange::new(Method::PATCH, "/repos/owner/repo/issues/9").body(json!({"state":"closed"})),
        Exchange::new(Method::PATCH, "/repos/owner/repo/issues/9").body(json!({"title":"Renamed issue"})),
        Exchange::new(post.clone(), "/repos/owner/repo/issues/9/comments").body(json!({"body":"Comment"})),
        Exchange::new(post.clone(), "/repos/owner/repo/pulls").body(json!({"title":"PR","head":"topic","base":"main","draft":true,"maintainer_can_modify":false})),
        Exchange::new(post, "/repos/owner/repo/pulls/8/reviews").body(json!({"body":"Review","event":"COMMENT","commit_id":"head","comments":[
            {"path":"x.rs","line":5,"body":"first"},{"path":"y.rs","position":6,"body":"second"}]})),
        Exchange::new(Method::PUT, "/repos/owner/repo/pulls/8/merge").body(json!({"merge_method":"squash","commit_title":"Merge"})),
        Exchange::new(Method::PUT, "/repos/owner/repo/pulls/8/update-branch").body(json!({"expected_head_sha":"old"})).status(StatusCode::ACCEPTED),
    ]).await?;
    fixture
        .run(
            "create_repository",
            json!({"name":"new","description":"Local fixture","autoInit":true,"private":true}),
        )
        .await;
    fixture
        .run("create_repository", json!({"name":"legacy"}))
        .await;
    fixture
        .run("fork_repository", json!({"organization":"sample-org"}))
        .await;
    fixture
        .run("create_branch", json!({"branch":"feature/new"}))
        .await;
    fixture.run("create_issue", json!({"title":"Open issue","body":"Example","assignees":["dev"],"labels":["bug"],"unexpected":"ignored"})).await;
    fixture
        .run("update_issue", json!({"issue_number":9,"state":"closed"}))
        .await;
    fixture
        .run(
            "update_issue",
            json!({"issue_number":9,"title":"Renamed issue"}),
        )
        .await;
    fixture
        .run(
            "add_issue_comment",
            json!({"issue_number":9,"body":"Comment"}),
        )
        .await;
    fixture.run("create_pull_request", json!({"title":"PR","head":"topic","base":"main","draft":true,"maintainer_can_modify":false})).await;
    fixture.run("create_pull_request_review", json!({"pull_number":8,"body":"Review","event":"COMMENT","commit_id":"head","comments":[
        {"path":"x.rs","line":5,"body":"first","unexpected":"ignored"},{"path":"y.rs","position":6,"body":"second"}]})).await;
    fixture
        .run(
            "merge_pull_request",
            json!({"pull_number":8,"merge_method":"squash","commit_title":"Merge"}),
        )
        .await;
    let update = fixture
        .run(
            "update_pull_request_branch",
            json!({"pull_number":8,"expected_head_sha":"old"}),
        )
        .await;
    assert!(update.contains("PR #8"));
    fixture.completed();
    Ok(())
}

#[tokio::test]
async fn guarded_file_writes_and_multi_file_commit_preserve_the_branch_head() -> Result<()> {
    let fixture = Fixture::new(vec![
        Exchange::new(Method::GET, "/repos/owner/repo/contents/existing").params(json!({"ref":"topic"})).reply(json!({"sha":"existing-blob"})),
        Exchange::new(Method::PUT, "/repos/owner/repo/contents/existing").body(json!({"content":"Y2Fmw6k=","sha":"existing-blob","message":"replace","branch":"topic"})),
        Exchange::new(Method::GET, "/repos/owner/repo/contents/new").params(json!({"ref":"topic"})).status(StatusCode::NOT_FOUND),
        Exchange::new(Method::PUT, "/repos/owner/repo/contents/new").body(json!({"content":"eA==","message":"add","branch":"topic"})),
        Exchange::new(Method::GET, "/repos/owner/repo/git/ref/heads/feature/test").reply(json!({"object":{"sha":"parent"}})),
        Exchange::new(Method::GET, "/repos/owner/repo/git/commits/parent").reply(json!({"tree":{"sha":"parent-tree"}})),
        Exchange::new(Method::POST, "/repos/owner/repo/git/trees").body(json!({"base_tree":"parent-tree","tree":[
            {"path":"docs/a.md","mode":"100644","type":"blob","content":"A"},{"path":"b.txt","mode":"100644","type":"blob","content":"B"}
        ]})).reply(json!({"sha":"new-tree"})),
        Exchange::new(Method::POST, "/repos/owner/repo/git/commits").body(json!({"tree":"new-tree","message":"batch","parents":["parent"]})).reply(json!({"sha":"new-commit"})),
        Exchange::new(Method::PATCH, "/repos/owner/repo/git/refs/heads/feature/test").body(json!({"sha":"new-commit","force":false})).status(StatusCode::CONFLICT),
        Exchange::new(Method::GET, "/repos/owner/repo/contents/refused").params(json!({"ref":"topic"})).status(StatusCode::FORBIDDEN),
    ]).await?;
    fixture
        .run(
            "create_or_update_file",
            json!({"path":"existing","content":"café","message":"replace","branch":"topic"}),
        )
        .await;
    fixture
        .run(
            "create_or_update_file",
            json!({"path":"new","content":"x","message":"add","branch":"topic"}),
        )
        .await;
    let push = fixture
        .api
        .call(
            "push_files",
            json_object(
                json!({"owner":"owner","repo":"repo","branch":"feature/test","message":"batch",
        "files":[{"path":"docs/a.md","content":"A"},{"path":"b.txt","content":"B"}],"force":true}),
            ),
            Some(TOKEN),
        )
        .await?;
    assert_eq!(push.is_error, Some(true));
    assert!(text(&push).contains("HTTP 409"));
    let refused = fixture
        .api
        .call(
            "create_or_update_file",
            json_object(json!({"owner":"owner","repo":"repo", "path":"refused",
        "content":"x","message":"add","branch":"topic"})),
            Some(TOKEN),
        )
        .await?;
    assert_eq!(refused.is_error, Some(true));
    assert!(text(&refused).contains("HTTP 403"));
    fixture.completed();
    Ok(())
}

#[tokio::test]
async fn malformed_inputs_missing_tokens_and_rate_limits_are_reported() -> Result<()> {
    let mut limited = Exchange::new(Method::GET, "/repos/owner/repo/issues/1")
        .anonymous()
        .status(StatusCode::TOO_MANY_REQUESTS);
    limited.retry_after = Some("12");
    let fixture = Fixture::new(vec![limited]).await?;
    let repo_args = |fields: Value| {
        let mut fields = json_object(fields);
        fields.insert("owner".into(), "owner".into());
        fields.insert("repo".into(), "repo".into());
        fields
    };
    assert!(
        fixture
            .api
            .call(
                "merge_pull_request",
                repo_args(json!({"pull_number":1,"merge_method":"overwrite"})),
                Some(TOKEN)
            )
            .await
            .is_err()
    );
    assert!(
        fixture
            .api
            .call(
                "search_code",
                json_object(json!({"q":"test","per_page":101})),
                Some(TOKEN)
            )
            .await
            .is_err()
    );
    assert!(fixture.api.call("create_pull_request_review", repo_args(json!({"pull_number":1,"body":"test","event":"COMMENT","comments":[{"path":"test","body":"bad"}]})), Some(TOKEN)).await.is_err());
    let no_token = fixture
        .api
        .call("create_issue", repo_args(json!({"title":"example"})), None)
        .await?;
    assert_eq!(no_token.is_error, Some(true));
    assert!(text(&no_token).contains("GITHUB_PERSONAL_ACCESS_TOKEN"));
    let invalid_repo = fixture
        .api
        .call(
            "get_issue",
            json_object(json!({"owner":"..","repo":"repo","issue_number":1})),
            None,
        )
        .await?;
    assert_eq!(invalid_repo.is_error, Some(true));
    let gated = fixture
        .api
        .call("get_issue", repo_args(json!({"issue_number":1})), None)
        .await?;
    assert_eq!(gated.is_error, Some(true));
    assert!(text(&gated).contains("12 seconds"));
    fixture.completed();
    Ok(())
}

#[tokio::test]
#[ignore = "requires GitHub API access and available quota, optionally with AGENTBRIDGE_TEST_GITHUB_TOKEN"]
async fn reads_public_github_content_with_the_native_provider() -> Result<()> {
    let api = Api::new(Url::parse(ORIGIN)?)?;
    let token = env::var("AGENTBRIDGE_TEST_GITHUB_TOKEN")
        .ok()
        .map(Zeroizing::new);
    let file = api
        .call(
            "get_file_contents",
            json_object(json!({"owner":"octocat","repo":"Hello-World","path":"README"})),
            token.as_ref().map(|token| token.as_str()),
        )
        .await?;
    assert_ne!(file.is_error, Some(true), "{file:?}");
    let body: Value = serde_json::from_str(text(&file))?;
    assert_eq!(body["name"], "README");
    assert!(body["content"].as_str().unwrap().contains("Hello World"));
    Ok(())
}
