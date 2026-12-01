import json
import os
from pathlib import Path
import stat
import tempfile
import unittest
from unittest.mock import patch

from migrator import jcode


_TIMESTAMP = "2026-12-01T18:45:00Z"


def _message(text):
    return {"role": "user", "content": [{"type": "text", "text": text}], "timestamp": _TIMESTAMP}


def _record(text, **changes):
    return {
        "meta": {
            "updated_at": _TIMESTAMP, "status": "Active", "is_canary": False,
            "is_debug": False, "saved": False, **changes,
        },
        "append_messages": [_message(text)],
    }


def _json(value):
    return json.dumps(value, separators=(",", ":")).encode()


class JcodeStorageTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        self.snapshot = {
            "id": "session_test", "created_at": _TIMESTAMP, "updated_at": _TIMESTAMP,
            "messages": [_message("snapshot")], "route_api_method": "test-route",
            "custom_title": "previous", "unknown_field": {"preserve": True},
        }
        self.path = jcode.save(self.root, self.snapshot)
        self.journal = self.path.with_suffix(".journal.jsonl")

    def write_journal(self, data):
        self.journal.write_bytes(data)
        later = self.path.stat().st_mtime_ns + 1_000_000_000
        os.utime(self.journal, ns=(later, later))

    def test_roundtrip_private_and_no_clobber(self):
        self.assertEqual(self.path, self.root / "sessions/session_test.json")
        self.assertEqual(stat.S_IMODE(self.path.stat().st_mode), 0o600)
        self.assertEqual(jcode.load(self.root, "session_test"), self.snapshot)
        original = self.path.read_bytes()
        with self.assertRaises(FileExistsError):
            jcode.save(self.root, {**self.snapshot, "messages": []})
        self.assertEqual(self.path.read_bytes(), original)
        self.assertEqual(list(self.path.parent.iterdir()), [self.path])

    def test_replays_all_vectors_and_replaces_only_native_metadata(self):
        first = _record("first", title="new", id="malicious", messages=[], route_api_method="other")
        first.update(append_env_snapshots=[{"value": 1}], append_memory_injections=[{"value": 2}],
                     append_replay_events=[{"value": 3}])
        second = _record("second", status="Closed", title="final")
        self.write_journal(_json(first) + b"\n\n" + _json(second))
        before = {path: path.read_bytes() for path in (self.path, self.journal)}
        loaded = jcode.load(self.root, "session_test")
        self.assertEqual(loaded["messages"], [_message(text) for text in ("snapshot", "first", "second")])
        self.assertEqual(loaded["env_snapshots"], [{"value": 1}])
        self.assertEqual(loaded["memory_injections"], [{"value": 2}])
        self.assertEqual(loaded["replay_events"], [{"value": 3}])
        self.assertEqual(loaded["id"], "session_test")
        self.assertEqual(loaded["route_api_method"], "test-route")
        self.assertIsNone(loaded["custom_title"])
        self.assertEqual(loaded["status"], "Closed")
        self.assertEqual(loaded["title"], "final")
        self.assertEqual(loaded["unknown_field"], {"preserve": True})
        self.assertEqual({path: path.read_bytes() for path in before}, before)
        self.assertEqual(set(self.path.parent.iterdir()), set(before))

    def test_keeps_valid_entries_around_torn_and_glued_appends(self):
        self.write_journal(
            _json(_record("normal")) + b'\n{"meta":{"bad":' + _json(_record("salvaged"))
            + _json(_record("glued")) + b'\n{"meta":{"title":"\xe2\x82'
        )
        loaded = jcode.load(self.root, "session_test")
        self.assertEqual(loaded["messages"], [_message(text) for text in ("snapshot", "normal", "salvaged", "glued")])

    def test_rejects_bad_complete_records_and_malformed_shapes(self):
        for malformed in (b'{"meta":\n', b'{"meta":{}}\n', b'{"meta":null}', b'\xff\n',
                          _json({**_record("bad"), "append_messages": None})):
            with self.subTest(malformed=malformed):
                self.write_journal(_json(_record("before")) + b"\n" + malformed)
                with self.assertRaisesRegex(ValueError, r"journal .*:2:"):
                    jcode.load(self.root, "session_test")

    def test_rejects_snapshot_mismatch_and_unsafe_ids(self):
        self.path.write_bytes(_json({**self.snapshot, "id": "other"}))
        with self.assertRaises(ValueError):
            jcode.load(self.root, "session_test")
        for unsafe in ("", ".", "..", "../escaped", "a/b", "a\\b", "a\x00b"):
            with self.subTest(unsafe=unsafe):
                with self.assertRaises(ValueError):
                    jcode.load(self.root, unsafe)
                with self.assertRaises(ValueError):
                    jcode.save(self.root, {**self.snapshot, "id": unsafe})

    def test_rejects_checkpoint_window(self):
        self.write_journal(_json(_record("old")))
        later = self.journal.stat().st_mtime_ns + 1_000_000_000
        os.utime(self.path, ns=(later, later))
        with self.assertRaises(OSError):
            jcode.load(self.root, "session_test")

    def test_rejects_journal_created_during_read(self):
        read = jcode._read

        def create_journal(path, expected):
            data = read(path, expected)
            self.write_journal(_json(_record("new")))
            return data

        with patch.object(jcode, "_read", side_effect=create_journal):
            with self.assertRaises(OSError):
                jcode.load(self.root, "session_test")

    def test_rejects_snapshot_replaced_during_read(self):
        read = jcode._read

        def replace_snapshot(path, expected):
            data = read(path, expected)
            replacement = path.with_suffix(".tmp")
            replacement.write_bytes(data)
            replacement.replace(path)
            return data

        with patch.object(jcode, "_read", side_effect=replace_snapshot):
            with self.assertRaises(OSError):
                jcode.load(self.root, "session_test")

    def test_save_does_not_replace_a_racing_publisher(self):
        link = os.link
        target = self.path.with_name("race.json")

        def competing_link(source, destination):
            self.assertEqual(stat.S_IMODE(Path(source).stat().st_mode), 0o600)
            destination.write_bytes(b"competing snapshot")
            link(source, destination)

        with patch.object(jcode.os, "link", side_effect=competing_link):
            with self.assertRaises(FileExistsError):
                jcode.save(self.root, {**self.snapshot, "id": "race"})
        self.assertEqual(target.read_bytes(), b"competing snapshot")
        self.assertEqual(set(self.path.parent.iterdir()), {self.path, target})

    def test_rejects_orphan_journal_and_leaves_no_temporary_file(self):
        orphan = self.path.with_name("orphan.journal.jsonl")
        orphan.write_bytes(b"orphan")
        with self.assertRaises(FileExistsError):
            jcode.save(self.root, {**self.snapshot, "id": "orphan"})
        self.assertEqual(orphan.read_bytes(), b"orphan")
        self.assertEqual(set(self.path.parent.iterdir()), {self.path, orphan})
