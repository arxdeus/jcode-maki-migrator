"""Convert Maki portable format 1 into a Jcode session snapshot."""

from __future__ import annotations

import base64
import binascii
import json
import re
from collections import Counter
from datetime import datetime, timezone
from itertools import groupby
from pathlib import Path


_TOOL_KEYS = {"tool_use": "id", "tool_result": "tool_use_id"}
_TOOL_TOKEN = re.compile(r"[A-Za-z0-9_-]+\Z")
_IMAGE_TYPES = {"image/png", "image/jpeg", "image/gif", "image/webp"}
_METADATA = {"format", "messages", "title", "model", "mode", "fast", "created_at", "updated_at"}


def _timestamp(value):
    if type(value) is int:
        return datetime.fromtimestamp(value, tz=timezone.utc)
    if isinstance(value, str):
        parsed = datetime.fromisoformat(value[:-1] + "+00:00" if value.endswith("Z") else value)
        if parsed.utcoffset() is not None:
            return parsed.astimezone(timezone.utc)
    raise ValueError("expected epoch seconds or a timestamp with a timezone")


def _utc(value):
    return value.isoformat().replace("+00:00", "Z")


def _text(text):
    return {"type": "text", "text": text}


def _tool_id(block):
    value = block.get(_TOOL_KEYS[block["type"]])
    return value if isinstance(value, str) and _TOOL_TOKEN.fullmatch(value) else None


def _tool_payload(block):
    kind = block["type"]
    if kind == "tool_use":
        name = block.get("name")
        if isinstance(name, str) and _TOOL_TOKEN.fullmatch(name) and isinstance(block.get("input"), dict):
            return {"type": kind, "id": _tool_id(block), "name": name, "input": block["input"]}
    elif isinstance(block.get("content"), str) and type(block.get("is_error", False)) is bool:
        return {"type": kind, "tool_use_id": _tool_id(block), "content": block["content"],
                "is_error": block.get("is_error", False)}
    return None


def _resolve_tools(messages, warnings):
    """Only replay complete assistant batches followed by a user result prefix."""
    runs = [
        (role, [block for message in run for block in message["content"]])
        for role, run in groupby(messages, key=lambda message: message["role"])
    ]
    counts = {kind: Counter() for kind in _TOOL_KEYS}
    for _, run in runs:
        for block in run:
            if block["type"] in _TOOL_KEYS:
                counts[block["type"]][_tool_id(block)] += 1

    replay = {}
    for index, (role, run) in enumerate(runs[:-1]):
        if role != "assistant":
            continue
        calls = [block for block in run if block["type"] == "tool_use"]
        if not calls:
            continue
        following_role, following = runs[index + 1]
        if following_role != "user":
            continue
        results = [block for block in following if block["type"] == "tool_result"]
        if not results or following[:len(results)] != results:
            continue
        ids = {_tool_id(block) for block in calls}
        if (None in ids or ids != {_tool_id(block) for block in results}
                or any(counts[kind][tool_id] != 1 for kind in counts for tool_id in ids)):
            continue
        payloads = [_tool_payload(block) for block in calls + results]
        if all(payload is not None for payload in payloads):
            replay.update((id(block), payload) for block, payload in zip(calls + results, payloads))

    for message in messages:
        for index, block in enumerate(message["content"]):
            kind = block["type"]
            if kind not in _TOOL_KEYS:
                continue
            if id(block) in replay:
                message["content"][index] = replay[id(block)]
                continue
            payload_keys = ("id", "name", "input") if kind == "tool_use" else ("tool_use_id", "content", "is_error")
            details = {key: block[key] for key in payload_keys if key in block}
            note = json.dumps(details, ensure_ascii=False, allow_nan=False)
            message["content"][index] = _text(f"[Maki historical {kind}, not replayed] {note}")
            warnings.append(f"{message['id']}: unmatched, malformed, or out-of-order {kind} preserved as a note")


def _block(block, where, warnings):
    if not isinstance(block, dict) or not isinstance(block.get("type"), str):
        raise ValueError(f"{where}: expected a typed content block")
    kind = block["type"]
    if kind == "text" and isinstance(block.get("text"), str):
        return _text(block["text"])
    if kind == "image":
        source = block.get("source")
        if isinstance(source, dict) and source.get("type", "base64") == "base64":
            media_type, data = source.get("media_type"), source.get("data")
            if isinstance(media_type, str) and media_type in _IMAGE_TYPES and isinstance(data, str) and data:
                try:
                    base64.b64decode(data, validate=True)
                except (ValueError, binascii.Error):
                    pass
                else:
                    return {"type": "image", "media_type": media_type, "data": data}
    if kind in _TOOL_KEYS:
        if block.get("thought_signature") is not None:
            warnings.append(f"{where}: tool thought signature not imported")
        return dict(block)
    if kind in {"thinking", "redacted_thinking", "reasoning", "anthropic_thinking", "openai_reasoning"}:
        warnings.append(f"{where}: provider reasoning ({kind}) not imported")
        return None
    warnings.append(f"{where}: unsupported or malformed block {kind!r} not imported")
    return _text(f"[Maki block omitted: {kind!r}]")


def convert(transcript: dict, *, session_id: str, cwd: Path, updated_at: int | None = None) -> tuple[dict, list[str]]:
    """Return a loadable snapshot and diagnostics without touching the filesystem.

    Unsupported formats and malformed message envelopes raise ValueError. Missing
    source dates fall back to message dates, the CLI's source update time, or now.
    """
    if not isinstance(transcript, dict) or type(transcript.get("format")) is not int or transcript["format"] != 1:
        raise ValueError("expected a Maki portable transcript with format 1")
    if not isinstance(transcript.get("messages"), list):
        raise ValueError("Maki portable transcript must contain a messages list")
    warnings = []

    def read_date(value, where):
        if value is not None:
            try:
                return _timestamp(value)
            except (ValueError, OverflowError, OSError):
                warnings.append(f"{where}: invalid timestamp not imported")
        return None

    messages, dates = [], []
    for index, message in enumerate(transcript["messages"]):
        where = f"messages[{index}]"
        if not isinstance(message, dict) or message.get("role") not in ("user", "assistant"):
            raise ValueError(f"{where}: expected a user or assistant message")
        if not isinstance(message.get("content"), list):
            raise ValueError(f"{where}: expected a content list")
        role = message["role"]
        for key in sorted(message.keys() - {"role", "content", "timestamp", "kind", "display_text"}):
            warnings.append(f"{where}: message metadata {key!r} not imported")
        date = read_date(message.get("timestamp"), where)
        if date is not None:
            dates.append(date)
        kind = message.get("kind", "turn")
        display = message.get("display_text")
        if kind != "turn" or (display is not None and (not isinstance(display, str) or not display)):
            warnings.append(f"{where}: observation, synthetic, or malformed display message omitted")
            # Keep a pairing boundary until tool resolution. A result after a
            # hidden message must not close a preceding batch accidentally.
            messages.append({"role": "omitted", "content": []})
            continue
        blocks = message["content"]
        if display is not None:
            if blocks != [_text(display)]:
                warnings.append(f"{where}: replaced hidden model content with visible display_text")
            blocks = [_text(display)]
        content = []
        for position, block in enumerate(blocks):
            converted = _block(block, f"{where}.content[{position}]", warnings)
            if converted is not None:
                content.append(converted)
        if not content:
            warnings.append(f"{where}: empty message omitted")
            continue
        stored = {"id": f"{session_id}-message-{index + 1}", "role": role, "content": content}
        if date is not None:
            stored["timestamp"] = _utc(date)
        messages.append(stored)
    _resolve_tools(messages, warnings)
    messages = [message for message in messages if message["role"] != "omitted"]
    if not messages:
        raise ValueError("Maki transcript contains no importable messages")

    for key in sorted(transcript.keys() - _METADATA):
        warnings.append(f"Maki metadata {key!r} not imported")
    if transcript.get("mode", "build") != "build" or transcript.get("fast", False) is not False:
        warnings.append("Maki mode/fast settings not imported")
    metadata = {}
    for key in ("title", "model"):
        value = transcript.get(key)
        if key == "model" and isinstance(value, str) and (not value.strip() or ":" in value or "@" in value):
            warnings.append("Maki model with an empty or explicit route ID was not imported")
        elif isinstance(value, str):
            metadata[key] = value
        elif value is not None:
            warnings.append(f"Maki {key} is not a string and was not imported")

    source_created = read_date(transcript.get("created_at"), "created_at")
    source_updated = read_date(updated_at, "source updated_at") or read_date(transcript.get("updated_at"), "updated_at")
    updated = source_updated or (max(dates) if dates else source_created) or datetime.now(timezone.utc)
    created = source_created or (min(dates) if dates else updated)
    return {
        "id": session_id,
        "parent_id": None,
        "title": None,
        "working_dir": str(cwd),
        "created_at": _utc(created),
        "updated_at": _utc(updated),
        "status": "Closed",
        "messages": messages,
        **metadata,
    }, warnings
