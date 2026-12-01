"""Read and write portable transcripts through the native Maki CLI."""

import json
from pathlib import Path
import re
import subprocess
from uuid import UUID


_PLAIN_ID = re.compile(r"[A-Za-z0-9]+")
_LEGACY_ID = re.compile(r"(?:[a-fA-F0-9]{32}|[a-fA-F0-9]{8}(?:-[a-fA-F0-9]{4}){3}-[a-fA-F0-9]{12})")
_BASE58 = "123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz"


def _run(
    operation: str,
    *,
    binary: str,
    args: tuple[str, ...] = (),
    cwd: Path | None = None,
    payload: bytes | None = None,
) -> str:
    try:
        result = subprocess.run(
            [binary, "session", operation, *args],
            cwd=cwd,
            input=payload,
            stdin=subprocess.DEVNULL if payload is None else None,
            capture_output=True,
            check=False,
        )
    except (OSError, ValueError):
        raise OSError(f"Could not start Maki session {operation}") from None
    if result.returncode:
        raise OSError(
            f"Maki session {operation} failed (exit status {result.returncode})"
        )
    try:
        return result.stdout.decode("utf-8")
    except UnicodeError:
        raise ValueError(f"Maki session {operation} returned invalid UTF-8") from None


def _validate_id(session_id: str) -> None:
    if not isinstance(session_id, str) or not (
        _PLAIN_ID.fullmatch(session_id) or _LEGACY_ID.fullmatch(session_id)
    ):
        raise ValueError("Invalid Maki session ID: expected an alphanumeric ID or legacy UUID")


def _canonical_id(legacy_id: str) -> str:
    raw = UUID(legacy_id).bytes
    leading_zeros = len(raw) - len(raw.lstrip(b"\0"))
    number = int.from_bytes(raw, "big")
    digits = []
    while number:
        number, remainder = divmod(number, 58)
        digits.append(_BASE58[remainder])
    return "1" * leading_zeros + "".join(reversed(digits))


def _read_json(output: str, operation: str) -> object:
    try:
        return json.loads(output)
    except (ValueError, RecursionError):
        raise ValueError(f"Maki session {operation} returned invalid JSON") from None


def export(session_id: str, *, binary: str = "maki") -> dict:
    """Export a native Maki session as a portable transcript object."""
    _validate_id(session_id)
    output = _run("export", binary=binary, args=(session_id,))
    transcript = _read_json(output, "export")
    if not isinstance(transcript, dict):
        raise ValueError("Maki session export did not return a JSON object")
    return transcript


def describe(session_id: str, *, binary: str = "maki") -> dict | None:
    """Return the matching session's global metadata, or None if absent."""
    _validate_id(session_id)
    output = _run("list", binary=binary, args=("--global", "--json"))
    sessions = _read_json(output, "list")
    if not isinstance(sessions, list) or not all(isinstance(row, dict) for row in sessions):
        raise ValueError("Maki session list did not return an array of JSON objects")
    exact = next((row for row in sessions if row.get("id") == session_id), None)
    if exact is None and _LEGACY_ID.fullmatch(session_id):
        canonical = _canonical_id(session_id)
        return next((row for row in sessions if row.get("id") == canonical), None)
    return exact


def import_session(transcript: dict, *, cwd: Path, binary: str = "maki") -> str:
    """Import a portable transcript in cwd and return its new session ID."""
    if not isinstance(transcript, dict):
        raise ValueError("Maki session import requires a transcript object")
    try:
        payload = json.dumps(transcript, ensure_ascii=False, allow_nan=False).encode(
            "utf-8"
        )
    except (TypeError, ValueError, RecursionError):
        raise ValueError("Maki transcript could not be encoded as JSON") from None
    session_id = _run("import", binary=binary, cwd=cwd, payload=payload).strip()
    if not (_PLAIN_ID.fullmatch(session_id) or _LEGACY_ID.fullmatch(session_id)):
        raise ValueError("Maki session import did not return a valid session ID")
    return session_id
