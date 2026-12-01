import json
from pathlib import Path
import unittest

from migrator.to_jcode import convert


_EPOCH = 1704153600


def text(value):
    return {"type": "text", "text": value}


def call(tool_id, **extra):
    return {"type": "tool_use", "id": tool_id, "name": "demo_tool", "input": {"x": 1}, **extra}


def result(tool_id, **extra):
    return {"type": "tool_result", "tool_use_id": tool_id, "content": "output", **extra}


def message(role, *blocks, **extra):
    return {"role": role, "content": list(blocks), **extra}


def snapshot(*messages, **metadata):
    return convert({"format": 1, "messages": list(messages), **metadata}, session_id="session-test",
                   cwd=Path("/project"), updated_at=_EPOCH)


class ToJcodeTests(unittest.TestCase):
    def test_native_shape_and_metadata(self):
        converted, warnings = snapshot(
            message("user", text("hello"), timestamp="2024-01-01T04:30:00+04:30"),
            mode="build", fast=False, title="Synthetic", model="test-model",
        )
        self.assertEqual(warnings, [])
        self.assertEqual(converted, {
            "id": "session-test", "parent_id": None, "title": "Synthetic", "model": "test-model",
            "working_dir": "/project", "created_at": "2024-01-01T00:00:00Z",
            "updated_at": "2024-01-02T00:00:00Z", "status": "Closed",
            "messages": [{"id": "session-test-message-1", "role": "user", "content": [text("hello")],
                          "timestamp": "2024-01-01T00:00:00Z"}],
        })

    def test_complete_ordered_history_and_tool_result_error(self):
        image = {"type": "image", "media_type": "image/png", "data": "aGk="}
        portable_image = {"type": "image", "source": {**image, "type": "base64"}}
        converted, warnings = snapshot(
            message("user", text("before"), portable_image, text("after")),
            message("assistant", text("checking"), call("a"), call("b")),
            message("user", result("b", is_error=True)),
            message("user", result("a"), text("continue")),
            message("assistant", text("done")),
        )
        self.assertEqual(warnings, [])
        self.assertEqual([msg["content"] for msg in converted["messages"]], [
            [text("before"), image, text("after")],
            [text("checking"), call("a"), call("b")],
            [result("b", is_error=True)],
            [result("a", is_error=False), text("continue")],
            [text("done")],
        ])

    def test_incomplete_or_invalid_batches_never_replay(self):
        cases = {
            "no results": [message("assistant", call("a"))],
            "orphan": [message("user", result("a"))],
            "partial batch": [message("assistant", call("a"), call("b")), message("user", result("a"))],
            "late result": [message("assistant", call("a")), message("user", text("new turn"), result("a"))],
            "wrong roles": [message("user", call("a")), message("assistant", result("a"))],
            "duplicate IDs": [message("assistant", call("a")), message("user", result("a"), result("a"))],
            "wrong result type": [message("assistant", call("a")), message("user", result("a", content=[]))],
            "wrong call type": [message("assistant", call("a", input=[])), message("user", result("a"))],
        }
        for name, messages in cases.items():
            with self.subTest(name=name):
                converted, warnings = snapshot(*messages)
                blocks = [block for msg in converted["messages"] for block in msg["content"]]
                self.assertTrue(all(block["type"] == "text" for block in blocks))
                self.assertIn("Maki historical", " ".join(block["text"] for block in blocks))
                self.assertTrue(any("preserved as a note" in warning for warning in warnings))

    def test_reasoning_and_permission_fields_are_not_imported(self):
        converted, warnings = snapshot(
            message("assistant", {"type": "thinking", "thinking": "private trace", "signature": "secret"},
                    call("a", thought_signature="secret")),
            message("user", result("a")),
            mode="plan", fast=True, permissions={"always_allow": ["demo_tool"]},
        )
        encoded = json.dumps(converted)
        for item in ("permissions", "secret", "private trace", "reasoning", "fast", "mode"):
            with self.subTest(item=item):
                self.assertNotIn(item, encoded)
        self.assertEqual(converted["messages"][0]["content"], [call("a")])
        for item in ("permissions", "reasoning", "signature", "mode/fast"):
            self.assertTrue(any(item in warning for warning in warnings))

    def test_unsupported_content_warns_without_disclosing_payload(self):
        converted, warnings = snapshot(message("user", text("kept"),
            {"type": "image", "source": {"media_type": "image/png", "data": "@@"}},
            {"type": "unknown", "secret": "don't copy"}, timestamp="2024-01-01"))
        self.assertEqual(converted["messages"][0]["content"][0], text("kept"))
        self.assertNotIn("don't copy", json.dumps(converted))
        self.assertEqual(len(warnings), 3)
        self.assertEqual(converted["created_at"], converted["updated_at"])

    def test_rejects_bad_envelopes(self):
        for data in ({"format": True, "messages": []}, {"format": 2, "messages": []},
                     {"format": 1, "messages": "bad"},
                     {"format": 1, "messages": [message("system", text("no"))]}):
            with self.subTest(data=data), self.assertRaises(ValueError):
                convert(data, session_id="test", cwd=Path("/project"))

    def test_hidden_messages_do_not_replay_or_close_tool_batches(self):
        converted, warnings = snapshot(
            message("user", text("expanded prompt"), display_text="visible input"),
            message("assistant", call("a")),
            message("user", text("external observation"), kind="observation"),
            message("user", text("synthetic prompt"), display_text=""),
            message("user", result("a")),
            model="custom-provider:some-model",
        )
        blocks = [block for msg in converted["messages"] for block in msg["content"]]
        self.assertEqual(blocks[0], text("visible input"))
        self.assertTrue(all(block["type"] == "text" for block in blocks))
        self.assertNotIn("model", converted)
        for value in ("expanded prompt", "external observation", "synthetic prompt"):
            self.assertNotIn(value, json.dumps(converted))
        for value in ("display_text", "synthetic", "route ID", "preserved as a note"):
            self.assertTrue(any(value in warning for warning in warnings))

    def test_rejects_empty_or_fully_filtered_transcripts(self):
        for messages in ((), (message("user", text("observation"), kind="observation"),),
                         (message("assistant", {"type": "thinking", "thinking": "hidden"}),)):
            with self.subTest(messages=messages), self.assertRaisesRegex(ValueError, "no importable messages"):
                snapshot(*messages)
