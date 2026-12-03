use std::{
    io::{BufRead, BufReader, Write},
    path::Path,
    process::{Child, ChildStdin, Command, Stdio},
    sync::mpsc::{self, Receiver},
    time::Duration,
};

use serde_json::{Value, json};

struct Client {
    child: Child,
    input: ChildStdin,
    replies: Receiver<String>,
    id: usize,
}

impl Client {
    fn start(root_flag: &str, path: &Path) -> Self {
        let mut command = Command::new(env!("CARGO_BIN_EXE_agentbridge"));
        command.arg("stdio").arg(root_flag).arg(path);
        Self::connect(command)
    }

    fn connect(mut command: Command) -> Self {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("start Rust MCP server");
        let input = child.stdin.take().expect("client input");
        let output = child.stdout.take().expect("client output");
        let (send, replies) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(output).lines().map_while(Result::ok) {
                if send.send(line).is_err() {
                    break;
                }
            }
        });
        let mut client = Self {
            child,
            input,
            replies,
            id: 0,
        };
        let info = client.request(
            "initialize",
            json!({
                "protocolVersion":"2025-11-25","capabilities":{},
                "clientInfo":{"name":"rust-mcp-test","version":"1"}
            }),
        );
        assert_eq!(info["serverInfo"]["name"], "AgentBridge Rust");
        client.send(json!({"jsonrpc":"2.0","method":"notifications/initialized"}));
        client
    }

    fn send(&mut self, message: Value) {
        writeln!(self.input, "{message}").expect("send JSON-RPC message");
        self.input.flush().expect("flush JSON-RPC message");
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let reply = self.reply(method, params);
        assert!(reply.get("result").is_some(), "{reply}");
        reply["result"].clone()
    }

    fn reply(&mut self, method: &str, params: Value) -> Value {
        self.id += 1;
        self.send(json!({"jsonrpc":"2.0","id":self.id,"method":method,"params":params}));
        let reply = self
            .replies
            .recv_timeout(Duration::from_secs(10))
            .expect("server reply");
        let reply: Value = serde_json::from_str(&reply).expect("valid JSON response");
        assert_eq!(reply["id"], self.id);
        reply
    }

    fn tool(&mut self, name: &str, arguments: Value) -> Value {
        self.request("tools/call", json!({"name":name,"arguments":arguments}))
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn data(result: &Value) -> &Value {
    assert_ne!(result["isError"], true, "{result}");
    &result["structuredContent"]
}

fn error(result: &Value, code: &str) {
    assert_eq!(result["isError"], true, "{result}");
    assert_eq!(result["structuredContent"]["code"], code, "{result}");
}

#[test]
fn file_batches_preserve_order_and_enforce_budgets_and_permissions() {
    let workspace = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let path = workspace.path();
    std::fs::write(path.join("first.txt"), "AéB").unwrap();
    std::fs::write(path.join("second.txt"), "xyz").unwrap();
    let mut client = Client::start("--write-root", path);

    let read = client.tool(
        "fs_batch_read",
        json!({
            "paths":["first.txt", "../outside.txt", "second.txt"],
            "maxBytesPerFile":2, "maxTotalBytes":3,
        }),
    );
    let read = data(&read);
    assert_eq!(read["items"][0]["data"]["content"], "A");
    assert_eq!(read["items"][0]["data"]["truncated"], true);
    assert_eq!(read["items"][1]["error"]["code"], "INVALID_PATH");
    assert_eq!(read["items"][2]["data"]["content"], "xy");
    assert_eq!(read["totalBytesReturned"], 3);
    assert_eq!(read["failed"], 1);

    let stat = client.tool(
        "fs_batch_stat",
        json!({"paths":["missing.txt", "first.txt"]}),
    );
    let stat = data(&stat);
    assert_eq!(stat["items"][0]["data"]["exists"], false);
    assert_eq!(
        stat["items"][1]["data"]["sha256"],
        read["items"][0]["data"]["sha256"]
    );

    let patched = client.tool("fs_batch_patch", json!({"items":[
        {"path":"first.txt", "expectedSha256":read["items"][0]["data"]["sha256"], "edits":[{"oldText":"é","newText":"ệ"}]},
        {"path":"../outside.txt", "expectedSha256":read["items"][2]["data"]["sha256"], "edits":[{"oldText":"x","newText":"y"}]}
    ]}));
    let patched = data(&patched);
    assert_eq!(patched["succeeded"], 1);
    assert_eq!(patched["items"][1]["error"]["code"], "INVALID_PATH");
    assert_eq!(
        std::fs::read_to_string(path.join("first.txt")).unwrap(),
        "AệB"
    );
}

#[test]
fn writable_workspace_supports_guarded_unicode_edits() {
    let workspace = tempfile::Builder::new()
        .prefix("agentbridge-rust-workspace-")
        .tempdir_in(env!("CARGO_MANIFEST_DIR"))
        .expect("create workspace");
    let root = workspace.path().join("Tiếng Việt");
    std::fs::create_dir(&root).expect("create Unicode workspace");
    std::fs::write(root.join("note.txt"), "đầu\ncuối").expect("write fixture");
    let mut client = Client::start("--write-root", &root);

    let catalog = client.request("tools/list", json!({}));
    let tools = catalog["tools"].as_array().expect("list of tools");
    assert!(tools.iter().any(|tool| tool["name"] == "fs_patch"));
    assert!(!tools.iter().any(|tool| tool["name"] == "screen_screenshot"));

    let file = client.tool("fs_read", json!({"path":"note.txt"}));
    assert_eq!(data(&file)["content"], "đầu\ncuối");
    let outside = client.tool("fs_read", json!({"path":"../outside.txt"}));
    error(&outside, "INVALID_PATH");
    let denied = client.tool("fs_read", json!({"path":"note.txt:alternate-stream"}));
    error(&denied, "INVALID_PATH");

    let conflict = client.tool(
        "fs_write",
        json!({
            "path":"note.txt","content":"wrong","expectedSha256":"stale"
        }),
    );
    error(&conflict, "HASH_MISMATCH");
    let patch = client.tool(
        "fs_patch",
        json!({
            "path":"note.txt","expectedSha256":data(&file)["sha256"],
            "edits":[{"oldText":"cuối","newText":"đã sửa"}]
        }),
    );
    assert_eq!(data(&patch)["replacementsMade"], 1);
    assert_eq!(
        std::fs::read_to_string(root.join("note.txt")).unwrap(),
        "đầu\nđã sửa"
    );
}

#[test]
fn read_only_workspace_refuses_creates() {
    let workspace = tempfile::Builder::new()
        .prefix("agentbridge-rust-readonly-")
        .tempdir_in(env!("CARGO_MANIFEST_DIR"))
        .expect("create workspace");
    let mut client = Client::start("--root", workspace.path());
    let result = client.tool(
        "fs_write",
        json!({
            "path":"denied.txt","content":"x","createIfMissing":true
        }),
    );
    error(&result, "WRITE_NOT_ALLOWED");
    assert!(!workspace.path().join("denied.txt").exists());
}

#[test]
fn mcp_loads_the_saved_profile_from_the_user_data_directory() {
    let temporary = tempfile::Builder::new()
        .prefix("agentbridge-profile-test-")
        .tempdir_in(env!("CARGO_MANIFEST_DIR"))
        .expect("profile directory");
    let app_directory = temporary.path().join("AgentBridge-Rust");
    std::fs::create_dir(&app_directory).unwrap();
    let workspace = temporary.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    std::fs::write(workspace.join("note.txt"), "saved profile").unwrap();
    std::fs::write(
        app_directory.join("config.json"),
        json!({
            "mcpMode": "stdio",
            "workspaces": [{"alias":"saved","path":workspace,"writable":false}],
        })
        .to_string(),
    )
    .unwrap();

    let mut command = Command::new(env!("CARGO_BIN_EXE_agentbridge"));
    command.arg("mcp").env("LOCALAPPDATA", temporary.path());
    let mut client = Client::connect(command);
    let entries = client.tool("workspace_list", json!({}));
    assert_eq!(data(&entries)["workspaces"][0]["alias"], "saved");
    let file = client.tool("fs_read", json!({"path":"note.txt"}));
    assert_eq!(data(&file)["content"], "saved profile");
}

#[test]
fn local_profile_lists_and_calls_enabled_external_providers_without_gateway() {
    use windows::Win32::{
        Foundation::{CloseHandle, WAIT_OBJECT_0},
        System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject},
    };

    let directory = tempfile::tempdir().unwrap();
    let script = directory.path().join("provider fixture.ps1");
    std::fs::write(&script, r#"
[Console]::InputEncoding = [Text.UTF8Encoding]::new($false)
[Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)
$calls = 0
while ($null -ne ($line = [Console]::ReadLine())) {
    $message = $line | ConvertFrom-Json
    if ($null -eq $message.id) { continue }
    $reply = @{jsonrpc='2.0'; id=$message.id}
    switch ($message.method) {
        'initialize' {
            $reply.result = @{
                protocolVersion=$message.params.protocolVersion
                serverInfo=@{name='fixture'; version='1'}
                capabilities=@{tools=@{}}
            }
        }
        'tools/list' {
            $schema = @{type='object'; properties=@{value=@{type='string'}}}
            if ($message.params.cursor -eq 'page2') {
                $reply.result = @{tools=@(@{name='second'; inputSchema=$schema})}
            } else {
                $reply.result = @{
                    tools=@(@{name='echo'; title='Fixture echo'; inputSchema=$schema; annotations=@{readOnlyHint=$true}})
                    nextCursor='page2'
                }
            }
        }
        'tools/call' {
            $calls++
            $reply.result = @{
                content=@(@{type='text'; text=$message.params.arguments.value})
                structuredContent=@{tool=$message.params.name; pid=$PID; calls=$calls}
            }
        }
    }
    [Console]::WriteLine(($reply | ConvertTo-Json -Depth 12 -Compress))
}
"#).unwrap();
    let shell = std::path::PathBuf::from(std::env::var_os("SystemRoot").unwrap())
        .join("System32/WindowsPowerShell/v1.0/powershell.exe");
    let provider = json!({
        "command":shell,
        "args":["-NoLogo","-NoProfile","-File",script],
        "initializeTimeoutSeconds":5,
        "toolCallTimeoutSeconds":5
    });
    let path = directory.path().join("profile.json");
    std::fs::write(
        &path,
        json!({
            "mcpMode":"stdio",
            "gateway":{"url":"http://127.0.0.1:1"},
            "externalMcp":{
                "enabled":["fixture","missing"],
                "servers":{
                    "fixture":provider,
                    "disabled":provider,
                    "missing":{"command":"agentbridge-test-executable-does-not-exist.exe"}
                }
            }
        })
        .to_string(),
    )
    .unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_agentbridge"));
    command.arg("mcp").arg("--config").arg(&path);
    let mut bridge = Client::connect(command);
    let catalog = bridge.request("tools/list", json!({}));
    let registered = catalog["tools"].as_array().unwrap();
    assert!(
        registered
            .iter()
            .any(|tool| tool["name"] == "workspace_list")
    );
    let echo = registered
        .iter()
        .find(|tool| tool["name"] == "fixture.echo")
        .unwrap();
    assert_eq!(echo["title"], "Fixture echo");
    assert_eq!(echo["inputSchema"]["properties"]["value"]["type"], "string");
    assert_eq!(echo["annotations"]["readOnlyHint"], true);
    assert!(
        registered
            .iter()
            .any(|tool| tool["name"] == "fixture.second")
    );
    assert!(
        !registered
            .iter()
            .any(|tool| tool["name"].as_str().unwrap().starts_with("disabled."))
    );
    assert_eq!(
        bridge.reply("tools/call", json!({"name":"disabled.echo","arguments":{}}))["error"]["code"],
        -32602
    );

    let first = bridge.tool("fixture.echo", json!({"value":"Tiếng Việt"}));
    assert_eq!(first["content"][0]["text"], "Tiếng Việt");
    assert_eq!(data(&first)["tool"], "echo");
    assert_eq!(data(&first)["calls"], 1);
    let second = bridge.tool("fixture.second", json!({"value":"again"}));
    assert_eq!(data(&second)["tool"], "second");
    assert_eq!(data(&second)["calls"], 2);
    assert_eq!(data(&second)["pid"], data(&first)["pid"]);
    let pid = data(&second)["pid"].as_u64().unwrap() as u32;
    let provider = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, pid) }.unwrap();
    drop(bridge);
    let exited = unsafe { WaitForSingleObject(provider, 5000) };
    unsafe { CloseHandle(provider) }.unwrap();
    assert_eq!(
        exited, WAIT_OBJECT_0,
        "provider should exit when the bridge process stops"
    );
}
