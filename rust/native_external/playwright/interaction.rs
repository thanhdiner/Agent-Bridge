use std::path::PathBuf;

use rmcp::{ErrorData, model::JsonObject};
use serde::Deserialize;
use serde_json::json;

use crate::{
    native_external::chrome_devtools::{MouseButton, PlaywrightEdit},
    tools::ToolResult,
};

use super::super::{args, unknown_tool};
use super::{Response, Session, error, snapshot};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Click {
    #[serde(rename = "element")]
    _element: Option<String>,
    target: String,
    #[serde(default)]
    double_click: bool,
    #[serde(default)]
    button: MouseButton,
    #[serde(default)]
    modifiers: Vec<Modifier>,
}

#[derive(Clone, Copy, Deserialize)]
enum Modifier {
    Alt,
    Control,
    ControlOrMeta,
    Meta,
    Shift,
}

impl Modifier {
    fn key(self) -> &'static str {
        match self {
            Self::Alt => "Alt",
            Self::Control | Self::ControlOrMeta => "Control",
            Self::Meta => "Meta",
            Self::Shift => "Shift",
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Drag {
    #[serde(rename = "startElement")]
    _start_element: Option<String>,
    start_target: String,
    #[serde(rename = "endElement")]
    _end_element: Option<String>,
    end_target: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct FillForm {
    fields: Vec<Field>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Field {
    #[serde(rename = "element")]
    _element: Option<String>,
    #[serde(rename = "name")]
    _name: String,
    target: String,
    #[serde(rename = "type")]
    kind: FieldType,
    value: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum FieldType {
    Textbox,
    Checkbox,
    Radio,
    Combobox,
    Slider,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Evaluate {
    #[serde(rename = "element")]
    _element: Option<String>,
    target: Option<String>,
    function: String,
    filename: Option<PathBuf>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Evaluation {
    is_function: bool,
    output: String,
}

pub(super) enum Action {
    Click(Click),
    Drag(Drag),
    FillForm(FillForm),
    Evaluate(Evaluate),
}

impl Action {
    pub(super) fn parse(name: &str, input: JsonObject) -> Result<Self, ErrorData> {
        match name {
            "browser_click" => Ok(Self::Click(args(input)?)),
            "browser_drag" => Ok(Self::Drag(args(input)?)),
            "browser_fill_form" => Ok(Self::FillForm(args(input)?)),
            "browser_evaluate" => Ok(Self::Evaluate(args(input)?)),
            _ => Err(unknown_tool()),
        }
    }

    pub(super) async fn run(self, session: &mut Session) -> ToolResult<Response> {
        let page = session.current().await?.id;
        let response = match self {
            Self::Click(input) => {
                let uid = session.target_uid(page, &input.target).await?;
                let count = if input.double_click { 2 } else { 1 };
                let modifiers = input
                    .modifiers
                    .into_iter()
                    .map(|modifier| modifier.key().to_owned())
                    .collect::<Vec<_>>();
                let code = format!(
                    "await {}.{}({});",
                    locator(&input.target),
                    if input.double_click {
                        "dblclick"
                    } else {
                        "click"
                    },
                    json!({"button": input.button.name(), "modifiers": modifiers})
                );
                session
                    .frontend
                    .playwright_edit_at(
                        &session.endpoint,
                        page,
                        uid,
                        PlaywrightEdit::Click {
                            count,
                            button: input.button,
                            modifiers,
                        },
                    )
                    .await?;
                Response::default().code(code)
            }
            Self::Drag(input) => {
                let from = session.target_uid(page, &input.start_target).await?;
                let to = session.target_uid(page, &input.end_target).await?;
                session
                    .chrome("drag", json!({"pageId":page,"from_uid":from,"to_uid":to}))
                    .await?;
                Response::default().code(format!(
                    "await {}.dragTo({});",
                    locator(&input.start_target),
                    locator(&input.end_target)
                ))
            }
            Self::FillForm(input) => {
                let mut lines = Vec::new();
                for field in input.fields {
                    let uid = session.target_uid(page, &field.target).await?;
                    let (edit, action) = match field.kind {
                        FieldType::Textbox | FieldType::Slider => (
                            PlaywrightEdit::Type {
                                text: field.value.clone(),
                                slowly: false,
                                submit: false,
                            },
                            format!("fill({})", json!(field.value)),
                        ),
                        FieldType::Checkbox | FieldType::Radio => {
                            let checked = field.value == "true";
                            (
                                PlaywrightEdit::Check(checked),
                                if checked {
                                    "check()".into()
                                } else {
                                    "uncheck()".into()
                                },
                            )
                        }
                        FieldType::Combobox => (
                            PlaywrightEdit::SelectLabel(field.value.clone()),
                            format!("selectOption({})", json!({"label":field.value})),
                        ),
                    };
                    session
                        .frontend
                        .playwright_edit_at(&session.endpoint, page, uid, edit)
                        .await?;
                    lines.push(format!("await {}.{action};", locator(&field.target)));
                    session.refresh_dialog(page).await;
                    if session.modal.is_some() {
                        return session
                            .snapshot(
                                Response::default().code(lines.join("\n")),
                                snapshot::Args::default(),
                            )
                            .await;
                    }
                }
                return Ok(Response::default().code(lines.join("\n")));
            }
            Self::Evaluate(input) => {
                let uid = match input.target.as_deref().filter(|target| !target.is_empty()) {
                    Some(target) => Some(session.target_uid(page, target).await?),
                    None => None,
                };
                let result = session
                    .frontend
                    .playwright_evaluate_at(&session.endpoint, page, uid, input.function.clone())
                    .await?;
                session.refresh_dialog(page).await;
                if session.modal.is_some() {
                    return session
                        .snapshot(Response::default(), snapshot::Args::default())
                        .await;
                }
                let data = result
                    .content
                    .first()
                    .and_then(|content| content.as_text())
                    .ok_or_else(|| error("Chrome returned no evaluation result"))?;
                let evaluation: Evaluation = serde_json::from_str(&data.text)
                    .map_err(|_| error("Chrome returned an invalid evaluation result"))?;
                let target = input
                    .target
                    .as_deref()
                    .filter(|target| !target.is_empty())
                    .map_or_else(|| "page".to_owned(), locator);
                let expression = if evaluation.is_function {
                    input.function
                } else {
                    format!("() => ({})", input.function)
                };
                return Ok(session
                    .file_result(
                        "Evaluation result",
                        evaluation.output,
                        input.filename.as_deref(),
                    )?
                    .code(format!("await {target}.evaluate({expression});")));
            }
        };
        session.refresh_dialog(page).await;
        session.snapshot(response, snapshot::Args::default()).await
    }
}

fn locator(target: &str) -> String {
    format!("page.locator({})", json!(target))
}
