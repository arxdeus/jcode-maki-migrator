//! Read and write portable transcripts through the native Maki CLI.

use anyhow::{Result, bail};
use serde_json::Value;
use std::ffi::OsStr;
use std::io::{ErrorKind, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use uuid::Uuid;

const BASE58: &[u8] = b"123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz";

fn legacy_uuid(id: &str) -> Option<Uuid> {
    matches!(id.len(), 32 | 36)
        .then(|| Uuid::try_parse(id).ok())
        .flatten()
}

fn valid_id(id: &str) -> bool {
    (!id.is_empty() && id.bytes().all(|byte| byte.is_ascii_alphanumeric()))
        || legacy_uuid(id).is_some()
}

fn validate_id(id: &str) -> Result<()> {
    if !valid_id(id) {
        bail!("Invalid Maki session ID: expected an alphanumeric ID or legacy UUID");
    }
    Ok(())
}

fn canonical_id(uuid: Uuid) -> String {
    let zeros = uuid
        .as_bytes()
        .iter()
        .take_while(|&&byte| byte == 0)
        .count();
    let mut number = uuid.as_u128();
    let mut digits = Vec::new();
    while number != 0 {
        digits.push(char::from(BASE58[(number % 58) as usize]));
        number /= 58;
    }
    let mut canonical = "1".repeat(zeros);
    canonical.extend(digits.into_iter().rev());
    canonical
}

fn run(
    operation: &str,
    binary: &OsStr,
    args: &[&str],
    cwd: Option<&Path>,
    payload: Option<&[u8]>,
) -> Result<String> {
    let mut command = Command::new(binary);
    command
        .args(["session", operation])
        .args(args)
        .stdin(if payload.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(cwd) = cwd {
        command.current_dir(cwd);
    }
    // Inherit the environment, including HOME and XDG directory settings.
    let mut child = command
        .spawn()
        .map_err(|_| anyhow::anyhow!("Could not start Maki session {operation}"))?;
    let stdin = child.stdin.take();
    // Write concurrently with draining stdout/stderr so full pipes cannot deadlock.
    let (output, written) = std::thread::scope(|scope| {
        let writer = stdin
            .zip(payload)
            .map(|(mut stdin, data)| scope.spawn(move || stdin.write_all(data)));
        let output = child.wait_with_output();
        let written = writer.map(|writer| writer.join().expect("Maki stdin writer panicked"));
        (output, written)
    });
    let output =
        output.map_err(|_| anyhow::anyhow!("Could not finish Maki session {operation}"))?;
    if !output.status.success() {
        bail!("Maki session {operation} failed ({})", output.status);
    }
    // As with subprocess.run, an early close of stdin is not itself a failure.
    if let Some(Err(error)) = written
        && error.kind() != ErrorKind::BrokenPipe
    {
        bail!("Could not write to Maki session {operation}");
    }
    String::from_utf8(output.stdout)
        .map_err(|_| anyhow::anyhow!("Maki session {operation} returned invalid UTF-8"))
}

fn read_json(output: &str, operation: &str) -> Result<Value> {
    serde_json::from_str(output)
        .map_err(|_| anyhow::anyhow!("Maki session {operation} returned invalid JSON"))
}

/// Export a native Maki session as a portable transcript object.
pub fn export(session_id: &str, binary: &OsStr) -> Result<Value> {
    validate_id(session_id)?;
    let transcript = read_json(&run("export", binary, &[session_id], None, None)?, "export")?;
    if !transcript.is_object() {
        bail!("Maki session export did not return a JSON object");
    }
    Ok(transcript)
}

/// Return the matching session's global metadata, or `None` if it is absent.
pub fn describe(session_id: &str, binary: &OsStr) -> Result<Option<Value>> {
    validate_id(session_id)?;
    let sessions = read_json(
        &run("list", binary, &["--global", "--json"], None, None)?,
        "list",
    )?;
    let Some(rows) = sessions
        .as_array()
        .filter(|rows| rows.iter().all(Value::is_object))
    else {
        bail!("Maki session list did not return an array of JSON objects");
    };
    let find_id = |id: &str| {
        rows.iter()
            .find(|row| row.get("id").and_then(Value::as_str) == Some(id))
    };
    let exact = find_id(session_id);
    Ok(exact
        .or_else(|| legacy_uuid(session_id).and_then(|uuid| find_id(&canonical_id(uuid))))
        .cloned())
}

/// Import a portable transcript in `cwd` and return its new session ID.
pub fn import_session(transcript: &Value, cwd: &Path, binary: &OsStr) -> Result<String> {
    if !transcript.is_object() {
        bail!("Maki session import requires a transcript object");
    }
    let payload = serde_json::to_vec(transcript)
        .map_err(|_| anyhow::anyhow!("Maki transcript could not be encoded as JSON"))?;
    let output = run("import", binary, &[], Some(cwd), Some(&payload))?;
    let session_id = output.trim();
    if !valid_id(session_id) {
        bail!("Maki session import did not return a valid session ID");
    }
    Ok(session_id.to_owned())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use serde_json::json;
    use std::{fs, os::unix::fs::PermissionsExt, path::PathBuf};

    const LEGACY: &str = "00000000-0000-0000-0000-000000000001";

    fn transcript() -> Value {
        json!({
            "title": "Synthetic",
            "messages": [{"role": "user", "content": [{"type": "text", "text": "hello ☃"}]}],
        })
    }

    fn fixture(root: &Path, body: &str) -> PathBuf {
        let path = root.join("custom maki");
        fs::write(&path, format!("#!/bin/sh\nset -eu\n{body}\n")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        path
    }

    #[test]
    fn import_uses_stdin_and_project_cwd() {
        let root = tempfile::tempdir().unwrap();
        let cwd = root.path().join("project");
        fs::create_dir(&cwd).unwrap();
        let binary = fixture(
            root.path(),
            r#"
            [ "$#" = 2 ] && [ "$1" = session ] && [ "$2" = import ] || exit 9
            cat > received.json
            printf ' New123\n'
        "#,
        );
        assert_eq!(
            import_session(&transcript(), &cwd, binary.as_os_str()).unwrap(),
            "New123"
        );
        let received: Value =
            serde_json::from_slice(&fs::read(cwd.join("received.json")).unwrap()).unwrap();
        assert_eq!(received, transcript());
    }

    #[test]
    fn export_passes_id_verbatim_and_disables_stdin() {
        let root = tempfile::tempdir().unwrap();
        let binary = fixture(
            root.path(),
            &format!(
                r#"
            [ "$#" = 3 ] && [ "$1" = session ] && [ "$2" = export ] && [ "$3" = '{LEGACY}' ] || exit 9
            if read -r line; then exit 8; fi
            printf '%s' '{}'
        "#,
                transcript()
            ),
        );
        assert_eq!(export(LEGACY, binary.as_os_str()).unwrap(), transcript());
    }

    #[test]
    fn describe_uses_global_list_and_prefers_exact_ids_to_aliases() {
        let root = tempfile::tempdir().unwrap();
        let binary = fixture(
            root.path(),
            r#"
            [ "$#" = 4 ] && [ "$1" = session ] && [ "$2" = list ] && [ "$3" = --global ] && [ "$4" = --json ] || exit 9
            printf '%s' '[{"id":"Old1234"},{"id":"Old123"},{"id":"1111111111111112","title":"canonical"},{"id":"00000000-0000-0000-0000-000000000001","title":"exact"},{"id":"1111111111111113","title":"second"}]'
        "#,
        );
        let binary = binary.as_os_str();
        assert_eq!(
            describe("Old123", binary).unwrap(),
            Some(json!({"id":"Old123"}))
        );
        assert_eq!(describe("old123", binary).unwrap(), None);
        assert_eq!(describe(LEGACY, binary).unwrap().unwrap()["title"], "exact");
        assert_eq!(
            describe(&LEGACY.replace('-', ""), binary).unwrap().unwrap()["title"],
            "canonical"
        );
        assert_eq!(
            describe("00000000-0000-0000-0000-000000000002", binary)
                .unwrap()
                .unwrap()["title"],
            "second"
        );
        assert_eq!(canonical_id(Uuid::nil()), "1111111111111111");
    }

    #[test]
    fn rejects_invalid_inputs_before_spawning() {
        let absent = OsStr::new("/no such private binary");
        for id in ["--help", "a/b", "", "☃", "one two"] {
            assert!(
                export(id, absent)
                    .unwrap_err()
                    .to_string()
                    .contains("Invalid Maki session ID")
            );
            assert!(
                describe(id, absent)
                    .unwrap_err()
                    .to_string()
                    .contains("Invalid Maki session ID")
            );
        }
        assert!(
            import_session(&json!([]), Path::new("private path"), absent)
                .unwrap_err()
                .to_string()
                .contains("requires a transcript object")
        );
        let error = import_session(&transcript(), Path::new("private path"), absent).unwrap_err();
        assert_eq!(format!("{error:#}"), "Could not start Maki session import");
    }

    #[test]
    fn errors_do_not_disclose_streams_or_ids() {
        let root = tempfile::tempdir().unwrap();
        let binary = fixture(
            root.path(),
            "printf 'private stdout'; printf 'private stderr' >&2; exit 7",
        );
        let error = export("PrivateSession123", binary.as_os_str()).unwrap_err();
        assert_eq!(
            format!("{error:#}"),
            "Maki session export failed (exit status: 7)"
        );
        for (body, detail) in [
            ("printf 'private history'", "returned invalid JSON"),
            ("printf '[]'", "did not return a JSON object"),
            (r"printf '\377'", "returned invalid UTF-8"),
        ] {
            let binary = fixture(root.path(), body);
            let error = export("Old123", binary.as_os_str()).unwrap_err();
            assert_eq!(
                format!("{error:#}"),
                format!("Maki session export {detail}")
            );
        }
        for body in [
            "printf ''",
            "printf 'one two'",
            r"printf 'one\ntwo'",
            r"printf '\377'",
        ] {
            let binary = fixture(root.path(), body);
            let error = import_session(&transcript(), root.path(), binary.as_os_str()).unwrap_err();
            assert!(error.to_string().starts_with("Maki session import"));
        }
        let binary = fixture(root.path(), "printf '%s' '[{\"id\":\"Old123\"}, 7]'");
        assert_eq!(
            describe("Old123", binary.as_os_str())
                .unwrap_err()
                .to_string(),
            "Maki session list did not return an array of JSON objects"
        );
    }

    #[test]
    #[ignore = "requires an installed maki binary"]
    fn native_round_trip() {
        let binary = std::env::var_os("PATH").and_then(|path| {
            std::env::split_paths(&path)
                .map(|dir| dir.join("maki"))
                .find(|path| {
                    path.is_absolute()
                        && fs::metadata(path).is_ok_and(|metadata| {
                            metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
                        })
                })
        });
        let native = binary.expect("maki binary is required for this test");
        let root = tempfile::tempdir().unwrap();
        let quote = |path: &Path| format!("'{}'", path.to_str().unwrap().replace('\'', "'\"'\"'"));
        let mut wrapper = String::new();
        // Scope environment overrides to the fixture process, not parallel tests.
        for key in [
            "HOME",
            "XDG_STATE_HOME",
            "XDG_CONFIG_HOME",
            "XDG_CACHE_HOME",
            "XDG_DATA_HOME",
            "XDG_RUNTIME_DIR",
            "XDG_CONFIG_DIRS",
            "XDG_DATA_DIRS",
        ] {
            let directory = root.path().join(key);
            fs::create_dir(&directory).unwrap();
            fs::set_permissions(&directory, fs::Permissions::from_mode(0o700)).unwrap();
            wrapper.push_str(&format!("export {key}={}\n", quote(&directory)));
        }
        wrapper.push_str(&format!("exec {} \"$@\"", quote(&native)));
        let binary = fixture(root.path(), &wrapper);
        let binary = binary.as_os_str();
        let cwd = root.path().join("project");
        fs::create_dir(&cwd).unwrap();
        let transcript = transcript();
        let session_id = import_session(&transcript, &cwd, binary).unwrap();
        assert!(session_id.bytes().all(|byte| byte.is_ascii_alphanumeric()));
        let exported = export(&session_id, binary).unwrap();
        assert_eq!(exported["format"], 1);
        assert_eq!(exported["mode"], "build");
        assert_eq!(exported["fast"], false);
        assert_eq!(exported["title"], transcript["title"]);
        assert_eq!(exported["messages"], transcript["messages"]);
        let metadata = describe(&session_id, binary).unwrap().unwrap();
        assert_eq!(metadata["id"], session_id);
        assert_eq!(metadata["title"], transcript["title"]);
        assert_eq!(
            fs::canonicalize(metadata["cwd"].as_str().unwrap()).unwrap(),
            fs::canonicalize(cwd).unwrap()
        );
        assert!(metadata["updated_at"].is_number());
    }
}
