//! Convert a Jcode session snapshot to Maki's portable format 1.

use std::collections::{HashMap, HashSet};

use anyhow::{Result, ensure};
use base64::{
    Engine as _, alphabet,
    engine::general_purpose::{GeneralPurpose, PAD},
};
use serde_json::{Value, json};

struct Block {
    path: String,
    data: Value,
}

impl Block {
    fn kind(&self) -> &str {
        self.data["type"].as_str().expect("normalized block type")
    }

    fn tool_id(&self) -> Option<&str> {
        self.data[tool_field(self.kind())?]
            .as_str()
            .filter(|id| token(id))
    }
}

type Row<'a> = (&'a str, Vec<Block>);

fn tool_field(kind: &str) -> Option<&'static str> {
    match kind {
        "tool_use" => Some("id"),
        "tool_result" => Some("tool_use_id"),
        _ => None,
    }
}

fn token(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
}

fn identifier(value: &str) -> bool {
    let mut chars = value.chars();
    chars.next().is_some_and(|c| c == '_' || c.is_alphabetic())
        && chars.all(|c| c == '_' || c.is_alphanumeric())
}

fn whitespace(c: char) -> bool {
    // Python treats these four information separators as whitespace as well.
    c.is_whitespace() || matches!(c, '\u{1c}'..='\u{1f}')
}

fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(v) => *v,
        Value::Number(v) => v.as_f64() != Some(0.0),
        Value::String(v) => !v.is_empty(),
        Value::Array(v) => !v.is_empty(),
        Value::Object(v) => !v.is_empty(),
    }
}

fn valid_base64(data: &str) -> bool {
    // Python's strict decoder accepts nonzero unused bits in the last sextet.
    const ENGINE: GeneralPurpose = GeneralPurpose::new(
        &alphabet::STANDARD,
        PAD.with_decode_allow_trailing_bits(true),
    );
    !data.is_empty() && ENGINE.decode(data).is_ok()
}

fn normalize(value: &Value, path: String, warnings: &mut Vec<String>) -> Option<Block> {
    let kind = value["type"].as_str();
    let data = match kind {
        _ if !value.is_object() => {
            warnings.push(format!("{path}: malformed content block omitted"));
            return None;
        }
        Some("text") if value["text"].is_string() => {
            let text = value["text"].as_str().unwrap();
            let trimmed = text.trim_start_matches(whitespace);
            if trimmed.starts_with("<system-reminder>") || trimmed.starts_with("[Scheduled task]\n")
            {
                warnings.push(format!("{path}: internal Jcode text omitted"));
                return None;
            }
            json!({"type": "text", "text": text})
        }
        Some("image") => {
            if let (Some(media), Some(data)) =
                (value["media_type"].as_str(), value["data"].as_str())
            {
                if matches!(
                    media,
                    "image/png" | "image/jpeg" | "image/gif" | "image/webp"
                ) && valid_base64(data)
                {
                    return Some(Block {
                        path,
                        data: json!({"type": "image", "source": {
                            "type": "base64", "media_type": media, "data": data,
                        }}),
                    });
                }
            }
            warnings.push(format!("{path}: unsupported or malformed image omitted"));
            return None;
        }
        Some("tool_use") => {
            if !value["thought_signature"].is_null() {
                warnings.push(format!(
                    "{path}: provider-specific tool thought signature omitted"
                ));
            }
            json!({"type": "tool_use", "id": value["id"], "name": value["name"], "input": value["input"]})
        }
        Some("tool_result") => json!({"type": "tool_result", "tool_use_id": value["tool_use_id"],
            "content": value["content"], "is_error": value["is_error"]}),
        _ => {
            let label = kind.filter(|s| identifier(s)).unwrap_or("unknown");
            warnings.push(format!(
                "{path}: unsupported or malformed {label} block omitted"
            ));
            return None;
        }
    };
    Some(Block { path, data })
}

/// Separate Jcode result rows may form one Maki user row, but never move
/// results across another turn, ordinary content, or an unrelated result row.
fn coalesce_results<'a>(rows: Vec<Row<'a>>) -> Vec<Row<'a>> {
    let mut grouped = Vec::new();
    let mut rows = rows.into_iter().peekable();
    while let Some((role, blocks)) = rows.next() {
        let ids: HashSet<_> = blocks
            .iter()
            .filter(|b| b.kind() == "tool_use")
            .filter_map(Block::tool_id)
            .collect();
        if role == "assistant"
            && !ids.is_empty()
            && rows.peek().is_some_and(|(next_role, next)| {
                *next_role == "user" && next[0].kind() == "tool_result"
            })
        {
            let (_, mut results) = rows.next().unwrap();
            while results.last().is_some_and(|b| b.kind() == "tool_result")
                && rows.peek().is_some_and(|(next_role, next)| {
                    *next_role == "user"
                        && next[0].kind() == "tool_result"
                        && next[0].tool_id().is_some_and(|id| ids.contains(id))
                })
            {
                results.extend(rows.next().unwrap().1);
            }
            grouped.push((role, blocks));
            grouped.push(("user", results));
        } else {
            grouped.push((role, blocks));
        }
    }
    grouped
}

fn complete_tool_ids<'a>(rows: &'a [Row<'_>]) -> HashSet<&'a str> {
    let mut counts = HashMap::new();
    for block in rows.iter().flat_map(|(_, blocks)| blocks) {
        if let Some(id) = block.tool_id() {
            *counts.entry((block.kind(), id)).or_insert(0) += 1;
        }
    }
    let mut paired = HashSet::new();
    for pair in rows.windows(2) {
        let [("assistant", assistant), ("user", user)] = pair else {
            continue;
        };
        let calls: Vec<_> = assistant
            .iter()
            .filter(|b| b.kind() == "tool_use")
            .collect();
        let results: Vec<_> = user
            .iter()
            .take_while(|b| b.kind() == "tool_result")
            .collect();
        if calls.is_empty()
            || results.is_empty()
            || user[results.len()..]
                .iter()
                .any(|b| b.kind() == "tool_result")
        {
            continue;
        }
        let ids: HashSet<_> = calls.iter().map(|b| b.tool_id()).collect();
        if ids.contains(&None)
            || ids != results.iter().map(|b| b.tool_id()).collect()
            || ids.iter().flatten().any(|id| {
                counts.get(&("tool_use", id)) != Some(&1)
                    || counts.get(&("tool_result", id)) != Some(&1)
            })
            || !calls
                .iter()
                .all(|b| b.data["name"].as_str().is_some_and(token) && b.data["input"].is_object())
            || !results.iter().all(|b| {
                b.data["content"].is_string()
                    && (b.data["is_error"].is_null() || b.data["is_error"].is_boolean())
            })
        {
            continue;
        }
        paired.extend(ids.into_iter().flatten());
    }
    paired
}

fn display_json(value: &Value) -> String {
    match value {
        Value::Array(items) => format!(
            "[{}]",
            items
                .iter()
                .map(display_json)
                .collect::<Vec<_>>()
                .join(", ")
        ),
        Value::Object(fields) => format!(
            "{{{}}}",
            fields
                .iter()
                .map(|(key, value)| { format!("{}: {}", json!(key), display_json(value)) })
                .collect::<Vec<_>>()
                .join(", ")
        ),
        _ => value.to_string(),
    }
}

fn fallback(block: &Block) -> Value {
    let (label, fields) = if block.kind() == "tool_use" {
        ("tool call", ["id", "name", "input"])
    } else {
        ("tool result", ["tool_use_id", "content", "is_error"])
    };
    let payload = fields
        .iter()
        .map(|key| format!("{}: {}", json!(key), display_json(&block.data[*key])))
        .collect::<Vec<_>>()
        .join(", ");
    json!({"type": "text", "text": format!("[Jcode historical {label}, not replayed] {{{payload}}}")})
}

/// Return a portable transcript and compatibility warnings without I/O.
pub fn convert(snapshot: &Value) -> Result<(Value, Vec<String>)> {
    let messages = snapshot["messages"]
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("Jcode snapshot must contain a messages array"))?;
    let mut warnings = Vec::new();
    let mut transcript = json!({"format": 1, "mode": "build", "fast": false});
    let nonempty = |value: &Value| {
        value
            .as_str()
            .is_some_and(|s| !s.trim_matches(whitespace).is_empty())
    };
    for field in ["custom_title", "title", "save_label"] {
        if nonempty(&snapshot[field]) {
            transcript["title"] = snapshot[field].clone();
            break;
        }
    }
    if nonempty(&snapshot["model"]) {
        transcript["model"] = snapshot["model"].clone();
    }
    if truthy(&snapshot["compaction"]) {
        warnings.push("Jcode compaction state omitted; using stored conversation messages".into());
    }
    for field in ["memory_injections", "replay_events", "env_snapshots"] {
        if truthy(&snapshot[field]) {
            warnings.push(format!("Jcode {field} omitted from portable transcript"));
        }
    }

    let mut rows = Vec::new();
    for (index, message) in messages.iter().enumerate() {
        let path = format!("messages[{index}]");
        if !message.is_object() {
            warnings.push(format!("{path}: malformed message omitted"));
            continue;
        }
        let role = message["role"].as_str();
        if !message["display_role"].is_null() || matches!(role, Some("system" | "developer")) {
            warnings.push(format!("{path}: internal Jcode message omitted"));
            continue;
        }
        let (Some(role @ ("user" | "assistant")), Some(content)) =
            (role, message["content"].as_array())
        else {
            warnings.push(format!(
                "{path}: unsupported role or malformed content omitted"
            ));
            continue;
        };
        let blocks: Vec<_> = content
            .iter()
            .enumerate()
            .filter_map(|(i, item)| normalize(item, format!("{path}.content[{i}]"), &mut warnings))
            .collect();
        if !blocks.is_empty() {
            rows.push((role, blocks));
        } else if content.is_empty() {
            warnings.push(format!("{path}: empty message omitted"));
        }
    }

    ensure!(
        !rows.is_empty(),
        "Jcode snapshot contains no importable messages"
    );
    let rows = coalesce_results(rows);
    let paired = complete_tool_ids(&rows);
    let converted: Vec<_> = rows.iter().map(|(role, blocks)| {
        let content: Vec<_> = blocks.iter().map(|block| {
            let kind = block.kind();
            if tool_field(kind).is_some() && !block.tool_id().is_some_and(|id| paired.contains(id)) {
                warnings.push(format!("{}: {kind} is not in a complete, ordered tool round; preserved as text", block.path));
                return fallback(block);
            }
            let mut data = block.data.clone();
            if kind == "tool_result" && data["is_error"] != true {
                data.as_object_mut().unwrap().remove("is_error");
            }
            data
        }).collect();
        json!({"role": role, "content": content})
    }).collect();
    transcript["messages"] = Value::Array(converted);
    Ok((transcript, warnings))
}

#[cfg(test)]
mod tests {
    use super::*;

    const PNG: &str = concat!(
        "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/",
        "x8AAwMCAO+jf2kAAAAASUVORK5CYII=",
    );

    fn message(role: &str, content: Vec<Value>) -> Value {
        json!({"role": role, "content": content})
    }

    fn text(value: &str) -> Value {
        json!({"type": "text", "text": value})
    }

    fn call(id: &str) -> Value {
        json!({"type": "tool_use", "id": id, "name": "read", "input": {"path": "test.txt"}})
    }

    fn result(id: &str, output: &str) -> Value {
        json!({"type": "tool_result", "tool_use_id": id, "content": output})
    }

    fn all_blocks(out: &Value) -> impl Iterator<Item = &Value> {
        out["messages"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|m| m["content"].as_array().unwrap())
    }

    #[test]
    fn minimal_portable_format() {
        let user = message("user", vec![text("hello")]);
        let (out, warnings) = convert(&json!({"title": "Synthetic", "messages": [user]})).unwrap();
        assert_eq!(
            out,
            json!({"format": 1, "mode": "build", "fast": false, "title": "Synthetic", "messages": [user]})
        );
        assert!(warnings.is_empty());
    }

    #[test]
    fn preserves_images_text_and_parallel_results_in_order() {
        let assistant = message("assistant", vec![text("Reading"), call("t1"), call("t2")]);
        let done = message("assistant", vec![text("Done")]);
        let mut failure = result("t2", "two");
        failure["is_error"] = json!(true);
        let mut success = result("t1", "one");
        success["is_error"] = json!(false);
        let src = json!({"title": "Synthetic", "model": "synthetic-model", "messages": [
            message("user", vec![text("before"), json!({"type": "image", "media_type": "image/png", "data": PNG}), text("после")]),
            assistant,
            message("user", vec![success]),
            message("user", vec![failure.clone()]),
            done,
        ]});
        let original = src.clone();
        let (mut out, warnings) = convert(&src).unwrap();
        assert!(warnings.is_empty());
        assert_eq!(out["model"], "synthetic-model");
        assert_eq!(
            out["messages"],
            json!([
                message(
                    "user",
                    vec![
                        text("before"),
                        json!({"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": PNG}}),
                        text("после")
                    ]
                ),
                assistant,
                message("user", vec![result("t1", "one"), failure]),
                done,
            ])
        );
        out["messages"][1]["content"][1]["input"]["path"] = json!("different");
        assert_eq!(src, original);
    }

    #[test]
    fn dangling_orphaned_late_ambiguous_and_invalid_tools_are_inert() {
        let mut bad = result("bad", "unused");
        bad["content"] = json!(["invalid"]);
        let rows = [
            message("user", vec![result("orphan", "result")]),
            message("assistant", vec![call("late")]),
            message("user", vec![text("intervening user turn")]),
            message("user", vec![result("late", "result")]),
            message(
                "assistant",
                vec![
                    call("duplicate"),
                    call("duplicate"),
                    call("bad"),
                    call("good"),
                ],
            ),
            message(
                "user",
                vec![result("duplicate", "result"), bad, result("good", "result")],
            ),
            message("assistant", vec![call("unfinished")]),
        ];
        let (out, warnings) = convert(&json!({"messages": rows})).unwrap();
        assert_eq!(out["messages"].as_array().unwrap().len(), rows.len());
        let blocks: Vec<_> = all_blocks(&out).collect();
        assert!(blocks.iter().all(|b| b["type"] == "text"));
        assert_eq!(warnings.len(), 11);
        assert!(
            blocks.last().unwrap()["text"]
                .as_str()
                .unwrap()
                .contains(r#""id": "unfinished""#)
        );
        assert!(
            blocks[0]["text"]
                .as_str()
                .unwrap()
                .contains(r#""tool_use_id": "orphan""#)
        );
    }

    #[test]
    fn duplicated_ids_across_rounds_are_inert() {
        let pair = [
            message("assistant", vec![call("reused")]),
            message("user", vec![result("reused", "result")]),
        ];
        let (out, warnings) =
            convert(&json!({"messages": [pair[0], pair[1], pair[0], pair[1]]})).unwrap();
        assert_eq!(warnings.len(), 4);
        assert!(all_blocks(&out).all(|b| b["type"] == "text"));
    }

    #[test]
    fn one_invalid_block_disables_entire_batch() {
        for (in_call, field, invalid) in [
            (true, "id", json!("invalid id")),
            (true, "name", json!("read.file")),
            (true, "input", json!([])),
            (false, "content", json!(["not text"])),
            (false, "is_error", json!("true")),
        ] {
            let mut bad_call = call("bad");
            let mut bad_result = result("bad", "result");
            if in_call {
                bad_call[field] = invalid;
            } else {
                bad_result[field] = invalid;
            }
            let (out, warnings) = convert(&json!({"messages": [
                message("assistant", vec![call("good"), bad_call]),
                message("user", vec![result("good", "result"), bad_result]),
            ]}))
            .unwrap();
            assert_eq!(warnings.len(), 4, "{field}");
            assert!(all_blocks(&out).all(|b| b["type"] == "text"), "{field}");
        }
    }

    #[test]
    fn ordinary_text_prevents_later_results_from_pairing() {
        let assistant = message("assistant", vec![call("first"), call("second")]);
        for (result_rows, expected_len) in [
            (
                vec![
                    message("user", vec![result("first", "result"), text("between")]),
                    message("user", vec![result("second", "result")]),
                ],
                3,
            ),
            (
                vec![message(
                    "user",
                    vec![
                        result("first", "result"),
                        text("between"),
                        result("second", "result"),
                    ],
                )],
                2,
            ),
        ] {
            let rows: Vec<_> = std::iter::once(assistant.clone())
                .chain(result_rows)
                .collect();
            let (out, warnings) = convert(&json!({"messages": rows})).unwrap();
            assert_eq!(out["messages"].as_array().unwrap().len(), expected_len);
            assert_eq!(warnings.len(), 4);
            assert!(all_blocks(&out).all(|b| b["type"] == "text"));
            assert_eq!(out["messages"][1]["content"][1], text("between"));
        }
    }

    #[test]
    fn hidden_history_and_provider_state_do_not_leak() {
        let mut hidden_system = message("user", vec![text("SENSITIVE")]);
        hidden_system["display_role"] = json!("system");
        let mut hidden_background = hidden_system.clone();
        hidden_background["display_role"] = json!("background_task");
        let mut provider_call = call("t");
        provider_call["thought_signature"] = json!("SENSITIVE");
        let mut cached = text("hello");
        cached["cache_control"] = json!({"type": "ephemeral"});
        let mut visible = message(
            "user",
            vec![
                cached,
                json!({"type": "openai_reasoning", "encrypted_content": "SENSITIVE"}),
            ],
        );
        visible["timestamp"] = json!("2026-01-01T00:00:00Z");
        let src = json!({
            "title": "old title", "custom_title": "chosen title", "working_dir": "/private",
            "security_settings": {"secret": "SENSITIVE"}, "provider_session_id": "SENSITIVE",
            "compaction": {"summary_text": "SENSITIVE"}, "memory_injections": [{"text": "SENSITIVE"}],
            "messages": [hidden_system, hidden_background, message("developer", vec![text("SENSITIVE")]),
                message("user", vec![text("  <system-reminder>SENSITIVE</system-reminder>")]),
                message("user", vec![text("[Scheduled task]\nSENSITIVE")]),
                visible, message("assistant", vec![provider_call]), message("user", vec![result("t", "result")]),
            ],
        });
        let (out, warnings) = convert(&src).unwrap();
        assert_eq!(out["title"], "chosen title");
        assert_eq!(
            out["messages"],
            json!([
                message("user", vec![text("hello")]),
                message("assistant", vec![call("t")]),
                message("user", vec![result("t", "result")]),
            ])
        );
        assert!(!json!([out, warnings]).to_string().contains("SENSITIVE"));
        assert!(out.get("working_dir").is_none());
        assert!(warnings.iter().any(|w| w.contains("compaction")));
        assert!(warnings.iter().any(|w| w.contains("openai_reasoning")));
    }

    #[test]
    fn malformed_content_does_not_prevent_later_valid_messages() {
        let valid = message("assistant", vec![text("ok")]);
        let (out, warnings) = convert(&json!({"messages": [null, {"role": "user", "content": "bad"},
            message("user", vec![json!({}), json!({"type": "image", "media_type": "image/png", "data": "!"}),
                json!({"type": "image", "media_type": "image/svg+xml", "data": "YQ=="})]), valid]})).unwrap();
        assert_eq!(out["messages"], json!([valid]));
        assert_eq!(warnings.len(), 5);
    }

    #[test]
    fn empty_and_malformed_snapshots_fail() {
        assert!(
            convert(&json!({"messages": []}))
                .unwrap_err()
                .to_string()
                .contains("no importable messages")
        );
        assert!(
            convert(&json!({"messages": null}))
                .unwrap_err()
                .to_string()
                .contains("messages array")
        );
    }
}
