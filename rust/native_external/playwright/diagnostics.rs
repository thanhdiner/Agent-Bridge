use std::{
    path::PathBuf,
    time::{SystemTime, UNIX_EPOCH},
};

use regex::Regex;
use rmcp::{ErrorData, model::JsonObject};
use serde::Deserialize;

use crate::{
    native_external::chrome_devtools::{
        PlaywrightQuery, PlaywrightReport, output,
        playwright_log_params::{LogLevel, Part},
    },
    tools::ToolResult,
};

use super::super::{args, unknown_tool};
use super::{Response, Session, error};

pub(super) struct Action {
    query: PlaywrightQuery,
    filename: Option<PathBuf>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Console {
    #[serde(default)]
    level: LogLevel,
    #[serde(default)]
    all: bool,
    filename: Option<PathBuf>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Requests {
    #[serde(rename = "static", default)]
    include_static: bool,
    filter: Option<String>,
    #[serde(default)]
    all: bool,
    filename: Option<PathBuf>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    index: f64,
    part: Option<Part>,
    filename: Option<PathBuf>,
}

impl Action {
    pub(super) fn parse(name: &str, input: JsonObject) -> Result<Self, ErrorData> {
        let (query, filename) = match name {
            "browser_console_messages" => {
                let Console {
                    level,
                    all,
                    filename,
                } = args(input)?;
                (PlaywrightQuery::Console { level, all }, filename)
            }
            "browser_network_requests" => {
                let Requests {
                    include_static,
                    filter,
                    all,
                    filename,
                } = args(input)?;
                let filter = filter
                    .filter(|filter| !filter.is_empty())
                    .map(|pattern| Regex::new(&pattern))
                    .transpose()
                    .map_err(|err| {
                        ErrorData::invalid_params(
                            format!("Invalid regular expression: {err}"),
                            None,
                        )
                    })?;
                (
                    PlaywrightQuery::Requests {
                        include_static,
                        filter,
                        all,
                    },
                    filename,
                )
            }
            "browser_network_request" => {
                let Request {
                    index,
                    part,
                    filename,
                } = args(input)?;
                if index.fract() != 0.0 || !(1.0..=9_007_199_254_740_991.0).contains(&index) {
                    return Err(ErrorData::invalid_params(
                        "index must be a positive integer",
                        None,
                    ));
                }
                (
                    PlaywrightQuery::Request {
                        index: index as u64,
                        part,
                    },
                    filename,
                )
            }
            _ => return Err(unknown_tool()),
        };
        Ok(Self { query, filename })
    }

    pub(super) async fn run(self, session: &Session) -> ToolResult<Response> {
        let page = session.current().await?;
        let report = session
            .frontend
            .playwright_diagnostics_at(&session.endpoint, page.id, self.query)
            .await?;
        match report {
            PlaywrightReport::Text(title, body) => {
                session.file_result(title, body, self.filename.as_deref())
            }
            PlaywrightReport::Binary(bytes, extension) => {
                let path = match self.filename {
                    Some(path) => session.save_file(&path, &bytes)?,
                    None => {
                        let now = SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .map_err(|err| error(err.to_string()))?;
                        let path = session
                            .output
                            .join(format!("response-{}.{extension}", now.as_nanos()));
                        output::save_exact_in(&session.output, &path, &bytes)?
                    }
                };
                Ok(Response::result(path.display().to_string()))
            }
            PlaywrightReport::Empty => Ok(Response::default()),
        }
    }
}
