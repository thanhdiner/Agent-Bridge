use std::{collections::BTreeSet, sync::Arc};

use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Map, Value, json};

use crate::{
    apps, chrome, chrome_workflows, desktop, external, files::Workspaces, git, powershell,
    process_supervisor, project, uia,
};

pub type ToolResult<T = Value> = Result<T, ToolError>;

#[derive(Debug, Serialize)]
pub struct ToolError {
    code: &'static str,
    message: String,
}

impl ToolError {
    pub fn code(&self) -> &'static str {
        self.code
    }

    pub(crate) fn message(&self) -> &str {
        &self.message
    }

    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    pub fn invalid(message: impl Into<String>) -> Self {
        Self::new("INVALID_REQUEST", message)
    }

    pub fn io(error: std::io::Error) -> Self {
        use std::io::ErrorKind;
        let code = match error.kind() {
            ErrorKind::NotFound => "FILE_NOT_FOUND",
            ErrorKind::PermissionDenied => "ACCESS_DENIED",
            ErrorKind::AlreadyExists => "FILE_ALREADY_EXISTS",
            _ => "INTERNAL_ERROR",
        };
        Self::new(code, error.to_string())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Access {
    Read,
    Write,
    DesktopRead,
    DesktopWrite,
    DevRead,
    DevWrite,
}

impl Access {
    pub fn desktop(self) -> bool {
        matches!(self, Self::DesktopRead | Self::DesktopWrite)
    }

    pub fn read_only(self) -> bool {
        matches!(self, Self::Read | Self::DesktopRead | Self::DevRead)
    }
}

pub struct Tool {
    pub name: &'static str,
    pub command: &'static str,
    pub description: &'static str,
    pub access: Access,
    properties: &'static str,
}

impl Tool {
    pub fn open_world(&self) -> bool {
        matches!(
            self.name,
            "powershell_exec"
                | "powershell_start"
                | "powershell_exec_visible"
                | "git_push"
                | "chrome_targets_list"
                | "chrome_target_snapshot"
                | "chrome_target_evaluate"
                | "browser_extension_inspect"
                | "dom_event_trace"
                | "extension_dev_workflow"
                | "project_verify"
                | "dev_session_run"
                | "visual_regression_compare"
        )
    }

    pub fn schema(&self) -> Map<String, Value> {
        use std::sync::OnceLock;
        type Schema = OnceLock<Map<String, Value>>;
        static SCHEMAS: OnceLock<std::collections::HashMap<&'static str, Schema>> = OnceLock::new();
        let registry =
            SCHEMAS.get_or_init(|| TOOLS.iter().map(|t| (t.name, Schema::new())).collect());
        registry.get(self.name).map_or_else(
            || self.build_schema(),
            |s| s.get_or_init(|| self.build_schema()).clone(),
        )
    }
    fn build_schema(&self) -> Map<String, Value> {
        let edits = || {
            json!({"type":"array","minItems":1,"maxItems":50,"items":{
                "type":"object","required":["oldText","newText"],
                "properties":{"oldText":{"type":"string"},"newText":{"type":"string"},"replaceAll":{"type":"boolean"}},
                "additionalProperties":false
            }})
        };
        let mut properties = Map::new();
        #[cfg(feature = "dev-live-preview")]
        if self.name == "window_screenshot" {
            properties.insert("previewPid".into(),json!({"type":"integer","minimum":1,"maximum":4294967295u32,
                "description":"Guard for user-started preview refreshes. Requires same foreground window process."}));
        }
        let mut required = Vec::new();
        for token in self.properties.split_ascii_whitespace() {
            let (name, property_type) = token.split_once(':').expect("static property");
            let property = match property_type.trim_end_matches('?') {
                "lease" => json!({"type":"integer","minimum":1,"maximum":60000,"default":10000}),
                "button" => json!({"type":"string","enum":["left","middle","right"]}),
                "s" => json!({"type": "string"}),
                "b" => json!({"type": "boolean"}),
                "i" => json!({"type": "integer"}),
                "n" => json!({"type": "number"}),
                "strings" => json!({"type":"array","items":{"type":"string"}}),
                "edits" => edits(),
                "batchReads" => {
                    json!({"type":"array","minItems":1,"maxItems":20,"items":{"type":"string"}})
                }
                "batchStats" => {
                    json!({"type":"array","minItems":1,"maxItems":100,"items":{"type":"string"}})
                }
                "batchPatches" => json!({"type":"array","minItems":1,"maxItems":20,"items":{
                    "type":"object","required":["path","expectedSha256","edits"],
                    "properties":{"path":{"type":"string"},"expectedSha256":{"type":"string"},"edits":edits()},
                    "additionalProperties":false
                }}),
                _ => unreachable!("static property type"),
            };
            // Advertise only limits enforced by the corresponding native handler.
            let bounds = match (self.name, name) {
                ("ui_tree", "limit") => Some((1, 1500, 1500)),
                ("ui_tree", "maxNodes") => Some((1, 1500, 500)),
                ("ui_tree", "maxDepth") => Some((0, 16, 6)),
                ("ui_find", "maxDepth") => Some((0, 16, 8)),
                ("ui_find", "maxResults") => Some((1, 200, 50)),
                ("window_list", "maxWindows") => Some((1, 1000, 100)),
                ("screen_drag" | "window_drag", "durationMs") => Some((0, 10000, 300)),
                ("screen_drag" | "window_drag", "steps") => Some((1, 240, 20)),
                ("screen_click" | "window_click", "clickCount") => Some((1, 3, 1)),
                (
                    "powershell_exec" | "powershell_exec_visible" | "powershell_start",
                    "timeoutSeconds",
                ) => Some((1, 900, 120)),
                (
                    "powershell_exec" | "powershell_exec_visible" | "powershell_start",
                    "maxOutputBytes",
                ) => Some((1024, 4194304, 1048576)),
                ("powershell_status", "maxOutputBytes") => Some((1, 262144, 65536)),
                ("fs_list" | "fs_tree" | "fs_copy", "maxEntries") => Some((1, 5000, 1000)),
                ("fs_search", "maxDepth") => Some((1, 16, 4)),
                ("fs_search_context", "maxDepth") => Some((1, 10, 4)),
                ("fs_search_context", "maxResults") => Some((1, 500, 100)),
                ("fs_search", "maxResults") => Some((1, 1000, 100)),
                ("clipboard_read", "maxCharacters") => Some((1, 16384, 2048)),
                ("wait_for", "timeoutMs") => Some((1, 30000, 10000)),
                ("process_wait" | "window_wait" | "ui_wait", "timeoutMs") => {
                    Some((1, 300000, 10000))
                }
                ("process_wait" | "window_wait" | "ui_wait" | "wait_for", "pollIntervalMs") => {
                    Some((25, 5000, 200))
                }
                _ => None,
            };
            let mut property = property;
            if let Some((min, max, default)) = bounds {
                property["minimum"] = json!(min);
                property["maximum"] = json!(max);
                property["default"] = json!(default);
            }
            match (self.name, name) {
                (_, "compact") => {
                    property["default"] = json!(false);
                    property["description"] = json!(match self.name {
                        "window_screenshot" | "screen_screenshot" =>
                            "Return frameHash of native pixels, omit redundant metadata. Max 16M source pixels.",
                        "window_list" =>
                            "Omit decimal HWND and default flags (visible, enabled, not cloaked/minimized/maximized).",
                        "ui_tree" | "ui_find" =>
                            "Drop empty fields, default enabled=true/isPassword=false. boundsRef indexes first equal bounds on page.",
                        "fs_list" | "fs_tree" | "fs_search" =>
                            "Keep root + name or relativePath; omit duplicate paths/names. Page with nextOffset.",
                        _ => "Omit empty fields.",
                    });
                }
                ("window_screenshot", "windowOnly") => {
                    property["description"] = json!(
                        "Foreground HWND only, requires expectedProcessId. DC or PrintWindow; no desktop fallback."
                    )
                }
                ("screen_screenshot" | "window_screenshot", "ocr") => {
                    property["enum"] = json!(["only", "both"]);
                    property["description"] = json!(
                        "Use ui_find first. Local OCR only=text, both=text + PNG; crop readable visible pixels."
                    );
                }
                ("screen_screenshot" | "window_screenshot", "diff") => {
                    property["description"] = json!(
                        "Return tiles. Send previousTiles next time. Apply patch at output x,y; no patch = full image unless unchanged."
                    )
                }
                ("screen_screenshot" | "window_screenshot", "ifFrameHash") => {
                    property["pattern"] = json!("^[0-9a-f]{64}$");
                    property["description"] = json!(
                        "Previous frameHash. Same frame and geometry: unchanged=true, no PNG."
                    );
                }
                ("screen_screenshot" | "window_screenshot", "maxWidth" | "maxHeight") => {
                    property["minimum"] = json!(1);
                    property["maximum"] = json!(4096);
                }
                (
                    "window_list" | "process_list" | "ui_tree" | "ui_find" | "fs_list" | "fs_tree"
                    | "fs_search",
                    "offset",
                ) => {
                    property["minimum"] = json!(0);
                    property["maximum"] = json!(u32::MAX);
                    property["default"] = json!(0);
                }
                ("screen_scroll" | "ui_scroll", "direction") => {
                    property["enum"] = json!(["up", "down", "left", "right"])
                }
                ("powershell_exec_visible", "elevated") => property["enum"] = json!([false]),
                ("mouse_move" | "window_resize", "expectedProcessId") => {
                    property["minimum"] = json!(1)
                }
                ("fs_write", "createIfMissing")
                | ("fs_copy" | "fs_move", "overwrite")
                | ("clipboard_read", "includeText") => property["default"] = json!(false),
                ("ui_find" | "ui_click" | "ui_set_value", "name") => {
                    property["description"] = json!("Exact, case-insensitive")
                }
                _ => {}
            }
            properties.insert(name.to_owned(), property);
            if !property_type.ends_with('?') {
                required.push(name);
            }
        }
        if matches!(self.name, "window_list" | "ui_tree") {
            properties.insert("cacheMs".into(),json!({"type":"integer","minimum":0,"maximum":3000,"default":0,"description":"Reuse same-session metadata only. Never use stale coordinates for input."}));
            properties.insert(
                "refresh".into(),
                json!({"type":"boolean","description":"Bypass and replace cached data."}),
            );
        }
        if desktop::sessions::tracked(self.name) || self.name == "session_end" {
            properties.insert("uiSession".into(), json!({"type":"string","format":"uuid","description":"ID from session_begin. Track this action for restoration. In execute use top-level uiSession:true instead. No default screenshot."}));
        }
        if self.name == "session_begin" {
            properties.insert(
                "timeoutMs".into(),
                json!({"type":"integer","minimum":5000,"maximum":60000,"default":30000}),
            );
            properties.insert(
                "maxSteps".into(),
                json!({"type":"integer","minimum":1,"maximum":64,"default":32}),
            );
        }
        if self.name == "session_end" {
            properties.insert(
                "restore".into(),
                json!({"type":"string","enum":["full","none","partial"],"default":"full"}),
            );
            properties.insert("parts".into(),json!({"type":"array","minItems":1,"maxItems":4,"uniqueItems":true,"items":{"enum":["popups","tabs","focus","cursor"],"type":"string"}}));
        }
        if desktop::feedback::supported(self.command) {
            properties.insert("autoScreenshot".into(), json!({
                "type":"string","enum":["off","window","adaptive","sheet"],
                "description":"Omit=device policy (Auto may capture all authorized monitors). off for secrets. window=1, adaptive=compare, sheet=6."
            }));
        }
        match json!({"type":"object","properties":properties,"required":required,"additionalProperties":false})
        {
            Value::Object(mut schema) => {
                if self.name == "hold_extend" {
                    schema.insert(
                        "oneOf".into(),
                        json!([{"required":["key"]},{"required":["button"]}]),
                    );
                }
                schema
            }
            _ => unreachable!("object literal"),
        }
    }

    pub fn validate_local(&self, args: &Map<String, Value>) -> ToolResult<()> {
        let schema = self.schema();
        let properties = &schema["properties"];
        for required in schema["required"]
            .as_array()
            .expect("schema required array")
        {
            let key = required.as_str().expect("required field name");
            if !args.contains_key(key) {
                return Err(ToolError::invalid(format!("Missing {key}")));
            }
        }
        for (key, value) in args {
            let valid = match properties[key]["type"].as_str() {
                Some("string") => value.is_string(),
                Some("boolean") => value.is_boolean(),
                Some("integer") => value.as_i64().is_some(),
                Some("number") => value.as_f64().is_some_and(f64::is_finite),
                Some("array") => value.is_array(),
                _ => return Err(ToolError::invalid(format!("Unknown argument {key}"))),
            };
            if !valid
                || (key == "offset"
                    && properties[key]["maximum"] == u32::MAX
                    && !matches!(value.as_u64(),Some(n) if n<=u32::MAX as u64))
                || (key == "leaseMs" && !matches!(value.as_u64(), Some(1..=60000)))
                || properties[key]
                    .get("enum")
                    .and_then(Value::as_array)
                    .is_some_and(|choices| !choices.contains(value))
            {
                return Err(ToolError::invalid(format!("Invalid value for {key}")));
            }
        }
        if self.name == "hold_extend" && args.contains_key("key") == args.contains_key("button") {
            return Err(ToolError::invalid("Specify exactly one key or button"));
        }
        Ok(())
    }

    // Alias-only fields must be injected after rejecting unknown client input.
    pub(crate) fn apply_alias(&self, args: &mut Map<String, Value>) {
        match self.name {
            "screen_double_click" => {
                args.insert("clickCount".into(), json!(2));
            }
            "screen_right_click" => {
                args.insert("button".into(), json!("right"));
            }
            _ => {}
        }
    }

    pub fn hold(&self) -> bool {
        matches!(
            self.name,
            "key_down" | "mouse_down" | "key_up" | "mouse_up" | "hold_extend" | "release_all"
        )
    }
}

macro_rules! tool {
    ($name:literal, $command:literal, $access:ident, $description:literal, $properties:expr) => {
        Tool {
            name: $name,
            command: $command,
            access: Access::$access,
            description: $description,
            properties: $properties,
        }
    };
}

macro_rules! ui_tool {
    ($name:literal, $command:literal, $access:ident, $description:literal, $extra:literal) => {
        tool!(
            $name,
            $command,
            $access,
            $description,
            concat!(
                "windowHandle:s automationId:s? name:s? controlType:s? occurrenceIndex:i? ",
                $extra
            )
        )
    };
}

pub static TOOLS: &[Tool] = &[
    tool!(
        "chrome_targets_list",
        "ChromeTargetsListCommand",
        DevRead,
        "List approved local CDP targets, including extension workers and frames. Default 100, max 300.",
        "urlContains:s? maxResults:i?"
    ),
    tool!(
        "chrome_target_snapshot",
        "ChromeTargetSnapshotCommand",
        DevRead,
        "Inspect CDP frames and accessibility nodes (250 by default, max 1000).",
        "targetId:s frameId:s? maxNodes:i?"
    ),
    tool!(
        "chrome_target_evaluate",
        "ChromeTargetEvaluateCommand",
        DevWrite,
        "Run JS in a local CDP target/frame. Can change page state.",
        "targetId:s function:s frameId:s?"
    ),
    tool!(
        "browser_extension_inspect",
        "BrowserExtensionInspectCommand",
        DevRead,
        "Read Chrome extension metadata, console and network. Storage may be sensitive.",
        "pageId:i? serviceWorkerId:s? maxConsoleMessages:i? maxNetworkRequests:i? includeStorage:b?"
    ),
    tool!(
        "dom_event_trace",
        "DomEventTraceCommand",
        DevWrite,
        "Trace DOM changes, listeners and timers temporarily. Restores browser APIs.",
        "pageId:i? durationMs:i? maxSamples:i? collectConsole:b?"
    ),
    tool!(
        "extension_dev_workflow",
        "ExtensionDevWorkflowCommand",
        DevWrite,
        "Build from a writable extension project. Optional selected reload and diagnostics.",
        "path:s packageScript:s? reloadSelectedExtension:b? testUrl:s? collectConsole:b? collectNetwork:b? timeoutSeconds:i?"
    ),
    tool!(
        "project_verify",
        "ProjectVerifyCommand",
        DevWrite,
        "Run build/test/lint/typecheck in a writable project. Ask the user first.",
        "path:s projectType:s? steps:strings? configuration:s? timeoutSeconds:i? maxOutputBytes:i?"
    ),
    tool!(
        "process_tree_supervisor",
        "ProcessTreeSupervisorCommand",
        DevWrite,
        "List workspace processes/ports or terminate by PID and expected name.",
        "action:s? path:s? rootPath:s? nameContains:s? includePorts:b? maxResults:i? processId:i? expectedProcessName:s? entireProcessTree:b? timeoutMs:i?"
    ),
    tool!(
        "dev_session_run",
        "DevSessionRunCommand",
        DevWrite,
        "Manage workspace profiles and sessions. Ask the user before running project commands.",
        "action:s path:s? configRelativePath:s? profileName:s? sessionId:s? stdoutOffset:i? stderrOffset:i? maxOutputBytes:i? timeoutSeconds:i?"
    ),
    tool!(
        "visual_regression_compare",
        "VisualRegressionCompareCommand",
        DevWrite,
        "Save a Chrome baseline or compare and write a PNG diff.",
        "path:s action:s name:s pageId:i? fullPage:b? channelThreshold:i?"
    ),
    tool!(
        "app_resolve",
        "AppResolveCommand",
        DesktopRead,
        "Resolve an installed app name or alias without opening it.",
        "appId:s refresh:b?"
    ),
    tool!(
        "app_open",
        "AppOpenCommand",
        DesktopWrite,
        "Open an installed app or focus its existing window.",
        "appId:s arguments:strings? refresh:b? focusIfRunning:b? waitForWindow:b? windowTitleContains:s? timeoutMs:i? pollIntervalMs:i?"
    ),
    tool!(
        "app_launch",
        "AppLaunchCommand",
        DesktopWrite,
        "Launch a GUI executable from a workspace or Windows allowlist.",
        "executable:s arguments:strings? workingDirectory:s? waitForWindow:b? windowTitleContains:s? timeoutMs:i? pollIntervalMs:i?"
    ),
    tool!(
        "app_close",
        "AppCloseCommand",
        DesktopWrite,
        "Request graceful app exit. Force requires explicit opt-in.",
        "processId:i? processName:s? allMatches:b? force:b? entireProcessTree:b? timeoutMs:i?"
    ),
    tool!(
        "process_kill",
        "ProcessKillCommand",
        DesktopWrite,
        "Terminate an interactive process by PID. Ask the user first.",
        "processId:i expectedProcessName:s? entireProcessTree:b? timeoutMs:i?"
    ),
    tool!(
        "workspace_list",
        "WorkspaceListCommand",
        Read,
        "List configured roots and paired fixed drives.",
        ""
    ),
    tool!(
        "workspace_resolve",
        "WorkspaceResolveCommand",
        Read,
        "Resolve a relative path under a workspace or drive alias.",
        "workspace:s relativePath:s? requireWritable:b?"
    ),
    tool!(
        "git_status",
        "GitStatusCommand",
        Read,
        "Inspect authorized working tree and tracking state.",
        "path:s includeUntracked:b? maxEntries:i?"
    ),
    tool!(
        "git_diff",
        "GitDiffCommand",
        Read,
        "Unstaged or staged diff. Use literal repo-relative pathSpecs.",
        "path:s staged:b? includeUntracked:b? pathSpecs:strings? contextLines:i? maxBytes:i?"
    ),
    tool!(
        "git_log",
        "GitLogCommand",
        Read,
        "Filter commits by date, author or literal repo path. Default 20, max 100.",
        "path:s maxCount:i? skip:i? pathSpec:s? author:s? since:s? until:s? includeStats:b?"
    ),
    tool!(
        "git_show",
        "GitShowCommand",
        Read,
        "Read one commit, optionally stats and patch.",
        "path:s revision:s pathSpecs:strings? includePatch:b? includeStats:b? contextLines:i? maxBytes:i?"
    ),
    tool!(
        "git_restore_file",
        "GitRestoreFileCommand",
        Write,
        "Restore one file from HEAD. Optional SHA-256 guard. Ask the user first.",
        "path:s pathSpec:s expectedSha256:s?"
    ),
    tool!(
        "git_refresh_index",
        "GitRefreshIndexCommand",
        Write,
        "Refresh stat data for one unchanged tracked file.",
        "path:s pathSpec:s"
    ),
    tool!(
        "git_push",
        "GitPushCommand",
        Write,
        "Push a local branch to its configured remote. Ask the user first.",
        "path:s remote:s? branch:s? setUpstream:b? timeoutSeconds:i? maxOutputBytes:i?"
    ),
    tool!(
        "repo_task_checkpoint",
        "RepoTaskCheckpointCommand",
        DevWrite,
        "Save/read/list/clear Git task checkpoints.",
        "path:s action:s? note:s? testSummary:s? debounceSeconds:i? maxEntries:i? listCount:i?"
    ),
    tool!(
        "powershell_exec",
        "PowerShellExecuteCommand",
        DevWrite,
        "Ask the user first. Run PS7 synchronously as Windows user. Writable cwd, absolute fixed-drive path on Shared.",
        "workingDirectory:s script:s timeoutSeconds:i? maxOutputBytes:i?"
    ),
    tool!(
        "powershell_exec_visible",
        "PowerShellExecuteVisibleCommand",
        DevWrite,
        "Ask the user first. Visible PS7 console with transcript. Writable cwd, signed-in user only. No elevation.",
        "workingDirectory:s script:s elevated:b? timeoutSeconds:i? maxOutputBytes:i?"
    ),
    tool!(
        "powershell_start",
        "PowerShellStartCommand",
        DevWrite,
        "Ask the user first. Start background PS7 as Windows user in writable cwd. Save sessionId for status/cancel.",
        "workingDirectory:s script:s timeoutSeconds:i? maxOutputBytes:i?"
    ),
    tool!(
        "powershell_status",
        "PowerShellStatusCommand",
        DevRead,
        "Poll a started job. Reuse output offsets to avoid duplicate bytes.",
        "sessionId:s stdoutOffset:i? stderrOffset:i? maxOutputBytes:i?"
    ),
    tool!(
        "powershell_cancel",
        "PowerShellCancelCommand",
        DevWrite,
        "Cancel one started job and return final state.",
        "sessionId:s"
    ),
    tool!(
        "fs_read",
        "ReadFileCommand",
        Read,
        "Read one UTF-8 file with SHA-256 for edits.",
        "path:s"
    ),
    tool!(
        "fs_read_range",
        "ReadRangeCommand",
        Read,
        "Read UTF-8 lines, 1-based. Default 200, max 2000.",
        "path:s startLine:i? lineCount:i?"
    ),
    tool!(
        "fs_batch_read",
        "BatchReadCommand",
        Read,
        "Read up to 20 UTF-8 files with per-file status. Default 256 KiB each, 2 MiB total.",
        "paths:batchReads maxBytesPerFile:i? maxTotalBytes:i?"
    ),
    tool!(
        "fs_stat",
        "StatCommand",
        Read,
        "Check one path, metadata and bounded file hash. No content.",
        "path:s"
    ),
    tool!(
        "fs_batch_stat",
        "BatchStatCommand",
        Read,
        "Check up to 100 paths in one call.",
        "paths:batchStats"
    ),
    tool!(
        "fs_list",
        "ListDirectoryCommand",
        Read,
        "List direct children. Shared needs an absolute fixed-drive path.",
        "path:s maxEntries:i? compact:b? offset:i? nameContains:s?"
    ),
    tool!(
        "fs_tree",
        "TreeCommand",
        Read,
        "List nested entries. Default depth 4, max 16.",
        "path:s maxDepth:i? maxEntries:i? includeHidden:b? compact:b? offset:i? nameContains:s?"
    ),
    tool!(
        "fs_search",
        "SearchFilesCommand",
        Read,
        "Literal filename or UTF-8 content search. Use fs_search_context for matching lines.",
        "path:s query:s maxDepth:i? maxResults:i? compact:b? offset:i? nameContains:s?"
    ),
    tool!(
        "fs_search_context",
        "SearchContextCommand",
        Read,
        "Return matching lines, context and hashes. Default literal, case-insensitive, 2 lines each side.",
        "path:s query:s useRegex:b? caseSensitive:b? includeGlobs:strings? excludeGlobs:strings? contextBefore:i? contextAfter:i? maxResults:i? maxDepth:i?"
    ),
    tool!(
        "fs_write",
        "WriteFileCommand",
        Write,
        "Replace UTF-8 using expectedSha256. New file requires createIfMissing=true.",
        "path:s content:s expectedSha256:s? createIfMissing:b?"
    ),
    tool!(
        "fs_patch",
        "PatchFileCommand",
        Write,
        "Apply exact replacements using the current SHA-256. Prefer for small edits.",
        "path:s expectedSha256:s edits:edits"
    ),
    tool!(
        "fs_batch_patch",
        "MultiFilePatchCommand",
        Write,
        "Patch up to 20 files with hashes. Per-item results, no rollback.",
        "items:batchPatches"
    ),
    tool!(
        "fs_mkdir",
        "CreateDirectoryCommand",
        Write,
        "Create directory. Set recursive for missing parents.",
        "path:s recursive:b?"
    ),
    tool!(
        "fs_delete",
        "DeleteCommand",
        Write,
        "Ask the user first. Delete one file. Supply expectedSha256 to guard contents.",
        "path:s expectedSha256:s? missingOk:b?"
    ),
    tool!(
        "fs_rmdir",
        "RemoveDirectoryCommand",
        Write,
        "Ask the user first. Remove one empty directory.",
        "path:s missingOk:b?"
    ),
    tool!(
        "fs_copy",
        "CopyCommand",
        Write,
        "Ask the user first. Copy file or bounded tree. Directory requires recursive and no overwrite.",
        "path:s destination:s overwrite:b? expectedSourceSha256:s? recursive:b? maxEntries:i? maxTotalBytes:i?"
    ),
    tool!(
        "fs_move",
        "MoveCommand",
        Write,
        "Ask the user first. Move/rename file or directory. Optional source hash.",
        "path:s destination:s overwrite:b? expectedSha256:s?"
    ),
    tool!(
        "wait_for",
        "WaitForCommand",
        DesktopRead,
        "Wait for a window or UIA element without screenshots. UI needs HWND and name/ID/type. Conditions exists, not-exists, enabled, disabled, focused; window also foreground.",
        "windowHandle:s? expectedProcessId:i? processName:s? titleContains:s? automationId:s? name:s? nameContains:s? controlType:s? occurrenceIndex:i? condition:s? timeoutMs:i? pollIntervalMs:i?"
    ),
    tool!(
        "window_list",
        "WindowListCommand",
        DesktopRead,
        "HWND, PID, bounds, focus. Filter by title substring or exact process name. Page with nextOffset.",
        "includeInvisible:b? includeUntitled:b? maxWindows:i? compact:b? titleContains:s? processName:s? offset:i?"
    ),
    tool!(
        "window_focus",
        "WindowFocusCommand",
        DesktopWrite,
        "Activate HWND before guarded screen input.",
        "windowHandle:s"
    ),
    tool!(
        "window_move",
        "WindowMoveCommand",
        DesktopWrite,
        "Move/resize HWND in screen pixels. Prefer window_resize for PID guard.",
        "windowHandle:s x:i y:i width:i height:i restoreIfNeeded:b?"
    ),
    tool!(
        "window_resize",
        "WindowMoveCommand",
        DesktopWrite,
        "Move/resize by HWND + PID in screen pixels. Restores by default, verifies bounds.",
        "windowHandle:s expectedProcessId:i x:i y:i width:i height:i restoreIfNeeded:b?"
    ),
    tool!(
        "window_close",
        "WindowCloseCommand",
        DesktopWrite,
        "Request graceful window close.",
        "windowHandle:s"
    ),
    tool!(
        "screen_screenshot",
        "ScreenScreenshotCommand",
        DesktopRead,
        "PNG of desktop, monitorIndex or absolute x,y,width,height. Crop before scaling.",
        "monitorIndex:i? x:i? y:i? width:i? height:i? maxWidth:i? maxHeight:i? compact:b? ifFrameHash:s? grayscale:b? ocr:s? diff:b? previousTiles:s?"
    ),
    tool!(
        "window_screenshot",
        "WindowScreenshotCommand",
        DesktopRead,
        "Visible pixels incl. occlusion. Crop x,y,width,height relative to window origin. Max 1920x1080 by default.",
        "windowHandle:s windowOnly:b? maxWidth:i? maxHeight:i? x:i? y:i? width:i? height:i? expectedProcessId:i? compact:b? ifFrameHash:s? grayscale:b? ocr:s? diff:b? previousTiles:s?"
    ),
    tool!(
        "screen_click",
        "ScreenClickCommand",
        DesktopWrite,
        "Physical screen px, foreground HWND. Separate Shell target needs hit HWND + PID, single click, capture off.",
        "expectedForegroundWindowHandle:s x:i y:i monitorIndex:i? button:s? clickCount:i? expectedProcessId:i? expectedWindowTitle:s? expectedHitWindowHandle:s?"
    ),
    tool!(
        "screen_double_click",
        "ScreenClickCommand",
        DesktopWrite,
        "Double left click at physical screen px in foreground HWND.",
        "expectedForegroundWindowHandle:s x:i y:i monitorIndex:i? expectedProcessId:i? expectedWindowTitle:s?"
    ),
    tool!(
        "screen_right_click",
        "ScreenClickCommand",
        DesktopWrite,
        "Right click at physical screen px in foreground HWND.",
        "expectedForegroundWindowHandle:s x:i y:i monitorIndex:i? expectedProcessId:i? expectedWindowTitle:s?"
    ),
    tool!(
        "window_click",
        "WindowClickCommand",
        DesktopWrite,
        "Click window-relative px after focus and hit checks.",
        "windowHandle:s x:i y:i button:s? clickCount:i? expectedProcessId:i? expectedWindowTitle:s?"
    ),
    tool!(
        "session_begin",
        "DesktopSessionBeginCommand",
        DesktopWrite,
        "Begin one RAM-only UI session. Pass returned uiSession to each tracked action. Absolute timeout auto-restores. No screenshots.",
        "timeoutMs:i? maxSteps:i?"
    ),
    tool!(
        "session_end",
        "DesktopSessionEndCommand",
        DesktopWrite,
        "End uiSession. full=guarded reverse UI cleanup, none=keep, partial=only parts. Check snapshotMatched, popupRounds, drift/skipped/unverified. No content undo.",
        "uiSession:s restore:s? parts:strings?"
    ),
    tool!(
        "mouse_move",
        "ScreenMouseMoveCommand",
        DesktopWrite,
        "Hover at screen px, no click. Requires foreground HWND + PID, target hit and no held buttons.",
        "expectedForegroundWindowHandle:s expectedProcessId:i x:i y:i monitorIndex:i? expectedWindowTitle:s?"
    ),
    tool!(
        "screen_scroll",
        "ScreenScrollCommand",
        DesktopWrite,
        "Scroll at guarded screen px. Default 3 notches, max 20.",
        "expectedForegroundWindowHandle:s x:i y:i direction:s notches:i? monitorIndex:i? expectedProcessId:i? expectedWindowTitle:s?"
    ),
    tool!(
        "mouse_down",
        "MouseDownCommand",
        DesktopWrite,
        "Hold button at guarded screen px. Default left. Keep Shared inputSession.",
        "expectedForegroundWindowHandle:s x:i y:i button:button? monitorIndex:i? expectedProcessId:i? expectedWindowTitle:s? leaseMs:lease?"
    ),
    tool!(
        "mouse_up",
        "MouseUpCommand",
        DesktopWrite,
        "Release session button (default left).",
        "button:button?"
    ),
    tool!(
        "key_down",
        "KeyDownCommand",
        DesktopWrite,
        "Hold a foreground key/modifier. Keep Shared inputSession.",
        "expectedForegroundWindowHandle:s key:s expectedProcessId:i? expectedWindowTitle:s? leaseMs:lease?"
    ),
    tool!(
        "key_up",
        "KeyUpCommand",
        DesktopWrite,
        "Release one session key.",
        "key:s"
    ),
    tool!(
        "hold_extend",
        "HoldExtendCommand",
        DesktopWrite,
        "Renew one held key or button before expiry.",
        "key:s? button:button? leaseMs:lease?"
    ),
    tool!(
        "release_all",
        "ReleaseAllCommand",
        DesktopWrite,
        "Release only this session's held inputs.",
        ""
    ),
    tool!(
        "screen_drag",
        "ScreenDragCommand",
        DesktopWrite,
        "Drag in guarded screen px. Preserves a held button.",
        "expectedForegroundWindowHandle:s startX:i startY:i endX:i endY:i button:s? durationMs:i? steps:i? startMonitorIndex:i? endMonitorIndex:i? expectedProcessId:i? expectedWindowTitle:s?"
    ),
    tool!(
        "window_drag",
        "WindowDragCommand",
        DesktopWrite,
        "Drag in initial window-relative px. Preserves a held button.",
        "windowHandle:s startX:i startY:i endX:i endY:i button:s? durationMs:i? steps:i? expectedProcessId:i? expectedWindowTitle:s?"
    ),
    tool!(
        "ui_tree",
        "UiTreeCommand",
        DesktopRead,
        "Nested UIA. compact=true returns flat nodes with parent indices; filters/offset/limit need compact. Prefer ui_find for selectors.",
        "windowHandle:s maxDepth:i? maxNodes:i? expectedProcessId:i? compact:b? nameContains:s? controlType:s? offset:i? limit:i?"
    ),
    tool!(
        "ui_find",
        "UiFindCommand",
        DesktopRead,
        "Match UIA by ID, name, substring or type. Reuse filters and index. Wait on /found or /absent.",
        "windowHandle:s automationId:s? name:s? nameContains:s? controlType:s? maxDepth:i? maxResults:i? expectedProcessId:i? compact:b? offset:i?"
    ),
    tool!(
        "ui_click",
        "UiClickCommand",
        DesktopWrite,
        "Invoke UIA control by selector and 0-based index. No coordinates.",
        "windowHandle:s automationId:s? name:s? controlType:s? occurrenceIndex:i? nameContains:s? focusWindow:b? expectedProcessId:i?"
    ),
    ui_tool!(
        "ui_focus",
        "UiFocusCommand",
        DesktopWrite,
        "Focus a UIA control and verify.",
        ""
    ),
    ui_tool!(
        "ui_get_state",
        "UiGetStateCommand",
        DesktopRead,
        "Read enabled, focus, selection, toggle and expansion states.",
        "focusWindow:b?"
    ),
    ui_tool!(
        "ui_get_value",
        "UiGetValueCommand",
        DesktopRead,
        "Read a UIA value. Passwords redacted.",
        "focusWindow:b?"
    ),
    ui_tool!(
        "ui_set_value",
        "UiSetValueCommand",
        DesktopWrite,
        "Set and verify a selected UIA value. Optional append. No passwords.",
        "value:s append:b? nameContains:s? focusWindow:b? expectedProcessId:i?"
    ),
    ui_tool!(
        "ui_get_text",
        "UiGetTextCommand",
        DesktopRead,
        "Read document, visible or selected text from a control.",
        "scope:s? startLine:i? lineCount:i? maxCharacters:i? focusWindow:b?"
    ),
    ui_tool!(
        "ui_toggle",
        "UiToggleCommand",
        DesktopWrite,
        "Set on/off or toggle a UIA control.",
        "action:s? focusWindow:b?"
    ),
    ui_tool!(
        "ui_expand_collapse",
        "UiExpandCollapseCommand",
        DesktopWrite,
        "Expand, collapse or toggle a UIA control.",
        "action:s? focusWindow:b?"
    ),
    ui_tool!(
        "ui_select",
        "UiSelectCommand",
        DesktopWrite,
        "Select a control or add/remove it from selection.",
        "action:s? focusWindow:b?"
    ),
    ui_tool!(
        "ui_range_value",
        "UiRangeValueCommand",
        DesktopWrite,
        "Get or change a UIA numeric range value.",
        "action:s? value:n? focusWindow:b?"
    ),
    ui_tool!(
        "ui_scroll",
        "UiScrollCommand",
        DesktopWrite,
        "Scroll UIA provider or window root. Default page.",
        "direction:s amount:s? focusWindow:b?"
    ),
    ui_tool!(
        "ui_wait",
        "UiWaitCommand",
        DesktopRead,
        "Wait for UIA existence, focus, enabled or value condition.",
        "condition:s? expectedValue:s? timeoutMs:i? pollIntervalMs:i?"
    ),
    ui_tool!(
        "ui_grid_read",
        "UiGridReadCommand",
        DesktopRead,
        "Read bounded grid cells and headers. Zero-based.",
        "rowStart:i? rowCount:i? columnStart:i? columnCount:i? maxCells:i? focusWindow:b?"
    ),
    ui_tool!(
        "ui_grid_select",
        "UiGridSelectCommand",
        DesktopWrite,
        "Select, deselect or activate a zero-based grid cell.",
        "row:i? column:i? action:s? focusWindow:b?"
    ),
    ui_tool!(
        "file_dialog_set_path",
        "FileDialogSetPathCommand",
        DesktopWrite,
        "Set and verify file dialog path. Submit only if requested.",
        "path:s focusWindow:b? submit:b?"
    ),
    tool!(
        "ui_type_text",
        "UiTypeTextCommand",
        DesktopWrite,
        "Type Unicode via keyboard into guarded window. Use off for sensitive input.",
        "windowHandle:s text:s automationId:s? name:s? controlType:s? occurrenceIndex:i? focusWindow:b?"
    ),
    tool!(
        "ui_hotkey",
        "UiPressKeyCommand",
        DesktopWrite,
        "Send chord such as CTRL+S to guarded window.",
        "windowHandle:s keys:s automationId:s? name:s? controlType:s? occurrenceIndex:i? focusWindow:b?"
    ),
    tool!(
        "clipboard_read",
        "ClipboardReadCommand",
        DesktopRead,
        "Ask the user first. Metadata only unless includeText + expectedSequence. Blocks protected/suspected secrets.",
        "includeText:b? expectedSequence:i? maxCharacters:i?"
    ),
    tool!(
        "clipboard_write",
        "ClipboardWriteCommand",
        DesktopWrite,
        "Ask the user first. Use sequence from clipboard_read. No secrets. Requests Windows monitoring exclusion.",
        "text:s expectedSequence:i"
    ),
    tool!(
        "clipboard_get",
        "ClipboardGetCommand",
        DesktopRead,
        "Legacy raw clipboard read. Prefer protected clipboard_read. Never expose secrets.",
        "maxCharacters:i?"
    ),
    tool!(
        "clipboard_set",
        "ClipboardSetCommand",
        DesktopWrite,
        "Legacy raw clipboard write. Prefer clipboard_write. Never copy secrets.",
        "text:s verify:b?"
    ),
    tool!(
        "process_list",
        "ProcessListCommand",
        DesktopRead,
        "List processes, including windowless by default.",
        "nameContains:s? includeWindowless:b? maxResults:i? compact:b? offset:i?"
    ),
    tool!(
        "process_wait",
        "ProcessWaitCommand",
        DesktopRead,
        "Wait for process by PID or name to appear or exit.",
        "processId:i? processName:s? occurrenceIndex:i? condition:s? timeoutMs:i? pollIntervalMs:i?"
    ),
    tool!(
        "window_wait",
        "WindowWaitCommand",
        DesktopRead,
        "Wait for window existence, foreground or title match.",
        "windowHandle:s? processId:i? processName:s? className:s? title:s? titleContains:s? occurrenceIndex:i? condition:s? expectedTitle:s? includeInvisible:b? timeoutMs:i? pollIntervalMs:i?"
    ),
];

pub struct Agent {
    #[cfg(all(test, feature = "dev-execution"))]
    pub(crate) checkbox_lab: bool,
    reads: desktop::reads::Cache,
    pub(crate) capture: desktop::feedback::Cache,
    pub desktop: bool,
    pub input: desktop::holds::Session,
    pub(crate) sessions: desktop::sessions::Sessions,
    workspaces: Workspaces,
    operations: Arc<tokio::sync::Semaphore>,
    execution: Arc<tokio::sync::RwLock<()>>,
    shell: powershell::Sessions,
    apps: apps::Apps,
    chrome: chrome::Browser,
    external: Option<Arc<external::Host>>,
    external_allowlist: Option<BTreeSet<String>>,
    browser_workflows: tokio::sync::Mutex<()>,
}

impl Agent {
    pub fn new(workspaces: Workspaces, desktop: bool) -> Self {
        Self {
            desktop,
            #[cfg(all(test, feature = "dev-execution"))]
            checkbox_lab: false,
            reads: Default::default(),
            capture: Default::default(),
            input: Default::default(),
            sessions: Default::default(),
            workspaces,
            operations: Arc::new(tokio::sync::Semaphore::new(4)),
            execution: Arc::new(tokio::sync::RwLock::new(())),
            shell: powershell::Sessions::default(),
            apps: apps::Apps::default(),
            chrome: chrome::Browser::default(),
            external: None,
            external_allowlist: None,
            browser_workflows: tokio::sync::Mutex::new(()),
        }
    }

    pub fn with_app_config(mut self, config: apps::Config) -> Self {
        self.apps = apps::Apps::new(config);
        self
    }

    pub fn with_external(mut self, external: Arc<external::Host>) -> Self {
        self.external = Some(external);
        self
    }

    pub fn restrict_external(&mut self, allowlist: BTreeSet<String>) {
        self.external_allowlist = Some(allowlist);
    }

    pub(crate) fn enable_fixed_drives(&mut self, cache: std::path::PathBuf) {
        self.workspaces.enable_fixed_drives(cache);
    }

    pub(crate) fn use_setup_workspace(&mut self, path: std::path::PathBuf) -> anyhow::Result<()> {
        self.workspaces = Workspaces::new(vec![crate::files::WorkspaceConfig {
            alias: "onboarding".into(),
            path,
            writable: false,
            description: Some("AgentBridge onboarding (read only)".into()),
        }])?;
        self.desktop = false;
        Ok(())
    }

    #[cfg(feature = "dev-execution")]
    pub(crate) fn completion(&self, id: &str) -> Option<tokio::sync::watch::Receiver<bool>> {
        self.shell.completion(id)
    }

    pub async fn execute(self: &Arc<Self>, tool: &'static Tool, args: Value) -> ToolResult {
        self.execute_as(tool, args, self.input.owner()).await
    }

    pub async fn execute_as(
        self: &Arc<Self>,
        tool: &'static Tool,
        args: Value,
        owner: desktop::holds::Owner,
    ) -> ToolResult {
        self.execute_granted(tool, args, owner, None).await
    }

    pub(crate) async fn execute_granted(
        self: &Arc<Self>,
        tool: &'static Tool,
        args: Value,
        owner: desktop::holds::Owner,
        capture_expiry: Option<desktop::feedback::Permit>,
    ) -> ToolResult {
        if tool.access.desktop() && !self.desktop {
            return Err(ToolError::new(
                "ACCESS_DENIED",
                "Desktop tools are disabled",
            ));
        }
        #[cfg(all(test, feature = "dev-execution"))]
        if self.checkbox_lab && tool.access.desktop() {
            return desktop::lab_checkbox(tool.name, &args, capture_expiry.is_some());
        }
        if tool.hold() {
            let mut pending = desktop::holds::Pending(Some(owner.clone()));
            let guard = if matches!(tool.name, "key_down" | "mouse_down") {
                Some(self.execution.clone().write_owned().await)
            } else {
                None
            };
            let result = tokio::task::spawn_blocking(move || {
                let _guard = guard;
                desktop::holds::execute(&owner, tool, args)
            })
            .await
            .map_err(|_| ToolError::new("INTERNAL_ERROR", "Input task failed"))?;
            pending.0 = None;
            return result;
        }
        if tool.command.starts_with("PowerShell") {
            // Status and cancellation must still work while a command runs.
            let _exclusive = if matches!(
                tool.name,
                "powershell_exec" | "powershell_exec_visible" | "powershell_start"
            ) {
                Some(self.execution.clone().write_owned().await)
            } else {
                None
            };
            return self
                .shell
                .execute(&self.workspaces, tool.command, args)
                .await;
        }
        if tool.command == "ProcessTreeSupervisorCommand" {
            return process_supervisor::execute(&self.workspaces, &self.shell, args).await;
        }
        if tool.command == "DevSessionRunCommand" {
            return crate::dev_sessions::execute(&self.workspaces, &self.shell, args).await;
        }
        let permit = self
            .operations
            .clone()
            .try_acquire_owned()
            .map_err(|_| ToolError::new("COMMAND_CAPACITY_EXCEEDED", "Agent is busy"))?;
        match tool.command {
            "ChromeTargetsListCommand"
            | "ChromeTargetSnapshotCommand"
            | "ChromeTargetEvaluateCommand" => {
                let _permit = permit;
                return self.chrome.execute(tool.command, args).await;
            }
            "BrowserExtensionInspectCommand"
            | "DomEventTraceCommand"
            | "ExtensionDevWorkflowCommand"
            | "VisualRegressionCompareCommand" => {
                let _permit = permit;
                let _workflow = self.browser_workflows.lock().await;
                if let Some(allowlist) = &self.external_allowlist {
                    chrome_workflows::authorize(allowlist, tool.command, &args)?;
                }
                let external = self.external.as_deref().ok_or_else(|| {
                    ToolError::new(
                        "EXTERNAL_TOOL_FAILED",
                        "Enable chrome-devtools on this device",
                    )
                })?;
                return chrome_workflows::execute(external, &self.workspaces, tool.command, args)
                    .await;
            }
            "ProjectVerifyCommand" => {
                let _permit = permit;
                return project::execute(&self.workspaces, args).await;
            }
            _ => {}
        }
        if matches!(
            tool.command,
            "UiWaitCommand"
                | "WaitForCommand"
                | "ProcessWaitCommand"
                | "WindowWaitCommand"
                | "AppOpenCommand"
                | "AppLaunchCommand"
                | "AppCloseCommand"
                | "ProcessKillCommand"
        ) {
            let agent = Arc::clone(self);
            return tokio::task::spawn_blocking(move || {
                let _permit = permit;
                match tool.command {
                    "UiWaitCommand" => uia::execute(tool.command, args),
                    "WaitForCommand" => desktop::wait_for(args),
                    "AppOpenCommand" | "AppLaunchCommand" => {
                        agent.apps.execute(&agent.workspaces, tool.command, args)
                    }
                    _ => desktop::execute(tool.command, args),
                }
            })
            .await
            .map_err(|_| ToolError::new("INTERNAL_ERROR", "UI wait task stopped unexpectedly"))?;
        }
        // Pure workspace reads share the same barrier with exclusive mutations.
        // Keep the permit and read lock in the worker even if the caller times out.
        if tool.access == Access::Read && tool.name.starts_with("fs_") {
            let agent = Arc::clone(self);
            let guard = self.execution.clone().read_owned().await;
            return tokio::task::spawn_blocking(move || {
                let (_permit, _guard) = (permit, guard);
                agent.workspaces.execute(tool.command, args)
            })
            .await
            .map_err(|_| {
                ToolError::new("INTERNAL_ERROR", "File read task stopped unexpectedly")
            })?;
        }
        // Waiting here lets a disconnected client drop queued commands before they start.
        let guard = self.execution.clone().write_owned().await;
        if matches!(
            tool.command,
            "GitStatusCommand"
                | "GitDiffCommand"
                | "GitLogCommand"
                | "GitShowCommand"
                | "GitRestoreFileCommand"
                | "GitRefreshIndexCommand"
                | "GitPushCommand"
                | "RepoTaskCheckpointCommand"
        ) {
            let _permit = permit;
            let _guard = guard;
            return git::execute(&self.workspaces, tool.command, args).await;
        }
        let agent = Arc::clone(self);
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let _guard = guard;
            if tool.access == Access::DesktopWrite {
                agent.reads.clear();
            }
            if matches!(tool.name, "ui_tree" | "window_list") && args.get("cacheMs").is_some() {
                return agent.reads.read(tool.command, args, &owner);
            }
            let mut args = args;
            if matches!(tool.name, "session_begin" | "session_end") {
                return agent.sessions.control(tool.name, &args, &owner);
            }
            let tag = if desktop::sessions::tracked(tool.name) {
                args.as_object_mut().and_then(|a| a.remove("uiSession"))
            } else {
                None
            };
            let capture_expiry = if tag.is_some() && args.get("autoScreenshot").is_none() {
                None
            } else {
                capture_expiry
            };
            let target = tag
                .as_ref()
                .and_then(|_| args["windowHandle"].as_str())
                .and_then(|h| desktop::handle(h).ok());
            agent.sessions.around(tag, &owner, tool.name, target, || {
                if desktop::feedback::supported(tool.command)
                    && (capture_expiry.is_some() || args.get("autoScreenshot").is_some())
                {
                    return desktop::feedback::execute(
                        tool.command,
                        args,
                        &owner,
                        &agent.capture,
                        capture_expiry,
                    );
                }
                let legacy = if matches!(
                    tool.command,
                    "ScreenClickCommand"
                        | "WindowClickCommand"
                        | "ScreenMouseMoveCommand"
                        | "ScreenScrollCommand"
                        | "ScreenDragCommand"
                        | "WindowDragCommand"
                        | "UiPressKeyCommand"
                        | "UiTypeTextCommand"
                        | "UiClickCommand"
                        | "UiSetValueCommand"
                        | "FileDialogSetPathCommand"
                ) {
                    Some(desktop::holds::legacy(&owner, tool.command, &args)?)
                } else {
                    None
                };
                match tool.command {
                    "AppResolveCommand" => {
                        agent.apps.execute(&agent.workspaces, tool.command, args)
                    }
                    command
                        if command.starts_with("Ui")
                            && !matches!(command, "UiTypeTextCommand" | "UiPressKeyCommand")
                            || command == "FileDialogSetPathCommand" =>
                    {
                        uia::execute(tool.command, args)
                    }
                    _ if tool.access.desktop() => {
                        desktop::scoped(tool.command, args, legacy.as_ref())
                    }
                    _ => agent.workspaces.execute(tool.command, args),
                }
            })
        })
        .await
        .map_err(|_| ToolError::new("INTERNAL_ERROR", "Agent task stopped unexpectedly"))?
    }
}

pub fn parse<T: DeserializeOwned>(args: Value) -> ToolResult<T> {
    serde_json::from_value(args).map_err(|error| ToolError::invalid(error.to_string()))
}

pub fn within(value: i32, min: i32, max: i32, name: &str) -> ToolResult<i32> {
    if (min..=max).contains(&value) {
        Ok(value)
    } else {
        Err(ToolError::invalid(format!(
            "{name} must be between {min} and {max}"
        )))
    }
}

pub fn sha256(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(bytes))
}

#[cfg(test)]
#[path = "compact_tests.rs"]
mod compact_tests;
#[cfg(test)]
mod tests {
    use super::*;
    use crate::{external, files::WorkspaceConfig};
    use std::{path::Path, process::Command, time::Duration};

    fn workspace(path: &Path, writable: bool) -> Arc<Agent> {
        Arc::new(Agent::new(
            Workspaces::new(vec![WorkspaceConfig {
                alias: "fixture".into(),
                path: path.to_owned(),
                writable,
                description: None,
            }])
            .unwrap(),
            false,
        ))
    }

    async fn call(agent: &Arc<Agent>, name: &str, args: Value) -> ToolResult {
        let tool = TOOLS.iter().find(|tool| tool.name == name).unwrap();
        tool.validate_local(args.as_object().unwrap())?;
        agent.execute(tool, args).await
    }

    #[tokio::test]
    async fn workspace_readers_share_barrier_and_writer_waits() {
        let dir = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let agent = workspace(dir.path(), true);
        let p = dir.path().join("demo.txt");
        std::fs::write(&p, "demo").unwrap();
        let read = agent.execution.read().await;
        let other = call(&agent, "fs_read", json!({"path":p}));
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), other)
                .await
                .unwrap()
                .unwrap()["content"],
            "demo"
        );
        let mut writer = std::pin::pin!(call(&agent, "fs_delete", json!({"path":p})));
        assert!(futures_util::poll!(&mut writer).is_pending());
        assert!(p.is_file());
        drop(read);
        writer.await.unwrap();
        assert!(!p.exists());
    }

    #[test]
    fn discovery_contract_is_consistent() {
        let mut names = std::collections::HashSet::new();
        for t in TOOLS {
            assert!(names.insert(t.name) && !t.description.is_empty());
            let schema = t.schema();
            assert_eq!(schema["additionalProperties"], false);
            let props = schema["properties"].as_object().unwrap();
            for key in schema["required"].as_array().unwrap() {
                assert!(props.contains_key(key.as_str().unwrap()));
            }
            assert_eq!(
                props.contains_key("autoScreenshot"),
                desktop::feedback::supported(t.command)
            );
            for (name, v) in props {
                if name == "autoScreenshot" {
                    assert!(v.get("default").is_none());
                }
                if let Some(n) = v["default"].as_i64() {
                    assert!(
                        n >= v["minimum"].as_i64().unwrap() && n <= v["maximum"].as_i64().unwrap()
                    );
                }
            }
        }
    }

    #[test]
    fn mouse_move_requires_identity_and_never_accepts_click_arguments() {
        let tool = TOOLS.iter().find(|t| t.name == "mouse_move").unwrap();
        let args = json!({"expectedForegroundWindowHandle":"0x123", "expectedProcessId":123,
            "x":-25, "y":310, "autoScreenshot":"window"});
        let valid = |v: &Value| tool.validate_local(v.as_object().unwrap()).is_ok();
        assert!(valid(&args));
        for field in [
            "expectedForegroundWindowHandle",
            "expectedProcessId",
            "x",
            "y",
        ] {
            let mut missing = args.clone();
            missing.as_object_mut().unwrap().remove(field);
            assert!(!valid(&missing));
        }
        for field in ["button", "clickCount", "windowHandle"] {
            let mut extra = args.clone();
            extra[field] = json!(1);
            assert!(!valid(&extra));
        }
    }

    #[tokio::test]
    async fn input_queued_down_is_fenced_on_cancel_and_release_all() {
        let agent = Arc::new(Agent::new(Workspaces::new(vec![]).unwrap(), true));
        let guard = agent.execution.write().await;
        let args = json!({"key":"F24","expectedForegroundWindowHandle":"0x0"});
        let old = agent.input.owner();
        {
            let mut request = std::pin::pin!(call(&agent, "key_down", args.clone()));
            assert!(futures_util::poll!(&mut request).is_pending());
        }
        let down = TOOLS.iter().find(|t| t.name == "key_down").unwrap();
        assert_eq!(
            desktop::holds::execute(&old, down, args.clone())
                .unwrap_err()
                .code(),
            "HOLD_NOT_FOUND"
        );
        let mut request = std::pin::pin!(call(&agent, "key_down", args));
        assert!(futures_util::poll!(&mut request).is_pending());
        call(&agent, "release_all", json!({})).await.unwrap();
        drop(guard);
        assert_eq!(request.await.unwrap_err().code(), "HOLD_NOT_FOUND");
    }

    #[tokio::test]
    async fn paired_fixed_drive_mode_runs_native_tools_without_a_configured_workspace() {
        let fixture = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let cache = fixture.path().join("fixed-drives.json");
        crate::control_center::refresh_fixed_drives(&cache).unwrap();

        let mut agent = Agent::new(Workspaces::new(vec![]).unwrap(), false);
        agent.enable_fixed_drives(cache.clone());
        let agent = Arc::new(agent);
        let dir = fixture.path().join("outside-workspace");
        let file = dir.join("note.txt");
        let drive = dir.ancestors().last().unwrap();
        let available = call(&agent, "workspace_list", json!({})).await.unwrap();
        let entry = available["workspaces"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["rootPath"] == json!(drive))
            .unwrap();
        assert_eq!(entry["writable"], true);
        let resolved = call(
            &agent,
            "workspace_resolve",
            json!({"workspace":entry["alias"],"requireWritable":true}),
        )
        .await
        .unwrap();
        assert_eq!(resolved["writable"], true);

        call(&agent, "fs_mkdir", json!({"path":dir})).await.unwrap();
        call(
            &agent,
            "fs_write",
            json!({"path":file,"content":"hello","createIfMissing":true}),
        )
        .await
        .unwrap();
        assert_eq!(
            call(&agent, "fs_read", json!({"path":file})).await.unwrap()["content"],
            "hello"
        );
        assert_eq!(
            call(&agent, "fs_list", json!({"path":dir})).await.unwrap()["totalFiles"],
            1
        );
        let shell = call(
            &agent,
            "powershell_exec",
            json!({"workingDirectory":dir,"script":"Write-Output 'fixed-drive-ok'"}),
        )
        .await;
        match shell {
            Ok(result) => assert!(
                result["stdout"]
                    .as_str()
                    .unwrap()
                    .contains("fixed-drive-ok"),
                "{result}"
            ),
            Err(error) if matches!(error.code(), "ACCESS_DENIED" | "POWERSHELL_NOT_AVAILABLE") => {
                eprintln!(
                    "PowerShell runtime fixture requires a non-elevated Windows process with PowerShell 7: {error:?}"
                );
            }
            Err(error) => panic!("Unexpected PowerShell failure: {error:?}"),
        }

        let root_removal = call(&agent, "fs_rmdir", json!({"path":drive}))
            .await
            .unwrap_err();
        assert_eq!(root_removal.code(), "ACCESS_DENIED");
        call(&agent, "fs_delete", json!({"path":file}))
            .await
            .unwrap();
        call(&agent, "fs_rmdir", json!({"path":dir})).await.unwrap();
        assert!(!dir.exists());

        std::fs::write(cache, "[]").unwrap();
        let denied = call(&agent, "fs_stat", json!({"path":fixture.path()}))
            .await
            .unwrap_err();
        assert_eq!(denied.code(), "PATH_OUTSIDE_ALLOWED_ROOT");
    }

    #[tokio::test]
    async fn git_dispatch_returns_real_status_diff_log_and_show() {
        let Some(git) = external::executable(Path::new("git.exe")) else {
            return;
        };
        let root = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let run = |args: &[&str]| {
            let output = Command::new(&git)
                .current_dir(root.path())
                .args(args)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        run(&["init", "-q"]);
        std::fs::write(root.path().join("note.txt"), "first\n").unwrap();
        run(&["add", "note.txt"]);
        run(&[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.test",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-qm",
            "first",
        ]);
        std::fs::write(root.path().join("note.txt"), "second\n").unwrap();
        std::fs::write(root.path().join("new.txt"), "untracked\n").unwrap();
        std::fs::write(root.path().join(".env"), "outside Git MCP policy\n").unwrap();
        let agent = workspace(root.path(), false);
        let path = root.path();
        let status = call(&agent, "git_status", json!({"path":path}))
            .await
            .unwrap();
        assert_eq!(status["omittedEntries"], 1);
        assert_eq!(status["entries"][0]["path"], "note.txt");
        let diff = call(&agent, "git_diff", json!({"path":path}))
            .await
            .unwrap();
        let patch = diff["diff"].as_str().unwrap();
        assert!(
            patch.contains("+second")
                && patch.contains("+untracked")
                && !patch.contains("outside Git MCP policy")
        );
        let log = call(&agent, "git_log", json!({"path":path,"includeStats":true}))
            .await
            .unwrap();
        assert_eq!(log["commits"][0]["subject"], "first");
        assert_eq!(log["commits"][0]["filesChanged"], 1);
        let show = call(&agent, "git_show", json!({"path":path,"revision":"HEAD"}))
            .await
            .unwrap();
        assert_eq!(show["commit"]["author"]["name"], "Fixture");
        assert_eq!(show["stats"]["insertions"], 1);
        assert!(show["patch"].as_str().unwrap().contains("+first"));
    }

    #[tokio::test]
    async fn git_restore_and_index_refresh_preserve_the_staged_version() {
        let Some(git) = external::executable(Path::new("git.exe")) else {
            return;
        };
        let root = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let path = root.path();
        let run = |args: &[&str]| {
            let output = Command::new(&git)
                .current_dir(path)
                .args(args)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            output.stdout
        };
        run(&["init", "-q"]);
        let file = path.join("binary.dat");
        let original = [0, 2, 255, 1];
        std::fs::write(&file, original).unwrap();
        run(&["add", "binary.dat"]);
        run(&[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.test",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-qm",
            "commit",
        ]);
        let staged = [0, 2, 255, 2];
        std::fs::write(&file, staged).unwrap();
        run(&["add", "binary.dat"]);
        let index = run(&["rev-parse", ":binary.dat"]);
        let agent = workspace(path, true);
        let args = json!({"path":path,"pathSpec":"binary.dat"});
        let denied = call(&workspace(path, false), "git_restore_file", args.clone())
            .await
            .unwrap_err();
        assert_eq!(denied.code(), "WRITE_NOT_ALLOWED");
        let refreshed = call(&agent, "git_refresh_index", args.clone())
            .await
            .unwrap();
        assert_eq!(refreshed["cleanAfterRefresh"], true, "{refreshed}");
        let mut guarded = args.clone();
        guarded["expectedSha256"] = json!(sha256(b"wrong"));
        assert_eq!(
            call(&agent, "git_restore_file", guarded)
                .await
                .unwrap_err()
                .code(),
            "HASH_MISMATCH"
        );
        let restored = call(&agent, "git_restore_file", args.clone())
            .await
            .unwrap();
        assert_eq!(restored["previousSha256"], sha256(&staged));
        assert_eq!(std::fs::read(file).unwrap(), original);
        assert_eq!(run(&["rev-parse", ":binary.dat"]), index);
        assert_eq!(
            call(&agent, "git_refresh_index", args)
                .await
                .unwrap_err()
                .code(),
            "FILE_CONFLICT"
        );
        let save = json!({"path":path,"note":"fixture note","testSummary":"passed"});
        let checkpoint = call(&agent, "repo_task_checkpoint", save.clone())
            .await
            .unwrap();
        assert_eq!(checkpoint["data"]["saved"], true);
        let duplicate = call(&agent, "repo_task_checkpoint", save).await.unwrap();
        assert_eq!(duplicate["data"]["reason"], "debounced_duplicate");
        let latest = call(
            &workspace(path, false),
            "repo_task_checkpoint",
            json!({"path":path,"action":"latest"}),
        )
        .await
        .unwrap();
        assert_eq!(latest["data"]["checkpoint"]["note"], "fixture note");
        let cleared = call(
            &agent,
            "repo_task_checkpoint",
            json!({"path":path,"action":"clear"}),
        )
        .await
        .unwrap();
        assert_eq!(cleared["data"]["cleared"], true);
    }

    #[tokio::test]
    async fn app_resolve_validates_names_and_process_kill_protects_agent() {
        let agent = Arc::new(Agent::new(Workspaces::new(vec![]).unwrap(), true));
        let invalid = call(
            &agent,
            "app_resolve",
            json!({"appId":"C:\\Windows\\notepad.exe"}),
        )
        .await
        .unwrap_err();
        assert_eq!(invalid.code(), "INVALID_REQUEST");
        let first = call(&agent, "app_resolve", json!({"appId":" NOTEPAD.EXE "}))
            .await
            .unwrap();
        assert_eq!(first["normalizedAppId"], "notepad");
        if first["resolved"] == true {
            let second = call(&agent, "app_resolve", json!({"appId":"Notepad"}))
                .await
                .unwrap();
            assert_eq!(second["cacheHit"], first["executablePath"].is_string());
            assert_eq!(second["executablePath"], first["executablePath"]);
        }
        let guarded = call(
            &agent,
            "process_kill",
            json!({"processId":std::process::id()}),
        )
        .await
        .unwrap_err();
        assert_eq!(guarded.code(), "PROCESS_KILL_PROTECTED");
    }

    #[tokio::test]
    #[ignore = "requires packaged ChatGPT and the running portable Twinkle Tray on Windows"]
    async fn installed_codex_and_running_twinkle_tray_are_resolved() -> anyhow::Result<()> {
        let agent = Arc::new(Agent::new(Workspaces::new(vec![])?, true));
        let aumid = "OpenAI.Codex_2p2nqsd0c76g0!App";
        for name in ["Codex", "ChatGPT", aumid] {
            let output = call(&agent, "app_resolve", json!({"appId":name}))
                .await
                .map_err(|error| anyhow::anyhow!("{error:?}"))?;
            assert_eq!(output["applicationUserModelId"], aumid);
            assert_eq!(output["source"], "start-menu-package");
        }
        let opened = call(
            &agent,
            "app_open",
            json!({"appId":"Codex","timeoutMs":4000}),
        )
        .await
        .map_err(|error| anyhow::anyhow!("{error:?}"))?;
        assert_eq!(opened["applicationUserModelId"], aumid);
        assert_eq!(opened["launch"]["windowFound"], true, "{opened}");
        let running = call(&agent, "app_resolve", json!({"appId":"Twinkle Tray"}))
            .await
            .map_err(|error| anyhow::anyhow!("{error:?}"))?;
        assert_eq!(running["source"], "running-application");
        assert_eq!(running["canLaunch"], false);
        assert_eq!(
            call(
                &agent,
                "app_open",
                json!({"appId":"Twinkle Tray","focusIfRunning":false})
            )
            .await
            .unwrap_err()
            .code(),
            "APP_EXECUTABLE_NOT_ALLOWED"
        );
        let open = call(&agent, "app_open", json!({"appId":"Twinkle Tray"})).await;
        match open {
            Ok(result) => {
                assert_eq!(result["focusedExisting"], true);
                assert_eq!(result["launch"]["started"], false);
            }
            Err(error) => assert_eq!(error.code(), "APP_WINDOW_NOT_FOUND", "{error:?}"),
        }
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires the interactive Windows desktop and an installed ChatGPT package"]
    async fn desktop_clicks_start_and_opens_a_packaged_app() -> anyhow::Result<()> {
        use anyhow::{Context, ensure};
        use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;

        let agent = Arc::new(Agent::new(Workspaces::new(vec![])?, true));
        let foreground = || desktop::hex(unsafe { GetForegroundWindow() });
        let bounds_point = |item: &Value| -> anyhow::Result<(i64, i64)> {
            let bounds = &item["bounds"];
            let w = bounds["width"].as_i64().context("control width")?;
            let h = bounds["height"].as_i64().context("control height")?;
            ensure!(w > 0 && h > 0, "control is outside the visible area");
            Ok((
                bounds["x"].as_i64().context("control x")? + w / 2,
                bounds["y"].as_i64().context("control y")? + h / 2,
            ))
        };
        desktop::enable_physical_coordinates();
        let app = call(
            &agent,
            "app_resolve",
            json!({"appId":"ChatGPT","refresh":true}),
        )
        .await
        .map_err(|error| anyhow::anyhow!("{error:?}"))?;
        ensure!(
            app["source"] == "start-menu-package",
            "Packaged ChatGPT resolution: {app}"
        );
        let invalid = call(
            &agent,
            "app_open",
            json!({"appId":"ChatGPT","arguments":["unsupported"]}),
        )
        .await
        .unwrap_err();
        assert_eq!(invalid.code(), "INVALID_REQUEST");
        let existing = call(&agent, "window_list", json!({}))
            .await
            .map_err(|error| anyhow::anyhow!("{error:?}"))?;
        if let Some(shell) = existing["windows"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|entry| {
                entry["isForeground"] == true
                    && matches!(
                        entry["shellSurface"].as_str(),
                        Some("startMenu" | "startSearch")
                    )
            })
        {
            call(
                &agent,
                "ui_hotkey",
                json!({"windowHandle":shell["windowHandle"],
                "keys":"ESC","focusWindow":false}),
            )
            .await
            .map_err(|error| anyhow::anyhow!("{error:?}"))?;
            tokio::time::sleep(Duration::from_millis(400)).await;
        }
        let mut start_at = None;
        for _ in 0..12 {
            let listing = call(&agent, "window_list", json!({"maxWindows":1000}))
                .await
                .map_err(|error| anyhow::anyhow!("{error:?}"))?;
            let previous = foreground();
            for taskbar in listing["windows"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|entry| entry["shellSurface"] == "taskbar")
            {
                let found = call(&agent, "ui_find", json!({
                    "windowHandle":taskbar["windowHandle"],"automationId":"StartButton","maxDepth":16
                })).await.map_err(|error| anyhow::anyhow!("{error:?}"))?;
                if let Some(point) = found["matches"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .find_map(|button| bounds_point(button).ok())
                {
                    start_at = Some((taskbar.clone(), point, previous.clone()));
                    break;
                }
            }
            if start_at.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        let (taskbar, (x, y), previous) =
            start_at.context("visible Windows taskbar Start button")?;
        ensure!(
            taskbar["windowHandle"] != previous,
            "fixture requires a separate foreground window"
        );
        let mut click = json!({"expectedForegroundWindowHandle":previous,"x":x,"y":y});
        let rejected = call(&agent, "screen_click", click.clone())
            .await
            .unwrap_err();
        assert_eq!(rejected.code(), "SCREEN_HIT_TARGET_MISMATCH");
        click["expectedHitWindowHandle"] = taskbar["windowHandle"].clone();
        click["expectedProcessId"] = json!(0);
        assert_eq!(
            call(&agent, "screen_click", click.clone())
                .await
                .unwrap_err()
                .code(),
            "INVALID_REQUEST"
        );
        click["expectedProcessId"] = taskbar["processId"].clone();
        let opened = call(&agent, "screen_click", click.clone())
            .await
            .map_err(|error| anyhow::anyhow!("{error:?}"))?;
        assert_eq!(opened["guard"]["shellSurface"], "taskbar");
        eprintln!(
            "Taskbar click verified HWND {} and foreground {}",
            taskbar["windowHandle"], previous
        );

        let mut active_shell = None;
        for _ in 0..25 {
            let listing = call(&agent, "window_list", json!({}))
                .await
                .map_err(|error| anyhow::anyhow!("{error:?}"))?;
            if let Some(entry) = listing["windows"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|entry| {
                    entry["isForeground"] == true
                        && matches!(
                            entry["shellSurface"].as_str(),
                            Some("startMenu" | "startSearch")
                        )
                })
            {
                active_shell = Some(entry.clone());
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let start = active_shell.context("Start or Search HWND after taskbar click")?;
        assert_eq!(
            call(&agent, "screen_click", click)
                .await
                .unwrap_err()
                .code(),
            "SCREEN_FOREGROUND_MISMATCH"
        );
        eprintln!(
            "{} visible and foreground as {}",
            start["shellSurface"], start["windowHandle"]
        );

        let (search, query) = if start["shellSurface"] == "startSearch" {
            (start, "ChatGPT")
        } else {
            call(
                &agent,
                "ui_hotkey",
                json!({"windowHandle":start["windowHandle"],"keys":"C","focusWindow":false}),
            )
            .await
            .map_err(|error| anyhow::anyhow!("{error:?}"))?;
            let mut search = None;
            for _ in 0..25 {
                let listing = call(&agent, "window_list", json!({}))
                    .await
                    .map_err(|error| anyhow::anyhow!("{error:?}"))?;
                if let Some(entry) =
                    listing["windows"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .find(|entry| {
                            entry["shellSurface"] == "startSearch" && entry["isForeground"] == true
                        })
                {
                    search = Some(entry.clone());
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            (search.context("Start Search foreground HWND")?, "hatGPT")
        };
        call(
            &agent,
            "ui_type_text",
            json!({"windowHandle":search["windowHandle"],"text":query,"focusWindow":false}),
        )
        .await
        .map_err(|error| anyhow::anyhow!("{error:?}"))?;
        let mut clicked = false;
        for _ in 0..25 {
            let found = call(
                &agent,
                "ui_find",
                json!({"windowHandle":search["windowHandle"],
                "nameContains":"ChatGPT","maxDepth":14}),
            )
            .await
            .map_err(|error| anyhow::anyhow!("{error:?}"))?;
            if let Some((x, y)) = found["matches"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|item| matches!(item["controlType"].as_str(), Some("Button" | "ListItem")))
                .find_map(|item| bounds_point(item).ok())
            {
                let result = call(
                    &agent,
                    "screen_click",
                    json!({
                        "expectedForegroundWindowHandle":search["windowHandle"],
                        "expectedProcessId":search["processId"],"x":x,"y":y
                    }),
                )
                .await
                .map_err(|error| anyhow::anyhow!("{error:?}"))?;
                assert_eq!(result["clicked"], true);
                clicked = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
        ensure!(
            clicked,
            "ChatGPT did not appear as a clickable Start search result"
        );
        for _ in 0..25 {
            let listing = call(&agent, "window_list", json!({}))
                .await
                .map_err(|error| anyhow::anyhow!("{error:?}"))?;
            if listing["windows"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|entry| entry["processName"] == "ChatGPT" && entry["isForeground"] == true)
            {
                let reopened = call(&agent, "app_open", json!({"appId":app["applicationUserModelId"],"waitForWindow":true,"timeoutMs":5000})).await.map_err(|error| anyhow::anyhow!("{error:?}"))?;
                ensure!(
                    reopened["launch"]["windowFound"] == true,
                    "app_open did not verify its packaged window: {reopened}"
                );
                eprintln!(
                    "ChatGPT opened via the Start search result and app_open verified the packaged window"
                );
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
        anyhow::bail!("ChatGPT did not become the foreground app after clicking the result");
    }

    #[tokio::test]
    async fn project_verify_runs_node_steps_in_workspace_order() {
        if external::executable(Path::new("node.exe")).is_none() {
            return;
        }
        let root = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let path = root.path();
        std::fs::write(path.join("package.json"),json!({"name":"agentbridge-tool-fixture","version":"1.0.0",
            "scripts":{"build":"node -e \"console.log('native-project-fixture')\"","test":"node -e \"process.exit(2)\""}}).to_string()).unwrap();
        let input = json!({"path":path,"projectType":"node","steps":["build","test","lint"],"timeoutSeconds":15});
        assert_eq!(
            call(&workspace(path, false), "project_verify", input.clone())
                .await
                .unwrap_err()
                .code(),
            "WRITE_NOT_ALLOWED"
        );
        let result = call(&workspace(path, true), "project_verify", input)
            .await
            .unwrap();
        assert_eq!(result["detectedProjectType"], "node");
        assert_eq!(result["steps"][0]["success"], true, "{result}");
        assert!(
            result["steps"][0]["output"]
                .as_str()
                .unwrap()
                .contains("native-project-fixture")
        );
        assert_eq!(result["steps"][1]["exitCode"], 2);
        assert_eq!(result["steps"][2]["skipped"], true);
    }

    #[tokio::test]
    async fn dev_session_reads_workspace_config_and_collects_child_output() {
        let root = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let path = root.path();
        let agent = workspace(path, true);
        let config = call(
            &agent,
            "dev_session_run",
            json!({"action":"init","path":path}),
        )
        .await
        .unwrap();
        assert_eq!(config["data"]["created"], true);
        let existing = call(
            &agent,
            "dev_session_run",
            json!({"action":"init","path":path}),
        )
        .await
        .unwrap();
        assert_eq!(existing["data"]["reason"], "already_exists");
        let config = path.join(".agentbridge/dev-sessions.json");
        std::fs::write(
            config,
            json!({"profiles":{"default":{"commands":[
            {"name":"fixture","command":"Write-Output 'dev-session-fixture'"}]}}})
            .to_string(),
        )
        .unwrap();
        let start = match call(
            &agent,
            "dev_session_run",
            json!({"action":"start","path":path,"timeoutSeconds":30}),
        )
        .await
        {
            Ok(result) => result,
            Err(error)
                if matches!(
                    error.code(),
                    "ACCESS_DENIED" | "POWERSHELL_NOT_FOUND" | "POWERSHELL_NOT_AVAILABLE"
                ) =>
            {
                return;
            }
            Err(error) => panic!("{error:?}"),
        };
        let deadline = tokio::time::Instant::now() + Duration::from_secs(12);
        let status = loop {
            let status = call(
                &agent,
                "dev_session_run",
                json!({"action":"status","sessionId":start["sessionId"]}),
            )
            .await
            .unwrap();
            if status["state"] != "running" {
                break status;
            }
            assert!(tokio::time::Instant::now() < deadline, "{status}");
            tokio::time::sleep(Duration::from_millis(100)).await;
        };
        assert_eq!(status["state"], "completed", "{status}");
        let folder = Path::new(start["sessionDirectory"].as_str().unwrap());
        assert!(
            std::fs::read_to_string(folder.join("fixture.stdout.log"))
                .unwrap()
                .contains("dev-session-fixture")
        );
        assert!(folder.join("session.json").is_file());
    }

    #[tokio::test]
    async fn native_remove_commands_respect_hashes_and_never_remove_nonempty_directories() {
        let root = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let dir = root.path().join("folder");
        std::fs::create_dir(&dir).unwrap();
        let file = dir.join("note.txt");
        std::fs::write(&file, b"original").unwrap();
        let agent = workspace(root.path(), true);
        let error = call(
            &agent,
            "fs_delete",
            json!({"path":file,"expectedSha256":sha256(b"different")}),
        )
        .await
        .unwrap_err();
        assert_eq!(json!(error)["code"], "HASH_MISMATCH");
        let error = call(&agent, "fs_rmdir", json!({"path":dir}))
            .await
            .unwrap_err();
        assert_eq!(json!(error)["code"], "DIRECTORY_NOT_EMPTY");
        let removed = call(
            &agent,
            "fs_delete",
            json!({"path":file,"expectedSha256":sha256(b"original")}),
        )
        .await
        .unwrap();
        assert_eq!(removed["bytesDeleted"], 8);
        assert_eq!(
            call(&agent, "fs_rmdir", json!({"path":dir})).await.unwrap()["removed"],
            true
        );
        assert!(!dir.exists());
    }

    #[tokio::test]
    async fn native_transfers_preserve_bytes_and_enforce_source_and_tree_guards() {
        let root = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let path = root.path();
        std::fs::create_dir(path.join("source")).unwrap();
        std::fs::write(path.join("source/data.bin"), [0, 4, 0xff, 3]).unwrap();
        let agent = workspace(path, true);
        let result = call(
            &agent,
            "fs_copy",
            json!({"path":"source","destination":"limited","recursive":true,"maxTotalBytes":3}),
        )
        .await;
        assert_eq!(result.unwrap_err().code(), "FILE_TOO_LARGE");
        assert!(!path.join("limited").exists());
        let result = call(
            &agent,
            "fs_copy",
            json!({"path":"source","destination":"copied","recursive":true}),
        )
        .await
        .unwrap();
        assert_eq!(result["filesCopied"], 1);
        assert_eq!(result["bytesCopied"], 4);
        let result=call(&agent,"fs_move",json!({"path":"copied/data.bin","destination":"moved.bin","expectedSha256":sha256(&[0,4,0xff,3])})).await.unwrap();
        assert_eq!(result["movedAcrossVolume"], false);
        assert_eq!(
            std::fs::read(path.join("moved.bin")).unwrap(),
            [0, 4, 0xff, 3]
        );
        assert!(!path.join("copied/data.bin").exists());
        let result = call(
            &agent,
            "fs_move",
            json!({"path":"source","destination":"renamed"}),
        )
        .await
        .unwrap();
        assert_eq!(result["isDirectory"], true);
        assert!(path.join("renamed/data.bin").exists());
    }

    #[tokio::test]
    async fn context_search_applies_globs_and_reports_line_context_and_sha() {
        let root = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let path = root.path();
        std::fs::create_dir(path.join("ignore")).unwrap();
        let content = "before\nWanted 123\nafter\n";
        std::fs::write(path.join("sample.txt"), content).unwrap();
        std::fs::write(path.join("ignore/skip.txt"), content).unwrap();
        std::fs::write(path.join("skip.md"), content).unwrap();
        let agent = workspace(path, false);
        let result=call(&agent,"fs_search_context",json!({"path":path,"query":"wanted [0-9]+","useRegex":true,
            "includeGlobs":["**/*.txt"],"excludeGlobs":["ignore/**"],"contextBefore":1,"contextAfter":1})).await.unwrap();
        assert_eq!(result["matches"].as_array().unwrap().len(), 1);
        let item = &result["matches"][0];
        assert_eq!(item["relativePath"], "sample.txt");
        assert_eq!(item["matchedText"], "Wanted 123");
        assert_eq!(item["beforeLines"], json!(["before"]));
        assert_eq!(item["afterLines"], json!(["after"]));
        assert_eq!(item["sha256"], sha256(content.as_bytes()));
    }

    #[tokio::test]
    async fn powershell_direct_execution_and_session_cancel_use_the_workspace_policy() {
        let root = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let path = root.path();
        let script = json!({"workingDirectory":path,"script":"[Console]::WriteLine('kiểm tra')"});
        let readonly = call(&workspace(path, false), "powershell_exec", script.clone())
            .await
            .unwrap_err();
        assert_eq!(json!(readonly)["code"], "WRITE_NOT_ALLOWED");
        let agent = workspace(path, true);
        let completed = match call(&agent, "powershell_exec", script).await {
            Ok(value) => value,
            Err(error)
                if matches!(
                    json!(error)["code"].as_str(),
                    Some("ACCESS_DENIED" | "POWERSHELL_NOT_AVAILABLE")
                ) =>
            {
                eprintln!(
                    "PowerShell runtime fixture requires a non-elevated Windows process with PowerShell 7"
                );
                return;
            }
            Err(error) => panic!("{error:?}"),
        };
        assert_eq!(completed["success"], true, "{completed}");
        assert_eq!(completed["stdout"].as_str().unwrap().trim(), "kiểm tra");
        let started = call(
            &agent,
            "powershell_start",
            json!({"workingDirectory":path,
            "script":"[Console]::WriteLine('ready'); Start-Sleep -Seconds 45"}),
        )
        .await
        .unwrap();
        let args = json!({"sessionId":started["sessionId"]});
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let state = call(&agent, "powershell_status", args.clone())
                .await
                .unwrap();
            if state["stdout"].as_str().unwrap().contains("ready") {
                break;
            }
            assert!(tokio::time::Instant::now() < deadline, "{state}");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let cancelled = call(&agent, "powershell_cancel", args).await.unwrap();
        assert_eq!(cancelled["state"], "cancelled");
    }
}
