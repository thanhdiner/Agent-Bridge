mod keyboard;
mod transfer;

use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};
use tokio::time::{Instant, sleep, timeout};

use crate::{
    chrome::Connection,
    tools::{ToolError, ToolResult},
};

use super::{
    browser_error,
    navigation::PendingDialog,
    page::{self, Frame},
    required,
    snapshot::Snapshots,
};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Click {
    page_id: f64,
    uid: String,
    #[serde(default)]
    dbl_click: bool,
    #[serde(default)]
    include_snapshot: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Hover {
    page_id: f64,
    uid: String,
    #[serde(default)]
    include_snapshot: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Drag {
    #[serde(rename = "pageId")]
    page_id: f64,
    from_uid: String,
    to_uid: String,
    #[serde(default, rename = "includeSnapshot")]
    include_snapshot: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Press {
    page_id: f64,
    key: String,
    #[serde(default)]
    include_snapshot: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Type {
    page_id: f64,
    text: String,
    submit_key: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Fill {
    page_id: f64,
    uid: String,
    value: String,
    #[serde(default)]
    include_snapshot: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct FillForm {
    page_id: f64,
    elements: Vec<FormEntry>,
    #[serde(default)]
    include_snapshot: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FormEntry {
    uid: String,
    value: String,
}

pub(super) enum Action {
    Click(Click),
    Drag(Drag),
    Hover(Hover),
    Press(Press),
    Type(Type),
    Fill(Fill),
    FillForm(FillForm),
    Upload(transfer::Upload),
    PlaywrightEvaluate {
        page_id: u64,
        uid: Option<String>,
        expression: String,
    },
    PlaywrightEdit {
        page_id: u64,
        uid: String,
        edit: PlaywrightEdit,
    },
}

pub(in crate::native_external) enum PlaywrightEdit {
    Type {
        text: String,
        slowly: bool,
        submit: bool,
    },
    Select(Vec<String>),
    SelectLabel(String),
    Drop {
        files: Vec<Value>,
        data: serde_json::Map<String, Value>,
    },
    Check(bool),
    Click {
        count: u8,
        button: MouseButton,
        modifiers: Vec<String>,
    },
}

#[derive(Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(in crate::native_external) enum MouseButton {
    #[default]
    Left,
    Right,
    Middle,
}

impl MouseButton {
    pub(in crate::native_external) fn name(self) -> &'static str {
        match self {
            Self::Left => "left",
            Self::Right => "right",
            Self::Middle => "middle",
        }
    }

    fn mask(self) -> u8 {
        match self {
            Self::Left => 1,
            Self::Right => 2,
            Self::Middle => 4,
        }
    }
}

pub(super) struct Outcome {
    pub notice: String,
    pub snapshot: bool,
    pub dialog: Option<PendingDialog>,
}

pub(super) struct InputSession<'a> {
    connection: &'a mut Connection,
    root: String,
    dialog: Option<String>,
    release_keys: Vec<Value>,
    release_mouse: Option<Value>,
    filling_uid: Option<String>,
    chooser: Option<(String, Value)>,
}

impl Action {
    pub(super) fn page_id(&self) -> f64 {
        match self {
            Self::Click(args) => args.page_id,
            Self::Drag(args) => args.page_id,
            Self::Hover(args) => args.page_id,
            Self::Press(args) => args.page_id,
            Self::Type(args) => args.page_id,
            Self::Fill(args) => args.page_id,
            Self::FillForm(args) => args.page_id,
            Self::Upload(args) => args.page_id,
            Self::PlaywrightEdit { page_id, .. } | Self::PlaywrightEvaluate { page_id, .. } => {
                *page_id as f64
            }
        }
    }

    pub(super) async fn execute(
        self,
        connection: &mut Connection,
        snapshots: &Snapshots,
        target: &str,
    ) -> ToolResult<Outcome> {
        let key = match &self {
            Self::Press(args) => Some(keyboard::Sequence::parse(&args.key)?),
            Self::Type(args) => {
                if let Some(submit) = args.submit_key.as_deref().filter(|key| !key.is_empty()) {
                    keyboard::validate(submit)?;
                }
                None
            }
            _ => None,
        };
        let root = connection.attach(target).await?;
        let mut session = InputSession {
            connection,
            root,
            dialog: None,
            release_keys: Vec::new(),
            release_mouse: None,
            filling_uid: None,
            chooser: None,
        };
        let result = timeout(Duration::from_secs(45), async {
            let frames = page::frames(session.connection, &session.root).await?;
            session.dispatch("Page.enable", json!({})).await?;
            let (notice, snapshot) = self
                .perform(&mut session, &frames, snapshots, target, key.as_ref())
                .await?;
            session.settle().await?;
            Ok::<_, ToolError>((notice, snapshot))
        })
        .await
        .unwrap_or_else(|_| {
            Err(ToolError::new(
                "COMMAND_TIMEOUT",
                "Chrome input did not complete",
            ))
        });
        if let Some(kind) = session.dialog.take() {
            let notice = format!(
                "{} Call handle_dialog for this tab.",
                self.dialog_notice(key.as_ref(), session.filling_uid.as_deref())
            );
            let cleanup = session
                .release_keys
                .into_iter()
                .map(|params| ("Input.dispatchKeyEvent", params))
                .chain(
                    session
                        .release_mouse
                        .take()
                        .map(|params| ("Input.dispatchMouseEvent", params)),
                )
                .collect();
            let dialog = PendingDialog::opened_by_input(session.root, kind, cleanup);
            return Ok(Outcome {
                notice,
                snapshot: false,
                dialog: Some(dialog),
            });
        }
        if !session.release_keys.is_empty() {
            let _ = timeout(Duration::from_secs(2), session.release_keyboard()).await;
        }
        if let Some(mouse_up) = session.release_mouse.take() {
            let _ = timeout(
                Duration::from_secs(2),
                session.dispatch("Input.dispatchMouseEvent", mouse_up),
            )
            .await;
        }
        let cleanup = session.connection.detach(&session.root).await;
        let (notice, snapshot) = result?;
        cleanup?;
        Ok(Outcome {
            notice,
            snapshot,
            dialog: None,
        })
    }

    async fn perform(
        &self,
        session: &mut InputSession<'_>,
        frames: &[Frame],
        snapshots: &Snapshots,
        target: &str,
        parsed_key: Option<&keyboard::Sequence>,
    ) -> ToolResult<(String, bool)> {
        let result = match self {
            Self::Click(args) => {
                let element =
                    Element::from_uid(session, frames, snapshots, target, &args.uid).await?;
                let count = if args.dbl_click { 2 } else { 1 };
                let option = count == 1
                    && element
                        .run(session, SELECT_OPTION, Vec::new(), true)
                        .await?
                        == true;
                if !option {
                    let point = element.point(session, frames, true).await?;
                    session.move_mouse(point).await?;
                    session.click_at(point, count).await?;
                }
                let verb = if args.dbl_click {
                    "double clicked"
                } else {
                    "clicked"
                };
                (
                    format!("Successfully {verb} on the element"),
                    args.include_snapshot,
                )
            }
            Self::Drag(args) => {
                drag(session, frames, snapshots, target, args).await?;
                (
                    "Successfully dragged an element".into(),
                    args.include_snapshot,
                )
            }
            Self::Hover(args) => {
                let element =
                    Element::from_uid(session, frames, snapshots, target, &args.uid).await?;
                let point = element.point(session, frames, false).await?;
                session.move_mouse(point).await?;
                (
                    "Successfully hovered over the element".into(),
                    args.include_snapshot,
                )
            }
            Self::Press(args) => {
                let keys = parsed_key.expect("validated key sequence");
                keys.dispatch(session).await?;
                (
                    format!("Successfully pressed key: {}", keys.label()),
                    args.include_snapshot,
                )
            }
            Self::Type(args) => {
                keyboard::type_text(session, &args.text).await?;
                if let Some(submit) = args.submit_key.as_deref().filter(|key| !key.is_empty()) {
                    keyboard::press_single(session, submit).await?;
                }
                (format!("Typed text {}", typed_label(args)), false)
            }
            Self::Fill(args) => {
                fill(session, frames, snapshots, target, &args.uid, &args.value).await?;
                (
                    "Successfully filled out the element".into(),
                    args.include_snapshot,
                )
            }
            Self::FillForm(args) => {
                for entry in &args.elements {
                    fill(session, frames, snapshots, target, &entry.uid, &entry.value).await?;
                }
                (
                    "Successfully filled out the form".into(),
                    args.include_snapshot,
                )
            }
            Self::Upload(args) => (
                args.execute(session, frames, snapshots, target).await?,
                args.include_snapshot,
            ),
            Self::PlaywrightEvaluate {
                uid, expression, ..
            } => {
                let root = frames
                    .first()
                    .ok_or_else(|| browser_error("Chrome returned no page frame"))?;
                let attached = uid
                    .as_deref()
                    .map(|uid| snapshots.element(target, uid, frames))
                    .transpose()?;
                let frame = attached.map_or(root, |(frame, _)| frame);
                let context =
                    page::main_context(session.connection, &frame.session, &frame.id).await?;
                if frame.session != session.root {
                    session
                        .send(&frame.session, "Page.enable", json!({}))
                        .await?;
                }
                let mut arguments = vec![json!({"value":expression})];
                if let Some((_, backend)) = attached {
                    let node = session
                        .send(
                            &frame.session,
                            "DOM.resolveNode",
                            json!({
                                "backendNodeId":backend,"executionContextId":context
                            }),
                        )
                        .await?;
                    arguments.push(json!({"objectId":required(&node["object"], "objectId")?}));
                }
                let reply = session.send(&frame.session, "Runtime.callFunctionOn", json!({
                    "executionContextId":context, "functionDeclaration":PLAYWRIGHT_EVALUATE,
                    "arguments":arguments,"awaitPromise":true,"returnByValue":true,"userGesture":true
                })).await?;
                let result = super::evaluate::script_result(&reply)?;
                (required(result, "value")?.to_owned(), false)
            }
            Self::PlaywrightEdit { uid, edit, .. } => {
                let element = Element::from_uid(session, frames, snapshots, target, uid).await?;
                match edit {
                    PlaywrightEdit::Select(values) => {
                        element
                            .run(
                                session,
                                PLAYWRIGHT_SELECT,
                                vec![json!(values), json!(false)],
                                true,
                            )
                            .await?;
                    }
                    PlaywrightEdit::SelectLabel(label) => {
                        element
                            .run(
                                session,
                                PLAYWRIGHT_SELECT,
                                vec![json!([label]), json!(true)],
                                true,
                            )
                            .await?;
                    }
                    PlaywrightEdit::Drop { files, data } => {
                        element.point(session, frames, false).await?;
                        element
                            .run(
                                session,
                                PLAYWRIGHT_DROP,
                                vec![json!(files), json!(data)],
                                true,
                            )
                            .await?;
                    }
                    PlaywrightEdit::Check(checked) => {
                        let current = element.run(session, CHECKED, Vec::new(), false).await?;
                        if current != *checked {
                            if !checked
                                && current == true
                                && element
                                    .run(
                                        session,
                                        "function() { return this.type === 'radio'; }",
                                        Vec::new(),
                                        false,
                                    )
                                    .await?
                                    == true
                            {
                                return Err(browser_error("Radio buttons cannot be unchecked"));
                            }
                            let point = element.point(session, frames, true).await?;
                            session.move_mouse(point).await?;
                            session.click_at(point, 1).await?;
                            if element.run(session, CHECKED, Vec::new(), false).await? != *checked {
                                return Err(browser_error(
                                    "Clicking the element did not change its checked state",
                                ));
                            }
                        }
                    }
                    PlaywrightEdit::Click {
                        count,
                        button,
                        modifiers,
                    } => {
                        let point = element.point(session, frames, true).await?;
                        let mask = if modifiers.is_empty() {
                            0
                        } else {
                            keyboard::Sequence::parse(&modifiers.join("+"))?
                                .hold(session)
                                .await?
                        };
                        session
                            .dispatch(
                                "Input.dispatchMouseEvent",
                                json!({
                                    "type":"mouseMoved","x":point.x,"y":point.y,"modifiers":mask
                                }),
                            )
                            .await?;
                        for click in 1..=*count {
                            session.mouse_down_with(point, click, *button, mask).await?;
                            session.mouse_up().await?;
                        }
                        session.release_keyboard().await?;
                    }
                    PlaywrightEdit::Type {
                        text,
                        slowly,
                        submit,
                    } => {
                        let direct = element
                            .run(
                                session,
                                PLAYWRIGHT_FOCUS,
                                vec![json!(text), json!(slowly)],
                                true,
                            )
                            .await?;
                        if *slowly {
                            keyboard::type_text(session, text).await?;
                        } else if direct != true {
                            if text.is_empty() {
                                keyboard::press_single(session, "Delete").await?;
                            } else {
                                session
                                    .dispatch("Input.insertText", json!({"text":text}))
                                    .await?;
                            }
                        }
                        if *submit {
                            keyboard::press_single(session, "Enter").await?;
                        }
                    }
                }
                ("Updated the form control.".into(), false)
            }
        };
        Ok(result)
    }

    fn dialog_notice(
        &self,
        parsed_key: Option<&keyboard::Sequence>,
        filling_uid: Option<&str>,
    ) -> String {
        match self {
            Self::Click(args) if args.dbl_click => {
                "The element was double clicked and it opened a dialog.".into()
            }
            Self::Click(_) => "The element was clicked and it opened a dialog.".into(),
            Self::Drag(_) => "The element was dragged and it opened a dialog.".into(),
            Self::Hover(_) => "The element was hovered and it opened a dialog.".into(),
            Self::Press(_) => format!(
                "Pressing the key {} opened a dialog.",
                parsed_key.expect("parsed key").label()
            ),
            Self::Type(args) => format!("Typing text {} opened a dialog.", typed_label(args)),
            Self::Fill(_) => "The element was filled out and it opened a dialog.".into(),
            Self::FillForm(args) => {
                let remaining = args.elements.last().map(|entry| entry.uid.as_str()) != filling_uid;
                let tail = if remaining {
                    " The remaining elements were not filled out."
                } else {
                    ""
                };
                format!(
                    "Filling out the element with uid {} opened a dialog.{tail}",
                    filling_uid.unwrap_or("unknown")
                )
            }
            Self::Upload(_) => "Uploading the file opened a dialog.".into(),
            Self::PlaywrightEdit { .. } => "The action opened a dialog.".into(),
            Self::PlaywrightEvaluate { .. } => "Evaluating JavaScript opened a dialog.".into(),
        }
    }
}

async fn drag(
    session: &mut InputSession<'_>,
    frames: &[Frame],
    snapshots: &Snapshots,
    target: &str,
    args: &Drag,
) -> ToolResult<()> {
    let source = Element::from_uid(session, frames, snapshots, target, &args.from_uid).await?;
    let destination = Element::from_uid(session, frames, snapshots, target, &args.to_uid).await?;
    destination.point(session, frames, false).await?;
    let start = source.point(session, frames, true).await?;
    session.move_mouse(start).await?;
    let start = source.current_point(session, frames, true).await?;
    let needs_scroll = destination
        .current_point(session, frames, false)
        .await
        .is_err();
    session.mouse_down(start, 1).await?;
    if needs_scroll {
        // Chrome needs to start the drag before scrolling its source out of view.
        let x = if start.x > 12.0 {
            start.x - 12.0
        } else {
            start.x + 12.0
        };
        session.drag_mouse(Point { x, y: start.y }).await?;
    }
    let end = destination.point(session, frames, false).await?;
    // Chromium starts the drag on a move after mouse down. Further moves target
    // the drop area with the original browser drag data.
    for progress in [0.5, 1.0, 1.0] {
        let x = start.x + (end.x - start.x) * progress;
        let y = start.y + (end.y - start.y) * progress;
        session.drag_mouse(Point { x, y }).await?;
    }
    sleep(Duration::from_millis(50)).await;
    session.mouse_up().await
}

async fn fill(
    session: &mut InputSession<'_>,
    frames: &[Frame],
    snapshots: &Snapshots,
    target: &str,
    uid: &str,
    value: &str,
) -> ToolResult<()> {
    let element = Element::from_uid(session, frames, snapshots, target, uid).await?;
    session.filling_uid = Some(uid.into());
    session
        .send(
            &element.frame.session,
            "DOM.scrollIntoViewIfNeeded",
            json!({"backendNodeId":element.backend}),
        )
        .await?;
    let response = element
        .run(session, PREPARE_FILL, vec![json!(value)], true)
        .await?;
    match response["action"].as_str() {
        Some("type") => keyboard::type_text(session, required(&response, "text")?).await?,
        Some("click") => {
            let point = element.point(session, frames, true).await?;
            session.move_mouse(point).await?;
            session.click_at(point, 1).await?;
        }
        Some("done") => {}
        _ => return Err(browser_error("Chrome did not prepare the form control")),
    }
    Ok(())
}

fn typed_label(args: &Type) -> String {
    match args.submit_key.as_deref().filter(|key| !key.is_empty()) {
        Some(key) => format!("\"{} + {key}\"", args.text),
        None => format!("\"{}\"", args.text),
    }
}

impl InputSession<'_> {
    async fn dispatch(&mut self, method: &str, params: Value) -> ToolResult<Value> {
        let root = self.root.clone();
        self.send(&root, method, params).await
    }

    async fn send(&mut self, session: &str, method: &str, params: Value) -> ToolResult<Value> {
        if self.dialog.is_some() {
            return Err(browser_error("Chrome input opened a dialog"));
        }
        let id = self
            .connection
            .request(method, params, Some(session))
            .await?;
        loop {
            let message = self.connection.receive().await?;
            self.observe(&message)?;
            if message["id"] == id {
                return Connection::response(message);
            }
        }
    }

    fn observe(&mut self, message: &Value) -> ToolResult<()> {
        match message["method"].as_str() {
            Some("Page.javascriptDialogOpening") if message["sessionId"] == self.root => {
                self.dialog = Some(
                    message["params"]["type"]
                        .as_str()
                        .unwrap_or("JavaScript")
                        .into(),
                );
                return Err(browser_error("Chrome input opened a dialog"));
            }
            Some("Page.fileChooserOpened") => {
                if let Some(session) = message["sessionId"].as_str() {
                    self.chooser = Some((session.into(), message["params"].clone()));
                }
            }
            _ => {}
        }
        Ok(())
    }

    async fn settle(&mut self) -> ToolResult<()> {
        let reply = timeout(
            Duration::from_secs(3),
            self.dispatch(
                "Runtime.evaluate",
                json!({
                    "expression":SETTLE_DOM, "awaitPromise":true, "returnByValue":true
                }),
            ),
        )
        .await;
        match reply {
            Ok(Err(error))
                if self.dialog.is_some() || error.code() == "CHROME_CONNECTION_CLOSED" =>
            {
                Err(error)
            }
            _ => Ok(()),
        }
    }

    async fn release_keyboard(&mut self) -> ToolResult<()> {
        while !self.release_keys.is_empty() {
            let event = self.release_keys[0].clone();
            self.dispatch("Input.dispatchKeyEvent", event).await?;
            self.release_keys.remove(0);
        }
        Ok(())
    }

    async fn move_mouse(&mut self, point: Point) -> ToolResult<()> {
        self.dispatch(
            "Input.dispatchMouseEvent",
            json!({"type":"mouseMoved","x":point.x,"y":point.y}),
        )
        .await?;
        Ok(())
    }

    async fn click_at(&mut self, point: Point, count: u8) -> ToolResult<()> {
        for click_count in 1..=count {
            self.mouse_down(point, click_count).await?;
            self.mouse_up().await?;
        }
        Ok(())
    }

    async fn drag_mouse(&mut self, point: Point) -> ToolResult<()> {
        self.release_mouse = Some(mouse_release(point, 1));
        self.dispatch(
            "Input.dispatchMouseEvent",
            json!({
                "type":"mouseMoved","x":point.x,"y":point.y,"button":"left","buttons":1
            }),
        )
        .await?;
        Ok(())
    }

    async fn mouse_down(&mut self, point: Point, click_count: u8) -> ToolResult<()> {
        self.mouse_down_with(point, click_count, MouseButton::Left, 0)
            .await
    }

    async fn mouse_down_with(
        &mut self,
        point: Point,
        click_count: u8,
        button: MouseButton,
        modifiers: u8,
    ) -> ToolResult<()> {
        let mut event = mouse_release(point, click_count);
        event["button"] = json!(button.name());
        event["modifiers"] = json!(modifiers);
        self.release_mouse = Some(event.clone());
        event["type"] = json!("mousePressed");
        event["buttons"] = json!(button.mask());
        self.dispatch("Input.dispatchMouseEvent", event).await?;
        Ok(())
    }

    async fn mouse_up(&mut self) -> ToolResult<()> {
        let released = self.release_mouse.take().expect("the mouse is down");
        self.dispatch("Input.dispatchMouseEvent", released).await?;
        Ok(())
    }
}

fn mouse_release(point: Point, count: u8) -> Value {
    json!({
        "type":"mouseReleased","x":point.x,"y":point.y,"button":"left","buttons":0,"clickCount":count
    })
}

#[derive(Clone, Copy, Deserialize)]
struct Point {
    x: f64,
    y: f64,
}

struct Element<'a> {
    frame: &'a Frame,
    backend: i64,
    object: String,
}

impl<'a> Element<'a> {
    async fn from_uid(
        session: &mut InputSession<'_>,
        frames: &'a [Frame],
        snapshots: &Snapshots,
        target: &str,
        uid: &str,
    ) -> ToolResult<Self> {
        let (frame, backend) = snapshots.element(target, uid, frames)?;
        Self::resolve(session, frame, backend).await
    }

    async fn resolve(
        session: &mut InputSession<'_>,
        frame: &'a Frame,
        backend: i64,
    ) -> ToolResult<Self> {
        let context = frame.isolated_context(session.connection).await?;
        let resolved = session
            .send(
                &frame.session,
                "DOM.resolveNode",
                json!({
                    "backendNodeId":backend,"executionContextId":context
                }),
            )
            .await?;
        let object = required(&resolved["object"], "objectId")?.to_owned();
        Ok(Self {
            frame,
            backend,
            object,
        })
    }

    async fn run(
        &self,
        session: &mut InputSession<'_>,
        function: &str,
        args: Vec<Value>,
        user_gesture: bool,
    ) -> ToolResult<Value> {
        let reply = session.send(&self.frame.session, "Runtime.callFunctionOn", json!({
            "objectId":self.object,"functionDeclaration":function,
            "arguments":args.into_iter().map(|arg| json!({"value":arg})).collect::<Vec<_>>(),
            "returnByValue":true,"awaitPromise":true,"userGesture":user_gesture
        })).await?;
        if reply.get("exceptionDetails").is_some() {
            return Err(browser_error(
                reply["result"]["description"]
                    .as_str()
                    .unwrap_or("Unable to interact with the Chrome element"),
            ));
        }
        Ok(reply["result"]["value"].clone())
    }

    async fn point(
        &self,
        session: &mut InputSession<'_>,
        frames: &'a [Frame],
        enabled: bool,
    ) -> ToolResult<Point> {
        session
            .send(
                &self.frame.session,
                "DOM.scrollIntoViewIfNeeded",
                json!({"backendNodeId":self.backend}),
            )
            .await?;
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut previous = None::<Point>;
        let position = loop {
            let result = self
                .run(session, ELEMENT_POINT, vec![json!(enabled)], false)
                .await?;
            if let Ok(point) = serde_json::from_value::<Point>(result) {
                if previous.is_some_and(|p| p.x == point.x && p.y == point.y) {
                    break point;
                }
                previous = Some(point);
            } else {
                previous = None;
            }
            if Instant::now() >= deadline {
                return Err(browser_error(
                    "The element is hidden, disabled, covered, or still moving",
                ));
            }
            sleep(Duration::from_millis(30)).await;
        };
        self.to_root(session, frames, position).await
    }

    async fn current_point(
        &self,
        session: &mut InputSession<'_>,
        frames: &'a [Frame],
        enabled: bool,
    ) -> ToolResult<Point> {
        let position = self
            .run(session, ELEMENT_POINT, vec![json!(enabled)], false)
            .await?;
        let position = serde_json::from_value(position)
            .map_err(|_| browser_error("The drag source moved or is no longer visible"))?;
        self.to_root(session, frames, position).await
    }

    async fn to_root(
        &self,
        session: &mut InputSession<'_>,
        frames: &'a [Frame],
        mut point: Point,
    ) -> ToolResult<Point> {
        let mut current = self.frame;
        for _ in 0..frames.len() {
            let Some(parent_id) = current.parent.as_deref() else {
                return Ok(point);
            };
            let parent = frames
                .iter()
                .find(|frame| frame.id == parent_id)
                .ok_or_else(|| browser_error("The element's frame is no longer attached"))?;
            let owner = session
                .send(
                    &parent.session,
                    "DOM.getFrameOwner",
                    json!({"frameId":current.id}),
                )
                .await?;
            let backend = owner["backendNodeId"]
                .as_i64()
                .ok_or_else(|| browser_error("Chrome did not return the frame element"))?;
            let owner = Self::resolve(session, parent, backend).await?;
            let coordinates = owner
                .run(
                    session,
                    FRAME_POINT,
                    vec![json!(point.x), json!(point.y)],
                    false,
                )
                .await?;
            point = serde_json::from_value(coordinates)
                .map_err(|_| browser_error("The element's frame is clipped or covered"))?;
            current = parent;
        }
        Err(browser_error("Invalid Chrome frame hierarchy"))
    }
}

const ELEMENT_POINT: &str = r#"function(requireEnabled) {
    const el = this.nodeType === Node.TEXT_NODE ? this.parentElement : this;
    if (!el?.isConnected || (requireEnabled && el.closest(':disabled,[aria-disabled="true"]'))) return null;
    const style = getComputedStyle(el);
    if (style.visibility !== 'visible' || style.display === 'none') return null;
    const root = el.getRootNode();
    for (const rect of el.getClientRects()) {
        const left = Math.max(rect.left, 0), right = Math.min(rect.right, innerWidth);
        const top = Math.max(rect.top, 0), bottom = Math.min(rect.bottom, innerHeight);
        if (right - left < 1 || bottom - top < 1) continue;
        const x = (left + right) / 2, y = (top + bottom) / 2;
        const hit = root.elementFromPoint?.(x,y) ?? document.elementFromPoint(x,y);
        if (el.contains(hit) && (root === document || document.elementFromPoint(x,y) === root.host)) return {x,y};
    }
    return null;
}"#;

const FRAME_POINT: &str = r#"function(x, y) {
    const rect = this.getBoundingClientRect();
    if (!this.isConnected || !this.offsetWidth || !this.offsetHeight) return null;
    x = rect.left + (this.clientLeft + x) * rect.width / this.offsetWidth;
    y = rect.top + (this.clientTop + y) * rect.height / this.offsetHeight;
    return this.getRootNode().elementFromPoint(x,y) === this ? {x,y} : null;
}"#;

const PLAYWRIGHT_DROP: &str = r#"function(files, entries) {
    const transfer = new DataTransfer();
    for (const file of files) {
        const contents = Uint8Array.from(atob(file.data), byte => byte.charCodeAt(0));
        transfer.items.add(new File([contents], file.name, {type: file.mime, lastModified: file.lastModified}));
    }
    for (const [type, value] of Object.entries(entries)) transfer.setData(type, value);
    const rect = this.getBoundingClientRect();
    const left = Math.max(0, rect.left), right = Math.min(innerWidth, rect.right);
    const top = Math.max(0, rect.top), bottom = Math.min(innerHeight, rect.bottom);
    const fire = type => this.dispatchEvent(new DragEvent(type, {
        bubbles: true, composed: true, cancelable: true, dataTransfer: transfer,
        clientX: (left + right) / 2, clientY: (top + bottom) / 2
    }));
    fire('dragenter');
    if (fire('dragover')) {
        fire('dragleave');
        throw new Error('Drop target did not accept the drop because its dragover handler did not call preventDefault()');
    }
    fire('drop');
}"#;

const PLAYWRIGHT_EVALUATE: &str = r#"async function(expression, element) {
    const value = (0, eval)(`(${expression})`);
    const isFunction = typeof value === 'function';
    const result = await (isFunction ? value(...(arguments.length === 2 ? [element] : [])) : value);
    let output;
    if (typeof result === 'bigint') output = String(result) + 'n';
    else if (typeof result === 'number' && !Number.isFinite(result)) output = String(result);
    else if (Object.is(result, -0)) output = '-0';
    else if (result instanceof Date) output = result.toISOString();
    else output = JSON.stringify(result, null, 2) ?? 'undefined';
    return JSON.stringify({isFunction, output});
}"#;

const PLAYWRIGHT_FOCUS: &str = r#"function(value, slowly) {
    const el = this instanceof HTMLLabelElement ? this.control : this;
    if (!el?.isConnected || el.closest(':disabled,[aria-disabled="true"]') || el.readOnly ||
        !el.getClientRects().length || getComputedStyle(el).visibility !== 'visible') {
        throw new Error('The element is hidden, disabled, or read-only');
    }
    const input = el instanceof HTMLInputElement;
    if (input && ['date','time','datetime-local','month','range','week','color'].includes(el.type) && !slowly) {
        const next = value.trim();
        const probe = document.createElement('input');
        probe.type = el.type;
        probe.value = next;
        if (probe.value !== next) throw new Error('The element did not accept the value');
        el.focus();
        el.value = next;
        el.dispatchEvent(new Event('input', {bubbles:true, composed:true}));
        el.dispatchEvent(new Event('change', {bubbles:true}));
        return true;
    }
    const text = input && ['text','search','url','tel','password','number','email'].includes(el.type);
    if (!text && !(el instanceof HTMLTextAreaElement) && !el.isContentEditable) {
        throw new Error('The selected element is not editable');
    }
    el.focus();
    if (slowly) return false;
    if (el.isContentEditable) {
        const selection = el.ownerDocument.getSelection();
        selection.removeAllRanges();
        const range = el.ownerDocument.createRange();
        range.selectNodeContents(el);
        selection.addRange(range);
    } else {
        el.select();
    }
    return false;
}"#;

const CHECKED: &str = r#"function() {
    const element = this instanceof HTMLLabelElement ? this.control : this;
    if (element?.matches('input[type=checkbox], input[type=radio]')) return element.checked;
    if (element?.matches('[role=checkbox], [role=radio], [role=switch]'))
        return element.getAttribute('aria-checked') === 'true';
    throw new Error('The selected element is not a checkbox or radio button');
}"#;

const PLAYWRIGHT_SELECT: &str = r#"function(values, labelsOnly) {
    const el = this instanceof HTMLLabelElement ? this.control : this;
    if (!(el instanceof HTMLSelectElement) || !el.isConnected || el.matches(':disabled') ||
        !el.getClientRects().length || getComputedStyle(el).visibility !== 'visible') {
        throw new Error('The selected element is not an enabled, visible select');
    }
    const options = Array.from(el.options).filter(option => !option.matches(':disabled'));
    const matches = (option, value) => (!labelsOnly && option.value === value) || option.label === value;
    if (values.some(value => !options.some(option => matches(option, value)))) {
        throw new Error('The select does not have an enabled matching option');
    }
    const selected = options.filter(option => values.some(value => matches(option, value)));
    el.selectedIndex = -1;
    for (const option of el.multiple ? selected : selected.slice(0, 1)) option.selected = true;
    el.dispatchEvent(new Event('input', {bubbles:true, composed:true}));
    el.dispatchEvent(new Event('change', {bubbles:true}));
}"#;

const SELECT_OPTION: &str = r#"function() {
    if (!(this instanceof HTMLOptionElement)) return false;
    const select = this.closest('select');
    if (!select || select.multiple || select.matches(':disabled') || this.matches(':disabled')) return false;
    select.scrollIntoView({block:'nearest',inline:'nearest'});
    if (!select.getClientRects().length || getComputedStyle(select).visibility !== 'visible') return false;
    select.value = this.value;
    select.dispatchEvent(new Event('input', { bubbles:true, composed:true }));
    select.dispatchEvent(new Event('change', { bubbles:true }));
    return true;
}"#;

const PREPARE_FILL: &str = r#"function(value) {
    const el = this;
    if (!el.isConnected || el.closest(':disabled,[aria-disabled="true"]') ||
        !el.getClientRects().length || getComputedStyle(el).visibility !== 'visible') {
        throw new Error('The element is hidden or disabled.');
    }
    const fire = (target, name) => target.dispatchEvent(new Event(name, {bubbles:true}));
    if (el instanceof HTMLSelectElement) {
        const options = Array.from(el.options);
        const option = options.find(option => option.label === value) ?? options.find(option => option.value === value);
        if (!option || option.matches(':disabled')) throw new Error('The select does not have an enabled matching option.');
        if (el.multiple) {
            for (const item of options) item.selected = item.value === option.value;
        } else {
            el.value = option.value;
        }
        fire(el, 'input'); fire(el, 'change');
        return {action:'done'};
    }
    const input = el instanceof HTMLInputElement;
    const textarea = el instanceof HTMLTextAreaElement;
    const role = el.getAttribute('role');
    if ((input && ['checkbox','radio'].includes(el.type)) || ['checkbox','radio','switch'].includes(role)) {
        if (value !== 'true' && value !== 'false') throw new Error('Checkboxes, radio boxes and toggles require true or false.');
        const state = el.getAttribute('aria-checked');
        const checked = el.checked || state === 'true';
        return {action: el.indeterminate || state === 'mixed' || checked !== (value === 'true') ? 'click' : 'done'};
    }
    const editable = el.isContentEditable;
    if (!input && !textarea && !editable) throw new Error('Element cannot be filled out.');
    if (el.readOnly) throw new Error('Element is read-only.');
    if (input && value !== '') {
        if (el.type === 'file') throw new Error('Use upload_file to set a file input.');
        const probe = document.createElement('input');
        probe.type = el.type;
        probe.value = value;
        if (probe.value === '') throw new Error('Element did not accept the value.');
    }
    const previous = editable ? el.innerText : el.value;
    if (previous === value) return {action:'done'};
    const set = (text) => { if (editable) el.innerText = text; else el.value = text; };
    const typeable = editable || textarea || ['text','search','url','tel','password','number','email'].includes(el.type);
    if (typeable && value.length < 100) {
        const keep = previous && value.startsWith(previous);
        set('');
        if (keep) set(previous);
        el.focus();
        const selection = editable && el.ownerDocument.getSelection();
        if (selection) { selection.selectAllChildren(el); selection.collapseToEnd(); }
        else if (typeof el.selectionStart === 'number') el.setSelectionRange(el.value.length, el.value.length);
        const text = keep ? value.slice(previous.length) : value;
        return {action:'type',text};
    }
    el.focus();
    set(value);
    fire(el,'input'); fire(el,'change');
    return {action:'done'};
}"#;

pub(super) const SETTLE_DOM: &str = r#"new Promise(resolve => {
    let quiet;
    const finish = () => { clearTimeout(quiet); clearTimeout(limit); observer.disconnect(); resolve(true); };
    const delay = () => { clearTimeout(quiet); quiet = setTimeout(finish, 120); };
    const observer = new MutationObserver(delay);
    const limit = setTimeout(finish, 1500);
    observer.observe(document, {subtree:true, childList:true, attributes:true, characterData:true});
    delay();
})"#;
