"""Read and publish Jcode snapshots without changing the source store."""

import errno
import json
import os
from pathlib import Path
import re
import stat
import tempfile


_VECTORS = ("messages", "env_snapshots", "memory_injections", "replay_events")
# SessionJournalMeta is a replacement for these fields, not a patch. An
# omitted native Option is None. Unknown fields must not overwrite the snapshot.
_OPTIONAL_META = (
    "parent_id", "title", "custom_title", "compaction", "provider_session_id",
    "model_usage_turn_id", "provider_key", "model", "reasoning_effort",
    "subagent_model", "improve_mode", "autoreview_enabled", "autojudge_enabled",
    "testing_build", "working_dir", "short_name", "last_pid", "last_active_at",
    "save_label",
)
_REQUIRED_META = ("updated_at", "is_canary", "status", "is_debug", "saved")
_ENTRY_START = '{"meta":'


def _paths(root: Path, session_id: str) -> tuple[Path, Path]:
    if not isinstance(session_id, str) or not re.fullmatch(r"[A-Za-z0-9_-][A-Za-z0-9_.-]*", session_id):
        raise ValueError(f"unsafe Jcode session ID: {session_id!r}")
    directory = root / "sessions"
    return directory / f"{session_id}.json", directory / f"{session_id}.journal.jsonl"


def _signature(info: os.stat_result) -> tuple[int, ...]:
    return (info.st_dev, info.st_ino, info.st_size, info.st_mtime_ns, info.st_ctime_ns)


def _state(path: Path, *, optional: bool = False) -> tuple[int, ...] | None:
    try:
        info = path.lstat()
    except FileNotFoundError:
        if optional:
            return None
        raise
    if not stat.S_ISREG(info.st_mode):
        raise ValueError(f"not a regular Jcode storage file: {path}")
    return _signature(info)


def _changed(path: Path) -> OSError:
    return OSError(errno.EAGAIN, "Jcode session changed during read; retry with the session idle", path)


def _read(path: Path, expected: tuple[int, ...]) -> bytes:
    # O_NONBLOCK also avoids getting stuck if a racing replacement is a FIFO.
    fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    with os.fdopen(fd, "rb") as handle:
        if _signature(os.fstat(handle.fileno())) != expected:
            raise _changed(path)
        data = handle.read(expected[2])
        if len(data) != expected[2] or _signature(os.fstat(handle.fileno())) != expected:
            raise _changed(path)
    return data


def _bad_constant(value: str) -> None:
    raise ValueError(f"invalid JSON constant: {value}")


def _unique_object(pairs: list[tuple[str, object]]) -> dict:
    obj = {}
    for key, value in pairs:
        if key in obj:
            raise ValueError(f"duplicate JSON key: {key!r}")
        obj[key] = value
    return obj


_DECODER = json.JSONDecoder(parse_constant=_bad_constant, object_pairs_hook=_unique_object)


def _vector(value: object, name: str) -> list:
    if not isinstance(value, list) or not all(isinstance(item, dict) for item in value):
        raise ValueError(f"{name} must be an array of objects")
    return value


def _snapshot(value: object, session_id: str) -> dict:
    if not isinstance(value, dict) or value.get("id") != session_id:
        raise ValueError("Jcode snapshot ID does not match the requested session")
    _vector(value.get("messages"), "messages")
    for name in _VECTORS[1:]:
        if name in value:
            _vector(value[name], name)
    return value


def _entry(value: object) -> dict:
    if not isinstance(value, dict) or not isinstance(value.get("meta"), dict):
        raise ValueError("invalid Jcode journal entry metadata")
    meta = value["meta"]
    if not isinstance(meta.get("updated_at"), str) or not isinstance(meta.get("status"), (str, dict)):
        raise ValueError("Jcode journal metadata requires updated_at and status")
    for key in ("is_canary", "is_debug", "saved"):
        if not isinstance(meta.get(key), bool):
            raise ValueError(f"Jcode journal metadata requires boolean {key}")
    for name in _VECTORS:
        key = f"append_{name}"
        if key in value:
            _vector(value[key], key)
    return value


def _glued_entries(line: str) -> list[dict]:
    # Native writer starts each serialized record with {"meta":. A second
    # append can land immediately after an interrupted record on the same line.
    entries = []
    pos = 0
    while (start := line.find(_ENTRY_START, pos)) != -1:
        try:
            value, end = _DECODER.raw_decode(line, start)
            entries.append(_entry(value))
        except ValueError:
            pos = start + len(_ENTRY_START)
        else:
            pos = end
    return entries


def _replay(snapshot: dict, data: bytes, path: Path) -> None:
    lines = data.split(b"\n")
    for index, raw in enumerate(lines, 1):
        unterminated = index == len(lines)
        try:
            try:
                line = raw.decode("utf-8").strip()
            except UnicodeDecodeError as error:
                if not unterminated or error.reason != "unexpected end of data":
                    raise
                line = raw[:error.start].decode("utf-8").strip()
            if not line:
                continue
            try:
                entries = [_entry(_DECODER.decode(line))]
            except ValueError as error:
                entries = _glued_entries(line)
                if not entries and not (unterminated and isinstance(error, json.JSONDecodeError)):
                    raise
            for entry in entries:
                meta = entry["meta"]
                snapshot.update((key, meta.get(key)) for key in _OPTIONAL_META)
                snapshot.update((key, meta[key]) for key in _REQUIRED_META)
                for name in _VECTORS:
                    appended = entry.get(f"append_{name}", [])
                    if appended:
                        snapshot.setdefault(name, []).extend(appended)
        except ValueError as error:
            raise ValueError(f"invalid Jcode journal {path}:{index}: {error}") from error


def load(root: Path, session_id: str) -> dict:
    """Restore a stable snapshot and its journal without writing either file."""
    snapshot_path, journal_path = _paths(root, session_id)
    snapshot_state = _state(snapshot_path)
    assert snapshot_state is not None
    journal_state = _state(journal_path, optional=True)
    raw_snapshot = _read(snapshot_path, snapshot_state)
    raw_journal = _read(journal_path, journal_state) if journal_state is not None else b""
    if (_state(journal_path, optional=True) != journal_state
            or _state(snapshot_path, optional=True) != snapshot_state):
        raise _changed(snapshot_path)
    # Native checkpoints replace the snapshot and only then unlink the old
    # journal. Refuse an ambiguous pair instead of replaying already folded rows.
    if raw_journal and journal_state is not None and journal_state[3] <= snapshot_state[3]:
        raise _changed(snapshot_path)
    snapshot = _snapshot(_DECODER.decode(raw_snapshot.decode("utf-8")), session_id)
    _replay(snapshot, raw_journal, journal_path)
    return snapshot


def save(root: Path, snapshot: dict) -> Path:
    """Publish a new owner-only snapshot atomically, never replacing an existing one."""
    session_id = snapshot.get("id") if isinstance(snapshot, dict) else None
    path, journal_path = _paths(root, session_id)
    _snapshot(snapshot, session_id)
    try:
        data = (json.dumps(snapshot, ensure_ascii=False, allow_nan=False) + "\n").encode("utf-8")
    except TypeError as error:
        raise ValueError(f"snapshot is not JSON serializable: {error}") from error
    path.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
    fd, temporary = tempfile.mkstemp(prefix=".migration-", dir=path.parent)
    try:
        with os.fdopen(fd, "wb") as handle:
            os.fchmod(handle.fileno(), 0o600)
            handle.write(data)
            handle.flush()
            os.fsync(handle.fileno())
        # Do not adopt a leftover journal under the destination ID.
        if os.path.lexists(journal_path):
            raise FileExistsError(errno.EEXIST, "Jcode journal already exists", journal_path)
        os.link(temporary, path)
    finally:
        os.unlink(temporary)
    return path
