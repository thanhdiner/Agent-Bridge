//! Feature and module-size data projected from the pinned DevTools matcher.
use std::{collections::HashSet, sync::LazyLock};

use regex::Regex;
use serde::Deserialize;

#[derive(Deserialize)]
struct Data {
    features: Vec<(String, String, Vec<usize>)>,
    sizes: Vec<usize>,
    maximum: usize,
}

struct Matcher {
    data: Data,
    pattern: Regex,
    feature_by_group: Vec<usize>,
}

static MATCHER: LazyLock<Matcher> = LazyLock::new(|| {
    let data: Data = serde_json::from_str(include_str!("trace_polyfills.json"))
        .expect("embedded DevTools polyfill data");
    let mut alternatives = Vec::new();
    let mut feature_by_group = Vec::new();
    for form in 0..6 {
        for (index, (name, module, _)) in data.features.iter().enumerate() {
            let (object, member) = name.rsplit_once('.').unwrap_or(("", name));
            let key = regex::escape(member);
            let target = regex::escape(object.trim_end_matches(".prototype"));
            let object = regex::escape(object);
            let full = regex::escape(name);
            let module = regex::escape(module);
            let pattern = match form {
                0 => format!(r"{full}\s?=[^=]"),
                1 => format!(r#"{object}\[['"]{key}['"]\]\s?=[^=]"#),
                2 => format!(r#"defineProperty\({object},\s?['"]{key}['"]"#),
                3 => format!(r"\({object},\s*\{{{key}:[^}};]*\}},\s*\{{{key}\b"),
                4 => format!(r#"\{{target:['"]{target}['"][^;]*?\}},\{{{key}:"#),
                _ => format!(r#"{module}(?:\.js)?""#),
            };
            alternatives.push(format!("({pattern})"));
            feature_by_group.push(index);
        }
    }
    let pattern = regex::RegexBuilder::new(&alternatives.join("|"))
        .size_limit(32 * 1024 * 1024)
        .build()
        .expect("valid DevTools polyfill expressions");
    Matcher {
        data,
        pattern,
        feature_by_group,
    }
});

pub(super) fn matches(content: &str) -> (Vec<(&'static str, usize)>, usize) {
    let mut hits = Vec::new();
    let mut seen = HashSet::new();
    let mut modules = HashSet::new();
    for groups in MATCHER.pattern.captures_iter(content) {
        let Some((group, matched)) = groups
            .iter()
            .enumerate()
            .skip(1)
            .find_map(|(i, m)| Some((i, m?)))
        else {
            continue;
        };
        let feature = MATCHER.feature_by_group[group - 1];
        if seen.insert(feature) {
            let (name, _, dependencies) = &MATCHER.data.features[feature];
            hits.push((name.as_str(), matched.start()));
            modules.extend(dependencies.iter().copied());
        }
    }
    let bytes = modules
        .into_iter()
        .map(|index| MATCHER.data.sizes[index])
        .sum::<usize>()
        .min(MATCHER.data.maximum);
    (hits, bytes)
}
