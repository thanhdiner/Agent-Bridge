use std::{
    borrow::Cow,
    fs::{self, File, Metadata, OpenOptions},
    io::{self, Read, Write},
    os::windows::{
        fs::{MetadataExt, OpenOptionsExt},
        io::AsRawHandle,
    },
    path::{Component, Path, PathBuf, Prefix},
    time::{Duration, Instant, SystemTime},
};

#[path = "file_search.rs"]
mod context_search;
#[path = "file_transfer.rs"]
mod transfer;

use anyhow::{Context, Result, bail};
use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use windows::Win32::{
    Foundation::HANDLE,
    Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, DELETE, FILE_DISPOSITION_INFO, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_FLAG_OPEN_REPARSE_POINT, FileDispositionInfo, GetFileInformationByHandle,
        SetFileInformationByHandle,
    },
};

use crate::{
    control_center::{drive_cache_path, is_fixed_volume, load_fixed_drives},
    tools::{ToolError, ToolResult, parse, sha256, within},
};

const MAX_READ: usize = 2 * 1024 * 1024;
pub(crate) const MAX_WRITE: usize = 512 * 1024;
const REPARSE_POINT: u32 = 0x400;

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkspaceConfig {
    pub alias: String,
    pub path: PathBuf,
    #[serde(default)]
    pub writable: bool,
    pub description: Option<String>,
}

pub struct Workspaces {
    configured: Vec<WorkspaceConfig>,
    fixed_drive_cache: Option<PathBuf>,
}

pub(crate) struct CheckedPath<'a> {
    pub(crate) path: PathBuf,
    pub(crate) workspace: Cow<'a, WorkspaceConfig>,
    relative: PathBuf,
    _directories: Vec<File>,
}

impl Workspaces {
    pub fn entries(&self) -> &[WorkspaceConfig] {
        &self.configured
    }

    pub(crate) fn enable_fixed_drives(&mut self, cache: PathBuf) {
        self.fixed_drive_cache = Some(cache);
    }

    fn fixed_workspaces(&self) -> ToolResult<Vec<WorkspaceConfig>> {
        let Some(cache) = &self.fixed_drive_cache else {
            return Ok(Vec::new());
        };
        Ok(saved_drives(cache)?
            .into_iter()
            .filter(|letter| is_fixed_volume(*letter as u8))
            .map(|letter| drive_workspace(letter as u8))
            .collect())
    }

    pub fn new(config: Vec<WorkspaceConfig>) -> Result<Self> {
        let mut roots: Vec<WorkspaceConfig> = Vec::new();
        for mut entry in config {
            if entry.alias.is_empty()
                || entry.alias.len() > 64
                || !entry
                    .alias
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
            {
                bail!("Invalid workspace alias '{}'", entry.alias);
            }
            if roots
                .iter()
                .any(|root| root.alias.eq_ignore_ascii_case(&entry.alias))
            {
                bail!("Duplicate workspace alias '{}'", entry.alias);
            }
            if !entry.path.is_absolute() {
                bail!("Workspace '{}' needs an absolute path", entry.alias);
            }
            let canonical = fs::canonicalize(&entry.path)
                .with_context(|| format!("Opening workspace '{}'", entry.alias))?;
            let plain = canonical
                .to_str()
                .and_then(|path| path.strip_prefix(r"\\?\"))
                .context("Workspace path must be on a local Windows drive")?;
            entry.path = PathBuf::from(plain);
            let (_, parts) = split_path(&entry.path, false)
                .map_err(|e| anyhow::anyhow!("Invalid workspace '{}': {e:?}", entry.alias))?;
            if parts.is_empty() || !entry.path.is_dir() {
                bail!(
                    "Workspace '{}' needs a directory below the drive root",
                    entry.alias
                );
            }
            if roots.iter().any(|root| same_path(&root.path, &entry.path)) {
                bail!("Workspace '{}' duplicates another root", entry.alias);
            }
            roots.push(entry);
        }
        roots.sort_by_key(|root| std::cmp::Reverse(root.path.components().count()));
        Ok(Self {
            configured: roots,
            fixed_drive_cache: None,
        })
    }

    pub(crate) fn check(&self, input: &Path, write: bool) -> ToolResult<CheckedPath<'_>> {
        let (absolute, parts) = split_path(input, write)?;
        let rooted;
        let input = if absolute {
            input
        } else if let [workspace] = self.configured.as_slice() {
            rooted = workspace.path.join(parts.iter().collect::<PathBuf>());
            &rooted
        } else {
            return Err(ToolError::invalid(
                "Use an absolute path when there is no single workspace alias",
            ));
        };

        let drive = match (self.fixed_drive_cache.as_deref(), drive_letter(input)) {
            (Some(cache), Some(letter))
                if saved_drives(cache)?.contains(&char::from(letter))
                    && is_fixed_volume(letter) =>
            {
                Some(drive_workspace(letter))
            }
            _ => None,
        };
        let (workspace, relative) = if let Some(drive) = drive {
            (Cow::Owned(drive), input.components().skip(2).collect())
        } else {
            let input_parts: Vec<_> = input.components().map(|part| part.as_os_str()).collect();
            self.configured
                .iter()
                .find_map(|root| {
                    let root_parts: Vec<_> = root
                        .path
                        .components()
                        .map(|part| part.as_os_str())
                        .collect();
                    let under_root = root_parts.len() <= input_parts.len()
                        && root_parts
                            .iter()
                            .zip(&input_parts)
                            .all(|(left, right)| same_name(left, right));
                    under_root.then(|| {
                        (
                            Cow::Borrowed(root),
                            input_parts[root_parts.len()..].iter().collect::<PathBuf>(),
                        )
                    })
                })
                .ok_or_else(|| {
                    ToolError::new(
                        "PATH_OUTSIDE_ALLOWED_ROOT",
                        "Path is outside the available fixed drives or configured workspaces",
                    )
                })?
        };

        if write && !workspace.writable {
            return Err(ToolError::new(
                "WRITE_NOT_ALLOWED",
                "Workspace is read-only",
            ));
        }
        let path = workspace.path.join(&relative);
        let mut directories = Vec::new();
        for directory in path
            .parent()
            .into_iter()
            .flat_map(Path::ancestors)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
        {
            if directory.parent().is_none() {
                continue;
            }
            match pin_directory(directory) {
                Ok(file) => directories.push(file),
                Err(error) if error.kind() == io::ErrorKind::NotFound => break,
                Err(error) => return Err(ToolError::io(error)),
            }
        }

        metadata(&path)?;
        Ok(CheckedPath {
            path,
            workspace,
            relative,
            _directories: directories,
        })
    }

    pub fn execute(&self, command: &str, args: Value) -> ToolResult {
        match command {
            "WorkspaceListCommand" => {
                let fixed = self.fixed_workspaces()?;
                let unaliased_drives = fixed.iter().filter(|drive| {
                    !self
                        .configured
                        .iter()
                        .any(|alias| alias.alias.eq_ignore_ascii_case(&drive.alias))
                });
                let workspaces: Vec<_> = self.configured.iter().chain(unaliased_drives).map(|root| {
                    let writable = root.writable || fixed.iter().any(|drive| {
                        drive_letter(&drive.path) == drive_letter(&root.path)
                    });
                    json!({
                        "alias": root.alias, "rootPath": root.path, "description": root.description,
                        "available": pin_directory(&root.path).is_ok(), "allowed": true, "writable": writable
                    })
                }).collect();
                Ok(json!({"workspaces": workspaces}))
            }
            "WorkspaceResolveCommand" => {
                let args: Resolve = parse(args)?;
                let fixed;
                let root = if let Some(root) = self
                    .configured
                    .iter()
                    .find(|root| root.alias.eq_ignore_ascii_case(&args.alias))
                {
                    root
                } else {
                    fixed = self.fixed_workspaces()?;
                    fixed
                        .iter()
                        .find(|root| root.alias.eq_ignore_ascii_case(&args.alias))
                        .ok_or_else(|| {
                            ToolError::new(
                                "WORKSPACE_NOT_FOUND",
                                "Unknown workspace or drive alias",
                            )
                        })?
                };
                let input = args.relative_path.unwrap_or_default();
                if split_path(&input, args.require_writable)?.0 {
                    return Err(ToolError::invalid("relativePath must be relative"));
                }
                let checked = self.check(&root.path.join(&input), args.require_writable)?;
                let entry = metadata(&checked.path)?;
                Ok(json!({
                    "alias": root.alias, "rootPath": root.path, "relativePath": input,
                    "absolutePath": checked.path, "writable": checked.workspace.writable,
                    "exists": entry.is_some(),
                    "entryType": entry.as_ref().map(entry_type).unwrap_or("missing")
                }))
            }
            "ReadFileCommand" | "ReadRangeCommand" => {
                let args: ReadArgs = parse(args)?;
                let checked = self.check(&args.path, false)?;
                let bytes = read_file(&checked.path)?;
                let content = utf8(&bytes)?;
                let hash = sha256(&bytes);
                if command == "ReadFileCommand" {
                    return Ok(json!({"path":checked.path,"content":content,
                        "encoding":"utf-8","size":bytes.len(),"sha256":hash}));
                }
                let start =
                    within(args.start_line.unwrap_or(1), 1, i32::MAX, "startLine")? as usize;
                let count = within(args.line_count.unwrap_or(200), 1, 2000, "lineCount")? as usize;
                let total = content.lines().count();
                let selected: Vec<_> = content.lines().skip(start - 1).take(count).collect();
                let end = if selected.is_empty() {
                    0
                } else {
                    start + selected.len() - 1
                };
                Ok(
                    json!({"path":checked.path,"startLine":start,"endLine":end,"totalLines":total,
                    "truncated":end != 0 && end < total,"content":selected.join("\n"),"sha256":hash,"encoding":"utf-8"}),
                )
            }
            "StatCommand" => {
                let args: PathArgs = parse(args)?;
                self.stat(&args.path)
            }
            "BatchStatCommand" => {
                let args: BatchPaths = parse(args)?;
                validate_batch_len(args.paths.len(), 100, "paths")?;
                Ok(batch_response(
                    args.paths
                        .iter()
                        .map(|path| batch_item(path, self.stat(path))),
                ))
            }
            "BatchReadCommand" => self.batch_read(parse(args)?),
            "ListDirectoryCommand" | "TreeCommand" | "SearchFilesCommand" => {
                self.list(command, parse(args)?, &drive_cache_path())
            }
            "SearchContextCommand" => context_search::execute(self, args),
            "WriteFileCommand" => {
                let args: WriteArgs = parse(args)?;
                let checked = self.check(&args.path, true)?;
                let before = previous(
                    &checked.path,
                    args.expected_sha256.as_deref(),
                    args.create_if_missing,
                )?;
                save(&checked.path, args.content.as_bytes(), before.as_deref())?;
                Ok(
                    json!({"path":checked.path,"created":before.is_none(),"bytesWritten":args.content.len(),
                    "previousSha256":before,"sha256":sha256(args.content.as_bytes()),"encoding":"utf-8",
                    "lastWriteTimeUtc":timestamp(metadata(&checked.path)?.and_then(|meta| meta.modified().ok()))}),
                )
            }
            "PatchFileCommand" => self.patch_file(&parse(args)?),
            "MultiFilePatchCommand" => {
                let args: BatchPatches = parse(args)?;
                validate_batch_len(args.items.len(), 20, "items")?;
                Ok(batch_response(args.items.into_iter().map(|item| {
                    let path = item["path"].as_str().unwrap_or_default().to_owned();
                    let result = parse(item).and_then(|patch| self.patch_file(&patch));
                    batch_item(Path::new(&path), result)
                })))
            }
            "CreateDirectoryCommand" => {
                let args: MkdirArgs = parse(args)?;
                let checked = self.check(&args.path, true)?;
                let mut created = Vec::new();
                let mut locks = Vec::new();
                let mut path = checked.workspace.path.clone();
                for component in checked.relative.components() {
                    path.push(component);
                    if metadata(&path)?.is_none() {
                        if !args.recursive && path != checked.path {
                            return Err(ToolError::new(
                                "DIRECTORY_NOT_FOUND",
                                "Parent directory does not exist",
                            ));
                        }
                        self.check(&path, true)?;
                        fs::create_dir(&path).map_err(ToolError::io)?;
                        created.push(path.clone());
                    }
                    locks.push(pin_directory(&path).map_err(ToolError::io)?);
                }
                Ok(
                    json!({"path":checked.path,"created":!created.is_empty(),"directoriesCreated":created}),
                )
            }
            "DeleteCommand" | "RemoveDirectoryCommand" => self.remove(command, parse(args)?),
            "CopyCommand" | "MoveCommand" => transfer::execute(self, command, args),
            _ => Err(ToolError::new(
                "UNSUPPORTED_COMMAND",
                "Filesystem command is unavailable",
            )),
        }
    }

    fn remove(&self, command: &str, args: RemoveArgs) -> ToolResult {
        use sha2::{Digest, Sha256};

        let checked = self.check(&args.path, true)?;
        let directory = command == "RemoveDirectoryCommand";
        if checked.relative.as_os_str().is_empty() {
            return Err(ToolError::new(
                "ACCESS_DENIED",
                "A drive or workspace root cannot be removed",
            ));
        }
        let mut options = OpenOptions::new();
        if directory {
            options.access_mode(DELETE.0);
        } else {
            options.access_mode(DELETE.0 | 0x8000_0000);
        }
        let opened = options
            .share_mode(1)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0 | FILE_FLAG_BACKUP_SEMANTICS.0)
            .open(&checked.path);
        let mut file = match opened {
            Ok(file) => file,
            Err(error) if args.missing_ok && error.kind() == io::ErrorKind::NotFound => {
                return Ok(if directory {
                    json!({"path":checked.path,"removed":false})
                } else {
                    json!({"path":checked.path,"bytesDeleted":0,"sha256":null})
                });
            }
            Err(error) => return Err(ToolError::io(error)),
        };
        let meta = file.metadata().map_err(ToolError::io)?;
        if reparse(&meta) || (directory && !meta.is_dir()) || (!directory && !meta.is_file()) {
            return Err(ToolError::new(
                "ACCESS_DENIED",
                "The target has an unexpected file type",
            ));
        }
        let hash = if directory {
            None
        } else {
            let mut links = BY_HANDLE_FILE_INFORMATION::default();
            unsafe { GetFileInformationByHandle(HANDLE(file.as_raw_handle()), &mut links) }
                .map_err(|error| ToolError::new("READ_ERROR", error.to_string()))?;
            if links.nNumberOfLinks != 1 || meta.permissions().readonly() {
                return Err(ToolError::new(
                    "ACCESS_DENIED",
                    "Expected a writable file without links",
                ));
            }
            let mut digest = Sha256::new();
            io::copy(&mut file, &mut digest).map_err(ToolError::io)?;
            let hash = format!("{:x}", digest.finalize());
            if let Some(expected) = args.expected_sha256.as_deref() {
                ensure_hash(&hash, expected)?;
            }
            Some(hash)
        };
        let disposition = FILE_DISPOSITION_INFO { DeleteFile: true };
        unsafe {
            SetFileInformationByHandle(
                HANDLE(file.as_raw_handle()),
                FileDispositionInfo,
                (&disposition as *const FILE_DISPOSITION_INFO).cast(),
                std::mem::size_of::<FILE_DISPOSITION_INFO>() as u32,
            )
        }
        .map_err(|error| {
            if directory && error.code() == windows::core::HRESULT::from_win32(145) {
                ToolError::new("DIRECTORY_NOT_EMPTY", "The directory is not empty")
            } else {
                ToolError::new("ACCESS_DENIED", error.to_string())
            }
        })?;
        drop(file);
        Ok(if directory {
            json!({"path":checked.path,"removed":true})
        } else {
            json!({"path":checked.path,"bytesDeleted":meta.len(),"sha256":hash})
        })
    }

    fn stat(&self, path: &Path) -> ToolResult {
        let checked = self.check(path, false)?;
        let Some(meta) = metadata(&checked.path)? else {
            return Ok(json!({"exists":false}));
        };
        let bytes = meta
            .is_file()
            .then(|| read_file(&checked.path))
            .and_then(Result::ok);
        let encoding = bytes
            .as_ref()
            .and_then(|bytes| utf8(bytes).ok())
            .map(|_| "utf-8");
        Ok(
            json!({"exists":true,"type":entry_type(&meta),"size":meta.is_file().then_some(meta.len()),
            "readOnly":meta.permissions().readonly() || !checked.workspace.writable,
            "lastWriteTimeUtc":timestamp(meta.modified().ok()),"isReparsePoint":false,
            "contentMetadataAvailable":encoding.is_some(),"contentMetadataSkipped":meta.is_file() && bytes.is_none(),
            "sha256":bytes.as_deref().map(sha256),"encoding":encoding}),
        )
    }

    fn batch_read(&self, args: BatchReadArgs) -> ToolResult {
        validate_batch_len(args.paths.len(), 20, "paths")?;
        let per_file = within(
            args.max_bytes_per_file.unwrap_or(262_144),
            1,
            1_048_576,
            "maxBytesPerFile",
        )? as usize;
        let max_total = within(
            args.max_total_bytes.unwrap_or(2_097_152),
            1,
            8_388_608,
            "maxTotalBytes",
        )? as usize;
        let mut remaining = max_total;
        // Keep room for result metadata and the bounded Gateway frame.
        let mut encoded_remaining = 8 * 1024 * 1024;
        let mut response = batch_response(args.paths.iter().map(|path| {
            let result = (|| {
                let checked = self.check(path, false)?;
                let bytes = read_file(&checked.path)?;
                let content = utf8(&bytes)?;
                let end =
                    json_text_prefix(content, per_file.min(remaining), &mut encoded_remaining);
                remaining -= end;
                Ok(
                    json!({"path":checked.path, "content":&content[..end], "encoding":"utf-8",
                    "size":bytes.len(), "sha256":sha256(&bytes), "bytesReturned":end,
                    "truncated":end < content.len()}),
                )
            })();
            batch_item(path, result)
        }));
        response["totalBytesReturned"] = json!(max_total - remaining);
        Ok(response)
    }

    fn patch_file(&self, args: &PatchArgs) -> ToolResult {
        let checked = self.check(&args.path, true)?;
        let bytes = read_file(&checked.path)?;
        let text = utf8(&bytes)?;
        let before = sha256(&bytes);
        ensure_hash(&before, &args.expected_sha256)?;
        let (mut updated, count) = patch(text, &args.edits)?;
        if bytes.starts_with(&[0xef, 0xbb, 0xbf]) {
            updated.insert(0, '\u{feff}');
        }
        save(&checked.path, updated.as_bytes(), Some(&before))?;
        Ok(
            json!({"path":checked.path,"editsApplied":args.edits.len(),"replacementsMade":count,
            "bytesWritten":updated.len(),"previousSha256":before,"sha256":sha256(updated.as_bytes()),
            "lastWriteTimeUtc":timestamp(metadata(&checked.path)?.and_then(|meta| meta.modified().ok()))}),
        )
    }

    fn list(&self, command: &str, args: ListArgs, drive_cache: &Path) -> ToolResult {
        let list = command == "ListDirectoryCommand";
        let search = command == "SearchFilesCommand";
        let drive_root = if list {
            fixed_drive_root(
                &args.path,
                self.fixed_drive_cache.as_deref().unwrap_or(drive_cache),
            )?
        } else {
            None
        };
        let checked;
        let root = if let Some(root) = drive_root.as_deref() {
            root
        } else {
            checked = self.check(&args.path, false)?;
            &checked.path
        };
        let limit = if search {
            within(args.max_results.unwrap_or(100), 1, 1000, "maxResults")?
        } else {
            within(args.max_entries.unwrap_or(1000), 1, 5000, "maxEntries")?
        } as usize;
        let depth = if list {
            1
        } else {
            within(args.max_depth.unwrap_or(4), 1, 16, "maxDepth")?
        };
        let query = if search {
            let query = args.query.unwrap_or_default().to_lowercase();
            if query.is_empty() || query.len() > 1024 {
                return Err(ToolError::invalid(
                    "query must contain between 1 and 1024 bytes",
                ));
            }
            Some(query)
        } else {
            None
        };
        let mut entries = Vec::new();
        let mut dirs = Vec::new();
        let mut files = Vec::new();
        let paged = args.compact || args.offset.is_some() || args.name_contains.is_some();
        let offset = args.offset.unwrap_or_default();
        let mut skip = offset;
        let mut more = false;
        let filter = args.name_contains.unwrap_or_default().to_lowercase();
        let mut search_bytes = 32 * MAX_READ;
        let truncated = walk(
            root,
            depth,
            drive_root.is_none() && (list || args.include_hidden),
            |path, meta, depth| {
                let name = path.file_name().unwrap_or_default().to_string_lossy();
                if !filter.is_empty() && !name.to_lowercase().contains(&filter) {
                    return true;
                }
                let relative = path.strip_prefix(root).unwrap_or(path);
                let before = entries.len();
                if let Some(query) = &query {
                    if name.to_lowercase().contains(query) {
                        entries.push(
                            json!({"relativePath":relative,"fullPath":path,"matchType":"name"}),
                        );
                    } else if meta.is_file()
                        && (meta.len() as usize) <= search_bytes
                        && let Ok(bytes) = read_file(path)
                    {
                        search_bytes -= bytes.len();
                        if let Ok(text) = utf8(&bytes)
                            && let Some((line, preview)) = text
                                .lines()
                                .enumerate()
                                .find(|(_, line)| line.to_lowercase().contains(query))
                        {
                            entries.push(json!({"relativePath":relative,"fullPath":path,"matchType":"content",
                            "lineNumber":line + 1,"linePreview":preview.chars().take(500).collect::<String>()}));
                        }
                    }
                } else if list {
                    if meta.is_dir() {
                        dirs.push(json!({"name":name,"path":path}));
                    } else {
                        let extension = path
                            .extension()
                            .map(|ext| format!(".{}", ext.to_string_lossy()))
                            .unwrap_or_default();
                        files.push(json!({"name":name,"path":path,"extension":extension,
                        "sizeBytes":meta.len(),"lastWriteTimeUtc":timestamp(meta.modified().ok())}));
                    }
                } else {
                    entries.push(json!({"name":name,"relativePath":relative,"depth":depth,
                    "type":entry_type(meta),"sizeBytes":if meta.is_dir() { 0 } else { meta.len() }}));
                }
                let count = entries.len() + dirs.len() + files.len();
                if paged && (!search || entries.len() > before) && (skip > 0 || count > limit) {
                    // One match of lookahead distinguishes the last page from
                    // an incomplete scan. Never increase the walk/read budgets.
                    if list && meta.is_dir() {
                        dirs.pop();
                    } else if list {
                        files.pop();
                    } else {
                        entries.pop();
                    }
                    if skip == 0 {
                        more = true;
                        return false;
                    }
                    skip -= 1;
                }
                (paged || count < limit) && search_bytes > 0
            },
        )?;
        if args.compact {
            for item in dirs.iter_mut().chain(files.iter_mut()) {
                item.as_object_mut().unwrap().remove("path");
            }
            for item in &mut entries {
                item.as_object_mut().unwrap().remove(if search { "fullPath" } else { "name" });
            }
        }
        let mut data = if search {
            json!({"matches":entries,"truncated":truncated})
        } else if list {
            json!({"normalizedPath":root,"totalDirectories":dirs.len(),"totalFiles":files.len(),
                "directories":dirs,"files":files,"truncated":truncated})
        } else {
            json!({"path":root,"entries":entries,"truncated":truncated})
        };
        if args.compact && search {
            data["path"] = json!(root);
        }
        if more {
            data["nextOffset"] = json!(offset + limit);
        }
        Ok(data)
    }
}

fn fixed_drive_root(path: &Path, cache: &Path) -> ToolResult<Option<PathBuf>> {
    let mut components = path.components();
    let (Some(Component::Prefix(prefix)), Some(Component::RootDir), None) =
        (components.next(), components.next(), components.next())
    else {
        return Ok(None);
    };
    let Prefix::Disk(letter) = prefix.kind() else {
        return Ok(None);
    };
    let letter = letter.to_ascii_uppercase();
    if !saved_drives(cache)?.contains(&char::from(letter)) || !is_fixed_volume(letter) {
        return Err(ToolError::new(
            "PATH_OUTSIDE_ALLOWED_ROOT",
            "The root is not an available fixed drive in the saved drive list. Refresh the list from the drives page if the drive changed.",
        ));
    }
    Ok(Some(drive_workspace(letter).path))
}

fn saved_drives(cache: &Path) -> ToolResult<Vec<char>> {
    load_fixed_drives(cache).map_err(|_| {
        ToolError::new(
            "DRIVE_INVENTORY_UNAVAILABLE",
            "Could not load the fixed drive list. Refresh it from the drives page.",
        )
    })
}

fn drive_letter(path: &Path) -> Option<u8> {
    match path.components().next() {
        Some(Component::Prefix(prefix)) => match prefix.kind() {
            Prefix::Disk(letter) => Some(letter.to_ascii_uppercase()),
            _ => None,
        },
        _ => None,
    }
}

fn drive_workspace(letter: u8) -> WorkspaceConfig {
    WorkspaceConfig {
        alias: format!("drive-{}", char::from(letter.to_ascii_lowercase())),
        path: PathBuf::from(format!("{}:\\", char::from(letter))),
        writable: true,
        description: Some("Windows fixed drive".into()),
    }
}

#[cfg(test)]
mod drive_listing_tests {
    use super::*;
    use crate::control_center::refresh_fixed_drives;

    #[test]
    fn lists_cached_fixed_drive_roots_without_authorizing_descendants() {
        let isolated = tempfile::tempdir().unwrap();
        let cache = isolated.path().join("fixed-drives.json");
        let drives = refresh_fixed_drives(&cache).unwrap();
        assert!(!drives.is_empty(), "A Windows fixed volume is required");

        let workspaces = Workspaces::new(vec![]).unwrap();
        for letter in drives {
            let path = format!("{}:/", letter.to_ascii_lowercase());
            let root = format!("{letter}:\\");
            let args = parse(json!({"path":path,"maxEntries":1})).unwrap();
            let listing = workspaces
                .list("ListDirectoryCommand", args, &cache)
                .unwrap();
            assert_eq!(listing["normalizedPath"], root);
            let entries = listing["directories"].as_array().unwrap().len()
                + listing["files"].as_array().unwrap().len();
            assert!(entries <= 1);

            let child = format!("{root}outside-fixture");
            let args = parse(json!({"path":child})).unwrap();
            assert_eq!(
                workspaces
                    .list("ListDirectoryCommand", args, &cache)
                    .unwrap_err()
                    .code(),
                "PATH_OUTSIDE_ALLOWED_ROOT"
            );
            for (command, path) in [("TreeCommand", &root), ("ReadFileCommand", &child)] {
                assert_eq!(
                    workspaces
                        .execute(command, json!({"path":path}))
                        .unwrap_err()
                        .code(),
                    "PATH_OUTSIDE_ALLOWED_ROOT"
                );
            }
        }
    }

    #[test]
    fn drive_root_listing_respects_the_saved_inventory() {
        let isolated = tempfile::tempdir().unwrap();
        let cache = isolated.path().join("fixed-drives.json");
        fs::write(&cache, "[]").unwrap();

        assert_eq!(
            fixed_drive_root(Path::new(r"D:\"), &cache)
                .unwrap_err()
                .code(),
            "PATH_OUTSIDE_ALLOWED_ROOT"
        );
        for path in [
            r"D:",
            r"D:\folder",
            r"D:\..",
            r"\\?\D:\",
            r"\\server\share\",
        ] {
            assert!(fixed_drive_root(Path::new(path), &cache).unwrap().is_none());
        }
        assert_eq!(fs::read_to_string(cache).unwrap(), "[]");
    }
}

fn same_name(left: &std::ffi::OsStr, right: &std::ffi::OsStr) -> bool {
    left == right
        || left
            .to_str()
            .zip(right.to_str())
            .is_some_and(|(left, right)| left.eq_ignore_ascii_case(right))
}

fn same_path(left: &Path, right: &Path) -> bool {
    left.components().count() == right.components().count()
        && left
            .components()
            .zip(right.components())
            .all(|(left, right)| same_name(left.as_os_str(), right.as_os_str()))
}

fn split_path(path: &Path, write: bool) -> ToolResult<(bool, Vec<&std::ffi::OsStr>)> {
    let mut components = path.components().peekable();
    let absolute = match components.peek() {
        Some(Component::Prefix(prefix))
            if matches!(prefix.kind(), Prefix::Disk(_)) && path.is_absolute() =>
        {
            components.next();
            components.next();
            true
        }
        _ => false,
    };
    let mut parts = Vec::new();
    for component in components {
        match component {
            Component::CurDir => {}
            Component::Normal(part) if valid_name(part, write) => parts.push(part),
            _ => {
                return Err(ToolError::new(
                    "INVALID_PATH",
                    "Path contains an unsafe or restricted component",
                ));
            }
        }
    }
    Ok((absolute, parts))
}

fn valid_name(name: &std::ffi::OsStr, write: bool) -> bool {
    let Some(name) = name.to_str().map(str::to_ascii_lowercase) else {
        return false;
    };
    if name.ends_with(['.', ' '])
        || name.contains([':', '*', '?', '<', '>', '|', '"'])
        || name.chars().any(char::is_control)
        || name.contains('~')
    {
        return false;
    }
    let device = name.split('.').next().unwrap_or_default().trim_end();
    if ["con", "prn", "aux", "nul", "conin$", "conout$"].contains(&device)
        || device
            .strip_prefix("com")
            .or_else(|| device.strip_prefix("lpt"))
            .is_some_and(|suffix| {
                matches!(
                    suffix,
                    "0" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
                )
            })
    {
        return false;
    }
    if [
        ".git",
        ".ssh",
        ".vs",
        ".idea",
        "appdata",
        "windows",
        "program files",
        "program files (x86)",
        "node_modules",
        "bin",
        "obj",
        ".env",
        "id_rsa",
        "id_ed25519",
        "credentials.json",
    ]
    .contains(&name.as_str())
        || name.starts_with(".env.")
    {
        return false;
    }
    !write
        || (![".gitconfig"].contains(&name.as_str())
            && ![".pem", ".key", ".pfx", ".p12", ".cer", ".der"]
                .iter()
                .any(|extension| name.ends_with(extension)))
}

fn reparse(meta: &Metadata) -> bool {
    meta.file_attributes() & REPARSE_POINT != 0
}

pub(crate) fn metadata(path: &Path) -> ToolResult<Option<Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(meta) if reparse(&meta) => Err(ToolError::new(
            "ACCESS_DENIED",
            "Reparse points are forbidden",
        )),
        Ok(meta) => Ok(Some(meta)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(ToolError::io(error)),
    }
}

pub(crate) fn pin_directory(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .share_mode(3)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0 | FILE_FLAG_BACKUP_SEMANTICS.0)
        .open(path)?;
    let info = file.metadata()?;
    if !info.is_dir() || reparse(&info) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Expected a directory without reparse points",
        ));
    }
    Ok(file)
}

pub(crate) fn read_file(path: &Path) -> ToolResult<Vec<u8>> {
    read_bounded_file(path, MAX_READ)
}

pub(crate) fn read_bounded_file(path: &Path, limit: usize) -> ToolResult<Vec<u8>> {
    let file = open_regular_read(path)?;
    let info = file.metadata().map_err(ToolError::io)?;
    if info.len() > limit as u64 {
        return Err(ToolError::new(
            "FILE_TOO_LARGE",
            format!("File exceeds the {limit} byte read limit"),
        ));
    }
    let mut bytes = Vec::with_capacity(info.len() as usize);
    file.take((limit + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(ToolError::io)?;
    if bytes.len() > limit {
        return Err(ToolError::new(
            "FILE_TOO_LARGE",
            format!("File exceeds the {limit} byte read limit"),
        ));
    }
    Ok(bytes)
}

pub(crate) fn open_regular_read(path: &Path) -> ToolResult<File> {
    let file = OpenOptions::new()
        .read(true)
        .share_mode(1)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
        .open(path)
        .map_err(ToolError::io)?;
    let info = file.metadata().map_err(ToolError::io)?;
    let mut links = BY_HANDLE_FILE_INFORMATION::default();
    unsafe { GetFileInformationByHandle(HANDLE(file.as_raw_handle()), &mut links) }
        .map_err(|error| ToolError::new("READ_ERROR", error.to_string()))?;
    if !info.is_file() || reparse(&info) || links.nNumberOfLinks != 1 {
        return Err(ToolError::new(
            "ACCESS_DENIED",
            "Expected a regular file without links",
        ));
    }
    Ok(file)
}

pub(crate) fn utf8(bytes: &[u8]) -> ToolResult<&str> {
    let bytes = bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(bytes);
    if bytes.contains(&0) {
        return Err(ToolError::new(
            "BINARY_FILE_NOT_SUPPORTED",
            "Only UTF-8 text is supported",
        ));
    }
    std::str::from_utf8(bytes)
        .map_err(|_| ToolError::new("UNSUPPORTED_TEXT_ENCODING", "Only UTF-8 text is supported"))
}

fn previous(path: &Path, expected: Option<&str>, create: bool) -> ToolResult<Option<String>> {
    if metadata(path)?.is_none() {
        if create && expected.is_none() {
            return Ok(None);
        }
        return Err(ToolError::new("FILE_NOT_FOUND", "File does not exist"));
    }
    let expected = expected.ok_or_else(|| {
        ToolError::new(
            "EXPECTED_HASH_REQUIRED",
            "Read the file first and supply its SHA-256",
        )
    })?;
    let bytes = read_file(path)?;
    utf8(&bytes)?;
    let actual = sha256(&bytes);
    ensure_hash(&actual, expected)?;
    Ok(Some(actual))
}

pub(crate) fn ensure_hash(actual: &str, expected: &str) -> ToolResult<()> {
    if actual.eq_ignore_ascii_case(expected) {
        Ok(())
    } else {
        Err(ToolError::new(
            "HASH_MISMATCH",
            "File has changed or the expected SHA-256 is incorrect",
        ))
    }
}

fn save(path: &Path, bytes: &[u8], expected: Option<&str>) -> ToolResult<()> {
    utf8(bytes)?;
    save_bytes(path, bytes, expected)
}

pub(crate) fn save_bytes(path: &Path, bytes: &[u8], expected: Option<&str>) -> ToolResult<()> {
    save_bounded_bytes(path, bytes, expected, MAX_WRITE)
}

pub(crate) fn save_bounded_bytes(
    path: &Path,
    bytes: &[u8],
    expected: Option<&str>,
    limit: usize,
) -> ToolResult<()> {
    if bytes.len() > limit {
        return Err(ToolError::new(
            "FILE_TOO_LARGE",
            format!("File exceeds the {limit} byte write limit"),
        ));
    }
    let parent = path
        .parent()
        .ok_or_else(|| ToolError::invalid("Missing destination directory"))?;
    let _pin = pin_directory(parent).map_err(ToolError::io)?;
    let mut staged = tempfile::NamedTempFile::new_in(parent).map_err(ToolError::io)?;
    staged
        .write_all(bytes)
        .and_then(|()| staged.as_file().sync_all())
        .map_err(ToolError::io)?;
    let committed = if let Some(expected) = expected {
        let before = read_bounded_file(path, limit.max(MAX_READ))?;
        ensure_hash(&sha256(&before), expected)?;
        // A same-directory rename replaces the directory entry atomically.
        staged.persist(path)
    } else {
        staged.persist_noclobber(path)
    };
    committed.map_err(|error| ToolError::io(error.error))?;
    Ok(())
}

fn patch(text: &str, edits: &[Edit]) -> ToolResult<(String, usize)> {
    if edits.is_empty() || edits.len() > 50 {
        return Err(ToolError::invalid("Provide between 1 and 50 edits"));
    }
    let mut changes = Vec::new();
    let mut output_size = text.len();
    for edit in edits {
        if edit.old_text.is_empty() {
            return Err(ToolError::invalid("oldText must not be empty"));
        }
        let mut matches = text.match_indices(&edit.old_text).peekable();
        if matches.peek().is_none() {
            return Err(ToolError::new(
                "PATCH_TARGET_NOT_FOUND",
                "oldText was not found",
            ));
        }
        if !edit.replace_all && matches.clone().nth(1).is_some() {
            return Err(ToolError::new(
                "PATCH_TARGET_AMBIGUOUS",
                "oldText matches multiple places",
            ));
        }
        for (start, matched) in matches {
            changes.push((start, start + matched.len(), edit.new_text.as_str()));
            output_size = output_size
                .saturating_add(edit.new_text.len())
                .saturating_sub(matched.len());
            if changes.len() > 50_000 || output_size > MAX_READ + MAX_WRITE {
                return Err(ToolError::new(
                    "RESULT_LIMIT_EXCEEDED",
                    "Patch produces too many replacements or bytes",
                ));
            }
        }
    }
    changes.sort_unstable_by_key(|change| change.0);
    let mut end = 0;
    let mut result = String::with_capacity(output_size);
    for &(start, next, replacement) in &changes {
        if start < end {
            return Err(ToolError::new("PATCH_EDITS_OVERLAP", "Patch edits overlap"));
        }
        result.push_str(&text[end..start]);
        result.push_str(replacement);
        end = next;
    }
    result.push_str(&text[end..]);
    Ok((result, changes.len()))
}

fn walk(
    root: &Path,
    max_depth: i32,
    include_hidden: bool,
    mut visit: impl FnMut(&Path, &Metadata, i32) -> bool,
) -> ToolResult<bool> {
    struct Walker<F> {
        deadline: Instant,
        examined: usize,
        max_depth: i32,
        include_hidden: bool,
        visit: F,
    }
    impl<F: FnMut(&Path, &Metadata, i32) -> bool> Walker<F> {
        fn directory(&mut self, path: &Path, depth: i32) -> ToolResult<bool> {
            let _pin = pin_directory(path).map_err(ToolError::io)?;
            for entry in fs::read_dir(path).map_err(ToolError::io)? {
                self.examined += 1;
                if self.examined > 20_000 || Instant::now() >= self.deadline {
                    return Ok(true);
                }
                let entry = entry.map_err(ToolError::io)?;
                if !valid_name(&entry.file_name(), false) {
                    continue;
                }
                let meta = entry.metadata().map_err(ToolError::io)?;
                if reparse(&meta)
                    || (!self.include_hidden
                        && ((meta.file_attributes() & 2) != 0
                            || entry.file_name().to_string_lossy().starts_with('.')))
                {
                    continue;
                }
                let path = entry.path();
                if !(self.visit)(&path, &meta, depth) {
                    return Ok(true);
                }
                if meta.is_dir() && depth < self.max_depth && self.directory(&path, depth + 1)? {
                    return Ok(true);
                }
            }
            Ok(false)
        }
    }

    Walker {
        deadline: Instant::now() + Duration::from_secs(5),
        examined: 0,
        max_depth,
        include_hidden,
        visit: &mut visit,
    }
    .directory(root, 1)
}

fn entry_type(meta: &Metadata) -> &'static str {
    if meta.is_dir() { "directory" } else { "file" }
}

fn timestamp(time: Option<SystemTime>) -> Option<String> {
    time.map(|time| DateTime::<Utc>::from(time).to_rfc3339_opts(SecondsFormat::Millis, true))
}

#[derive(Deserialize)]
struct PathArgs {
    path: PathBuf,
}

#[derive(Deserialize)]
struct BatchPaths {
    paths: Vec<PathBuf>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BatchReadArgs {
    paths: Vec<PathBuf>,
    max_bytes_per_file: Option<i32>,
    max_total_bytes: Option<i32>,
}

#[derive(Deserialize)]
struct BatchPatches {
    items: Vec<Value>,
}

fn validate_batch_len(count: usize, max: usize, field: &str) -> ToolResult<()> {
    if (1..=max).contains(&count) {
        Ok(())
    } else {
        Err(ToolError::invalid(format!(
            "{field} must contain between 1 and {max} entries"
        )))
    }
}

fn batch_item(path: &Path, result: ToolResult) -> Value {
    match result {
        Ok(data) => json!({"path":path,"success":true,"data":data}),
        Err(error) => json!({"path":path,"success":false,"error":error}),
    }
}

fn batch_response(items: impl Iterator<Item = Value>) -> Value {
    let items: Vec<_> = items.collect();
    let succeeded = items.iter().filter(|item| item["success"] == true).count();
    json!({"items":items,"succeeded":succeeded,"failed":items.len()-succeeded})
}

pub(crate) fn json_text_prefix(text: &str, bytes: usize, encoded_remaining: &mut usize) -> usize {
    let mut end = 0;
    for ch in text.chars() {
        let length = ch.len_utf8();
        let encoded = match ch {
            '"' | '\\' | '\x08' | '\t' | '\n' | '\x0c' | '\r' => 2,
            '\x00'..='\x1f' => 6,
            _ => length,
        };
        if end + length > bytes || encoded > *encoded_remaining {
            break;
        }
        *encoded_remaining -= encoded;
        end += length;
    }
    end
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Resolve {
    #[serde(alias = "workspace")]
    alias: String,
    relative_path: Option<PathBuf>,
    #[serde(default)]
    require_writable: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReadArgs {
    path: PathBuf,
    start_line: Option<i32>,
    line_count: Option<i32>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WriteArgs {
    path: PathBuf,
    content: String,
    expected_sha256: Option<String>,
    #[serde(default)]
    create_if_missing: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PatchArgs {
    path: PathBuf,
    expected_sha256: String,
    edits: Vec<Edit>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Edit {
    old_text: String,
    new_text: String,
    #[serde(default)]
    replace_all: bool,
}

#[derive(Deserialize)]
struct MkdirArgs {
    path: PathBuf,
    #[serde(default)]
    recursive: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RemoveArgs {
    path: PathBuf,
    expected_sha256: Option<String>,
    #[serde(default)]
    missing_ok: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ListArgs {
    #[serde(default)]
    compact: bool,
    offset: Option<usize>,
    name_contains: Option<String>,
    path: PathBuf,
    max_depth: Option<i32>,
    max_entries: Option<i32>,
    max_results: Option<i32>,
    query: Option<String>,
    #[serde(default)]
    include_hidden: bool,
}
