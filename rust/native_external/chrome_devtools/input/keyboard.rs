use std::{
    collections::{HashMap, HashSet},
    sync::OnceLock,
};

use serde::Deserialize;
use serde_json::{Value, json};

use crate::tools::{ToolError, ToolResult};

use super::InputSession;

// Chromium US keyboard definitions used by Puppeteer and the pinned provider.
// Derived from Puppeteer's USKeyboardLayout, Apache-2.0, Copyright Google LLC.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Key {
    key: String,
    #[serde(default)]
    code: String,
    #[serde(default)]
    key_code: u32,
    shift_key: Option<String>,
    shift_key_code: Option<u32>,
    text: Option<String>,
    shift_text: Option<String>,
    #[serde(default)]
    location: u32,
}

fn layout() -> &'static HashMap<String, Key> {
    static LAYOUT: OnceLock<HashMap<String, Key>> = OnceLock::new();
    LAYOUT.get_or_init(|| {
        serde_json::from_str(include_str!("us_keyboard_layout.json"))
            .expect("valid Puppeteer keyboard data")
    })
}

pub(super) struct Sequence {
    keys: Vec<String>,
}

impl Sequence {
    pub(super) fn parse(input: &str) -> ToolResult<Self> {
        let mut keys = Vec::new();
        let mut key = String::new();
        for character in input.chars() {
            if character == '+' && !key.is_empty() {
                keys.push(std::mem::take(&mut key));
            } else {
                key.push(character);
            }
        }
        if !key.is_empty() {
            keys.push(key);
        }
        if keys.is_empty() {
            return Err(ToolError::invalid("Provide a Chrome key"));
        }
        let mut seen = HashSet::new();
        for key in &keys {
            validate(key)?;
            if !seen.insert(key) {
                return Err(ToolError::invalid(
                    "A Chrome key combination contains duplicate keys",
                ));
            }
        }
        Ok(Self { keys })
    }

    pub(super) fn label(&self) -> String {
        self.keys.join("+")
    }

    pub(super) async fn dispatch(&self, session: &mut InputSession<'_>) -> ToolResult<()> {
        let result = self.hold(session).await;
        if session.dialog.is_none() {
            let cleanup = session.release_keyboard().await;
            if result.is_ok() {
                return cleanup;
            }
        }
        result.map(|_| ())
    }

    pub(super) async fn hold(&self, session: &mut InputSession<'_>) -> ToolResult<u8> {
        let mut held = Vec::with_capacity(self.keys.len());
        let mut modifiers = 0;
        for name in &self.keys {
            let key = &layout()[name];
            modifiers |= key.modifier();
            held.push(key);
            session.release_keys = release_keys(&held, modifiers);
            session
                .dispatch("Input.dispatchKeyEvent", key.event(true, modifiers))
                .await?;
        }
        Ok(modifiers)
    }
}

pub(super) fn validate(key: &str) -> ToolResult<()> {
    if layout().contains_key(key) {
        Ok(())
    } else {
        Err(ToolError::invalid(format!("Unknown Chrome key {key:?}")))
    }
}

pub(super) async fn type_text(session: &mut InputSession<'_>, text: &str) -> ToolResult<()> {
    for character in text.chars() {
        let mut buffer = [0; 4];
        let name = character.encode_utf8(&mut buffer);
        if layout().contains_key(name) {
            Sequence {
                keys: vec![name.to_owned()],
            }
            .dispatch(session)
            .await?;
        } else {
            session
                .dispatch("Input.insertText", json!({"text":name}))
                .await?;
        }
    }
    Ok(())
}

pub(super) async fn press_single(session: &mut InputSession<'_>, key: &str) -> ToolResult<()> {
    validate(key)?;
    Sequence {
        keys: vec![key.to_owned()],
    }
    .dispatch(session)
    .await
}

fn release_keys(held: &[&Key], mut modifiers: u8) -> Vec<Value> {
    held.iter()
        .rev()
        .map(|key| {
            modifiers &= !key.modifier();
            key.event(false, modifiers)
        })
        .collect()
}

impl Key {
    fn modifier(&self) -> u8 {
        match self.key.as_str() {
            "Alt" => 1,
            "Control" => 2,
            "Meta" => 4,
            "Shift" => 8,
            _ => 0,
        }
    }

    fn event(&self, down: bool, modifiers: u8) -> Value {
        let shifted = modifiers & 8 != 0;
        let key = if shifted {
            self.shift_key.as_deref().unwrap_or(&self.key)
        } else {
            &self.key
        };
        let key_code = if shifted {
            self.shift_key_code.unwrap_or(self.key_code)
        } else {
            self.key_code
        };
        let text = if !down || modifiers & 7 != 0 {
            ""
        } else if shifted && self.shift_text.is_some() {
            self.shift_text.as_deref().unwrap_or_default()
        } else if let Some(text) = &self.text {
            text
        } else if key.encode_utf16().count() == 1 {
            key
        } else {
            ""
        };
        let kind = match (down, text.is_empty()) {
            (true, false) => "keyDown",
            (true, true) => "rawKeyDown",
            (false, _) => "keyUp",
        };
        json!({
            "type":kind,"modifiers":modifiers,"key":key,"code":self.code,
            "windowsVirtualKeyCode":key_code,"location":self.location,
            "isKeypad":self.location == 3,"text":text,"unmodifiedText":text
        })
    }
}
