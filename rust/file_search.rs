use super::*;
use regex::{Regex, RegexBuilder};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Args {
    path: PathBuf,
    query: String,
    use_regex: Option<bool>,
    case_sensitive: Option<bool>,
    include_globs: Option<Vec<String>>,
    exclude_globs: Option<Vec<String>>,
    context_before: Option<i32>,
    context_after: Option<i32>,
    max_results: Option<i32>,
    max_depth: Option<i32>,
}

pub(super) fn execute(workspaces: &Workspaces, input: Value) -> ToolResult {
    let args: Args = parse(input)?;
    if args.query.is_empty() {
        return Err(ToolError::new(
            "SEARCH_QUERY_REQUIRED",
            "Search query is required",
        ));
    }
    if args.query.len() > 32_768 {
        return Err(ToolError::invalid(
            "Search pattern exceeds 32768 UTF-8 bytes",
        ));
    }
    let before = within(args.context_before.unwrap_or(2), 0, 10, "contextBefore")? as usize;
    let after = within(args.context_after.unwrap_or(2), 0, 10, "contextAfter")? as usize;
    let limit = within(args.max_results.unwrap_or(100), 1, 500, "maxResults")? as usize;
    let depth = within(args.max_depth.unwrap_or(4), 1, 10, "maxDepth")?;
    let includes = globs(args.include_globs.unwrap_or_default())?;
    let excludes = globs(args.exclude_globs.unwrap_or_default())?;
    let query = if args.use_regex.unwrap_or(false) {
        args.query
    } else {
        regex::escape(&args.query)
    };
    let pattern = compile(&query, !args.case_sensitive.unwrap_or(false))?;
    let checked = workspaces.check(&args.path, false)?;
    let mut matches = Vec::new();
    let mut remaining = 32 * MAX_READ;
    let mut response_budget = 4 * 1024 * 1024;
    let mut omitted_for_budget = false;
    let truncated = walk(&checked.path, depth, true, |path, meta, _| {
        if !meta.is_file() {
            return true;
        }
        let relative = path.strip_prefix(&checked.path).unwrap_or(path);
        let normalized = relative.to_string_lossy().replace('\\', "/");
        if (!includes.is_empty() && !includes.iter().any(|glob| glob.is_match(&normalized)))
            || excludes.iter().any(|glob| {
                glob.is_match(&normalized)
                    || relative.ancestors().skip(1).any(|parent| {
                        let parent = parent.to_string_lossy().replace('\\', "/");
                        !parent.is_empty()
                            && (glob.is_match(&parent) || glob.is_match(&format!("{parent}/")))
                    })
            })
        {
            return true;
        }
        if meta.len() > remaining as u64 {
            omitted_for_budget = true;
            return true;
        }
        let Ok(bytes) = read_file(path) else {
            return true;
        };
        remaining -= bytes.len();
        let Ok(text) = utf8(&bytes) else {
            return true;
        };
        let lines: Vec<_> = text.lines().collect();
        let mut hash = None;
        for (index, line) in lines.iter().enumerate() {
            let Some(found) = pattern.find(line) else {
                continue;
            };
            let before_lines: Vec<_> = lines[index.saturating_sub(before)..index]
                .iter()
                .map(|line| preview(line))
                .collect();
            let after_lines: Vec<_> = lines[index + 1..(index + 1 + after).min(lines.len())]
                .iter()
                .map(|line| preview(line))
                .collect();
            let entry = json!({"relativePath":normalized,"fullPath":path,"lineNumber":index+1,
                "matchedText":preview(found.as_str()),"lineText":preview(line),
                "beforeLines":before_lines,"afterLines":after_lines,
                "sha256":hash.get_or_insert_with(|| sha256(&bytes))});
            let size = entry.to_string().len() + 1;
            if size > response_budget {
                return false;
            }
            response_budget -= size;
            matches.push(entry);
            if matches.len() >= limit {
                return false;
            }
        }
        remaining > 0
    })?;
    Ok(json!({"matches":matches,"truncated":truncated || omitted_for_budget}))
}

fn preview(line: &str) -> String {
    let mut chars = line.char_indices();
    if chars.nth(499).is_none() || chars.next().is_none() {
        return line.to_owned();
    }
    let end = line.char_indices().nth(497).unwrap().0;
    format!("{}...", &line[..end])
}

fn compile(pattern: &str, ignore_case: bool) -> ToolResult<Regex> {
    RegexBuilder::new(pattern)
        .case_insensitive(ignore_case)
        .size_limit(1024 * 1024)
        .dfa_size_limit(256 * 1024)
        .build()
        .map_err(|error| ToolError::invalid(error.to_string()))
}

fn globs(patterns: Vec<String>) -> ToolResult<Vec<Regex>> {
    if patterns.len() > 20 {
        return Err(ToolError::invalid(
            "A glob list cannot contain more than 20 patterns",
        ));
    }
    patterns
        .into_iter()
        .map(|glob| {
            if glob.trim().is_empty() || glob.len() > 256 {
                return Err(ToolError::invalid(
                    "Glob patterns must contain 1 to 256 bytes",
                ));
            }
            let glob = glob.replace('\\', "/");
            let mut chars = glob.chars().peekable();
            let mut pattern = "^".to_owned();
            while let Some(ch) = chars.next() {
                match ch {
                    '*' if chars.next_if_eq(&'*').is_some() => {
                        if chars.next_if_eq(&'/').is_some() {
                            pattern.push_str("(?:.*/)?");
                        } else {
                            pattern.push_str(".*");
                        }
                    }
                    '*' => pattern.push_str("[^/]*"),
                    '?' => pattern.push_str("[^/]"),
                    ch => pattern.push_str(&regex::escape(&ch.to_string())),
                }
            }
            pattern.push('$');
            compile(&pattern, true)
        })
        .collect()
}
