//! Convert Maki portable format 1 into a Jcode session snapshot.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use anyhow::{Context, Result, ensure};
use base64::{
    Engine, alphabet,
    engine::general_purpose::{GeneralPurpose, GeneralPurposeConfig},
};
use chrono::{DateTime, Datelike, Timelike, Utc};
use serde_json::{Value, json};

fn timestamp(value: &Value) -> Option<DateTime<Utc>> {
    let date = if let Some(seconds) = value.as_i64() {
        DateTime::from_timestamp(seconds, 0)?
    } else {
        let stamp = value.as_str()?;
        let parsed = DateTime::parse_from_rfc3339(stamp).ok().or_else(|| {
            // ISO 8601 also permits compact offsets and reduced time precision.
            let separator = stamp.char_indices().nth(10)?.0;
            let time_start = stamp.char_indices().nth(11)?.0;
            let normalized = format!("{}T{}", &stamp[..separator], &stamp[time_start..]);
            [
                "%Y-%m-%dT%H:%M:%S%.f%#z",
                "%Y-%m-%dT%H:%M%#z",
                "%Y-%m-%dT%H%#z",
            ]
            .iter()
            .find_map(|format| DateTime::parse_from_str(&normalized, format).ok())
        })?;
        if parsed.year() < 1 || parsed.year() > 9999 || parsed.nanosecond() >= 1_000_000_000 {
            return None;
        }
        parsed.with_timezone(&Utc)
    };
    if !(1..=9999).contains(&date.year()) {
        return None;
    }
    DateTime::from_timestamp(date.timestamp(), date.timestamp_subsec_micros() * 1000)
}

fn read_date(value: &Value, location: &str, warnings: &mut Vec<String>) -> Option<DateTime<Utc>> {
    if value.is_null() {
        return None;
    }
    let date = timestamp(value);
    if date.is_none() {
        warnings.push(format!("{location}: invalid timestamp not imported"));
    }
    date
}

fn utc(date: DateTime<Utc>) -> String {
    date.to_rfc3339_opts(
        if date.timestamp_subsec_micros() == 0 {
            chrono::SecondsFormat::Secs
        } else {
            chrono::SecondsFormat::Micros
        },
        true,
    )
}

fn text(value: &str) -> Value {
    json!({"type": "text", "text": value})
}

fn repr(value: &str) -> String {
    let quote = if value.contains('\'') && !value.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut repr = String::from(quote);
    for c in value.chars() {
        match c {
            '\\' => repr.push_str("\\\\"),
            '\t' => repr.push_str("\\t"),
            '\r' => repr.push_str("\\r"),
            '\n' => repr.push_str("\\n"),
            c if c == quote => {
                repr.push('\\');
                repr.push(c);
            }
            c if c.is_control() && (c as u32) < 256 => {
                repr.push_str(&format!("\\x{:02x}", c as u32))
            }
            c => repr.push(c),
        }
    }
    repr.push(quote);
    repr
}

fn block_kind(block: &Value) -> Option<&str> {
    block["type"].as_str()
}

fn base64_valid(data: &str) -> bool {
    const ENGINE: GeneralPurpose = GeneralPurpose::new(
        &alphabet::STANDARD,
        GeneralPurposeConfig::new().with_decode_allow_trailing_bits(true),
    );
    let unpadded = data.trim_end_matches('=');
    let encoded = if unpadded.len() % 4 == 0 {
        unpadded
    } else {
        data
    };
    !encoded.is_empty() && ENGINE.decode(encoded).is_ok()
}

fn convert_block(
    block: &Value,
    location: &str,
    warnings: &mut Vec<String>,
) -> Result<Option<Value>> {
    let kind =
        block_kind(block).with_context(|| format!("{location}: expected a typed content block"))?;
    match kind {
        "text" => {
            if let Some(value) = block["text"].as_str() {
                return Ok(Some(text(value)));
            }
        }
        "image" => {
            let source = &block["source"];
            if let (Some(media), Some(data)) =
                (source["media_type"].as_str(), source["data"].as_str())
            {
                if source.get("type").is_none_or(|v| v == "base64")
                    && matches!(
                        media,
                        "image/png" | "image/jpeg" | "image/gif" | "image/webp"
                    )
                    && base64_valid(data)
                {
                    return Ok(Some(
                        json!({"type": "image", "media_type": media, "data": data}),
                    ));
                }
            }
        }
        "tool_use" | "tool_result" => {
            if !block["thought_signature"].is_null() {
                warnings.push(format!("{location}: tool thought signature not imported"));
            }
            return Ok(Some(block.clone()));
        }
        "thinking" | "redacted_thinking" | "reasoning" | "anthropic_thinking"
        | "openai_reasoning" => {
            warnings.push(format!(
                "{location}: provider reasoning ({kind}) not imported"
            ));
            return Ok(None);
        }
        _ => {}
    }
    let kind = repr(kind);
    warnings.push(format!(
        "{location}: unsupported or malformed block {kind} not imported"
    ));
    Ok(Some(text(&format!("[Maki block omitted: {kind}]"))))
}

fn token(value: &Value) -> Option<&str> {
    value.as_str().filter(|s| {
        !s.is_empty()
            && s.bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
    })
}

fn tool_payload(block: &Value) -> Option<(&str, Value)> {
    if block["type"] == "tool_use" {
        let id = token(&block["id"])?;
        let name = token(&block["name"])?;
        let input = block["input"].as_object()?;
        Some((
            id,
            json!({"type": "tool_use", "id": id, "name": name, "input": input}),
        ))
    } else {
        let id = token(&block["tool_use_id"])?;
        let content = block["content"].as_str()?;
        let is_error = match block.get("is_error") {
            Some(value) => value.as_bool()?,
            None => false,
        };
        Some((
            id,
            json!({"type": "tool_result", "tool_use_id": id, "content": content, "is_error": is_error}),
        ))
    }
}

#[derive(Default)]
struct NoteFormatter;

impl serde_json::ser::Formatter for NoteFormatter {
    fn begin_array_value<W: ?Sized + std::io::Write>(
        &mut self,
        writer: &mut W,
        first: bool,
    ) -> std::io::Result<()> {
        if first {
            Ok(())
        } else {
            writer.write_all(b", ")
        }
    }

    fn begin_object_key<W: ?Sized + std::io::Write>(
        &mut self,
        writer: &mut W,
        first: bool,
    ) -> std::io::Result<()> {
        self.begin_array_value(writer, first)
    }

    fn begin_object_value<W: ?Sized + std::io::Write>(
        &mut self,
        writer: &mut W,
    ) -> std::io::Result<()> {
        writer.write_all(b": ")
    }
}

fn note(block: &Value, kind: &str) -> Result<Value> {
    let keys = if kind == "tool_use" {
        ["id", "name", "input"]
    } else {
        ["tool_use_id", "content", "is_error"]
    };
    let mut details = Vec::new();
    for key in keys {
        if let Some(value) = block.get(key) {
            let mut encoded = Vec::new();
            serde::Serialize::serialize(
                value,
                &mut serde_json::Serializer::with_formatter(&mut encoded, NoteFormatter),
            )?;
            details.push(format!("\"{key}\": {}", String::from_utf8(encoded)?));
        }
    }
    Ok(text(&format!(
        "[Maki historical {kind}, not replayed] {{{}}}",
        details.join(", ")
    )))
}

type Position = (usize, usize);

struct Message {
    role: &'static str,
    id: String,
    date: Option<DateTime<Utc>>,
    blocks: Vec<Value>,
}

fn resolve_tools(messages: &mut [Message], warnings: &mut Vec<String>) -> Result<()> {
    let mut runs: Vec<(&str, Vec<Position>)> = Vec::new();
    let mut counts = HashMap::new();
    for (i, message) in messages.iter().enumerate() {
        if runs.last().is_none_or(|(role, _)| *role != message.role) {
            runs.push((message.role, Vec::new()));
        }
        let positions = &mut runs.last_mut().expect("run just initialized").1;
        for (j, block) in message.blocks.iter().enumerate() {
            positions.push((i, j));
            let kind = block_kind(block).expect("converted block type");
            if let Some(key) = match kind {
                "tool_use" => Some("id"),
                "tool_result" => Some("tool_use_id"),
                _ => None,
            } {
                if let Some(id) = token(&block[key]) {
                    *counts.entry((kind, id)).or_insert(0) += 1;
                }
            }
        }
    }

    let block = |(i, j): Position| &messages[i].blocks[j];
    let mut replay = HashMap::new();
    for pair in runs.windows(2) {
        let [("assistant", assistant), ("user", user)] = pair else {
            continue;
        };
        let calls: Vec<_> = assistant
            .iter()
            .copied()
            .filter(|&p| block_kind(block(p)) == Some("tool_use"))
            .collect();
        let results: Vec<_> = user
            .iter()
            .copied()
            .take_while(|&p| block_kind(block(p)) == Some("tool_result"))
            .collect();
        if calls.is_empty()
            || calls.len() != results.len()
            || user[results.len()..]
                .iter()
                .any(|&p| block_kind(block(p)) == Some("tool_result"))
        {
            continue;
        }
        let positions = calls.iter().chain(&results).copied();
        let Some(payloads) = positions
            .clone()
            .map(|p| tool_payload(block(p)))
            .collect::<Option<Vec<_>>>()
        else {
            continue;
        };
        let call_ids: HashSet<_> = payloads[..calls.len()].iter().map(|(id, _)| *id).collect();
        let result_ids: HashSet<_> = payloads[calls.len()..].iter().map(|(id, _)| *id).collect();
        if call_ids == result_ids
            && call_ids.iter().all(|id| {
                counts.get(&("tool_use", id)) == Some(&1)
                    && counts.get(&("tool_result", id)) == Some(&1)
            })
        {
            replay.extend(positions.zip(payloads.into_iter().map(|(_, value)| value)));
        }
    }

    for (i, message) in messages.iter_mut().enumerate() {
        for (j, block) in message.blocks.iter_mut().enumerate() {
            let Some(kind @ ("tool_use" | "tool_result")) = block_kind(block) else {
                continue;
            };
            if let Some(native) = replay.remove(&(i, j)) {
                *block = native;
            } else {
                let fallback = note(block, kind)?;
                warnings.push(format!(
                    "{}: unmatched, malformed, or out-of-order {kind} preserved as a note",
                    message.id
                ));
                *block = fallback;
            }
        }
    }
    Ok(())
}

/// Convert a transcript without touching the filesystem. Return conversion diagnostics
/// alongside the snapshot, or an error for an invalid envelope or fully filtered history.
pub fn convert(
    transcript: &Value,
    session_id: &str,
    cwd: &Path,
    updated_at: Option<i64>,
) -> Result<(Value, Vec<String>)> {
    ensure!(
        transcript["format"].as_i64() == Some(1),
        "expected a Maki portable transcript with format 1"
    );
    let source_messages = transcript["messages"]
        .as_array()
        .context("Maki portable transcript must contain a messages list")?;
    let mut warnings = Vec::new();
    let mut messages = Vec::new();
    let mut dates = Vec::new();
    for (index, message) in source_messages.iter().enumerate() {
        let location = format!("messages[{index}]");
        let role = match message["role"].as_str() {
            Some("assistant") => "assistant",
            Some("user") => "user",
            _ => anyhow::bail!("{location}: expected a user or assistant message"),
        };
        let source_blocks = message["content"]
            .as_array()
            .with_context(|| format!("{location}: expected a content list"))?;
        warn_unknown(
            message,
            &["role", "content", "timestamp", "kind", "display_text"],
            &format!("{location}: message metadata"),
            &mut warnings,
        );
        let date = read_date(&message["timestamp"], &location, &mut warnings);
        dates.extend(date);
        let display = &message["display_text"];
        if message.get("kind").is_some_and(|kind| kind != "turn")
            || (!display.is_null() && display.as_str().is_none_or(str::is_empty))
        {
            warnings.push(format!(
                "{location}: observation, synthetic, or malformed display message omitted"
            ));
            // Hidden messages split tool batches even though they never reach the snapshot.
            messages.push(Message {
                role: "omitted",
                id: String::new(),
                date: None,
                blocks: Vec::new(),
            });
            continue;
        }
        let blocks = if let Some(display) = display.as_str() {
            let visible = vec![text(display)];
            if source_blocks != &visible {
                warnings.push(format!(
                    "{location}: replaced hidden model content with visible display_text"
                ));
            }
            visible
        } else {
            let mut blocks = Vec::new();
            for (position, block) in source_blocks.iter().enumerate() {
                blocks.extend(convert_block(
                    block,
                    &format!("{location}.content[{position}]"),
                    &mut warnings,
                )?);
            }
            blocks
        };
        if blocks.is_empty() {
            warnings.push(format!("{location}: empty message omitted"));
            continue;
        }
        let id = format!("{session_id}-message-{}", index + 1);
        messages.push(Message {
            role,
            id,
            date,
            blocks,
        });
    }
    resolve_tools(&mut messages, &mut warnings)?;
    let messages: Vec<_> = messages
        .into_iter()
        .filter(|message| message.role != "omitted")
        .map(|message| {
            let mut stored =
                json!({"id": message.id, "role": message.role, "content": message.blocks});
            if let Some(date) = message.date {
                stored["timestamp"] = json!(utc(date));
            }
            stored
        })
        .collect();
    ensure!(
        !messages.is_empty(),
        "Maki transcript contains no importable messages"
    );

    warn_unknown(
        transcript,
        &[
            "format",
            "messages",
            "title",
            "model",
            "mode",
            "fast",
            "created_at",
            "updated_at",
        ],
        "Maki metadata",
        &mut warnings,
    );
    if transcript.get("mode").is_some_and(|mode| mode != "build")
        || transcript.get("fast").is_some_and(|fast| fast != false)
    {
        warnings.push("Maki mode/fast settings not imported".into());
    }
    let mut snapshot = json!({"id": session_id, "parent_id": null, "title": null, "working_dir": cwd.to_string_lossy(), "status": "Closed", "messages": messages});
    for key in ["title", "model"] {
        let value = &transcript[key];
        if let Some(string) = value.as_str() {
            if key == "model" && (string.trim().is_empty() || string.contains([':', '@'])) {
                warnings
                    .push("Maki model with an empty or explicit route ID was not imported".into());
            } else {
                snapshot[key] = value.clone();
            }
        } else if !value.is_null() {
            warnings.push(format!("Maki {key} is not a string and was not imported"));
        }
    }
    let source_created = read_date(&transcript["created_at"], "created_at", &mut warnings);
    let source_updated = read_date(&json!(updated_at), "source updated_at", &mut warnings)
        .or_else(|| read_date(&transcript["updated_at"], "updated_at", &mut warnings));
    let updated = source_updated
        .or_else(|| dates.iter().copied().max())
        .or(source_created)
        .unwrap_or_else(Utc::now);
    let created = source_created
        .or_else(|| dates.into_iter().min())
        .unwrap_or(updated);
    snapshot["created_at"] = json!(utc(created));
    snapshot["updated_at"] = json!(utc(updated));
    Ok((snapshot, warnings))
}

fn warn_unknown(value: &Value, known: &[&str], location: &str, warnings: &mut Vec<String>) {
    if let Some(map) = value.as_object() {
        let mut unknown: Vec<_> = map
            .keys()
            .filter(|key| !known.contains(&key.as_str()))
            .collect();
        unknown.sort_unstable();
        warnings.extend(
            unknown
                .into_iter()
                .map(|key| format!("{location} {} not imported", repr(key))),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const EPOCH: i64 = 1_704_153_600;

    fn call(id: &str) -> Value {
        json!({"type": "tool_use", "id": id, "name": "demo_tool", "input": {"x": 1}})
    }

    fn result(id: &str) -> Value {
        json!({"type": "tool_result", "tool_use_id": id, "content": "output"})
    }

    fn message(role: &str, blocks: Vec<Value>) -> Value {
        json!({"role": role, "content": blocks})
    }

    fn snapshot(messages: Vec<Value>, metadata: Value) -> Result<(Value, Vec<String>)> {
        let mut transcript = metadata;
        transcript["format"] = json!(1);
        transcript["messages"] = json!(messages);
        convert(
            &transcript,
            "session-test",
            Path::new("/project"),
            Some(EPOCH),
        )
    }

    fn blocks(snapshot: &Value) -> impl Iterator<Item = &Value> {
        snapshot["messages"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|m| m["content"].as_array().unwrap())
    }

    #[test]
    fn native_shape_and_metadata() {
        let (converted, warnings) = snapshot(vec![json!({"role": "user", "content": [text("hello")], "timestamp": "2024-01-01T04:30:00+04:30"})], json!({"mode": "build", "fast": false, "title": "Synthetic", "model": "test-model"})).unwrap();
        assert!(warnings.is_empty());
        assert_eq!(
            converted,
            json!({
                "id": "session-test", "parent_id": null, "title": "Synthetic", "model": "test-model",
                "working_dir": "/project", "created_at": "2024-01-01T00:00:00Z", "updated_at": "2024-01-02T00:00:00Z",
                "status": "Closed", "messages": [{"id": "session-test-message-1", "role": "user", "content": [text("hello")], "timestamp": "2024-01-01T00:00:00Z"}]
            })
        );
    }

    #[test]
    fn complete_ordered_tool_history_and_native_images() {
        let image = json!({"type": "image", "media_type": "image/png", "data": "aGk="});
        let mut portable = image.clone();
        portable["type"] = json!("base64");
        let mut a = result("a");
        let mut b = result("b");
        b["is_error"] = json!(true);
        let (converted, warnings) = snapshot(
            vec![
                message(
                    "user",
                    vec![
                        text("before"),
                        json!({"type": "image", "source": portable}),
                        text("after"),
                    ],
                ),
                message("assistant", vec![text("checking"), call("a"), call("b")]),
                message("user", vec![b.clone()]),
                message("user", vec![a.clone(), text("continue")]),
                message("assistant", vec![text("done")]),
            ],
            json!({}),
        )
        .unwrap();
        assert!(warnings.is_empty());
        a["is_error"] = json!(false);
        let expected = [
            text("before"),
            image,
            text("after"),
            text("checking"),
            call("a"),
            call("b"),
            b,
            a,
            text("continue"),
            text("done"),
        ];
        assert!(blocks(&converted).eq(expected.iter()));
    }

    #[test]
    fn incomplete_invalid_or_duplicate_batches_become_notes() {
        let assistant = |content| message("assistant", content);
        let user = |content| message("user", content);
        let mut malformed_call = call("a");
        malformed_call["input"] = json!([]);
        let mut malformed_result = result("a");
        malformed_result["content"] = json!([]);
        for messages in [
            vec![assistant(vec![call("a")])],
            vec![user(vec![result("a")])],
            vec![
                assistant(vec![call("a"), call("b")]),
                user(vec![result("a")]),
            ],
            vec![
                assistant(vec![call("a")]),
                user(vec![text("new turn"), result("a")]),
            ],
            vec![user(vec![call("a")]), assistant(vec![result("a")])],
            vec![
                assistant(vec![call("a")]),
                user(vec![result("a"), result("a")]),
            ],
            vec![assistant(vec![call("a")]), user(vec![malformed_result])],
            vec![assistant(vec![malformed_call]), user(vec![result("a")])],
            vec![
                assistant(vec![call("a")]),
                user(vec![result("a")]),
                assistant(vec![call("a")]),
            ],
        ] {
            let (converted, warnings) = snapshot(messages, json!({})).unwrap();
            assert!(blocks(&converted).all(|block| block["type"] == "text"));
            assert!(
                blocks(&converted)
                    .any(|block| block["text"].as_str().unwrap().contains("Maki historical"))
            );
            assert!(warnings.iter().any(|w| w.contains("preserved as a note")));
        }
        let (converted, _) = snapshot(vec![assistant(vec![call("a")])], json!({})).unwrap();
        assert_eq!(
            blocks(&converted).next().unwrap()["text"],
            r#"[Maki historical tool_use, not replayed] {"id": "a", "name": "demo_tool", "input": {"x": 1}}"#
        );
    }

    #[test]
    fn reasoning_signatures_and_permissions_are_not_imported() {
        let mut signed = call("a");
        signed["thought_signature"] = json!("secret");
        let (converted, warnings) = snapshot(vec![
            message("assistant", vec![json!({"type": "thinking", "thinking": "private trace", "signature": "secret"}), signed]),
            message("user", vec![result("a")]),
        ], json!({"mode": "plan", "fast": true, "permissions":{"always_allow": ["demo_tool"]}})).unwrap();
        let encoded = converted.to_string();
        for item in [
            "permissions",
            "secret",
            "private trace",
            "reasoning",
            "fast",
            "mode",
        ] {
            assert!(!encoded.contains(item), "leaked {item}");
        }
        assert_eq!(converted["messages"][0]["content"], json!([call("a")]));
        for item in ["permissions", "reasoning", "signature", "mode/fast"] {
            assert!(
                warnings.iter().any(|w| w.contains(item)),
                "no diagnostic for {item}"
            );
        }
    }

    #[test]
    fn unsupported_content_and_invalid_dates_warn_without_disclosing_payload() {
        let (converted, warnings) = snapshot(vec![json!({"role": "user", "content": [
            text("kept"), json!({"type": "image", "source": {"media_type": "image/png", "data": "@@"}}),
            json!({"type": "unknown", "secret": "don't copy"})], "timestamp": "2024-01-01"})], json!({})).unwrap();
        assert_eq!(blocks(&converted).next(), Some(&text("kept")));
        assert!(!converted.to_string().contains("don't copy"));
        assert_eq!(warnings.len(), 3);
        assert_eq!(converted["created_at"], converted["updated_at"]);
    }

    #[test]
    fn rejects_bad_envelopes() {
        for data in [
            json!({"format": true, "messages": []}),
            json!({"format": 1.0, "messages": []}),
            json!({"format": 2, "messages": []}),
            json!({"format": 1, "messages": "bad"}),
            json!({"format": 1, "messages": [message("system", vec![text("no")])]}),
            json!({"format": 1, "messages": [{"role": "user", "content": "bad"}]}),
            json!({"format": 1, "messages": [message("user", vec![json!({"type": 123})])]}),
        ] {
            assert!(
                convert(&data, "test", Path::new("/project"), None).is_err(),
                "accepted {data}"
            );
        }
    }

    #[test]
    fn hidden_messages_do_not_replay_or_close_tool_batches() {
        let (converted, warnings) = snapshot(vec![
            json!({"role": "user", "content":[text("expanded prompt")], "display_text":"visible input"}),
            message("assistant", vec![call("a")]),
            json!({"role": "user", "content":[text("external observation")], "kind":"observation"}),
            json!({"role": "user", "content":[text("synthetic prompt")], "display_text":""}),
            message("user", vec![result("a")]),
        ], json!({"model": "custom-provider:some-model"})).unwrap();
        assert_eq!(blocks(&converted).next(), Some(&text("visible input")));
        assert!(blocks(&converted).all(|block| block["type"] == "text"));
        assert!(converted.get("model").is_none());
        assert_eq!(converted["messages"][2]["id"], "session-test-message-5");
        let encoded = converted.to_string();
        for value in [
            "expanded prompt",
            "external observation",
            "synthetic prompt",
        ] {
            assert!(!encoded.contains(value));
        }
        for value in [
            "display_text",
            "synthetic",
            "route ID",
            "preserved as a note",
        ] {
            assert!(warnings.iter().any(|w| w.contains(value)));
        }
    }

    #[test]
    fn rejects_empty_or_fully_filtered_transcripts() {
        for messages in [
            vec![],
            vec![json!({"role":"user", "content":[text("observation")], "kind":"observation"})],
            vec![message(
                "assistant",
                vec![json!({"type": "thinking", "thinking": "hidden"})],
            )],
        ] {
            let error = snapshot(messages, json!({})).unwrap_err();
            assert!(error.to_string().contains("no importable messages"));
        }
    }

    #[test]
    fn timestamps_follow_precedence_and_include_hidden_message_dates() {
        let transcript = json!({"format": 1, "messages": [
            {"role": "user", "kind": "observation", "content": [], "timestamp": 0},
            {"role": "user", "content": [text("hello")], "timestamp": "2024-01-01T04:30:00.123456789+0430"}
        ], "created_at": false, "updated_at": "2024-01-04T00:00:00Z"});
        let (converted, warnings) =
            convert(&transcript, "test", Path::new("/project"), Some(i64::MAX)).unwrap();
        assert_eq!(converted["created_at"], "1970-01-01T00:00:00Z");
        assert_eq!(converted["updated_at"], "2024-01-04T00:00:00Z");
        assert_eq!(
            converted["messages"][0]["timestamp"],
            "2024-01-01T00:00:00.123456Z"
        );
        assert_eq!(warnings.len(), 3);
        let mut transcript = transcript;
        transcript["updated_at"] = Value::Null;
        let (converted, _) = convert(&transcript, "test", Path::new("/project"), None).unwrap();
        assert_eq!(converted["updated_at"], "2024-01-01T00:00:00.123456Z");
    }
}
