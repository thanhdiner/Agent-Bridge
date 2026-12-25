use super::*;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Args {
    process_id: Option<u32>,
    process_name: Option<String>,
    window_handle: Option<String>,
    class_name: Option<String>,
    title: Option<String>,
    title_contains: Option<String>,
    expected_title: Option<String>,
    condition: Option<String>,
    occurrence_index: Option<i32>,
    include_invisible: Option<bool>,
    timeout_ms: Option<i32>,
    poll_interval_ms: Option<i32>,
}

pub(super) fn execute(command: &str, input: Value) -> ToolResult {
    let strict = input["strictWait"] == true;
    let args: Args = parse(input)?;
    let process_wait = command == "ProcessWaitCommand";
    let condition = match args.condition.as_deref().unwrap_or("exists") {
        "appears" => "exists",
        "disappears" => "not-exists",
        "exited" if process_wait => "not-exists",
        "focused" if !process_wait => "foreground",
        condition => condition,
    };
    if !(matches!(condition, "exists" | "not-exists")
        || (!process_wait && matches!(condition, "foreground" | "title-equals" | "title-contains")))
    {
        return Err(ToolError::invalid("Unsupported wait condition"));
    }
    let id = args.process_id;
    if id == Some(0) {
        return Err(ToolError::invalid("processId must be positive"));
    }
    let handle = args
        .window_handle
        .as_deref()
        .map(parse_handle)
        .transpose()?
        .map(hex);
    let name = args.process_name.as_deref().map(normalized_process);
    if name.as_deref() == Some("")
        || (id.is_none()
            && name.is_none()
            && (process_wait
                || (handle.is_none()
                    && args.class_name.is_none()
                    && args.title.is_none()
                    && args.title_contains.is_none())))
    {
        return Err(ToolError::invalid("Provide a process or window selector"));
    }
    if matches!(condition, "title-equals" | "title-contains") && args.expected_title.is_none() {
        return Err(ToolError::invalid("expectedTitle is required"));
    }
    let index = within(
        args.occurrence_index.unwrap_or(0),
        0,
        1000,
        "occurrenceIndex",
    )?;
    let timeout = within(args.timeout_ms.unwrap_or(10_000), 1, 300_000, "timeoutMs")?;
    let interval = within(
        args.poll_interval_ms.unwrap_or(200),
        25,
        5000,
        "pollIntervalMs",
    )?;
    let start = std::time::Instant::now();
    let deadline = start + Duration::from_millis(timeout as u64);
    for poll in 1.. {
        let (mut entry, found, foreground) = if process_wait {
            let mut candidates: Vec<_> = processes()?
                .into_iter()
                .filter(|(pid, exe)| {
                    id.is_none_or(|id| id == *pid)
                        && name
                            .as_ref()
                            .is_none_or(|value| &normalized_process(exe) == value)
                })
                .collect();
            candidates.sort_unstable_by_key(|(pid, _)| *pid);
            let process = candidates.get(index as usize);
            (
                json!({"processFound":process.is_some(),"processId":process.map(|(pid,_)|*pid),
                "processName":process.map(|(_,name)|name)}),
                process.is_some(),
                false,
            )
        } else {
            let candidates = window_list(WindowList {
                include_invisible: args.include_invisible.unwrap_or(false),
                include_untitled: true,
                max_windows: Some(1000),
                ..Default::default()
            })?;
            let matched = candidates["windows"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|window| {
                    handle
                        .as_ref()
                        .is_none_or(|handle| window["windowHandle"] == *handle)
                        && id.is_none_or(|id| window["processId"] == id)
                        && name.as_ref().is_none_or(|value| {
                            window["processName"]
                                .as_str()
                                .is_some_and(|name| &normalized_process(name) == value)
                        })
                        && args
                            .class_name
                            .as_ref()
                            .is_none_or(|query| equal(&window["className"], query))
                        && args
                            .title
                            .as_ref()
                            .is_none_or(|query| equal(&window["title"], query))
                        && args
                            .title_contains
                            .as_ref()
                            .is_none_or(|query| included(&window["title"], query))
                })
                .nth(index as usize);
            if strict
                && condition == "not-exists"
                && matched.is_none()
                && candidates["truncated"] == true
            {
                return Err(ToolError::new(
                    "WINDOW_SCAN_TRUNCATED",
                    "Cannot confirm absence in a truncated window list",
                ));
            }
            (
                json!({"windowFound":matched.is_some(),"window":matched,"expectedTitle":args.expected_title}),
                matched.is_some(),
                matched.is_some_and(|window| window["isForeground"] == true),
            )
        };
        let satisfied = match condition {
            "exists" => found,
            "not-exists" => !found,
            "foreground" => foreground,
            "title-equals" => equal(
                &entry["window"]["title"],
                args.expected_title.as_deref().unwrap(),
            ),
            "title-contains" => included(
                &entry["window"]["title"],
                args.expected_title.as_deref().unwrap(),
            ),
            _ => unreachable!(),
        };
        if satisfied {
            let elapsed = start.elapsed().as_millis();
            entry.as_object_mut().unwrap().extend(
                json!({"condition":condition,"completionReason":"condition-satisfied",
                "finalState":if foreground{"foreground"}else if found{"exists"}else{"not-exists"},
                "elapsedMs":elapsed,"waitedMs":elapsed,"pollCount":poll,"occurrenceIndex":index})
                .as_object()
                .unwrap()
                .clone(),
            );
            return Ok(entry);
        }
        if std::time::Instant::now() >= deadline {
            let code = if process_wait {
                "PROCESS_WAIT_TIMEOUT"
            } else {
                "WINDOW_WAIT_TIMEOUT"
            };
            return Err(ToolError::new(
                code,
                format!("Condition '{condition}' was not satisfied within {timeout} ms"),
            ));
        }
        std::thread::sleep(
            Duration::from_millis(interval as u64)
                .min(deadline.saturating_duration_since(std::time::Instant::now())),
        );
    }
    unreachable!()
}

fn normalized_process(name: &str) -> String {
    let name = name.trim().to_lowercase();
    name.strip_suffix(".exe").unwrap_or(&name).to_owned()
}

fn equal(value: &Value, expected: &str) -> bool {
    value
        .as_str()
        .is_some_and(|value| value.to_lowercase() == expected.to_lowercase())
}

fn included(value: &Value, expected: &str) -> bool {
    value
        .as_str()
        .is_some_and(|value| value.to_lowercase().contains(&expected.to_lowercase()))
}
