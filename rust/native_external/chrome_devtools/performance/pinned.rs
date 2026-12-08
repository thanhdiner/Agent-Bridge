use std::{
    collections::BTreeMap,
    fs::File,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use serde::Deserialize;
use tokio::{io::AsyncReadExt, process::Command, time::timeout};

const INPUT_LIMIT: u64 = 128 * 1024 * 1024;
const OUTPUT_LIMIT: u64 = 4 * 1024 * 1024;

pub(super) struct Parser {
    node: PathBuf,
    processor: PathBuf,
}

#[derive(Deserialize)]
pub(super) struct Set {
    pub start: Option<f64>,
    pub insights: BTreeMap<String, String>,
}

impl Parser {
    pub(super) fn installed(root: &Path) -> Option<Self> {
        let (node, processor) = crate::external::installed_chrome_trace_parser(root)?;
        Some(Self { node, processor })
    }

    pub(super) async fn analyze(&self, trace: File, frame: &str) -> Result<Vec<Set>, &'static str> {
        if trace
            .metadata()
            .map_err(|_| "cannot inspect the recorded trace")?
            .len()
            > INPUT_LIMIT
        {
            return Err("the recorded trace exceeds the 128 MiB analysis limit");
        }
        let mut command = Command::new(&self.node);
        command
            .env_clear()
            .args([
                "--max-old-space-size=768",
                "--input-type=module",
                "-e",
                include_str!("pinned.mjs"),
                "--",
            ])
            .arg(&self.processor)
            .arg(frame)
            .stdin(Stdio::from(trace))
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        for name in ["SystemRoot", "TEMP", "TMP"] {
            if let Some(value) = std::env::var_os(name) {
                command.env(name, value);
            }
        }
        let mut child = crate::external::managed_command(command)
            .spawn()
            .map_err(|_| "cannot start the installed processor")?;
        timeout(Duration::from_secs(20), async {
            let stdout = child
                .stdout()
                .take()
                .ok_or("cannot read the installed processor")?;
            let mut output = Vec::new();
            stdout
                .take(OUTPUT_LIMIT + 1)
                .read_to_end(&mut output)
                .await
                .map_err(|_| "cannot read the installed processor")?;
            if output.len() as u64 > OUTPUT_LIMIT {
                return Err("the formatted insights exceed the 4 MiB result limit");
            }
            if !child
                .wait()
                .await
                .map_err(|_| "cannot wait for the installed processor")?
                .success()
            {
                return Err("the installed processor could not analyze the recorded trace");
            }
            serde_json::from_slice(&output)
                .map_err(|_| "the installed processor returned an invalid result")
        })
        .await
        .map_err(|_| "the installed processor timed out")?
    }
}
