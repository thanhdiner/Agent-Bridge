use std::{
    fs::File,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::Command,
    time::timeout,
};

use crate::{
    external::{executable, managed_command},
    files::{self, CheckedPath, Workspaces},
    tools::{ToolError, ToolResult, parse, sha256, within},
};

const MAX_NAMES: usize = 2 * 1024 * 1024;
const MAX_TEXT: i32 = 4 * 1024 * 1024;
const METADATA: &str = "%H%x00%h%x00%P%x00%an%x00%ae%x00%aI%x00%s%x00%b";
const DIFF_FLAGS: [&str; 7] = [
    "--no-color",
    "--no-ext-diff",
    "--no-textconv",
    "--no-renames",
    "--ignore-submodules=all",
    "--src-prefix=a/",
    "--dst-prefix=b/",
];

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Args {
    path: PathBuf,
    include_untracked: Option<bool>,
    max_entries: Option<i32>,
    staged: Option<bool>,
    max_bytes: Option<i32>,
    context_lines: Option<i32>,
    path_specs: Option<Vec<String>>,
    path_spec: Option<String>,
    revision: Option<String>,
    include_patch: Option<bool>,
    include_stats: Option<bool>,
    max_count: Option<i32>,
    skip: Option<i32>,
    author: Option<String>,
    since: Option<String>,
    until: Option<String>,
    expected_sha256: Option<String>,
    action: Option<String>,
    note: Option<String>,
    test_summary: Option<String>,
    debounce_seconds: Option<i32>,
    list_count: Option<i32>,
    remote: Option<String>,
    branch: Option<String>,
    set_upstream: Option<bool>,
    timeout_seconds: Option<i32>,
    max_output_bytes: Option<i32>,
}

pub async fn execute(workspaces: &Workspaces, command: &str, args: Value) -> ToolResult {
    let args: Args = parse(args)?;
    let seconds = if command == "GitPushCommand" {
        within(
            args.timeout_seconds.unwrap_or(120),
            10,
            900,
            "timeoutSeconds",
        )? as u64
    } else {
        40
    };
    timeout(Duration::from_secs(seconds), async {
        let repo = Repo::open(workspaces, &args.path).await?;
        match command {
            "GitStatusCommand" => repo.status(&args).await,
            "GitDiffCommand" => repo.diff(&args).await,
            "GitLogCommand" => repo.log(&args).await,
            "GitShowCommand" => repo.show(&args).await,
            "GitRestoreFileCommand" => repo.restore_file(&args).await,
            "GitRefreshIndexCommand" => repo.refresh_index(&args).await,
            "GitPushCommand" => repo.push(&args).await,
            "RepoTaskCheckpointCommand" => repo.checkpoint(&args).await,
            _ => unreachable!("registered Git command"),
        }
    })
    .await
    .map_err(|_| ToolError::new("COMMAND_TIMEOUT", "Git command timed out"))?
}

struct Repo<'a> {
    executable: PathBuf,
    root: PathBuf,
    git_dir: PathBuf,
    workspaces: &'a Workspaces,
    _directory: File,
    _git_directory: File,
    _request_path: CheckedPath<'a>,
}

impl<'a> Repo<'a> {
    async fn open(workspaces: &'a Workspaces, path: &Path) -> ToolResult<Self> {
        let request = workspaces.check(path, false)?;
        let _request_directory = files::pin_directory(&request.path).map_err(ToolError::io)?;
        let (root, git_dir) = request
            .path
            .ancestors()
            .take_while(|path| path.starts_with(&request.workspace.path))
            .find_map(|path| {
                let git = path.join(".git");
                git.symlink_metadata()
                    .is_ok()
                    .then(|| (path.to_owned(), git))
            })
            .ok_or_else(|| {
                ToolError::new(
                    "GIT_REPOSITORY_NOT_FOUND",
                    "No Git repository inside the workspace",
                )
            })?;
        let directory = files::pin_directory(&root).map_err(ToolError::io)?;
        let git_directory = files::pin_directory(&git_dir)
            .map_err(|_| git_failed("Expected a repository with a local .git directory"))?;
        for name in [
            "commondir",
            "config.worktree",
            "objects/info/alternates",
            "objects/info/http-alternates",
        ] {
            match git_dir.join(name).symlink_metadata() {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                _ => return Err(git_failed("Git metadata redirects are not supported")),
            }
        }
        for name in [
            "objects",
            "objects/info",
            "objects/pack",
            "refs",
            "config",
            "HEAD",
            "packed-refs",
            "index",
        ] {
            files::metadata(&git_dir.join(name))?;
        }
        let executable = executable(Path::new("git.exe"))
            .or_else(|| crate::external::installed_dependency("git"))
            .ok_or_else(|| {
                ToolError::new("GIT_NOT_AVAILABLE", "Git is not installed on this device")
            })?;
        let repo = Self {
            executable,
            root,
            git_dir,
            workspaces,
            _directory: directory,
            _git_directory: git_directory,
            _request_path: request,
        };
        let config = repo
            .run(
                ["config", "--local", "--no-includes", "--null", "--list"],
                65_536,
            )
            .await?
            .untruncated()?;
        for field in config.split('\0') {
            let key = field
                .split('\n')
                .next()
                .unwrap_or_default()
                .to_ascii_lowercase();
            if key.starts_with("include.")
                || key.starts_with("includeif.")
                || key == "core.worktree"
                || key == "extensions.worktreeconfig"
                || (key.starts_with("filter.")
                    && (key.ends_with(".clean") || key.ends_with(".process")))
            {
                return Err(git_failed(
                    "Git configuration redirects or executable content filters are not supported",
                ));
            }
        }
        Ok(repo)
    }

    async fn run(
        &self,
        args: impl IntoIterator<Item = impl AsRef<std::ffi::OsStr>>,
        cap: usize,
    ) -> ToolResult<Output> {
        let (success, bytes, truncated) = self.run_bytes(args, cap).await?;
        let mut text = String::from_utf8_lossy(&bytes).into_owned();
        let trimmed = truncate_utf8(&mut text, cap);
        Ok(Output {
            success,
            text,
            truncated: truncated || trimmed,
        })
    }

    async fn run_bytes(
        &self,
        args: impl IntoIterator<Item = impl AsRef<std::ffi::OsStr>>,
        cap: usize,
    ) -> ToolResult<(bool, Vec<u8>, bool)> {
        let mut command = self.base_command();
        command
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut child = managed_command(command)
            .spawn()
            .map_err(|_| git_failed("Git could not be started"))?;
        let stdout = child.stdout().take().expect("piped Git output");
        let (result, output) = tokio::join!(child.wait(), capture(stdout, cap));
        let result = result.map_err(ToolError::io)?;
        let (bytes, truncated) = output.map_err(ToolError::io)?;
        Ok((result.success(), bytes, truncated))
    }

    fn base_command(&self) -> Command {
        let mut command = Command::new(&self.executable);
        command.current_dir(&self.root).env_clear();
        for key in ["SystemRoot", "SystemDrive", "WINDIR", "TEMP", "TMP"] {
            if let Some(value) = std::env::var_os(key) {
                command.env(key, value);
            }
        }
        command
            .env("LC_ALL", "C")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "NUL")
            .env("GIT_OPTIONAL_LOCKS", "0")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_NO_LAZY_FETCH", "1")
            .env("GIT_NO_REPLACE_OBJECTS", "1")
            .env("GIT_ATTR_NOSYSTEM", "1")
            .env("GIT_ALLOW_PROTOCOL", "")
            .args([
                "--no-pager",
                "--literal-pathspecs",
                "-c",
                "core.fsmonitor=false",
                "-c",
                "core.hooksPath=NUL",
                "-c",
                "core.attributesFile=NUL",
                "-c",
                "core.excludesFile=NUL",
                "-c",
                "core.untrackedCache=false",
                "-c",
                "core.quotePath=true",
                "-c",
                "log.showSignature=false",
                "-c",
                "log.mailmap=false",
            ])
            .arg("--git-dir")
            .arg(&self.git_dir)
            .arg("--work-tree")
            .arg(&self.root);
        command
    }

    async fn push(&self, args: &Args) -> ToolResult {
        let _writable = self.workspaces.check(&self.root, true)?;
        let cap = within(
            args.max_output_bytes.unwrap_or(65_536),
            1,
            262_144,
            "maxOutputBytes",
        )? as usize;
        let explicit_remote = args
            .remote
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty());
        let explicit_branch = args
            .branch
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty());
        if explicit_branch.is_some() && explicit_remote.is_none() {
            return Err(ToolError::invalid(
                "remote is required when branch is provided",
            ));
        }
        let current = self
            .optional(&["symbolic-ref", "--quiet", "--short", "HEAD"])
            .await;
        let branch = explicit_branch
            .or(current.as_deref())
            .ok_or_else(|| ToolError::invalid("A local branch is required"))?;
        safe_ref(branch)?;
        let remote = match explicit_remote {
            Some(name) => name.to_owned(),
            None => self
                .optional(&[
                    "config",
                    "--local",
                    "--get",
                    &format!("branch.{branch}.remote"),
                ])
                .await
                .ok_or_else(|| {
                    ToolError::invalid("Configure an upstream remote or specify its name")
                })?,
        };
        safe_ref(&remote)?;
        let source = format!("refs/heads/{branch}");
        if self
            .optional(&["show-ref", "--verify", "--hash", &source])
            .await
            .is_none()
        {
            return Err(ToolError::new(
                "BRANCH_NOT_FOUND",
                "The requested local branch does not exist",
            ));
        }
        let merge = if explicit_remote.is_none() {
            self.optional(&[
                "config",
                "--local",
                "--get",
                &format!("branch.{branch}.merge"),
            ])
            .await
            .ok_or_else(|| ToolError::invalid("The current branch has no upstream branch"))?
        } else {
            source.clone()
        };
        let dest = merge
            .strip_prefix("refs/heads/")
            .ok_or_else(|| ToolError::invalid("Upstream must be a branch"))?;
        safe_ref(dest)?;
        let names = self.run(["remote"], 65_536).await?.untruncated()?;
        if !names.lines().any(|name| name == remote) {
            return Err(ToolError::invalid(
                "remote must be a configured remote name",
            ));
        }
        let config = self
            .run(
                [
                    "config",
                    "--local",
                    "--no-includes",
                    "--null",
                    "--name-only",
                    "--list",
                ],
                65_536,
            )
            .await?
            .untruncated()?;
        if config.split_terminator('\0').any(|key| {
            let key = key.to_ascii_lowercase();
            key.starts_with("credential.")
                || key.starts_with("http.")
                || key.starts_with("url.")
                || key.starts_with("include")
                || key == "core.sshcommand"
                || key == "core.gitproxy"
                || key == "core.askpass"
                || key == "push.gpgsign"
                || key == "gpg.program"
                || key.starts_with("gpg.")
                || (key.starts_with("remote.")
                    && [".receivepack", ".uploadpack", ".vcs", ".mirror", ".proxy"]
                        .iter()
                        .any(|ending| key.ends_with(ending)))
        }) {
            return Err(git_failed(
                "The repository contains a transport or credential override unsupported by Git push",
            ));
        }
        let urls = self
            .run(["remote", "get-url", "--push", "--all", &remote], 65_536)
            .await?
            .untruncated()?;
        let mut urls = urls.lines().filter(|value| !value.is_empty());
        let url = urls
            .next()
            .filter(|_| urls.next().is_none())
            .ok_or_else(|| ToolError::invalid("The remote must have exactly one push URL"))?;
        if !url::Url::parse(url).is_ok_and(|parsed| {
            parsed.scheme() == "https"
                && parsed.host().is_some()
                && parsed.username().is_empty()
                && parsed.password().is_none()
                && parsed.query().is_none()
                && parsed.fragment().is_none()
        }) {
            return Err(ToolError::invalid(
                "Use a configured HTTPS remote without embedded credentials",
            ));
        }
        let mut command = self.base_command();
        command
            .env("GIT_ALLOW_PROTOCOL", "https")
            .env("GCM_INTERACTIVE", "never")
            .env("GIT_CONFIG_SYSTEM", "NUL")
            .env("GIT_ASKPASS", "")
            .args([
                "-c",
                "http.followRedirects=false",
                "-c",
                "http.sslVerify=true",
                "-c",
                "credential.helper=",
                "-c",
                "push.followTags=false",
                "-c",
                "push.gpgSign=false",
                "-c",
                "submodule.recurse=false",
            ]);
        for key in [
            "USERPROFILE",
            "HOMEDRIVE",
            "HOMEPATH",
            "LOCALAPPDATA",
            "APPDATA",
            "ProgramFiles",
            "PATH",
        ] {
            if let Some(value) = std::env::var_os(key) {
                command.env(key, value);
            }
        }
        command.args(["-c", "credential.helper=manager"]);
        let upstream = args.set_upstream.unwrap_or(false);
        command.args([
            "push",
            "--porcelain",
            "--no-verify",
            "--no-signed",
            "--recurse-submodules=no",
        ]);
        if upstream {
            command.arg("--set-upstream");
        }
        command
            .arg("--")
            .arg(&remote)
            .arg(format!("{source}:{merge}"))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = managed_command(command)
            .spawn()
            .map_err(|_| git_failed("Git could not start the push"))?;
        let stdout = child.stdout().take().expect("piped Git stdout");
        let stderr = child.stderr().take().expect("piped Git stderr");
        let (status, out, err) =
            tokio::join!(child.wait(), capture(stdout, cap), capture(stderr, cap));
        let status = status.map_err(ToolError::io)?;
        let (out, out_cut) = out.map_err(ToolError::io)?;
        let (err, err_cut) = err.map_err(ToolError::io)?;
        let mut stdout = String::from_utf8_lossy(&out).into_owned();
        let mut stderr = String::from_utf8_lossy(&err).into_owned();
        let out_cut = truncate_utf8(&mut stdout, cap) || out_cut;
        let err_cut = truncate_utf8(&mut stderr, cap - stdout.len()) || err_cut;
        if !status.success() {
            return Err(git_failed(&format!(
                "Git push failed: {}",
                stderr
                    .lines()
                    .last()
                    .unwrap_or("check the remote authorization")
                    .chars()
                    .take(500)
                    .collect::<String>()
            )));
        }
        Ok(
            json!({"repositoryRoot":self.root,"branch":branch,"remote":remote,"setUpstream":upstream,
            "exitCode":status.code(),"stdout":stdout,"stderr":stderr,"timedOut":false,
            "stdoutTruncated":out_cut,"stderrTruncated":err_cut}),
        )
    }

    fn write_target<'b>(&self, args: &'b Args) -> ToolResult<(&'b str, CheckedPath<'_>)> {
        let path = args
            .path_spec
            .as_deref()
            .filter(|path| {
                !path.trim().is_empty()
                    && path.len() <= 4096
                    && !path.contains(['*', '?', '[', ']', '\\', ':'])
                    && !path.chars().any(char::is_control)
                    && Path::new(path)
                        .components()
                        .all(|part| matches!(part, std::path::Component::Normal(_)))
            })
            .ok_or_else(|| {
                ToolError::invalid("pathSpec must select one literal repository-relative file")
            })?;
        let checked = self.workspaces.check(&self.root.join(path), true)?;
        if files::metadata(&checked.path)?.is_some_and(|meta| !meta.is_file()) {
            return Err(ToolError::new("ACCESS_DENIED", "Expected a regular file"));
        }
        Ok((path, checked))
    }

    async fn no_file_filter(&self, path: &str) -> ToolResult<()> {
        let attrs = self
            .run(["check-attr", "-z", "filter", "--", path], 65_536)
            .await?
            .untruncated()?;
        if attrs.split_terminator('\0').last() != Some("unspecified") {
            return Err(ToolError::new(
                "ACCESS_DENIED",
                "Files with Git content filters are not supported",
            ));
        }
        Ok(())
    }

    async fn restore_file(&self, args: &Args) -> ToolResult {
        let (path, checked) = self.write_target(args)?;
        let row = self
            .run(["ls-tree", "-z", "HEAD", "--", path], 65_536)
            .await?
            .untruncated()?;
        let object = tree_entry(&row, path, false)?;
        self.no_file_filter(path).await?;
        let (ok, blob, truncated) = self
            .run_bytes(["cat-file", "blob", object], files::MAX_WRITE)
            .await?;
        if truncated {
            return Err(ToolError::new(
                "FILE_TOO_LARGE",
                "The version in HEAD exceeds the workspace write limit",
            ));
        }
        if !ok {
            return Err(git_failed("Git could not read the tracked file at HEAD"));
        }
        let previous = files::metadata(&checked.path)?
            .map(|_| files::read_file(&checked.path).map(|bytes| sha256(&bytes)))
            .transpose()?;
        if let Some(expected) = args.expected_sha256.as_deref() {
            let before = previous.as_deref().ok_or_else(|| {
                ToolError::new("FILE_NOT_FOUND", "The guarded file does not exist")
            })?;
            files::ensure_hash(before, expected)?;
        }
        let hash = sha256(&blob);
        let changed = previous.as_deref() != Some(&hash);
        if changed {
            files::save_bytes(&checked.path, &blob, previous.as_deref())?;
        }
        Ok(
            json!({"repositoryRoot":self.root,"path":checked.path,"source":"HEAD","previousSha256":previous,
            "sha256":hash,"size":blob.len(),"changed":changed}),
        )
    }

    async fn refresh_index(&self, args: &Args) -> ToolResult {
        let (path, checked) = self.write_target(args)?;
        self.workspaces.check(&self.root, true)?;
        // Holding a read-only control handle prevents file replacement during Git's checks.
        let file = files::open_regular_read(&checked.path)?;
        let output = self
            .run(["ls-files", "--stage", "-z", "--", path], 65_536)
            .await?
            .untruncated()?;
        let index = tree_entry(&output, path, true)?;
        self.no_file_filter(path).await?;
        let working = self
            .run(["hash-object", "--", path], 65_536)
            .await?
            .untruncated()?;
        if working.trim() != index {
            return Err(ToolError::new(
                "FILE_CONFLICT",
                "Working tree content differs from the Git index",
            ));
        }
        // --refresh updates stat information only and never stages the worktree file.
        let update = self
            .run(["update-index", "--refresh", "--", path], 65_536)
            .await?;
        let final_index = self
            .run(["ls-files", "--stage", "-z", "--", path], 65_536)
            .await?
            .untruncated()?;
        if tree_entry(&final_index, path, true)? != index {
            return Err(ToolError::new(
                "FILE_CONFLICT",
                "The index changed during refresh",
            ));
        }
        let diff = self
            .run(["diff-files", "--quiet", "--", path], 65_536)
            .await?;
        drop(file);
        Ok(
            json!({"repositoryRoot":self.root,"path":checked.path,"indexObjectId":index,
            "workingTreeObjectId":working.trim(),"rewrittenFromIndex":false,
            "cleanAfterRefresh":update.success && diff.success}),
        )
    }

    async fn checkpoint(&self, args: &Args) -> ToolResult {
        let action = args
            .action
            .as_deref()
            .unwrap_or("save")
            .trim()
            .to_ascii_lowercase();
        if !matches!(action.as_str(), "save" | "latest" | "list" | "clear") {
            return Err(ToolError::invalid(
                "action must be save, latest, list, or clear",
            ));
        }
        let note = checkpoint_text(args.note.as_deref(), 2000, "note")?;
        let tests = checkpoint_text(args.test_summary.as_deref(), 4000, "testSummary")?;
        let debounce = within(
            args.debounce_seconds.unwrap_or(10),
            0,
            300,
            "debounceSeconds",
        )?;
        let keep = within(args.max_entries.unwrap_or(200), 10, 1000, "maxEntries")? as usize;
        let count = within(args.list_count.unwrap_or(20), 1, 200, "listCount")? as usize;
        let folder = self.root.join(".agentbridge");
        let path = folder.join("checkpoints.jsonl");
        let writing = matches!(action.as_str(), "save" | "clear");
        let checked = self.workspaces.check(&path, writing)?;
        let prior = files::metadata(&checked.path)?
            .map(|_| files::read_file(&checked.path))
            .transpose()?;
        let mut history = Vec::new();
        if let Some(bytes) = &prior {
            history.extend(
                files::utf8(bytes)?
                    .lines()
                    .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                    .filter(|entry| entry.is_object()),
            );
        }
        let data = match action.as_str() {
            "latest" => json!({"path":path,"checkpoint":history.last()}),
            "list" => {
                let entries = &history[history.len().saturating_sub(count)..];
                json!({"path":path,"count":entries.len(),"checkpoints":entries})
            }
            "clear" => {
                if let Some(prior) = prior {
                    self.workspaces.execute(
                        "DeleteCommand",
                        json!({"path":path,"expectedSha256":sha256(&prior),"missingOk":true}),
                    )?;
                }
                json!({"cleared":true,"path":path})
            }
            _ => {
                let status_args: Args = parse(json!({"path":self.root,"maxEntries":505}))?;
                let status = self.status(&status_args).await?;
                let mut files: Vec<_> = status["entries"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|entry| {
                        entry["path"].as_str().is_some_and(|path| {
                            path != ".agentbridge/checkpoints.jsonl"
                                && !path.starts_with(".agentbridge/sessions/")
                                && !path.starts_with(".agentbridge/visual-regression/")
                        })
                    })
                    .map(|entry| json!({"path":entry["path"],"status":entry["status"]}))
                    .collect();
                let truncated = status["truncated"] == true || files.len() > 500;
                files.truncate(500);
                let canonical = json!({"branch":status["branch"],"head":status["headCommit"],"note":note,
                    "testSummary":tests,"filesTruncated":truncated,"files":files});
                let hash = sha256(canonical.to_string().as_bytes());
                let now = DateTime::<Utc>::from(std::time::SystemTime::now());
                if let Some(last) = history.last().filter(|last| {
                    last["contentHash"] == hash
                        && last["createdAt"]
                            .as_str()
                            .and_then(|time| DateTime::parse_from_rfc3339(time).ok())
                            .is_some_and(|time| {
                                let elapsed = (now - time.with_timezone(&Utc)).num_seconds();
                                elapsed >= 0 && elapsed < i64::from(debounce)
                            })
                }) {
                    return Ok(
                        json!({"data":{"path":path,"saved":false,"reason":"debounced_duplicate","checkpoint":last}}),
                    );
                }
                let mut checkpoint = canonical;
                checkpoint["id"] = json!(uuid::Uuid::new_v4().simple().to_string());
                checkpoint["createdAt"] = json!(now.to_rfc3339());
                checkpoint["root"] = json!(self.root);
                checkpoint["changedFileCount"] = json!(files.len());
                checkpoint["contentHash"] = json!(hash);
                let mut contents = checkpoint.to_string();
                contents.push('\n');
                if contents.len() > files::MAX_WRITE {
                    return Err(ToolError::new(
                        "FILE_TOO_LARGE",
                        "Checkpoint exceeds the workspace write limit",
                    ));
                }
                let mut retained = 1;
                let mut prefix = Vec::new();
                let mut total = contents.len();
                for entry in history.iter().rev().take(keep - 1) {
                    let line = entry.to_string();
                    if total + line.len() + 1 > files::MAX_WRITE {
                        break;
                    }
                    total += line.len() + 1;
                    prefix.push(line);
                    retained += 1;
                }
                let mut serialized = String::with_capacity(total);
                for line in prefix.iter().rev() {
                    serialized.push_str(line);
                    serialized.push('\n');
                }
                serialized.push_str(&contents);
                self.workspaces.execute(
                    "CreateDirectoryCommand",
                    json!({"path":folder,"recursive":false}),
                )?;
                let checked = self.workspaces.check(&path, true)?;
                let expected = prior.as_deref().map(sha256);
                files::save_bytes(&checked.path, serialized.as_bytes(), expected.as_deref())?;
                json!({"path":path,"saved":true,"retained":retained,"checkpoint":checkpoint})
            }
        };
        Ok(json!({"data":data}))
    }

    async fn optional(&self, args: &[&str]) -> Option<String> {
        let out = self.run(args, 65_536).await.ok()?.untruncated().ok()?;
        let out = out.trim_end();
        (!out.is_empty()).then(|| out.to_owned())
    }

    fn allowed(&self, path: &str) -> bool {
        let path = Path::new(path);
        !path.as_os_str().is_empty()
            && path.is_relative()
            && self.workspaces.check(&self.root.join(path), false).is_ok()
    }

    fn filters<'b>(&self, args: &'b Args) -> ToolResult<&'b [String]> {
        let filters = args.path_specs.as_deref().unwrap_or_default();
        if filters.len() > 100
            || filters.iter().map(String::len).sum::<usize>() > 16_384
            || filters
                .iter()
                .any(|path| path.len() > 512 || !self.allowed(path))
        {
            return Err(ToolError::invalid(
                "pathSpecs must contain up to 100 authorized literal repository-relative paths",
            ));
        }
        Ok(filters)
    }

    async fn status(&self, args: &Args) -> ToolResult {
        let limit = within(args.max_entries.unwrap_or(1000), 1, 5000, "maxEntries")? as usize;
        let include_untracked = args.include_untracked.unwrap_or(true);
        let out = self
            .run(
                [
                    "status",
                    "--porcelain=v1",
                    "-z",
                    "--ignore-submodules=all",
                    if include_untracked {
                        "--untracked-files=all"
                    } else {
                        "--untracked-files=no"
                    },
                ],
                8 * 1024 * 1024,
            )
            .await?
            .untruncated()?;
        let mut fields = out.split_terminator('\0');
        let mut entries = Vec::new();
        let mut omitted = 0;
        let mut total = 0;
        let mut visible = 0;
        while let Some(field) = fields.next() {
            let Some((status, path)) = field.get(..2).zip(field.get(3..)) else {
                return Err(git_failed("Git returned malformed status"));
            };
            let original = if status.contains(['R', 'C']) {
                fields.next()
            } else {
                None
            };
            total += 1;
            if !self.allowed(path) || original.is_some_and(|path| !self.allowed(path)) {
                omitted += 1;
                continue;
            }
            visible += 1;
            if entries.len() < limit {
                entries.push(json!({"path":path, "originalPath":original,
                    "status":status,"indexStatus":&status[..1],"workTreeStatus":&status[1..],
                    "isUntracked":status=="??","isConflict":matches!(status,"DD"|"AU"|"UD"|"UA"|"DU"|"AA"|"UU")}));
            }
        }
        let (branch, head, upstream) = tokio::join!(
            self.optional(&["symbolic-ref", "--quiet", "--short", "HEAD"]),
            self.optional(&["rev-parse", "--verify", "--short=12", "HEAD"]),
            self.optional(&[
                "rev-parse",
                "--abbrev-ref",
                "--symbolic-full-name",
                "@{upstream}"
            ]),
        );
        let counts = if upstream.is_some() {
            self.optional(&["rev-list", "--left-right", "--count", "HEAD...@{upstream}"])
                .await
        } else {
            None
        };
        let mut counts = counts
            .iter()
            .flat_map(|value| value.split_ascii_whitespace())
            .map(|value| value.parse::<u32>().unwrap_or_default());
        Ok(
            json!({"repositoryRoot":self.root,"branch":branch,"headCommit":head,
            "detachedHead":branch.is_none() && head.is_some(),"upstream":upstream,
            "ahead":counts.next().unwrap_or(0),"behind":counts.next().unwrap_or(0),
            "includeUntracked":include_untracked,"isClean":total==0,"entries":entries,
            "omittedEntries":omitted,"truncated":visible>limit}),
        )
    }

    async fn names(
        &self,
        command: &[String],
        filters: &[String],
    ) -> ToolResult<(Vec<String>, usize)> {
        let out = self
            .run(
                command
                    .iter()
                    .map(String::as_str)
                    .chain(["--"])
                    .chain(filters.iter().map(String::as_str)),
                MAX_NAMES,
            )
            .await?
            .untruncated()?;
        let (names, omitted): (Vec<_>, Vec<_>) = out
            .split_terminator('\0')
            .partition(|path| self.allowed(path));
        Ok((
            names.into_iter().map(str::to_owned).collect(),
            omitted.len(),
        ))
    }

    async fn patch(
        &self,
        command: &[String],
        names: &[String],
        cap: usize,
    ) -> ToolResult<(String, bool)> {
        let mut text = String::new();
        let mut truncated = false;
        let mut start = 0;
        while start < names.len() {
            let mut end = start;
            let mut length = 0;
            while end < names.len() {
                length += names[end].encode_utf16().count() + 3;
                if end > start && length > 12_000 {
                    break;
                }
                end += 1;
            }
            let out = self
                .run(
                    command
                        .iter()
                        .map(String::as_str)
                        .chain(["--"])
                        .chain(names[start..end].iter().map(String::as_str)),
                    cap - text.len(),
                )
                .await?;
            if !out.success {
                return Err(git_failed("Git could not produce the patch"));
            }
            text.push_str(&out.text);
            if out.truncated {
                truncated = true;
                break;
            }
            start = end;
        }
        Ok((text, truncated))
    }

    async fn diff(&self, args: &Args) -> ToolResult {
        let filters = self.filters(args)?;
        let cap = within(args.max_bytes.unwrap_or(1_048_576), 1, MAX_TEXT, "maxBytes")? as usize;
        let lines = within(args.context_lines.unwrap_or(3), 0, 20, "contextLines")?;
        let staged = args.staged.unwrap_or(false);
        let include_untracked = args.include_untracked.unwrap_or(true) && !staged;
        let mut base = git_args(["diff"]);
        if staged {
            base.push("--cached".into());
        }
        let mut discovery = base.clone();
        discovery.extend(git_args([
            "--name-only",
            "-z",
            "--no-renames",
            "--ignore-submodules=all",
        ]));
        let (names, mut omitted) = self.names(&discovery, filters).await?;
        base.extend(git_args(DIFF_FLAGS));
        base.push(format!("--unified={lines}"));
        let (mut diff, mut truncated) = self.patch(&base, &names, cap).await?;
        let mut untracked = Vec::new();
        if include_untracked {
            let (names, hidden) = self
                .names(
                    &git_args(["ls-files", "--others", "--exclude-standard", "-z"]),
                    filters,
                )
                .await?;
            omitted += hidden;
            for name in names {
                let path = self.workspaces.check(&self.root.join(&name), false)?;
                let size = files::metadata(&path.path)?.map_or(0, |m| m.len());
                let mut info = json!({"path":name,"size":size,"included":false,"truncated":false});
                if diff.len() >= cap || truncated {
                    info["reason"] = json!("Output limit reached");
                    truncated = true;
                } else if let Ok(bytes) = files::read_file(&path.path) {
                    if let Ok(content) = files::utf8(&bytes) {
                        let display = name.replace(['\r', '\n'], "");
                        let lines: Vec<_> = content.split_terminator('\n').collect();
                        let mut patch = format!(
                            "diff --git a/{display} b/{display}\nnew file mode 100644\n--- /dev/null\n+++ b/{display}\n"
                        );
                        if !lines.is_empty() {
                            patch.push_str(&format!("@@ -0,0 +1,{} @@\n", lines.len()));
                            for line in lines {
                                patch.push('+');
                                patch.push_str(line);
                                patch.push('\n');
                            }
                            if !content.ends_with('\n') {
                                patch.push_str("\\ No newline at end of file\n");
                            }
                        }
                        truncated |= truncate_utf8(&mut patch, cap - diff.len());
                        diff.push_str(&patch);
                        info["included"] = json!(true);
                        info["truncated"] = json!(truncated);
                    } else {
                        info["reason"] = json!("Not supported UTF-8 text");
                    }
                } else {
                    info["reason"] = json!("File could not be read within workspace limits");
                }
                untracked.push(info);
                if untracked.len() >= 5000 {
                    truncated = true;
                    break;
                }
            }
        }
        Ok(
            json!({"repositoryRoot":self.root,"staged":staged,"includeUntracked":include_untracked,
            "diff":diff,"bytesReturned":diff.len(),"truncated":truncated,"omittedFiles":omitted,"untrackedFiles":untracked}),
        )
    }

    async fn log(&self, args: &Args) -> ToolResult {
        let limit = within(args.max_count.unwrap_or(20), 1, 100, "maxCount")? as usize;
        let skip = within(args.skip.unwrap_or(0), 0, 1_000_000, "skip")?;
        let mut command = git_args([
            "log",
            "-z",
            "--no-show-signature",
            "--no-notes",
            "--no-decorate",
        ]);
        command.extend([
            format!("--max-count={}", limit + 1),
            format!("--skip={skip}"),
            format!("--format={METADATA}"),
        ]);
        if let Some(filter) = &args.author {
            if filter.len() > 256 || filter.chars().any(char::is_control) {
                return Err(ToolError::invalid("Invalid author filter"));
            }
            command.push(format!("--author={filter}"));
        }
        for (flag, filter) in [("since", &args.since), ("until", &args.until)] {
            if let Some(filter) = filter {
                if chrono::NaiveDate::parse_from_str(filter, "%Y-%m-%d").is_err()
                    && chrono::DateTime::parse_from_rfc3339(filter).is_err()
                {
                    return Err(ToolError::invalid(format!("{flag} must be an ISO date")));
                }
                command.push(format!("--{flag}={filter}"));
            }
        }
        command.push("--".into());
        if let Some(path) = &args.path_spec {
            if path.len() > 512 || !self.allowed(path) {
                return Err(ToolError::invalid(
                    "pathSpec must be an authorized literal repository-relative path",
                ));
            }
            command.push(path.clone());
        }
        let out = self.run(&command, MAX_TEXT as usize).await?;
        if !out.success {
            return Err(git_failed("Git could not read the history"));
        }
        let fields: Vec<_> = out.text.split_terminator('\0').collect();
        let mut commits = Vec::new();
        for fields in fields.chunks_exact(8).take(limit) {
            let mut commit = commit(fields)?;
            if args.include_stats.unwrap_or(false) {
                let mut stat = git_args([
                    "show",
                    "--format=",
                    "--shortstat",
                    "--diff-merges=first-parent",
                ]);
                stat.extend(git_args(DIFF_FLAGS));
                stat.extend([fields[0].to_owned(), "--".into()]);
                if let Some(path) = &args.path_spec {
                    stat.push(path.clone());
                }
                let counts = stats(&self.run(&stat, 65_536).await?.untruncated()?);
                for key in ["filesChanged", "insertions", "deletions"] {
                    commit[key] = counts[key].clone();
                }
            }
            commits.push(commit);
        }
        let branch = self
            .optional(&["symbolic-ref", "--quiet", "--short", "HEAD"])
            .await;
        Ok(
            json!({"repositoryRoot":self.root,"branch":branch,"commits":commits,
            "truncated":out.truncated || fields.len()/8 > limit}),
        )
    }

    async fn show(&self, args: &Args) -> ToolResult {
        let requested = args
            .revision
            .as_deref()
            .filter(|rev| {
                !rev.trim().is_empty() && rev.len() <= 256 && !rev.chars().any(char::is_control)
            })
            .ok_or_else(|| ToolError::invalid("Invalid revision"))?;
        let filters = self.filters(args)?;
        let cap = within(args.max_bytes.unwrap_or(1_048_576), 1, MAX_TEXT, "maxBytes")? as usize;
        let lines = within(args.context_lines.unwrap_or(3), 0, 20, "contextLines")?;
        let rev = self
            .optional(&[
                "rev-parse",
                "--verify",
                "--end-of-options",
                &format!("{requested}^{{commit}}"),
            ])
            .await
            .filter(|value| is_hash(value))
            .ok_or_else(|| git_failed("Git revision was not found"))?;
        let metadata = self
            .run(
                [
                    "show",
                    "--no-patch",
                    "--no-show-signature",
                    "--no-notes",
                    &format!("--format={METADATA}"),
                    &rev,
                    "--",
                ],
                MAX_TEXT as usize,
            )
            .await?
            .untruncated()?;
        let mut commit = commit(
            &metadata
                .trim_end_matches('\n')
                .split('\0')
                .collect::<Vec<_>>(),
        )?;
        commit["author"] = json!({"name":commit["authorName"], "email":commit["authorEmail"]});
        for key in ["shortHash", "authorName", "authorEmail"] {
            commit.as_object_mut().unwrap().remove(key);
        }
        let mut discovery = git_args([
            "show",
            "--format=",
            "--name-only",
            "-z",
            "--diff-merges=first-parent",
            "--no-renames",
            "--ignore-submodules=all",
        ]);
        discovery.push(rev.clone());
        let (names, _) = self.names(&discovery, filters).await?;
        let mut stats_value = None;
        let mut patch = String::new();
        let mut truncated = false;
        let mut command = git_args(["show", "--format=", "--diff-merges=first-parent"]);
        command.extend(git_args(DIFF_FLAGS));
        if args.include_stats.unwrap_or(true) {
            let mut stat = command.clone();
            stat.extend(["--shortstat".into(), rev.clone()]);
            let (values, overflow) = self.patch(&stat, &names, MAX_NAMES).await?;
            stats_value = Some(stats(&values));
            truncated |= overflow;
        }
        if args.include_patch.unwrap_or(true) {
            command.extend([format!("--unified={lines}"), rev]);
            let (value, overflow) = self.patch(&command, &names, cap).await?;
            patch = value;
            truncated |= overflow;
        }
        Ok(
            json!({"repositoryRoot":self.root,"revision":requested,"commit":commit,"stats":stats_value,
            "patch":patch,"bytesReturned":patch.len(),"truncated":truncated}),
        )
    }
}

fn commit(fields: &[&str]) -> ToolResult {
    let [hash, short, parents, name, email, date, subject, body] = fields else {
        return Err(git_failed("Git returned malformed commit metadata"));
    };
    if !is_hash(hash) {
        return Err(git_failed("Git returned an invalid commit hash"));
    }
    Ok(
        json!({"hash":hash,"shortHash":short,"parents":parents.split_ascii_whitespace().collect::<Vec<_>>(),
        "authorName":name,"authorEmail":email,"authoredAt":date,"subject":subject,"body":body.trim_end_matches('\n')}),
    )
}

fn stats(output: &str) -> Value {
    let (mut files, mut insertions, mut deletions) = (0u32, 0u32, 0u32);
    for part in output.lines().flat_map(|line| line.split(',')) {
        let mut words = part.split_ascii_whitespace();
        let Some(number) = words.next().and_then(|word| word.parse::<u32>().ok()) else {
            continue;
        };
        let Some(what) = words.next() else {
            continue;
        };
        if what.starts_with("file") {
            files += number;
        } else if what.starts_with("insertion") {
            insertions += number;
        } else if what.starts_with("deletion") {
            deletions += number;
        }
    }
    json!({"filesChanged":files,"insertions":insertions,"deletions":deletions})
}

fn is_hash(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn safe_ref(value: &str) -> ToolResult<()> {
    if value.is_empty()
        || value.len() > 255
        || value.starts_with('-')
        || value.contains("..")
        || value.contains("@{")
        || value.split('/').any(|part| {
            part.is_empty()
                || part.starts_with('.')
                || part.ends_with('.')
                || part.ends_with(".lock")
        })
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'/' | b'.'))
    {
        return Err(ToolError::invalid("Invalid Git branch or remote name"));
    }
    Ok(())
}

fn tree_entry<'a>(output: &'a str, path: &str, index: bool) -> ToolResult<&'a str> {
    let mut rows = output.split_terminator('\0');
    let (fields, name) = rows
        .next()
        .and_then(|row| row.split_once('\t'))
        .ok_or_else(|| {
            ToolError::new("FILE_NOT_FOUND", "No tracked regular file matched pathSpec")
        })?;
    let mut fields = fields.split_ascii_whitespace();
    let mode = fields.next();
    let middle = fields.next();
    let last = fields.next();
    let (object, valid) = if index {
        (middle, last == Some("0"))
    } else {
        (last, middle == Some("blob"))
    };
    if !valid
        || name != path
        || rows.next().is_some()
        || fields.next().is_some()
        || !matches!(mode, Some("100644" | "100755"))
    {
        return Err(ToolError::new(
            "ACCESS_DENIED",
            "Symlinks, submodules and unmerged entries are unavailable",
        ));
    }
    object
        .filter(|object| is_hash(object))
        .ok_or_else(|| git_failed("Git returned an invalid object ID"))
}

fn checkpoint_text<'a>(
    value: Option<&'a str>,
    limit: usize,
    field: &str,
) -> ToolResult<Option<&'a str>> {
    if value.is_some_and(|text| {
        text.encode_utf16().count() > limit
            || text
                .chars()
                .any(|ch| ch.is_control() && !matches!(ch, '\n' | '\t' | '\r'))
    }) {
        return Err(ToolError::invalid(format!(
            "{field} is too long or contains unsupported characters"
        )));
    }
    Ok(value.filter(|text| !text.trim().is_empty()))
}

fn git_args<const N: usize>(args: [&str; N]) -> Vec<String> {
    args.into_iter().map(str::to_owned).collect()
}

fn git_failed(message: &str) -> ToolError {
    ToolError::new("GIT_COMMAND_FAILED", message)
}

struct Output {
    success: bool,
    text: String,
    truncated: bool,
}

impl Output {
    fn untruncated(self) -> ToolResult<String> {
        if !self.success {
            return Err(git_failed("Git could not complete the operation"));
        }
        if self.truncated {
            return Err(ToolError::new(
                "FILE_TOO_LARGE",
                "Git output exceeded the discovery limit",
            ));
        }
        Ok(self.text)
    }
}

async fn capture(
    mut stdout: impl AsyncRead + Unpin,
    cap: usize,
) -> std::io::Result<(Vec<u8>, bool)> {
    let mut data = Vec::new();
    let mut truncated = false;
    let mut chunk = vec![0; 16_384];
    loop {
        let count = stdout.read(&mut chunk).await?;
        if count == 0 {
            break;
        }
        let keep = count.min(cap - data.len());
        data.extend_from_slice(&chunk[..keep]);
        truncated |= keep < count;
    }
    Ok((data, truncated))
}

fn truncate_utf8(text: &mut String, max: usize) -> bool {
    if text.len() <= max {
        return false;
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    true
}
