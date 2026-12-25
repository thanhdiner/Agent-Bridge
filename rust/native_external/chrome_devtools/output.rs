use std::os::windows::fs::OpenOptionsExt;
use std::{
    fs,
    io::{Read, Write},
    path::{Component, Path, PathBuf},
};

use windows::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;

use crate::{
    files,
    tools::{ToolError, ToolResult},
};

pub(super) fn check(path: &Path) -> ToolResult<()> {
    let requested = std::path::absolute(path).map_err(ToolError::io)?;
    validate_name(&requested)?;
    let parent = requested.parent().ok_or_else(denied)?;
    let (_, canonical, _) = allowed_parent(parent)?;
    if files::metadata(&requested)?.is_some() {
        let existing = fs::canonicalize(&requested).map_err(ToolError::io)?;
        if existing.parent() != Some(canonical.as_path()) {
            return Err(denied());
        }
    }
    Ok(())
}

pub(in crate::native_external) struct OpenInput {
    pub path: PathBuf,
    _directories: Vec<fs::File>,
    _file: fs::File,
}

impl OpenInput {
    pub(in crate::native_external) fn read_script(&self, limit: u64) -> ToolResult<Vec<u8>> {
        let mut bytes = Vec::new();
        (&self._file)
            .take(limit + 1)
            .read_to_end(&mut bytes)
            .map_err(ToolError::io)?;
        if bytes.len() as u64 > limit {
            return Err(ToolError::invalid(
                "Playwright script exceeds the permitted size",
            ));
        }
        Ok(bytes)
    }

    pub(in crate::native_external) fn read_for_drop(
        &self,
        limit: u64,
    ) -> ToolResult<(Vec<u8>, u128)> {
        let stat = self._file.metadata().map_err(ToolError::io)?;
        let modified = stat.modified().map_err(ToolError::io)?;
        let modified = modified
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        let mut bytes = Vec::new();
        (&self._file)
            .take(limit + 1)
            .read_to_end(&mut bytes)
            .map_err(ToolError::io)?;
        if bytes.len() as u64 > limit {
            return Err(ToolError::invalid(
                "Files in a drop exceed the 32 MiB limit",
            ));
        }
        Ok((bytes, modified))
    }
}

pub(super) fn open_input(path: &Path) -> ToolResult<OpenInput> {
    open_input_in(&std::env::temp_dir(), path)
}

pub(in crate::native_external) fn open_input_in(
    scope: &Path,
    path: &Path,
) -> ToolResult<OpenInput> {
    let requested = std::path::absolute(path).map_err(ToolError::io)?;
    validate_name(&requested)?;
    let parent = requested.parent().ok_or_else(denied)?;
    let (root, directory, existing) = allowed_parent_in(parent, scope)?;
    if existing != parent {
        return Err(ToolError::new(
            "FILE_NOT_FOUND",
            "Chrome upload directory does not exist",
        ));
    }
    let relative = directory.strip_prefix(&root).map_err(|_| denied())?;
    let mut current = root;
    let mut directories = vec![files::pin_directory(&current).map_err(ToolError::io)?];
    for part in relative.components() {
        let Component::Normal(part) = part else {
            return Err(denied());
        };
        current.push(part);
        directories.push(files::pin_directory(&current).map_err(ToolError::io)?);
    }
    let input = current.join(requested.file_name().ok_or_else(denied)?);
    let metadata = files::metadata(&input)?
        .ok_or_else(|| ToolError::new("FILE_NOT_FOUND", "Chrome upload file does not exist"))?;
    if !metadata.is_file() {
        return Err(ToolError::invalid(
            "Chrome upload paths must identify files",
        ));
    }
    let file = fs::OpenOptions::new()
        .read(true)
        .share_mode(1)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
        .open(&input)
        .map_err(ToolError::io)?;
    // Recheck the pinned pathname after opening it without following a reparse point.
    files::metadata(&input)?.ok_or_else(denied)?;
    Ok(OpenInput {
        path: display_path(&input).to_owned(),
        _directories: directories,
        _file: file,
    })
}

pub(super) fn save(path: &Path, extension: &str, bytes: &[u8]) -> ToolResult<PathBuf> {
    let mut staged = create(path, extension)?;
    staged.write(bytes)?;
    staged.finish()
}

pub(super) struct StagedOutput {
    file: tempfile::NamedTempFile,
    destination: PathBuf,
    reported_path: PathBuf,
    _pins: Vec<fs::File>,
}

impl StagedOutput {
    pub(super) fn writer(&mut self) -> &mut fs::File {
        self.file.as_file_mut()
    }

    pub(super) fn canonical_path(&self) -> &Path {
        display_path(&self.destination)
    }

    pub(super) fn write(&mut self, bytes: &[u8]) -> ToolResult<()> {
        self.file.write_all(bytes).map_err(ToolError::io)
    }

    pub(super) fn finish(self) -> ToolResult<PathBuf> {
        files::metadata(&self.destination)?;
        self.file
            .persist(&self.destination)
            .map_err(|error| ToolError::io(error.error))?;
        Ok(self.reported_path)
    }
}

fn display_path(path: &Path) -> &Path {
    path.to_str()
        .and_then(|path| path.strip_prefix(r"\\?\"))
        .map(Path::new)
        .unwrap_or(path)
}

pub(super) fn create(path: &Path, extension: &str) -> ToolResult<StagedOutput> {
    create_scoped(path, Some(extension), &std::env::temp_dir())
}

pub(in crate::native_external) fn save_exact_in(
    scope: &Path,
    path: &Path,
    bytes: &[u8],
) -> ToolResult<PathBuf> {
    let mut staged = create_scoped(path, None, scope)?;
    staged.write(bytes)?;
    staged.finish()
}

fn create_scoped(path: &Path, extension: Option<&str>, scope: &Path) -> ToolResult<StagedOutput> {
    let requested = std::path::absolute(path).map_err(ToolError::io)?;
    validate_name(&requested)?;
    let destination =
        extension.map_or_else(|| requested.clone(), |ext| requested.with_extension(ext));
    let parent = destination.parent().ok_or_else(denied)?;
    let (root, canonical, existing) = allowed_parent_in(parent, scope)?;
    let relative = canonical.strip_prefix(&root).map_err(|_| denied())?;
    let missing = parent.strip_prefix(existing).map_err(|_| denied())?;
    let mut directory = root;
    let mut pins = vec![files::pin_directory(&directory).map_err(ToolError::io)?];
    for part in relative.components().chain(missing.components()) {
        let Component::Normal(part) = part else {
            return Err(denied());
        };
        directory.push(part);
        match fs::create_dir(&directory) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(ToolError::io(error)),
        }
        pins.push(files::pin_directory(&directory).map_err(ToolError::io)?);
    }
    if files::metadata(&requested)?.is_some() {
        let original = fs::canonicalize(&requested).map_err(ToolError::io)?;
        if original.parent() != Some(directory.as_path()) {
            return Err(denied());
        }
    }
    let output = directory.join(destination.file_name().ok_or_else(denied)?);
    files::metadata(&output)?;
    Ok(StagedOutput {
        file: tempfile::NamedTempFile::new_in(&directory).map_err(ToolError::io)?,
        destination: output,
        reported_path: destination,
        _pins: pins,
    })
}

fn allowed_parent(parent: &Path) -> ToolResult<(PathBuf, PathBuf, &Path)> {
    // Without MCP roots, the installed Chrome provider grants access to the OS temp root.
    allowed_parent_in(parent, &std::env::temp_dir())
}

fn allowed_parent_in<'a>(
    parent: &'a Path,
    scope: &Path,
) -> ToolResult<(PathBuf, PathBuf, &'a Path)> {
    let root = fs::canonicalize(scope).map_err(ToolError::io)?;
    let mut existing = parent;
    while files::metadata(existing)?.is_none() {
        existing = existing.parent().ok_or_else(denied)?;
    }
    let canonical = fs::canonicalize(existing).map_err(ToolError::io)?;
    if !canonical.starts_with(&root) {
        return Err(denied());
    }
    Ok((root, canonical, existing))
}

pub(super) fn save_temporary(extension: &str, bytes: &[u8]) -> ToolResult<PathBuf> {
    let suffix = format!(".{extension}");
    let mut output = tempfile::Builder::new()
        .prefix("agentbridge-chrome-")
        .suffix(&suffix)
        .tempfile()
        .map_err(ToolError::io)?;
    output.write_all(bytes).map_err(ToolError::io)?;
    if std::env::var("AGENTBRIDGE_RETENTION").as_deref() == Ok("1") {
        return lease_screenshot(output, std::time::Duration::from_secs(600));
    }
    output
        .into_temp_path()
        .keep()
        .map_err(|error| ToolError::io(error.error))
}

// Only files created by save_temporary enter this queue. Never walk TEMP
// or expire a destination explicitly selected by a caller.
fn lease_screenshot(
    output: tempfile::NamedTempFile,
    ttl: std::time::Duration,
) -> ToolResult<PathBuf> {
    static SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(32);
    let slot = SLOTS.try_acquire().map_err(|_| {
        ToolError::new(
            "TEMP_LIMIT",
            "Too many temporary screenshots. Use a crop or explicit destination.",
        )
    })?;
    let runtime = tokio::runtime::Handle::try_current()
        .map_err(|_| ToolError::new("TEMP_UNAVAILABLE", "No cleanup worker"))?;
    let path = output.path().to_owned();
    let original = output.into_temp_path();
    runtime.spawn(async move {
        tokio::time::sleep(ttl).await;
        drop(original);
        drop(slot);
    });
    Ok(path)
}

#[tokio::test]
async fn efficiency_temp_cleanup() {
    let f = tempfile::NamedTempFile::new().unwrap();
    let path = lease_screenshot(f, std::time::Duration::from_millis(30)).unwrap();
    assert!(path.exists());
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while path.exists() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await
        }
    })
    .await
    .unwrap();
}

fn validate_name(path: &Path) -> ToolResult<()> {
    let name = path
        .file_name()
        .and_then(|part| part.to_str())
        .ok_or_else(denied)?;
    if name.is_empty()
        || name.contains([':', '<', '>', '"', '|', '?', '*'])
        || name.ends_with([' ', '.'])
        || name.chars().any(char::is_control)
        || path.components().any(|part| part == Component::ParentDir)
    {
        return Err(denied());
    }
    Ok(())
}

fn denied() -> ToolError {
    ToolError::new(
        "ACCESS_DENIED",
        "Chrome file paths must stay inside the local temp directory",
    )
}
