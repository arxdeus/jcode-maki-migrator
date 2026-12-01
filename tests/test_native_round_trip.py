"""Opt-in test using the real binaries and only synthetic session data."""

import json
import os
from pathlib import Path
import shlex
import subprocess
import sys
import tempfile
import unittest


REPO = Path(__file__).resolve().parents[1]
PNG = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+jf5sAAAAASUVORK5CYII="


@unittest.skipUnless(os.environ.get("RUN_NATIVE_TESTS") == "1", "set RUN_NATIVE_TESTS=1 for native CLIs")
class NativeRoundTripTests(unittest.TestCase):
    def test_resume_snapshot_round_trip_includes_tool_image_and_journal_history(self):
        with tempfile.TemporaryDirectory(dir=os.environ.get("JCODE_SCRATCH_DIR")) as sandbox:
            root = Path(sandbox).resolve()
            project = root / "project with spaces"
            project.mkdir()
            home = root / "home"
            home.mkdir()
            jcode_home = root / "jcode-home"
            env = {
                **os.environ,
                "HOME": str(home),
                "JCODE_HOME": str(jcode_home),
                **{f"XDG_{key.upper()}_HOME": str(root / key) for key in ("config", "state", "data", "cache")},
            }

            def invoke(*args, cwd=project, payload=None):
                result = subprocess.run(
                    args, cwd=cwd, env=env, input=payload, text=True,
                    encoding="utf-8", capture_output=True, timeout=30,
                )
                self.assertEqual(result.returncode, 0, f"{args!r}\n{result.stderr}")
                return result.stdout.strip()

            original = {
                "format": 1,
                "title": "Синтетическая сессия",
                "messages": [
                    {"role": "user", "content": [{"type": "text", "text": "Вопрос из Maki"}, {
                        "type": "image", "source": {"type": "base64", "media_type": "image/png", "data": PNG},
                    }]},
                    {"role": "assistant", "content": [{
                        "type": "tool_use", "id": "call_fixture", "name": "inspect_test", "input": {"value": 42},
                    }]},
                    {"role": "user", "content": [{
                        "type": "tool_result", "tool_use_id": "call_fixture", "content": "fixture result",
                    }]},
                    {"role": "assistant", "content": [{"type": "text", "text": "Ответ из Maki"}]},
                ],
            }
            maki_id = invoke("maki", "session", "import", payload=json.dumps(original, ensure_ascii=False))
            archive = root / "maki-export.json"
            migrate = (sys.executable, "-m", "migrator")
            invoke(*migrate, "maki-to-jcode", maki_id, "--dry-run", "--archive", str(archive), cwd=REPO)
            self.assertFalse(jcode_home.exists())
            self.assertFalse(archive.exists())

            resume = invoke(*migrate, "maki-to-jcode", maki_id, "--archive", str(archive), cwd=REPO)
            jcode_id = shlex.split(resume)[-1]
            self.assertIn("--resume", shlex.split(resume))
            self.assertEqual(json.loads(archive.read_text(encoding="utf-8"))["messages"], original["messages"])
            path = jcode_home / "sessions" / f"{jcode_id}.json"
            snapshot = json.loads(path.read_text(encoding="utf-8"))
            self.assertEqual(snapshot["working_dir"], str(project))
            self.assertEqual(snapshot["messages"][0]["content"][1]["data"], PNG)
            self.assertIn("fixture result", json.dumps(snapshot))
            self.assertIn("Ответ из Maki", invoke("jcode", "replay", "--export", jcode_id))

            # A legal native journal record with a message absent from the base snapshot.
            late = {"id": "msg_fixture_late", "role": "user", "content": [{"type": "text", "text": "Хвост журнала"}]}
            meta = {key: snapshot[key] for key in snapshot.keys() & {
                "parent_id", "title", "custom_title", "updated_at", "working_dir", "model", "provider_key",
            }}
            meta.update(status="Closed", is_canary=False, is_debug=False, saved=False)
            journal_path = path.with_suffix(".journal.jsonl")
            journal_path.write_text(json.dumps({"meta": meta, "append_messages": [late]}) + "\n", encoding="utf-8")
            self.assertIn("Хвост журнала", invoke("jcode", "replay", "--export", jcode_id))

            jcode_archive = root / "jcode-export.json"
            resume = invoke(*migrate, "jcode-to-maki", jcode_id, "--archive", str(jcode_archive), cwd=REPO)
            target_id = shlex.split(resume)[-1]
            self.assertNotEqual(target_id, maki_id)
            exported = json.loads(invoke("maki", "session", "export", target_id))
            self.assertEqual(exported["title"], original["title"])
            self.assertEqual(exported["messages"], [*original["messages"], {k: v for k, v in late.items() if k != "id"}])
            self.assertEqual(json.loads(jcode_archive.read_text(encoding="utf-8"))["messages"][-1], late)
            self.assertEqual(json.loads(path.read_text(encoding="utf-8")), snapshot)
