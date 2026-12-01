import json
import unittest
from copy import deepcopy

from migrator.to_maki import convert


def text(value):
    return {"type": "text", "text": value}


def message(role, *blocks, **metadata):
    return {"role": role, "content": list(blocks), **metadata}


def call(id):
    return {"type": "tool_use", "id": id, "name": "read", "input": {"path": "test.txt"}}


def result(id, output="result", **metadata):
    return {"type": "tool_result", "tool_use_id": id, "content": output, **metadata}


PNG = ("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/"
       "x8AAwMCAO+jf2kAAAAASUVORK5CYII=")


def mixed_snapshot():
    return {"title": "Synthetic", "model": "synthetic-model", "messages": [
        message("user", text("before"), {"type": "image", "media_type": "image/png", "data": PNG},
                text("после")),
        message("assistant", text("Reading"), call("t1"), call("t2")),
        message("user", result("t1", "one")),
        message("user", result("t2", "two", is_error=True)),
        message("assistant", text("Done")),
    ]}


class ToMakiTests(unittest.TestCase):
    def test_minimal_portable_format(self):
        user = message("user", text("hello"))
        out, warnings = convert({"title": "Synthetic", "messages": [user]})
        self.assertEqual(out, {"format": 1, "mode": "build", "fast": False,
                               "title": "Synthetic", "messages": [user]})
        self.assertEqual(warnings, [])

    def test_order_and_schema_of_text_images_and_parallel_results(self):
        src = mixed_snapshot()
        original = deepcopy(src)
        out, warnings = convert(src)
        self.assertEqual(warnings, [])
        self.assertEqual(out["model"], "synthetic-model")
        self.assertEqual(out["messages"], [
            message("user", text("before"), {"type": "image", "source": {
                "type": "base64", "media_type": "image/png", "data": PNG}}, text("после")),
            original["messages"][1],
            message("user", result("t1", "one"), result("t2", "two", is_error=True)),
            original["messages"][-1],
        ])
        out["messages"][1]["content"][1]["input"]["path"] = "different"
        self.assertEqual(src, original)

    def test_dangling_orphaned_late_ambiguous_and_invalid_tools_are_inert(self):
        rows = [
            message("user", result("orphan")),
            message("assistant", call("late")),
            message("user", text("intervening user turn")),
            message("user", result("late")),
            message("assistant", call("duplicate"), call("duplicate"), call("bad"), call("good")),
            message("user", result("duplicate"), result("bad", ["invalid"]), result("good")),
            message("assistant", call("unfinished")),
        ]
        out, warnings = convert({"messages": rows})
        self.assertEqual(len(out["messages"]), len(rows))
        blocks = [b for m in out["messages"] for b in m["content"]]
        self.assertTrue(all(b["type"] == "text" for b in blocks))
        self.assertEqual(len(warnings), 11)
        self.assertIn('"id": "unfinished"', blocks[-1]["text"])
        self.assertIn('"tool_use_id": "orphan"', blocks[0]["text"])

    def test_duplicate_ids_across_rounds_are_inert(self):
        rows = [message("assistant", call("reused")), message("user", result("reused"))] * 2
        out, warnings = convert({"messages": rows})
        self.assertEqual(len(warnings), 4)
        self.assertTrue(all(b["type"] == "text" for m in out["messages"] for b in m["content"]))

    def test_tool_results_after_ordinary_text_render_as_notes_without_reordering(self):
        rows = [message("assistant", call("first"), call("second")),
                message("user", result("first"), text("between")),
                message("user", result("second"))]
        out, warnings = convert({"messages": rows})
        self.assertEqual(len(out["messages"]), len(rows))
        self.assertEqual(len(warnings), 4)
        self.assertTrue(all(b["type"] == "text" for m in out["messages"] for b in m["content"]))
        self.assertEqual(out["messages"][1]["content"][1], text("between"))

    def test_reminders_hidden_roles_and_provider_state_are_not_copied(self):
        src = {
            "title": "old title", "custom_title": "chosen title", "working_dir": "/private",
            "security_settings": {"secret": "SENSITIVE"}, "provider_session_id": "SENSITIVE",
            "compaction": {"summary_text": "SENSITIVE"}, "memory_injections": [{"text": "SENSITIVE"}],
            "messages": [
                message("user", text("SENSITIVE"), display_role="system"),
                message("user", text("SENSITIVE"), display_role="background_task"),
                message("developer", text("SENSITIVE")),
                message("user", text("  <system-reminder>SENSITIVE</system-reminder>")),
                message("user", text("[Scheduled task]\nSENSITIVE")),
                message("user", {**text("hello"), "cache_control": {"type": "ephemeral"}},
                        {"type": "openai_reasoning", "encrypted_content": "SENSITIVE"},
                        timestamp="2026-01-01T00:00:00Z"),
                message("assistant", {**call("t"), "thought_signature": "SENSITIVE"}),
                message("user", result("t")),
            ],
        }
        out, warnings = convert(src)
        self.assertEqual(out["title"], "chosen title")
        self.assertEqual(out["messages"], [message("user", text("hello")),
                         message("assistant", call("t")), message("user", result("t"))])
        self.assertNotIn("SENSITIVE", json.dumps([out, warnings]))
        self.assertNotIn("working_dir", out)
        self.assertTrue(any("compaction" in warning for warning in warnings))
        self.assertTrue(any("openai_reasoning" in warning for warning in warnings))

    def test_malformed_content_does_not_prevent_later_valid_messages(self):
        valid = message("assistant", text("ok"))
        out, warnings = convert({"messages": [None, {"role": "user", "content": "bad"},
            message("user", {}, {"type": "image", "media_type": "image/png", "data": "!"},
                    {"type": "image", "media_type": "image/svg+xml", "data": "YQ=="}), valid]})
        self.assertEqual(out["messages"], [valid])
        self.assertEqual(len(warnings), 5)

    def test_empty_and_malformed_snapshot(self):
        with self.assertRaisesRegex(ValueError, "no importable messages"):
            convert({"messages": []})
        with self.assertRaisesRegex(ValueError, "messages array"):
            convert({"messages": None})
