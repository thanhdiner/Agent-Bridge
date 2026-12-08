use std::{collections::VecDeque, sync::Mutex};

use rmcp::{
    ErrorData,
    model::{CallToolResult, JsonObject},
};
use serde::{Deserialize, Deserializer, de};
use serde_json::json;

use super::JS_MAX_INTEGER;

const MAX_THOUGHTS: usize = 1000;

#[derive(Default)]
pub struct History {
    thoughts: VecDeque<Option<String>>,
    branches: Vec<(String, usize)>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Thought {
    #[serde(rename = "thought")]
    _thought: String,
    next_thought_needed: Flag,
    thought_number: Index,
    total_thoughts: Index,
    #[serde(rename = "isRevision")]
    _is_revision: Option<Flag>,
    #[serde(rename = "revisesThought")]
    _revises_thought: Option<Index>,
    branch_from_thought: Option<Index>,
    branch_id: Option<String>,
    #[serde(rename = "needsMoreThoughts")]
    _needs_more_thoughts: Option<Flag>,
}

struct Flag(bool);

impl<'de> Deserialize<'de> for Flag {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Input {
            Bool(bool),
            Text(String),
        }

        Ok(Self(match Input::deserialize(deserializer)? {
            Input::Bool(value) => value,
            Input::Text(value) if value.trim().eq_ignore_ascii_case("true") => true,
            Input::Text(value) if value.trim().eq_ignore_ascii_case("false") => false,
            Input::Text(_) => return Err(de::Error::custom("expected true or false")),
        }))
    }
}

struct Index(u64);

impl<'de> Deserialize<'de> for Index {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Input {
            Number(u64),
            Text(String),
        }

        let value = match Input::deserialize(deserializer)? {
            Input::Number(value) => value,
            Input::Text(value) => value.trim().parse().map_err(de::Error::custom)?,
        };
        if (1..=JS_MAX_INTEGER).contains(&value) {
            Ok(Self(value))
        } else {
            Err(de::Error::custom("expected a positive safe integer"))
        }
    }
}

pub fn call(history: &Mutex<History>, args: JsonObject) -> Result<CallToolResult, ErrorData> {
    let thought: Thought = super::args(args)?;
    let mut history = history
        .lock()
        .map_err(|_| ErrorData::internal_error("Thought history is unavailable", None))?;
    let branch = thought
        .branch_from_thought
        .and(thought.branch_id)
        .filter(|name| !name.is_empty());
    if let Some(name) = &branch {
        match history
            .branches
            .iter_mut()
            .find(|(branch, _)| branch == name)
        {
            Some((_, count)) => *count += 1,
            None => history.branches.push((name.clone(), 1)),
        }
    }
    history.thoughts.push_back(branch);
    if history.thoughts.len() > MAX_THOUGHTS
        && let Some(Some(name)) = history.thoughts.pop_front()
        && let Some(index) = history
            .branches
            .iter()
            .position(|(branch, _)| *branch == name)
    {
        history.branches[index].1 -= 1;
        if history.branches[index].1 == 0 {
            history.branches.remove(index);
        }
    }
    let branches: Vec<_> = history.branches.iter().map(|(name, _)| name).collect();
    Ok(CallToolResult::structured(json!({
        "thoughtNumber":thought.thought_number.0,
        "totalThoughts":thought.total_thoughts.0.max(thought.thought_number.0),
        "nextThoughtNeeded":thought.next_thought_needed.0,
        "branches": branches,
        "thoughtHistoryLength":history.thoughts.len(),
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn revisions_branches_and_eviction_follow_the_contract() {
        let history = Mutex::default();
        let run = |value: serde_json::Value| {
            call(&history, value.as_object().unwrap().clone())
                .unwrap()
                .structured_content
                .unwrap()
        };
        let first = run(
            json!({"thought":"Check A","thoughtNumber":"2","totalThoughts":1,
            "nextThoughtNeeded":"true","branchFromThought":1,"branchId":"A","isRevision":true,"revisesThought":1}),
        );
        assert_eq!(
            first,
            json!({"thoughtNumber":2,"totalThoughts":2,"nextThoughtNeeded":true,"branches":["A"],"thoughtHistoryLength":1})
        );
        let invalid =
            json!({"thought":"Bad","thoughtNumber":0,"totalThoughts":2,"nextThoughtNeeded":true});
        assert!(call(&history, invalid.as_object().unwrap().clone()).is_err());
        let mut last = serde_json::Value::Null;
        for _ in 0..MAX_THOUGHTS {
            last = run(
                json!({"thought":"Done","thoughtNumber":1,"totalThoughts":1,"nextThoughtNeeded":false}),
            );
        }
        assert_eq!(last["branches"], json!([]));
        assert_eq!(last["nextThoughtNeeded"], false);
        assert_eq!(last["thoughtHistoryLength"], MAX_THOUGHTS);
    }
}
