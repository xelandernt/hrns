//! Argument layouts for the built-in coding agent's tools.

use std::borrow::Cow;

use serde_json::Value;

use crate::highlight::diff::DetailBlock;

/// How a built-in tool call is written as `Name(arguments)`.
pub struct ToolInput {
    pub name: Cow<'static, str>,
    /// Everything inside the parentheses, in full.
    pub arguments: String,
    /// Argument content that is too large for the header, such as a script.
    pub input: Vec<DetailBlock>,
    /// File changes described by the arguments.
    pub changes: Vec<DetailBlock>,
    /// Result lines a collapsed row shows before its line counter.
    pub preview_lines: usize,
}

/// Result lines shown under a collapsed tool call that is not a read or a search.
pub const PREVIEW_LINES: usize = 2;

pub fn decode(value: &Value) -> Cow<'_, Value> {
    if let Some(text) = value.as_str()
        && let Ok(parsed @ Value::Object(_)) = serde_json::from_str(text)
    {
        Cow::Owned(parsed)
    } else {
        Cow::Borrowed(value)
    }
}

/// Lay out a built-in tool's call. `has_diff` says the agent sent the call's diffs itself,
/// so they are not rebuilt from the arguments.
pub fn present(name: &str, input: &Value, has_diff: bool) -> Option<ToolInput> {
    let text_block = |text: String| -> Vec<DetailBlock> {
        if text.is_empty() {
            Vec::new()
        } else {
            vec![DetailBlock::Text(text)]
        }
    };
    let mut changes = Vec::new();
    let (name, arguments, input, preview_lines) = match name {
        "run_code" => {
            let code = text(input, "code")?;
            (
                "Python",
                count_label(code.lines().count(), "line", "lines"),
                vec![DetailBlock::FileContent {
                    path: "script.py".into(),
                    content: code.to_owned(),
                }],
                PREVIEW_LINES,
            )
        }
        "read_file" => {
            let mut arguments = text(input, "path")?.to_owned();
            for key in ["offset", "limit"] {
                if let Some(value) = input.get(key).filter(|value| !value.is_null()) {
                    arguments.push_str(&format!(" · {key} {value}"));
                }
            }
            ("Read", arguments, Vec::new(), 0)
        }
        "list_files" => {
            let path = text(input, "path").unwrap_or(".");
            let arguments = text(input, "glob")
                .map_or_else(|| path.to_owned(), |glob| format!("{path} · {glob}"));
            ("List", arguments, Vec::new(), 0)
        }
        "grep" => {
            let path = text(input, "path").unwrap_or(".");
            let pattern = text(input, "pattern")?;
            let mut arguments = format!("{pattern:?} in {path}");
            for (key, label) in [("glob", "glob"), ("file_type", "type")] {
                if let Some(value) = text(input, key).filter(|value| !value.is_empty()) {
                    arguments.push_str(&format!(" · {label} {value}"));
                }
            }
            for (key, label) in [("ignore_case", "ignore case"), ("literal", "literal")] {
                if input.get(key).and_then(Value::as_bool) == Some(true) {
                    arguments.push_str(&format!(" · {label}"));
                }
            }
            if let Some(context) = input.get("context").filter(|value| !value.is_null()) {
                arguments.push_str(&format!(" · context {context}"));
            }
            ("Search", arguments, Vec::new(), 0)
        }
        "write_file" | "edit_file" => {
            let path = text(input, "path")?;
            let write = name == "write_file";
            if write {
                text(input, "content")?;
            }
            if !has_diff {
                append_file_input(&mut changes, path, input, write);
            }
            (
                if write { "Write" } else { "Edit" },
                path.to_owned(),
                Vec::new(),
                PREVIEW_LINES,
            )
        }
        "apply_changes" => {
            let entries = input.get("changes")?.as_array()?;
            let mut paths: Vec<&str> = Vec::new();
            for change in entries {
                let write = text(change, "kind") == Some("write");
                let path = text(change, "path").unwrap_or("Unknown path");
                if !paths.contains(&path) {
                    paths.push(path);
                }
                if !has_diff {
                    append_file_input(&mut changes, path, change, write);
                }
            }
            ("Edit", paths.join(", "), Vec::new(), PREVIEW_LINES)
        }
        "delegate_task" => {
            let mut arguments = text(input, "agent_name")?.to_owned();
            let task = text(input, "task")?;
            match (
                text(input, "model").filter(|value| !value.is_empty()),
                text(input, "effort").filter(|value| !value.is_empty()),
            ) {
                (Some(model), Some(effort)) => {
                    arguments.push_str(&format!(" ({model}, {effort})"));
                }
                (Some(detail), None) | (None, Some(detail)) => {
                    arguments.push_str(&format!(" ({detail})"));
                }
                (None, None) => {}
            }
            arguments.push_str(" · ");
            arguments.push_str(task);
            ("Agent", arguments, Vec::new(), PREVIEW_LINES)
        }
        "list_models" => {
            let mut arguments = String::from("models");
            for key in ["provider", "query"] {
                if let Some(value) = text(input, key).filter(|value| !value.is_empty()) {
                    arguments.push_str(&format!(" · {value}"));
                }
            }
            ("List", arguments, Vec::new(), 0)
        }
        "Task" | "task" | "spawn_agent" => {
            let agent = ["subagent_type", "agent_type", "agent_name", "role", "name"]
                .into_iter()
                .find_map(|key| text(input, key));
            let (task_key, task) = ["description", "prompt", "task", "message"]
                .into_iter()
                .find_map(|key| Some((key, text(input, key)?)))?;
            let mut arguments = agent.map_or_else(String::new, str::to_owned);
            if let Some(model) = text(input, "model").filter(|value| !value.is_empty()) {
                if !arguments.is_empty() {
                    arguments.push(' ');
                }
                arguments.push_str(&format!("({model})"));
            }
            if !arguments.is_empty() {
                arguments.push_str(" · ");
            }
            arguments.push_str(task);
            // A short description leads the header, so the full prompt goes below it.
            let prompt = text(input, "prompt")
                .filter(|_| task_key == "description")
                .map_or_else(String::new, str::to_owned);
            ("Agent", arguments, text_block(prompt), PREVIEW_LINES)
        }
        "ask_user_question" => {
            let questions = input.get("questions")?.as_array()?;
            let mut detail = String::new();
            for question in questions {
                let title = text(question, "header").unwrap_or("Question");
                let question_text = text(question, "question").unwrap_or_default();
                let select = if question.get("multi_select").and_then(Value::as_bool) == Some(true)
                {
                    "multiple choices"
                } else {
                    "one choice"
                };
                add(&mut detail, &format!("{title} · {select}\n{question_text}"));
                if let Some(options) = question.get("options").and_then(Value::as_array) {
                    for option in options {
                        let label = text(option, "label").unwrap_or_default();
                        let line = text(option, "description").map_or_else(
                            || format!("  • {label}"),
                            |description| format!("  • {label} · {description}"),
                        );
                        add(&mut detail, &line);
                    }
                }
            }
            let count = count_label(questions.len(), "question", "questions");
            let first = questions
                .first()
                .and_then(|question| text(question, "header"));
            let arguments =
                first.map_or_else(|| count.clone(), |header| format!("{count} · {header}"));
            ("Ask", arguments, text_block(detail), PREVIEW_LINES)
        }
        "read_plan" => ("Read", "plan".into(), Vec::new(), 0),
        "write_plan" => {
            let items = input.get("items")?.as_array()?;
            let mut detail = String::new();
            for item in items {
                let content = text(item, "content").unwrap_or_default();
                let status = match text(item, "status") {
                    Some("completed") => "✓",
                    Some("in_progress") => "◐",
                    _ => "○",
                };
                let priority = text(item, "priority").unwrap_or("medium");
                add(
                    &mut detail,
                    &format!("{status} {content} · {priority} priority"),
                );
            }
            let arguments = if items.is_empty() {
                "clear".into()
            } else {
                count_label(items.len(), "step", "steps")
            };
            ("Plan", arguments, text_block(detail), PREVIEW_LINES)
        }
        "load_capability" => (
            "Load",
            format!("capability {}", text(input, "id")?),
            Vec::new(),
            0,
        ),
        "read_skill_resource" | "run_skill_script" => {
            let skill = text(input, "skill_name")?;
            let script = name == "run_skill_script";
            let target = text(
                input,
                if script {
                    "script_name"
                } else {
                    "resource_name"
                },
            )?;
            let mut arguments = format!("{skill} / {target}");
            if let Some(args) = input.get("args").filter(|value| !value.is_null()) {
                arguments.push_str(&format!(" · {}", compact_value(args)));
            }
            (
                "Skill",
                arguments,
                Vec::new(),
                if script { PREVIEW_LINES } else { 0 },
            )
        }
        "search_tools" => {
            let queries = input.get("queries")?.as_array()?;
            let arguments = queries
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(", ");
            ("ToolSearch", arguments, Vec::new(), 0)
        }
        _ => return None,
    };
    Some(ToolInput {
        name: name.into(),
        arguments,
        input,
        changes,
        preview_lines,
    })
}

/// What a `run_code` script printed and returned, without the wrapper Code Mode puts
/// around them: `{}` for nothing, `{"output": printed}`, or `{"output": printed,
/// "result": value}`. Printed text comes first and the returned value follows it, as in
/// a Python session. A value returned without printing arrives bare and is kept as it is.
pub fn script_output(raw: &Value) -> String {
    let wrapped = raw.as_object().filter(|fields| {
        fields.keys().all(|key| key == "output" || key == "result")
            && (fields.is_empty() || fields.get("output").is_some_and(Value::is_string))
    });
    let Some(fields) = wrapped else {
        return pretty_value(raw);
    };
    let mut output = text(raw, "output")
        .unwrap_or_default()
        .trim_end()
        .to_owned();
    if let Some(result) = fields.get("result") {
        if !output.is_empty() {
            output.push('\n');
        }
        output.push_str(&pretty_value(result));
    }
    output
}

/// Write a tool's input as the inside of a call: `query: "flaky test", limit: 5`.
pub fn signature(input: &Value) -> String {
    match input {
        Value::Null => String::new(),
        Value::Object(values) => values
            .iter()
            .map(|(key, value)| format!("{key}: {}", compact_value(value)))
            .collect::<Vec<_>>()
            .join(", "),
        other => compact_value(other),
    }
}

fn compact_value(value: &Value) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| value.to_string())
}

pub fn text<'a>(input: &'a Value, key: &str) -> Option<&'a str> {
    input.get(key)?.as_str()
}

pub fn pretty_value(value: &Value) -> String {
    value.as_str().map(str::to_owned).unwrap_or_else(|| {
        serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string())
    })
}

pub fn preview(text: &str) -> String {
    let mut chars = text
        .lines()
        .map(str::trim)
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .collect::<Vec<_>>();
    if chars.len() > 110 {
        chars.truncate(109);
        chars.push('…');
    }
    chars.into_iter().collect()
}

pub fn count_label(count: usize, singular: &str, plural: &str) -> String {
    format!("{count} {}", if count == 1 { singular } else { plural })
}

fn append_file_input(changes: &mut Vec<DetailBlock>, path: &str, input: &Value, write: bool) {
    if write {
        if let Some(content) = text(input, "content") {
            changes.push(DetailBlock::FileDiff {
                path: path.to_owned(),
                old: None,
                new: content.to_owned(),
            });
        }
        return;
    }
    if let Some(replacements) = input.get("replacements").and_then(Value::as_array) {
        for replacement in replacements {
            append_replacement(changes, path, replacement);
        }
    } else {
        append_replacement(changes, path, input);
    }
}

fn append_replacement(changes: &mut Vec<DetailBlock>, path: &str, input: &Value) {
    let old = text(input, "old_text").map(str::to_owned);
    let new = text(input, "new_text").map(str::to_owned);
    if old.is_some() || new.is_some() {
        changes.push(DetailBlock::FileDiff {
            path: path.to_owned(),
            old,
            new: new.unwrap_or_default(),
        });
    }
}

fn add(detail: &mut String, line: &str) {
    if line.is_empty() {
        return;
    }
    if !detail.is_empty() {
        detail.push('\n');
    }
    detail.push_str(line);
}
