use super::*;
use sha2::{Digest, Sha256};
use std::{
    io::{Seek, SeekFrom},
    os::windows::ffi::OsStrExt,
};
use windows::{
    Win32::{
        Foundation::GENERIC_READ,
        Storage::FileSystem::{FILE_RENAME_INFO, FileRenameInfo, MOVE_FILE_FLAGS, MoveFileExW},
    },
    core::{HRESULT, PCWSTR},
};

const MAX_BYTES: u64 = 1024 * 1024 * 1024;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Args {
    path: PathBuf,
    destination: PathBuf,
    overwrite: Option<bool>,
    expected_sha256: Option<String>,
    expected_source_sha256: Option<String>,
    recursive: Option<bool>,
    max_entries: Option<i32>,
    max_total_bytes: Option<i64>,
}

pub(super) fn execute(workspaces: &Workspaces, command: &str, input: Value) -> ToolResult {
    let args: Args = parse(input)?;
    let moving = command == "MoveCommand";
    let source = workspaces.check(&args.path, moving)?;
    let destination = workspaces.check(&args.destination, true)?;
    let expected = if moving {
        args.expected_sha256.as_deref()
    } else {
        args.expected_source_sha256.as_deref()
    };
    if (moving && source.relative.as_os_str().is_empty())
        || destination.relative.as_os_str().is_empty()
    {
        return Err(ToolError::new(
            "ACCESS_DENIED",
            "Drive and workspace roots cannot be replaced or moved",
        ));
    }
    if destination
        .path
        .ancestors()
        .any(|parent| same_path(&source.path, parent))
    {
        return Err(ToolError::invalid(
            "Destination cannot equal or descend from the source",
        ));
    }
    let parent = destination
        .path
        .parent()
        .ok_or_else(|| ToolError::invalid("Missing destination parent"))?;
    let _destination_pin = pin_directory(parent).map_err(ToolError::io)?;
    let source_meta = metadata(&source.path)?
        .ok_or_else(|| ToolError::new("FILE_NOT_FOUND", "Source does not exist"))?;
    let dest_meta = metadata(&destination.path)?;
    let overwrite = args.overwrite.unwrap_or(false);
    if let Some(dest) = &dest_meta {
        if !overwrite || !dest.is_file() || !source_meta.is_file() {
            return Err(ToolError::new("FILE_ALREADY_EXISTS", "Destination exists"));
        }
        open_regular(&destination.path, false)?;
    }
    if source_meta.is_dir() {
        if expected.is_some() {
            return Err(ToolError::invalid(
                "Directory transfers cannot use a source SHA-256",
            ));
        }
        if moving {
            if workspaces.entries().iter().any(|workspace| {
                workspace
                    .path
                    .ancestors()
                    .any(|part| same_path(part, &source.path))
            }) {
                return Err(ToolError::new(
                    "ACCESS_DENIED",
                    "A directory containing a configured workspace cannot be moved",
                ));
            }
            let mut limits = Tree::new(MAX_BYTES, 5000);
            limits.visit(workspaces, &source.path, &destination.path, None, 0)?;
            let folder = OpenOptions::new()
                .access_mode(DELETE.0)
                .share_mode(3)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0 | FILE_FLAG_BACKUP_SEMANTICS.0)
                .open(&source.path)
                .map_err(ToolError::io)?;
            let meta = folder.metadata().map_err(ToolError::io)?;
            if !meta.is_dir() || reparse(&meta) {
                return Err(ToolError::new(
                    "ACCESS_DENIED",
                    "Expected a directory without links",
                ));
            }
            rename_handle(&folder, &destination.path, false).map_err(|error| {
                if error.code() == HRESULT::from_win32(17) {
                    ToolError::new(
                        "CROSS_VOLUME_DIRECTORY_MOVE",
                        "Directory moves require the same volume",
                    )
                } else {
                    os(error)
                }
            })?;
            return Ok(
                json!({"path":destination.path,"isDirectory":true,"movedAcrossVolume":false,
                "bytesMoved":0,"sha256":null,"lastWriteTimeUtc":timestamp(meta.modified().ok())}),
            );
        }
        if !args.recursive.unwrap_or(false) || overwrite {
            return Err(ToolError::invalid(
                "Directory copy requires recursive=true and overwrite=false",
            ));
        }
        let mut tree = Tree::new(
            bytes_limit(args.max_total_bytes)?,
            within(args.max_entries.unwrap_or(1000), 1, 5000, "maxEntries")? as usize,
        );
        let staging = tempfile::tempdir_in(parent).map_err(ToolError::io)?;
        tree.visit(
            workspaces,
            &source.path,
            &destination.path,
            Some(staging.path()),
            0,
        )?;
        let temporary: Vec<u16> = staging
            .path()
            .as_os_str()
            .encode_wide()
            .chain([0])
            .collect();
        let target: Vec<u16> = destination
            .path
            .as_os_str()
            .encode_wide()
            .chain([0])
            .collect();
        unsafe {
            MoveFileExW(
                PCWSTR(temporary.as_ptr()),
                PCWSTR(target.as_ptr()),
                MOVE_FILE_FLAGS(0),
            )
        }
        .map_err(os)?;
        let _ = staging.keep();
        return Ok(
            json!({"path":destination.path,"isDirectory":true,"filesCopied":tree.files,
            "directoriesCreated":tree.directories+1,"bytesCopied":tree.bytes,"sha256":null,
            "lastWriteTimeUtc":modified(&destination.path)?}),
        );
    }
    let mut file = open_regular(&source.path, moving)?;
    if !moving {
        let mut staging = tempfile::NamedTempFile::new_in(parent).map_err(ToolError::io)?;
        let (bytes, hash) =
            copy_content(&mut file, &mut staging, bytes_limit(args.max_total_bytes)?)?;
        if let Some(expected) = expected {
            ensure_hash(&hash, expected)?;
        }
        install(staging, &destination.path, overwrite)?;
        return Ok(
            json!({"path":destination.path,"isDirectory":false,"filesCopied":1,"directoriesCreated":0,
            "bytesCopied":bytes,"sha256":hash,"lastWriteTimeUtc":modified(&destination.path)?}),
        );
    }
    let mut digest = Sha256::new();
    let bytes = io::copy(&mut file, &mut digest).map_err(ToolError::io)?;
    let hash = format!("{:x}", digest.finalize());
    if let Some(expected) = expected {
        ensure_hash(&hash, expected)?;
    }
    let mut across = false;
    match rename_handle(&file, &destination.path, overwrite) {
        Ok(()) => {}
        Err(error) if error.code() == HRESULT::from_win32(17) => {
            across = true;
            let mut stage = tempfile::NamedTempFile::new_in(parent).map_err(ToolError::io)?;
            file.seek(SeekFrom::Start(0)).map_err(ToolError::io)?;
            let (_, verified) = copy_content(&mut file, &mut stage, MAX_BYTES)?;
            ensure_hash(&verified, &hash)?;
            let backup = if dest_meta.is_some() {
                let mut original = open_regular(&destination.path, false)?;
                let mut backup = tempfile::NamedTempFile::new_in(parent).map_err(ToolError::io)?;
                copy_content(&mut original, &mut backup, MAX_BYTES)?;
                Some(backup)
            } else {
                None
            };
            install(stage, &destination.path, dest_meta.is_some())?;
            if let Err(error) = mark_deleted(&file) {
                let restored = if let Some(backup) = backup {
                    install(backup, &destination.path, true)
                } else {
                    fs::remove_file(&destination.path).map_err(ToolError::io)
                };
                return if restored.is_ok() {
                    Err(os(error))
                } else {
                    Err(ToolError::new(
                        "MOVE_PARTIAL_FAILURE",
                        "The source remains and destination rollback failed",
                    ))
                };
            }
        }
        Err(error) => return Err(os(error)),
    }
    drop(file);
    Ok(
        json!({"path":destination.path,"isDirectory":false,"movedAcrossVolume":across,
        "bytesMoved":bytes,"sha256":hash,"lastWriteTimeUtc":modified(&destination.path)?}),
    )
}

fn open_regular(path: &Path, move_access: bool) -> ToolResult<File> {
    let access = if move_access {
        GENERIC_READ.0 | DELETE.0
    } else {
        GENERIC_READ.0
    };
    let file = OpenOptions::new()
        .access_mode(access)
        .share_mode(1)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
        .open(path)
        .map_err(ToolError::io)?;
    let meta = file.metadata().map_err(ToolError::io)?;
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    unsafe { GetFileInformationByHandle(HANDLE(file.as_raw_handle()), &mut info) }.map_err(os)?;
    if !meta.is_file()
        || reparse(&meta)
        || info.nNumberOfLinks != 1
        || (move_access && meta.permissions().readonly())
    {
        return Err(ToolError::new(
            "ACCESS_DENIED",
            "Expected a regular file without links, writable for moves",
        ));
    }
    Ok(file)
}

fn copy_content(
    source: &mut File,
    destination: &mut impl Write,
    limit: u64,
) -> ToolResult<(u64, String)> {
    let mut bytes = 0u64;
    let mut hash = Sha256::new();
    let mut buffer = [0; 64 * 1024];
    loop {
        let count = source.read(&mut buffer).map_err(ToolError::io)?;
        if count == 0 {
            break;
        }
        bytes += count as u64;
        if bytes > limit {
            return Err(ToolError::new(
                "FILE_TOO_LARGE",
                "Transfer exceeds the configured byte limit",
            ));
        }
        destination
            .write_all(&buffer[..count])
            .map_err(ToolError::io)?;
        hash.update(&buffer[..count]);
    }
    Ok((bytes, format!("{:x}", hash.finalize())))
}

fn bytes_limit(limit: Option<i64>) -> ToolResult<u64> {
    let limit = limit.unwrap_or(104_857_600);
    if (1..=MAX_BYTES as i64).contains(&limit) {
        Ok(limit as u64)
    } else {
        Err(ToolError::invalid(
            "maxTotalBytes must be between 1 and 1073741824",
        ))
    }
}

fn install(temp: tempfile::NamedTempFile, path: &Path, overwrite: bool) -> ToolResult<()> {
    temp.as_file().sync_all().map_err(ToolError::io)?;
    let result = if overwrite {
        temp.persist(path)
    } else {
        temp.persist_noclobber(path)
    };
    result.map_err(|error| ToolError::io(error.error))?;
    Ok(())
}

fn modified(path: &Path) -> ToolResult<Option<String>> {
    Ok(timestamp(
        metadata(path)?.and_then(|meta| meta.modified().ok()),
    ))
}

fn rename_handle(file: &File, path: &Path, overwrite: bool) -> windows::core::Result<()> {
    let name: Vec<u16> = path.as_os_str().encode_wide().collect();
    let offset = std::mem::offset_of!(FILE_RENAME_INFO, FileName);
    let length = name.len() * std::mem::size_of::<u16>();
    // Keep a trailing UTF-16 NUL even when the name ends on an allocation
    // boundary. FileNameLength counts only the path bytes.
    let size = (offset + length + std::mem::size_of::<u16>())
        .max(std::mem::size_of::<FILE_RENAME_INFO>());
    let mut buffer = vec![0usize; size.div_ceil(std::mem::size_of::<usize>())];
    let info = buffer.as_mut_ptr().cast::<FILE_RENAME_INFO>();
    unsafe {
        (*info).Anonymous.Flags = u32::from(overwrite);
        (*info).FileNameLength = length as u32;
        let name_ptr = buffer.as_mut_ptr().cast::<u8>().add(offset).cast::<u16>();
        std::ptr::copy_nonoverlapping(name.as_ptr(), name_ptr, name.len());
        SetFileInformationByHandle(
            HANDLE(file.as_raw_handle()),
            FileRenameInfo,
            info.cast(),
            size as u32,
        )
    }
}

fn mark_deleted(file: &File) -> windows::core::Result<()> {
    let disposition = FILE_DISPOSITION_INFO { DeleteFile: true };
    unsafe {
        SetFileInformationByHandle(
            HANDLE(file.as_raw_handle()),
            FileDispositionInfo,
            (&disposition as *const FILE_DISPOSITION_INFO).cast(),
            std::mem::size_of::<FILE_DISPOSITION_INFO>() as u32,
        )
    }
}

fn os(error: windows::core::Error) -> ToolError {
    ToolError::io(io::Error::from_raw_os_error(error.code().0 & 0xffff))
}

struct Tree {
    max_bytes: u64,
    max_entries: usize,
    files: usize,
    directories: usize,
    bytes: u64,
}

impl Tree {
    fn new(max_bytes: u64, max_entries: usize) -> Self {
        Self {
            max_bytes,
            max_entries,
            files: 0,
            directories: 0,
            bytes: 0,
        }
    }

    fn visit(
        &mut self,
        workspaces: &Workspaces,
        source: &Path,
        target: &Path,
        staging: Option<&Path>,
        depth: usize,
    ) -> ToolResult<()> {
        if depth > 64 {
            return Err(ToolError::new(
                "FILE_TOO_LARGE",
                "Directory nesting exceeds the transfer limit",
            ));
        }
        let _pin = pin_directory(source).map_err(ToolError::io)?;
        for entry in fs::read_dir(source).map_err(ToolError::io)? {
            let entry = entry.map_err(ToolError::io)?;
            if self.files + self.directories >= self.max_entries {
                return Err(ToolError::new(
                    "FILE_TOO_LARGE",
                    "Directory exceeds the entry limit",
                ));
            }
            let name = entry.file_name();
            let to = target.join(&name);
            let from = entry.path();
            workspaces.check(&from, staging.is_none())?;
            workspaces.check(&to, true)?;
            let meta = metadata(&from)?.ok_or_else(|| {
                ToolError::new(
                    "FILE_NOT_FOUND",
                    "Directory entry was removed during transfer",
                )
            })?;
            let staged = staging.map(|base| base.join(&name));
            if meta.is_dir() {
                if let Some(path) = &staged {
                    fs::create_dir(path).map_err(ToolError::io)?;
                }
                self.directories += 1;
                self.visit(workspaces, &from, &to, staged.as_deref(), depth + 1)?;
            } else {
                let mut file = open_regular(&from, false)?;
                if let Some(path) = staged {
                    let mut dest = OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .open(path)
                        .map_err(ToolError::io)?;
                    let (copied, _) =
                        copy_content(&mut file, &mut dest, self.max_bytes - self.bytes)?;
                    dest.sync_all().map_err(ToolError::io)?;
                    self.bytes += copied;
                }
                self.files += 1;
            }
        }
        Ok(())
    }
}

#[test]
fn rename_preserves_exact_name_at_each_alignment() {
    let dir = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    for n in 1..=8 {
        let src = dir.path().join("source");
        let dst = dir.path().join("x".repeat(n));
        fs::write(&src, b"fixture").unwrap();
        let file = open_regular(&src, true).unwrap();
        rename_handle(&file, &dst, false).unwrap();
        drop(file);
        assert_eq!(fs::read(&dst).unwrap(), b"fixture");
        assert!(!src.exists());
    }
}
