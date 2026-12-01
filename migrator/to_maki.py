"""Convert a Jcode session snapshot to Maki's portable format 1."""

from __future__ import annotations

import base64
import binascii
from collections import Counter
from copy import deepcopy
import json
import re


_IMAGE_TYPES = ("image/png", "image/jpeg", "image/gif", "image/webp")
_INTERNAL_PREFIXES = ("<system-reminder>", "[Scheduled task]\n")
_TOOL_FIELDS = {"tool_use": "id", "tool_result": "tool_use_id"}
_TOOL_TOKEN = re.compile(r"[A-Za-z0-9_-]+")
_Row = tuple[str, list[tuple[str, dict]]]


def _nonempty(value: object) -> bool:
    return isinstance(value, str) and bool(value.strip())


def _block(block: object, location: str, warnings: list[str]) -> dict | None:
    if not isinstance(block, dict):
        warnings.append(f"{location}: malformed content block omitted")
        return None
    kind = block.get("type")
    if kind == "text" and isinstance(text := block.get("text"), str):
        if text.lstrip().startswith(_INTERNAL_PREFIXES):
            warnings.append(f"{location}: internal Jcode text omitted")
            return None
        return {"type": "text", "text": text}
    if kind == "image":
        media_type, data = block.get("media_type"), block.get("data")
        if media_type in _IMAGE_TYPES and isinstance(data, str) and data:
            try:
                base64.b64decode(data, validate=True)
            except (ValueError, binascii.Error):
                pass
            else:
                return {"type": "image", "source": {
                    "type": "base64", "media_type": media_type, "data": data,
                }}
        warnings.append(f"{location}: unsupported or malformed image omitted")
        return None
    if kind == "tool_use":
        if block.get("thought_signature") is not None:
            warnings.append(f"{location}: provider-specific tool thought signature omitted")
        return {"type": kind, "id": block.get("id"), "name": block.get("name"),
                "input": deepcopy(block.get("input"))}
    if kind == "tool_result":
        return {"type": kind, "tool_use_id": block.get("tool_use_id"),
                "content": block.get("content"), "is_error": block.get("is_error")}
    # Report the type, not reasoning, encrypted state, or internal payloads.
    label = kind if isinstance(kind, str) and kind.isidentifier() else "unknown"
    warnings.append(f"{location}: unsupported or malformed {label} block omitted")
    return None


def _tool_id(block: dict) -> str | None:
    field = _TOOL_FIELDS.get(block["type"])
    value = block.get(field) if field else None
    return value if isinstance(value, str) and _TOOL_TOKEN.fullmatch(value) else None


def _fallback(block: dict) -> dict:
    kind = block["type"]
    # This is transcript text only, not a call Maki can dispatch. Include only
    # the allow-listed fields, never provider thought signatures or raw blocks.
    label = "tool call" if kind == "tool_use" else "tool result"
    payload = {key: value for key, value in block.items() if key != "type"}
    return {"type": "text", "text": f"[Jcode historical {label}, not replayed] "
            + json.dumps(payload, ensure_ascii=False, allow_nan=False)}


def _coalesce_results(rows: list[_Row]) -> list[_Row]:
    """Jcode can store separate result rows; Maki needs one following user row."""
    grouped = []
    pos = 0
    while pos < len(rows):
        role, blocks = rows[pos]
        grouped.append((role, blocks))
        pos += 1
        if role != "assistant" or pos == len(rows) or rows[pos][0] != "user":
            continue
        ids = {_tool_id(block) for _, block in blocks if block["type"] == "tool_use"}
        ids.discard(None)
        if not ids:
            continue
        result_blocks = list(rows[pos][1])
        if result_blocks[0][1]["type"] != "tool_result":
            continue
        grouped.append(("user", result_blocks))
        pos += 1
        while pos < len(rows) and rows[pos][0] == "user":
            following = rows[pos][1]
            first = following[0][1]
            if (result_blocks[-1][1]["type"] != "tool_result"
                    or first["type"] != "tool_result" or _tool_id(first) not in ids):
                break
            result_blocks.extend(following)
            pos += 1
    return grouped


def _finish_tools(rows: list[_Row], warnings: list[str]) -> list[dict]:
    counts = {kind: Counter() for kind in _TOOL_FIELDS}
    for _, blocks in rows:
        for _, block in blocks:
            if (tool_id := _tool_id(block)) is not None:
                counts[block["type"]][tool_id] += 1

    paired = set()
    for index, (role, blocks) in enumerate(rows[:-1]):
        next_role, next_blocks = rows[index + 1]
        if role != "assistant" or next_role != "user":
            continue
        calls = [b for _, b in blocks if b["type"] == "tool_use"]
        results = [b for _, b in next_blocks if b["type"] == "tool_result"]
        if not calls or not results or [b for _, b in next_blocks[:len(results)]] != results:
            continue
        ids = {_tool_id(b) for b in calls}
        if (None in ids or ids != {_tool_id(b) for b in results}
                or any(counts[kind][tool_id] != 1 for kind in counts for tool_id in ids)):
            continue
        if not all(isinstance(b["name"], str) and _TOOL_TOKEN.fullmatch(b["name"])
                   and isinstance(b["input"], dict) for b in calls):
            continue
        if not all(isinstance(b["content"], str) and
                   (b["is_error"] is None or isinstance(b["is_error"], bool)) for b in results):
            continue
        paired.update(ids)

    messages = []
    for role, blocks in rows:
        content = []
        for location, block in blocks:
            kind = block["type"]
            if kind in _TOOL_FIELDS:
                if _tool_id(block) not in paired:
                    warnings.append(f"{location}: {kind} is not in a complete, ordered tool round; preserved as text")
                    block = _fallback(block)
                elif kind == "tool_result" and not block["is_error"]:
                    block = {key: value for key, value in block.items() if key != "is_error"}
            content.append(block)
        messages.append({"role": role, "content": content})
    return messages


def convert(snapshot: dict) -> tuple[dict, list[str]]:
    """Return a portable transcript and compatibility warnings without I/O."""
    if not isinstance(snapshot, dict) or not isinstance(snapshot.get("messages"), list):
        raise ValueError("Jcode snapshot must contain a messages array")

    warnings = []
    transcript = {"format": 1, "mode": "build", "fast": False}
    for field in ("custom_title", "title", "save_label"):
        if _nonempty(snapshot.get(field)):
            transcript["title"] = snapshot[field]
            break
    if _nonempty(snapshot.get("model")):
        transcript["model"] = snapshot["model"]
    if snapshot.get("compaction"):
        warnings.append("Jcode compaction state omitted; using stored conversation messages")
    for field in ("memory_injections", "replay_events", "env_snapshots"):
        if snapshot.get(field):
            warnings.append(f"Jcode {field} omitted from portable transcript")

    rows = []
    for index, message in enumerate(snapshot["messages"]):
        location = f"messages[{index}]"
        if not isinstance(message, dict):
            warnings.append(f"{location}: malformed message omitted")
            continue
        role, content = message.get("role"), message.get("content")
        if message.get("display_role") is not None or role in ("system", "developer"):
            warnings.append(f"{location}: internal Jcode message omitted")
            continue
        if role not in ("user", "assistant") or not isinstance(content, list):
            warnings.append(f"{location}: unsupported role or malformed content omitted")
            continue
        blocks = []
        for block_index, item in enumerate(content):
            path = f"{location}.content[{block_index}]"
            if (block := _block(item, path, warnings)) is not None:
                blocks.append((path, block))
        if blocks:
            rows.append((role, blocks))
        elif not content:
            warnings.append(f"{location}: empty message omitted")

    transcript["messages"] = _finish_tools(_coalesce_results(rows), warnings)
    if not transcript["messages"]:
        raise ValueError("Jcode snapshot contains no importable messages")
    return transcript, warnings
