use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::{env, fs};

const MIGRATOR: &str = env!("CARGO_BIN_EXE_jcode-maki-migrator");
const PNG: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+jf5sAAAAASUVORK5CYII=";

struct Sandbox {
    temporary: tempfile::TempDir,
    project: PathBuf,
    jcode_home: PathBuf,
}

impl Sandbox {
    fn new() -> Result<Self> {
        let temporary = if let Some(scratch) = env::var_os("JCODE_SCRATCH_DIR") {
            tempfile::tempdir_in(scratch)?
        } else {
            tempfile::tempdir()?
        };
        let path = temporary.path().canonicalize()?;
        let project = path.join("project with spaces and 'quotes'");
        fs::create_dir(&project)?;
        for folder in ["home", "config", "state", "data", "cache", "runtime"] {
            fs::create_dir(path.join(folder))?;
        }
        Ok(Self {
            temporary,
            project,
            jcode_home: path.join("jcode-home"),
        })
    }

    fn root(&self) -> &Path {
        self.temporary.path()
    }

    fn command(&self, program: &str) -> Command {
        let mut command = Command::new(program);
        command
            .current_dir(&self.project)
            .env("HOME", self.root().join("home"))
            .env("JCODE_HOME", &self.jcode_home)
            .env("XDG_CONFIG_HOME", self.root().join("config"))
            .env("XDG_STATE_HOME", self.root().join("state"))
            .env("XDG_DATA_HOME", self.root().join("data"))
            .env("XDG_CACHE_HOME", self.root().join("cache"))
            .env("XDG_RUNTIME_DIR", self.root().join("runtime"))
            .env("XDG_CONFIG_DIRS", self.root().join("config"))
            .env("XDG_DATA_DIRS", self.root().join("data"))
            .stdin(Stdio::null());
        command
    }

    fn run(&self, mut command: Command, input: Option<&Value>) -> Result<String> {
        let description = format!("{command:?}");
        if input.is_some() {
            command.stdin(Stdio::piped());
        }
        let mut child = command
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        if let Some(input) = input {
            child
                .stdin
                .take()
                .context("missing stdin")?
                .write_all(&serde_json::to_vec(input)?)?;
        }
        let output = child.wait_with_output()?;
        ensure!(
            output.status.success(),
            "{description}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(String::from_utf8(output.stdout)?.trim().to_owned())
    }
}

#[test]
fn strict_warnings_fail_before_creating_archive_or_invoking_maki() -> Result<()> {
    let sandbox = Sandbox::new()?;
    let sessions = sandbox.jcode_home.join("sessions");
    fs::create_dir_all(&sessions)?;
    let snapshot = json!({
        "id": "session_strict",
        "working_dir": sandbox.project,
        "messages": [{"id": "one", "role": "user", "content": [{"type": "text", "text": "hello"}]}],
        "replay_events": [{"event": "display_message"}]
    });
    fs::write(
        sessions.join("session_strict.json"),
        serde_json::to_vec(&snapshot)?,
    )?;
    let archive = sandbox.root().join("strict.json");
    let output = sandbox
        .command(MIGRATOR)
        .args([
            "jcode-to-maki",
            "session_strict",
            "--strict",
            "--maki",
            "/does-not-exist/maki",
            "--archive",
        ])
        .arg(&archive)
        .output()?;
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8(output.stderr)?;
    assert!(
        stderr.contains("strict mode refused the migration"),
        "{stderr}"
    );
    assert!(!archive.exists());
    assert!(output.stdout.is_empty());
    Ok(())
}

#[test]
#[ignore = "requires installed maki and jcode binaries"]
fn preserves_conversation_through_both_native_agents() -> Result<()> {
    let sandbox = Sandbox::new()?;
    let transcript = json!({
        "format": 1,
        "title": "Synthetic session ☃",
        "messages": [
            {"role": "user", "content": [
                {"type": "text", "text": "Question from Maki ☃"},
                {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": PNG}}
            ]},
            {"role": "assistant", "content": [{"type": "tool_use", "id": "call_fixture", "name": "inspect_test", "input": {"value": 42}}]},
            {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "call_fixture", "content": "fixture result"}]},
            {"role": "assistant", "content": [{"type": "text", "text": "Answer from Maki ☃"}]}
        ]
    });
    let mut import = sandbox.command("maki");
    import.args(["session", "import"]);
    let maki_id = sandbox.run(import, Some(&transcript))?;

    let archive = sandbox.root().join("maki-export.json");
    let mut dry_run = sandbox.command(MIGRATOR);
    dry_run
        .args(["maki-to-jcode", &maki_id, "--dry-run", "--archive"])
        .arg(&archive)
        .current_dir(sandbox.root());
    assert!(
        sandbox
            .run(dry_run, None)?
            .contains("4 destination messages")
    );
    assert!(!sandbox.jcode_home.exists());
    assert!(!archive.exists());

    let mut forward = sandbox.command(MIGRATOR);
    forward
        .args(["maki-to-jcode", &maki_id, "--archive"])
        .arg(&archive)
        .current_dir(sandbox.root());
    let resume = sandbox.run(forward, None)?;
    let args = shlex::split(&resume).context("invalid resume command")?;
    let jcode_id = args.last().context("missing imported ID")?;
    assert_eq!(
        args[4],
        sandbox.project.to_str().context("invalid project path")?
    );
    assert_eq!(args[5], "--resume");
    let archived: Value = serde_json::from_slice(&fs::read(&archive)?)?;
    assert_eq!(archived["messages"], transcript["messages"]);
    let snapshot_path = sandbox
        .jcode_home
        .join("sessions")
        .join(format!("{jcode_id}.json"));
    let saved = fs::read(&snapshot_path)?;
    let snapshot: Value = serde_json::from_slice(&saved)?;
    assert_eq!(snapshot["working_dir"], json!(sandbox.project));
    assert_eq!(snapshot["messages"][0]["content"][1]["data"], PNG);
    assert_eq!(
        snapshot["messages"][2]["content"][0]["content"],
        "fixture result"
    );

    let mut replay = sandbox.command("jcode");
    replay.args(["--no-update", "replay", "--export", jcode_id]);
    assert!(sandbox.run(replay, None)?.contains("Answer from Maki ☃"));

    let late = json!({"id": "msg_fixture_late", "role": "user", "content": [{"type": "text", "text": "Message from the journal ☃"}]});
    let journal = json!({
        "meta": {"title": snapshot["title"], "updated_at": snapshot["updated_at"],
                 "working_dir": snapshot["working_dir"], "status": "Closed",
                 "is_canary": false, "is_debug": false, "saved": false},
        "append_messages": [late]
    });
    let journal_path = snapshot_path.with_extension("journal.jsonl");
    let journal_bytes = format!("{journal}\n");
    fs::write(&journal_path, &journal_bytes)?;
    let mut replay = sandbox.command("jcode");
    replay.args(["--no-update", "replay", "--export", jcode_id]);
    assert!(
        sandbox
            .run(replay, None)?
            .contains("Message from the journal ☃")
    );

    let archive = sandbox.root().join("jcode-export.json");
    let mut backward = sandbox.command(MIGRATOR);
    backward
        .args(["jcode-to-maki", jcode_id, "--archive"])
        .arg(&archive)
        .current_dir(sandbox.root());
    let resume = sandbox.run(backward, None)?;
    let args = shlex::split(&resume).context("invalid resume command")?;
    let copied_id = args.last().context("missing imported ID")?;
    assert_ne!(copied_id, &maki_id);
    assert_eq!(
        args[1],
        sandbox.project.to_str().context("invalid project path")?
    );
    let mut export = sandbox.command("maki");
    export.args(["session", "export", copied_id]);
    let exported: Value = serde_json::from_str(&sandbox.run(export, None)?)?;
    assert_eq!(exported["title"], transcript["title"]);
    let mut expected = transcript["messages"]
        .as_array()
        .context("invalid fixture")?
        .clone();
    expected.push(json!({"role": late["role"], "content": late["content"]}));
    assert_eq!(exported["messages"], json!(expected));
    let archived: Value = serde_json::from_slice(&fs::read(&archive)?)?;
    assert_eq!(
        archived["messages"]
            .as_array()
            .and_then(|history| history.last()),
        Some(&late)
    );
    assert_eq!(fs::read(&snapshot_path)?, saved);
    assert_eq!(fs::read_to_string(&journal_path)?, journal_bytes);
    Ok(())
}
