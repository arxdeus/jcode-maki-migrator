import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest
from unittest.mock import patch

from migrator import maki


TRANSCRIPT = {
    "title": "Synthetic",
    "messages": [{"role": "user", "content": [{"type": "text", "text": "hello ☃"}]}],
}
MAKI_BINARY = shutil.which("maki")


class MakiTests(unittest.TestCase):
    def test_import_passes_json_on_stdin_and_sets_cwd(self):
        with patch.object(maki.subprocess, "run", return_value=subprocess.CompletedProcess(
            [], 0, b"New123\n", b""
        )) as run:
            self.assertEqual(
                maki.import_session(TRANSCRIPT, cwd=Path("project"), binary="custom maki"),
                "New123",
            )
        self.assertEqual(run.call_args.args[0], ["custom maki", "session", "import"])
        self.assertEqual(run.call_args.kwargs["cwd"], Path("project"))
        self.assertEqual(json.loads(run.call_args.kwargs["input"]), TRANSCRIPT)
        self.assertNotIn("env", run.call_args.kwargs)

    def test_export_parses_json_and_disables_stdin(self):
        with patch.object(maki.subprocess, "run", return_value=subprocess.CompletedProcess(
            [], 0, json.dumps(TRANSCRIPT).encode(), b""
        )) as run:
            self.assertEqual(maki.export("Old123"), TRANSCRIPT)
        self.assertEqual(run.call_args.args[0], ["maki", "session", "export", "Old123"])
        self.assertEqual(run.call_args.kwargs["stdin"], subprocess.DEVNULL)

    def test_export_rejects_option_like_id_before_spawning(self):
        with patch.object(maki.subprocess, "run") as run:
            with self.assertRaises(ValueError):
                maki.export("--help")
        run.assert_not_called()

    def test_failed_command_does_not_expose_private_output_or_arguments(self):
        with patch.object(maki.subprocess, "run", return_value=subprocess.CompletedProcess(
            [], 7, b"private history", b"private history"
        )):
            with self.assertRaisesRegex(OSError, "export failed .*7") as failure:
                maki.export("PrivateSession123")
        self.assertNotIn("private", str(failure.exception).lower())

    def test_startup_error_is_sanitized(self):
        with patch.object(maki.subprocess, "run", side_effect=FileNotFoundError("private path")):
            with self.assertRaisesRegex(OSError, "Could not start Maki session import") as failure:
                maki.import_session(TRANSCRIPT, cwd=Path("private path"))
        self.assertNotIn("private", str(failure.exception))

    def test_export_rejects_invalid_output(self):
        for output in (b"private history", b"[]", b"\xff"):
            with self.subTest(output=output), patch.object(
                maki.subprocess, "run", return_value=subprocess.CompletedProcess([], 0, output, b"")
            ):
                with self.assertRaisesRegex(ValueError, "Maki session export") as failure:
                    maki.export("Old123")
                self.assertNotIn("private", str(failure.exception))

    def test_import_rejects_invalid_id_output(self):
        for output in (b"", b"one two", b"one\ntwo", b"\xff"):
            with self.subTest(output=output), patch.object(
                maki.subprocess, "run", return_value=subprocess.CompletedProcess([], 0, output, b"")
            ):
                with self.assertRaisesRegex(ValueError, "Maki session import"):
                    maki.import_session(TRANSCRIPT, cwd=Path("project"))

    def test_import_rejects_nonserializable_transcript(self):
        with patch.object(maki.subprocess, "run") as run:
            with self.assertRaisesRegex(ValueError, "encoded as JSON"):
                maki.import_session({"messages": object()}, cwd=Path("project"))
        run.assert_not_called()

    def test_describe_looks_for_exact_id_in_global_list(self):
        metadata = {"id": "Old123", "title": "Synthetic", "cwd": "/project", "updated_at": 10}
        output = json.dumps([{"id": "Old1234"}, metadata]).encode()
        with patch.object(maki.subprocess, "run", return_value=subprocess.CompletedProcess(
            [], 0, output, b""
        )) as run:
            self.assertEqual(maki.describe("Old123", binary="custom maki"), metadata)
            self.assertIsNone(maki.describe("old123", binary="custom maki"))
        self.assertEqual(run.call_args.args[0], ["custom maki", "session", "list", "--global", "--json"])

    def test_legacy_uuid_is_accepted_and_matched_to_a_listed_canonical_id(self):
        legacy = "00000000-0000-0000-0000-000000000001"
        listed = {"id": "1111111111111112", "cwd": "/project"}
        with patch.object(maki.subprocess, "run", return_value=subprocess.CompletedProcess(
            [], 0, json.dumps([listed]).encode(), b""
        )):
            self.assertEqual(maki.describe(legacy), listed)
            self.assertEqual(maki.describe(legacy.replace("-", "")), listed)

    @unittest.skipUnless(MAKI_BINARY, "native maki binary not installed")
    def test_native_round_trip(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            env = {}
            for key in (
                "HOME", "XDG_STATE_HOME", "XDG_CONFIG_HOME", "XDG_CACHE_HOME",
                "XDG_DATA_HOME", "XDG_RUNTIME_DIR", "XDG_CONFIG_DIRS", "XDG_DATA_DIRS",
            ):
                folder = root / key
                folder.mkdir(mode=0o700)
                env[key] = str(folder)
            cwd = root / "project"
            cwd.mkdir()
            with patch.dict(os.environ, env):
                session_id = maki.import_session(TRANSCRIPT, cwd=cwd, binary=MAKI_BINARY)
                exported = maki.export(session_id, binary=MAKI_BINARY)
                metadata = maki.describe(session_id, binary=MAKI_BINARY)
            self.assertRegex(session_id, r"^[A-Za-z0-9]+$")
            self.assertEqual(exported["format"], 1)
            self.assertEqual(exported["mode"], "build")
            self.assertIs(exported["fast"], False)
            self.assertEqual(exported["title"], TRANSCRIPT["title"])
            self.assertEqual(exported["messages"], TRANSCRIPT["messages"])
            self.assertIsNotNone(metadata)
            self.assertEqual(metadata["id"], session_id)
            self.assertEqual(metadata["title"], TRANSCRIPT["title"])
            self.assertEqual(Path(metadata["cwd"]).resolve(), cwd.resolve())
            self.assertIsInstance(metadata["updated_at"], (int, float))
