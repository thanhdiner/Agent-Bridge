mod chrome_devtools;
mod context7;
mod fetch;
mod github;
mod memory;
mod playwright;
mod thinking;

use std::{
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
};

use rmcp::{
    ErrorData,
    model::{CallToolResult, ContentBlock, JsonObject, Tool},
};
use serde::de::DeserializeOwned;
use serde_json::Value;

pub const NAMES: [&str; 5] = [
    "memory",
    "fetch-mcp",
    "sequential-thinking",
    "context7",
    "github-mcp",
];
const JS_MAX_INTEGER: u64 = 9_007_199_254_740_991;

pub enum Provider {
    ChromeDevTools(Box<chrome_devtools::ChromeDevTools>),
    Playwright(Box<playwright::Playwright>),
    Context7,
    Memory(memory::Store),
    Fetch,
    GitHub,
    Thinking(Mutex<thinking::History>),
}

impl Provider {
    pub fn new(
        name: &str,
        root: &Path,
        legacy_memory_entry: Option<PathBuf>,
        config: &crate::external::Config,
        browser: Option<PathBuf>,
        workspaces: &[crate::files::WorkspaceConfig],
    ) -> Option<Self> {
        match name {
            "chrome-devtools" if config.native_chrome_dev_tools || config.hybrid_browsers => {
                Some(Self::ChromeDevTools(Box::new(
                    chrome_devtools::ChromeDevTools::new(root, !config.hybrid_browsers),
                )))
            }
            "playwright" if config.native_playwright || config.hybrid_browsers => {
                Some(Self::Playwright(Box::new(playwright::Playwright::new(
                    browser,
                    workspaces.to_vec(),
                    config.playwright_profile.clone().unwrap_or_default(),
                ))))
            }
            "context7" => Some(Self::Context7),
            "memory" => Some(Self::Memory(memory::Store::new(root, legacy_memory_entry))),
            "fetch-mcp" => Some(Self::Fetch),
            "github-mcp" => Some(Self::GitHub),
            "sequential-thinking" => Some(Self::Thinking(Mutex::default())),
            _ => None,
        }
    }

    fn name(&self) -> &'static str {
        match self {
            Self::ChromeDevTools(_) => "chrome-devtools",
            Self::Playwright(_) => "playwright",
            Self::Context7 => "context7",
            Self::Memory(_) => "memory",
            Self::Fetch => "fetch-mcp",
            Self::GitHub => "github-mcp",
            Self::Thinking(_) => "sequential-thinking",
        }
    }

    pub fn tools(&self) -> Vec<Tool> {
        catalog()
            .iter()
            .filter(|tool| {
                tool.name
                    .split_once('.')
                    .is_some_and(|(provider, _)| provider == self.name())
            })
            .cloned()
            .collect()
    }

    pub async fn call(&self, tool: &str, args: JsonObject) -> Result<CallToolResult, ErrorData> {
        match (self, tool) {
            (Self::ChromeDevTools(chrome), _) => chrome.call(tool, args).await,
            (Self::Playwright(playwright), _) => playwright.call(tool, args).await,
            (Self::Context7, _) => context7::call(tool, args).await,
            (Self::Memory(store), _) => {
                let store = store.clone();
                let tool = tool.to_owned();
                tokio::task::spawn_blocking(move || store.call(&tool, args))
                    .await
                    .map_err(|error| ErrorData::internal_error(error.to_string(), None))?
            }
            (Self::Fetch, "fetch") => fetch::call(args).await,
            (Self::GitHub, _) => github::call(tool, args).await,
            (Self::Thinking(history), "sequentialthinking") => thinking::call(history, args),
            _ => Err(unknown_tool()),
        }
    }

    pub(crate) async fn hybrid_target(
        &self,
        args: &JsonObject,
    ) -> crate::tools::ToolResult<BrowserTarget> {
        match self {
            Self::ChromeDevTools(chrome) => {
                let page = args
                    .get("pageId")
                    .and_then(Value::as_f64)
                    .filter(|id| *id > 0.0 && id.fract() == 0.0 && *id <= JS_MAX_INTEGER as f64)
                    .ok_or_else(|| {
                        crate::tools::ToolError::invalid("Provide a positive Chrome pageId")
                    })?;
                chrome
                    .hybrid_target(crate::chrome::profile_endpoint, Some(page), true)
                    .await
            }
            Self::Playwright(playwright) => playwright.hybrid_target().await,
            _ => unreachable!("only browser providers are hybrid"),
        }
    }

    pub(crate) async fn hybrid_browser_running(&self) -> bool {
        match self {
            Self::Playwright(playwright) => playwright.hybrid_browser_running().await,
            _ => true,
        }
    }
}

#[derive(PartialEq, Eq)]
pub(crate) struct BrowserTarget {
    pub endpoint: String,
    pub target_id: String,
    pub playwright_context: Option<PlaywrightContext>,
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct PlaywrightContext {
    pub id: String,
    pub isolated: bool,
    pub scoped: bool,
}

pub(crate) fn read_hybrid_playwright_script(
    root: &Path,
    filename: &Path,
) -> crate::tools::ToolResult<String> {
    let file =
        chrome_devtools::output::open_input_in(root, &root.join(filename)).map_err(|error| {
            if error.code() == "ACCESS_DENIED" {
                crate::tools::ToolError::invalid(
                    "Playwright filename must stay inside the provider's working directory",
                )
            } else {
                error
            }
        })?;
    String::from_utf8(file.read_script(1024 * 1024)?)
        .map_err(|_| crate::tools::ToolError::invalid("Playwright source must be UTF-8"))
}

fn catalog() -> &'static [Tool] {
    static TOOLS: OnceLock<Vec<Tool>> = OnceLock::new();
    TOOLS.get_or_init(|| {
        let mut tools: Vec<Tool> =
            serde_json::from_str(include_str!("catalog.json")).expect("native provider schemas");
        let github: Vec<Tool> = serde_json::from_str(include_str!("github_catalog.json"))
            .expect("GitHub provider schemas");
        tools.extend(github);
        let chrome: Vec<Tool> = serde_json::from_str(include_str!("chrome_catalog.json"))
            .expect("Chrome DevTools provider schemas");
        tools.extend(chrome);
        let playwright: Vec<Tool> = serde_json::from_str(include_str!("playwright_catalog.json"))
            .expect("Playwright provider schemas");
        tools.extend(playwright);
        tools
    })
}

fn args<T: DeserializeOwned>(args: JsonObject) -> Result<T, ErrorData> {
    serde_json::from_value(Value::Object(args))
        .map_err(|error| ErrorData::invalid_params(error.to_string(), None))
}

fn unknown_tool() -> ErrorData {
    ErrorData::invalid_params("External provider does not advertise this tool", None)
}

pub(crate) fn failure(error: impl std::fmt::Display) -> CallToolResult {
    CallToolResult::error(vec![ContentBlock::text(error.to_string())])
}
