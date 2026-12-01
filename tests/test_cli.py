import contextlib
import io
import json
import os
from pathlib import Path
import stat
import tempfile
import unittest
from unittest import mock

from migrator import cli


class CliTests(unittest.TestCase):
    def test_strict_warnings_do_not_write_archive_or_destination(self):
        with tempfile.TemporaryDirectory() as sandbox:
            archive = Path(sandbox) / "archive.json"
            with (
                mock.patch.object(cli.jcode, "load", return_value={}),
                mock.patch.object(cli.to_maki, "convert", return_value=({"messages": []}, ["loss"])),
                mock.patch.object(cli.maki, "import_session") as store,
                contextlib.redirect_stderr(io.StringIO()) as stderr,
            ):
                result = cli.main(["jcode-to-maki", "session_test", "--strict", "--archive", str(archive)])
            self.assertEqual(result, 1)
            self.assertIn("loss", stderr.getvalue())
            self.assertFalse(archive.exists())
            store.assert_not_called()

    def test_archive_is_private_and_never_replaces_files_or_links(self):
        with tempfile.TemporaryDirectory() as sandbox:
            root = Path(sandbox)
            target = root / "archive.json"
            cli._write_archive(target, {"title": "Сессия"})
            self.assertEqual(json.loads(target.read_text(encoding="utf-8")), {"title": "Сессия"})
            if os.name == "posix":
                self.assertEqual(stat.S_IMODE(target.stat().st_mode), 0o600)
            with self.assertRaises(FileExistsError):
                cli._write_archive(target, {})
            link = root / "symlink.json"
            link.symlink_to(root / "missing.json")
            with self.assertRaises(FileExistsError):
                cli._write_archive(link, {})
            self.assertFalse(link.exists())
            self.assertTrue(link.is_symlink())
            self.assertEqual(sorted(path.name for path in root.iterdir()), ["archive.json", "symlink.json"])

    def test_project_override_can_remap_a_missing_source_directory(self):
        with tempfile.TemporaryDirectory() as sandbox:
            root = Path(sandbox)
            with self.assertRaisesRegex(ValueError, "--cwd"):
                cli._project_dir(None, str(root / "missing"))
            self.assertEqual(cli._project_dir(root, str(root / "missing")), root.resolve())
