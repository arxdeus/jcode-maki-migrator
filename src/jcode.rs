//! Read a stable native Jcode snapshot and publish a new one without clobbering.

use anyhow::{Context, Result, ensure};
use serde::de::{self, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer};
use serde_json::{Map, Value};
use std::fmt;
use std::fs::{self, DirBuilder, Metadata, OpenOptions, Permissions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

const VECTORS: [(&str, &str); 4] = [
    ("messages", "append_messages"),
    ("env_snapshots", "append_env_snapshots"),
    ("memory_injections", "append_memory_injections"),
    ("replay_events", "append_replay_events"),
];
const OPTIONAL_META: &[&str] = &[
    "parent_id",
    "title",
    "custom_title",
    "compaction",
    "provider_session_id",
    "model_usage_turn_id",
    "provider_key",
    "model",
    "reasoning_effort",
    "subagent_model",
    "improve_mode",
    "autoreview_enabled",
    "autojudge_enabled",
    "testing_build",
    "working_dir",
    "short_name",
    "last_pid",
    "last_active_at",
    "save_label",
];
const REQUIRED_META: &[&str] = &["updated_at", "is_canary", "status", "is_debug", "saved"];
const ENTRY_START: &str = "{\"meta\":";

fn paths(root: &Path, id: &str) -> Result<(PathBuf, PathBuf)> {
    let mut bytes = id.bytes();
    let safe = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-');
    ensure!(
        bytes.next().is_some_and(safe) && bytes.all(|b| safe(b) || b == b'.'),
        "unsafe Jcode session ID: {id:?}"
    );
    let sessions = root.join("sessions");
    Ok((
        sessions.join(format!("{id}.json")),
        sessions.join(format!("{id}.journal.jsonl")),
    ))
}

#[derive(Debug, PartialEq, Eq)]
struct Signature {
    dev: u64,
    ino: u64,
    size: u64,
    mtime: (i64, i64),
    ctime: (i64, i64),
}

impl From<Metadata> for Signature {
    fn from(m: Metadata) -> Self {
        Self {
            dev: m.dev(),
            ino: m.ino(),
            size: m.size(),
            mtime: (m.mtime(), m.mtime_nsec()),
            ctime: (m.ctime(), m.ctime_nsec()),
        }
    }
}

fn state(path: &Path, optional: bool) -> Result<Option<Signature>> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if optional && err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err).with_context(|| format!("stat {}", path.display())),
    };
    ensure!(
        meta.is_file(),
        "not a regular Jcode storage file: {}",
        path.display()
    );
    Ok(Some(meta.into()))
}

fn changed(path: &Path) -> anyhow::Error {
    anyhow::Error::new(io::Error::from_raw_os_error(libc::EAGAIN)).context(format!(
        "Jcode session changed during read; retry with the session idle: {}",
        path.display()
    ))
}

fn read_stable(path: &Path, expected: &Signature) -> Result<Vec<u8>> {
    // Refuse a racing symlink and never block opening a racing FIFO.
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .with_context(|| format!("open {}", path.display()))?;
    if Signature::from(file.metadata()?) != *expected {
        return Err(changed(path));
    }
    let mut data = Vec::new();
    (&mut file).take(expected.size).read_to_end(&mut data)?;
    if data.len() as u64 != expected.size || Signature::from(file.metadata()?) != *expected {
        return Err(changed(path));
    }
    Ok(data)
}

// serde_json::Value normally accepts duplicate keys with last-write-wins semantics.
struct Unique(Value);

impl<'de> Deserialize<'de> for Unique {
    fn deserialize<D: Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        struct UniqueVisitor;
        impl<'de> Visitor<'de> for UniqueVisitor {
            type Value = Unique;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a JSON value without duplicate object keys")
            }
            fn visit_bool<E: de::Error>(self, value: bool) -> std::result::Result<Unique, E> {
                Ok(Unique(value.into()))
            }
            fn visit_i64<E: de::Error>(self, value: i64) -> std::result::Result<Unique, E> {
                Ok(Unique(value.into()))
            }
            fn visit_u64<E: de::Error>(self, value: u64) -> std::result::Result<Unique, E> {
                Ok(Unique(value.into()))
            }
            fn visit_f64<E: de::Error>(self, value: f64) -> std::result::Result<Unique, E> {
                Ok(Unique(value.into()))
            }
            fn visit_str<E: de::Error>(self, value: &str) -> std::result::Result<Unique, E> {
                Ok(Unique(value.into()))
            }
            fn visit_unit<E: de::Error>(self) -> std::result::Result<Unique, E> {
                Ok(Unique(Value::Null))
            }
            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut sequence: A,
            ) -> std::result::Result<Unique, A::Error> {
                let mut values = Vec::new();
                while let Some(Unique(value)) = sequence.next_element()? {
                    values.push(value);
                }
                Ok(Unique(Value::Array(values)))
            }
            fn visit_map<A: MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<Unique, A::Error> {
                let mut values = Map::new();
                let mut duplicate = None;
                while let Some((key, Unique(value))) = map.next_entry::<String, Unique>()? {
                    if values.contains_key(&key) {
                        duplicate.get_or_insert(key);
                    } else {
                        values.insert(key, value);
                    }
                }
                if let Some(key) = duplicate {
                    return Err(de::Error::custom(format_args!(
                        "duplicate JSON key: {key:?}"
                    )));
                }
                Ok(Unique(Value::Object(values)))
            }
        }
        d.deserialize_any(UniqueVisitor)
    }
}

fn vector(value: Option<&Value>, name: &str) -> Result<()> {
    ensure!(
        value
            .and_then(Value::as_array)
            .is_some_and(|items| items.iter().all(Value::is_object)),
        "{name} must be an array of objects"
    );
    Ok(())
}

fn validate_snapshot(value: &Value, id: &str) -> Result<()> {
    ensure!(
        value.get("id").and_then(Value::as_str) == Some(id),
        "Jcode snapshot ID does not match the requested session"
    );
    for (name, _) in VECTORS {
        if name == "messages" || value.get(name).is_some() {
            vector(value.get(name), name)?;
        }
    }
    Ok(())
}

fn validate_entry(value: &Value) -> Result<()> {
    let meta = value
        .get("meta")
        .and_then(Value::as_object)
        .context("invalid Jcode journal entry metadata")?;
    ensure!(
        meta.get("updated_at").is_some_and(Value::is_string)
            && meta
                .get("status")
                .is_some_and(|s| s.is_string() || s.is_object()),
        "Jcode journal metadata requires updated_at and status"
    );
    for name in ["is_canary", "is_debug", "saved"] {
        ensure!(
            meta.get(name).is_some_and(Value::is_boolean),
            "Jcode journal metadata requires boolean {name}"
        );
    }
    for (_, append) in VECTORS {
        if let Some(items) = value.get(append) {
            vector(Some(items), append)?;
        }
    }
    Ok(())
}

fn glued_entries(mut line: &str) -> Vec<Value> {
    let mut entries = Vec::new();
    while let Some(start) = line.find(ENTRY_START) {
        line = &line[start..];
        let mut stream = serde_json::Deserializer::from_str(line).into_iter::<Unique>();
        if let Some(Ok(Unique(value))) = stream.next()
            && validate_entry(&value).is_ok()
        {
            entries.push(value);
            line = &line[stream.byte_offset()..];
        } else {
            line = &line[ENTRY_START.len()..];
        }
    }
    entries
}

// Python's decoder reports these non-JSON constants through a separate error
// path, even on an unterminated line. serde_json reports them as syntax errors.
fn invalid_constant(line: &str, error: &serde_json::Error) -> bool {
    let Some(index) = error.column().checked_sub(1) else {
        return false;
    };
    let Some(tail) = line.get(index..) else {
        return false;
    };
    let description = error.to_string();
    (description.starts_with("expected value at line ")
        && (tail.starts_with("NaN") || tail.starts_with("Infinity")))
        || (description.starts_with("invalid number at line ")
            && tail.starts_with("Infinity")
            && line.as_bytes()[..index].ends_with(b"-"))
}

fn line_entries(raw: &[u8], unterminated: bool) -> Result<Vec<Value>> {
    let line = match std::str::from_utf8(raw) {
        Ok(line) => line,
        Err(e) if unterminated && e.error_len().is_none() => {
            std::str::from_utf8(&raw[..e.valid_up_to()])?
        }
        Err(e) => return Err(e.into()),
    }
    .trim();
    if line.is_empty() {
        return Ok(Vec::new());
    }
    let (error, syntax) = match serde_json::from_str::<Unique>(line) {
        Ok(Unique(value)) => match validate_entry(&value) {
            Ok(()) => return Ok(vec![value]),
            Err(e) => (e, false),
        },
        Err(e) => {
            let syntax = e.is_eof() || (e.is_syntax() && !invalid_constant(line, &e));
            (e.into(), syntax)
        }
    };
    let entries = glued_entries(line);
    if entries.is_empty() && !(unterminated && syntax) {
        return Err(error);
    }
    Ok(entries)
}

fn replay(snapshot: &mut Map<String, Value>, data: &[u8], path: &Path) -> Result<()> {
    let mut lines = data.split(|b| *b == b'\n').enumerate().peekable();
    while let Some((index, raw)) = lines.next() {
        let entries = line_entries(raw, lines.peek().is_none())
            .with_context(|| format!("invalid Jcode journal {}:{}", path.display(), index + 1))?;
        for entry in entries {
            let meta = &entry["meta"];
            for &key in OPTIONAL_META.iter().chain(REQUIRED_META) {
                snapshot.insert(key.to_owned(), meta[key].clone());
            }
            for (name, append) in VECTORS {
                if let Some(items) = entry[append].as_array().filter(|items| !items.is_empty()) {
                    snapshot
                        .entry(name)
                        .or_insert_with(|| Value::Array(Vec::new()))
                        .as_array_mut()
                        .expect("validated vector")
                        .extend(items.iter().cloned());
                }
            }
        }
    }
    Ok(())
}

pub fn load(root: &Path, session_id: &str) -> Result<Value> {
    load_with(root, session_id, read_stable)
}

fn load_with(
    root: &Path,
    session_id: &str,
    mut read: impl FnMut(&Path, &Signature) -> Result<Vec<u8>>,
) -> Result<Value> {
    let (path, journal) = paths(root, session_id)?;
    let base = state(&path, false)?.expect("snapshot is required");
    let log = state(&journal, true)?;
    let raw_base = read(&path, &base)?;
    let raw_log = if let Some(log) = &log {
        read(&journal, log)?
    } else {
        Vec::new()
    };
    if state(&journal, true)? != log || state(&path, true)?.as_ref() != Some(&base) {
        return Err(changed(&path));
    }
    // Native checkpoints replace the snapshot before unlinking the journal.
    if !raw_log.is_empty() && log.is_some_and(|log| log.mtime <= base.mtime) {
        return Err(changed(&path));
    }
    let Unique(mut snapshot) = serde_json::from_str(std::str::from_utf8(&raw_base)?)
        .with_context(|| format!("invalid Jcode snapshot {}", path.display()))?;
    validate_snapshot(&snapshot, session_id)?;
    replay(
        snapshot.as_object_mut().expect("validated snapshot"),
        &raw_log,
        &journal,
    )?;
    Ok(snapshot)
}

pub fn save(root: &Path, snapshot: &Value) -> Result<PathBuf> {
    save_with(root, snapshot, |src, dst| fs::hard_link(src, dst))
}

fn save_with(
    root: &Path,
    snapshot: &Value,
    publish: impl FnOnce(&Path, &Path) -> io::Result<()>,
) -> Result<PathBuf> {
    let id = snapshot
        .get("id")
        .and_then(Value::as_str)
        .context("unsafe Jcode session ID: expected a string")?;
    let (path, journal) = paths(root, id)?;
    validate_snapshot(snapshot, id)?;
    let directory = path.parent().expect("sessions directory");
    fs::create_dir_all(root)?;
    if let Err(e) = DirBuilder::new().mode(0o700).create(directory)
        && !(e.kind() == io::ErrorKind::AlreadyExists && directory.is_dir())
    {
        return Err(e.into());
    }
    let mut temp = tempfile::Builder::new()
        .prefix(".migration-")
        .tempfile_in(directory)?;
    temp.as_file()
        .set_permissions(Permissions::from_mode(0o600))?;
    serde_json::to_writer(&mut temp, snapshot)?;
    temp.write_all(b"\n")?;
    temp.flush()?;
    temp.as_file().sync_all()?;
    match fs::symlink_metadata(&journal) {
        Ok(_) => {
            return Err(
                anyhow::Error::new(io::Error::from_raw_os_error(libc::EEXIST)).context(format!(
                    "Jcode journal already exists: {}",
                    journal.display()
                )),
            );
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => (),
        Err(err) => return Err(err).with_context(|| format!("stat {}", journal.display())),
    }
    publish(temp.path(), &path)
        .with_context(|| format!("publish Jcode snapshot {}", path.display()))?;
    temp.close()?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::{
        fs::{File, FileTimes},
        os::unix::fs::symlink,
        time::Duration,
    };

    const ID: &str = "session_test";
    fn snap() -> Value {
        json!({"id": ID,"messages":[{"text":"snapshot"}],"custom_title":"previous","route_api_method":"route","unknown_field":{"preserve":true}})
    }
    fn record(text: &str) -> Value {
        json!({"meta":{"updated_at":"2026-12-01T18:45:00Z","status":"Active","is_canary":false,"is_debug":false,"saved":false},"append_messages":[{"text":text}]})
    }
    fn native(record: &Value) -> String {
        let mut rest = record.as_object().unwrap().clone();
        let meta = rest.remove("meta").unwrap();
        format!(
            "{{\"meta\":{meta},{}",
            &Value::Object(rest).to_string()[1..]
        )
    }
    struct Fixture {
        dir: tempfile::TempDir,
        path: PathBuf,
        journal: PathBuf,
    }
    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let path = save(dir.path(), &snap()).unwrap();
            let journal = path.with_extension("journal.jsonl");
            Self { dir, path, journal }
        }
        fn write_journal(&self, bytes: impl AsRef<[u8]>) {
            fs::write(&self.journal, bytes).unwrap();
            set_later(&self.journal, &self.path);
        }
        fn load(&self) -> Result<Value> {
            load(self.dir.path(), ID)
        }
        fn entries(&self) -> Vec<PathBuf> {
            let mut paths: Vec<_> = fs::read_dir(self.path.parent().unwrap())
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .collect();
            paths.sort();
            paths
        }
    }
    fn set_later(path: &Path, other: &Path) {
        let later = fs::metadata(other).unwrap().modified().unwrap() + Duration::from_secs(1);
        File::open(path)
            .unwrap()
            .set_times(FileTimes::new().set_modified(later))
            .unwrap();
    }
    fn errno(error: anyhow::Error) -> i32 {
        error
            .downcast_ref::<io::Error>()
            .unwrap()
            .raw_os_error()
            .unwrap()
    }
    #[test]
    fn roundtrip_private_and_no_clobber() {
        let f = Fixture::new();
        assert_eq!(f.path, f.dir.path().join("sessions/session_test.json"));
        assert_eq!(fs::metadata(&f.path).unwrap().mode() & 0o777, 0o600);
        assert_eq!(f.load().unwrap(), snap());
        let original = fs::read(&f.path).unwrap();
        assert_eq!(
            errno(save(f.dir.path(), &json!({"id":ID,"messages":[]})).unwrap_err()),
            libc::EEXIST
        );
        assert_eq!(fs::read(&f.path).unwrap(), original);
        assert_eq!(f.entries(), [f.path]);
    }
    #[test]
    fn replays_all_vectors_and_only_replaces_native_metadata() {
        let f = Fixture::new();
        let mut first = record("first");
        first["meta"]["title"] = json!("new");
        first["meta"]["id"] = json!("malicious");
        first["meta"]["messages"] = json!([]);
        first["meta"]["route_api_method"] = json!("other");
        first["append_env_snapshots"] = json!([{"value":1}]);
        first["append_memory_injections"] = json!([{"value":2}]);
        first["append_replay_events"] = json!([{"value":3}]);
        let mut second = record("second");
        second["meta"]["status"] = json!("Closed");
        second["meta"]["title"] = json!("final");
        f.write_journal(format!("{first}\n\n{second}"));
        let before = [fs::read(&f.path).unwrap(), fs::read(&f.journal).unwrap()];
        let loaded = f.load().unwrap();
        assert_eq!(
            loaded["messages"],
            json!([{"text":"snapshot"},{"text":"first"},{"text":"second"}])
        );
        assert_eq!(loaded["env_snapshots"], json!([{"value":1}]));
        assert_eq!(loaded["memory_injections"], json!([{"value":2}]));
        assert_eq!(loaded["replay_events"], json!([{"value":3}]));
        assert_eq!(loaded["id"], ID);
        assert_eq!(loaded["route_api_method"], "route");
        assert_eq!(loaded.get("custom_title"), Some(&Value::Null));
        assert_eq!(loaded["status"], "Closed");
        assert_eq!(loaded["title"], "final");
        assert_eq!(loaded["unknown_field"], json!({"preserve":true}));
        assert_eq!(
            [fs::read(&f.path).unwrap(), fs::read(&f.journal).unwrap()],
            before
        );
        assert_eq!(f.entries(), [f.journal, f.path]);
    }
    #[test]
    fn salvages_torn_and_glued_appends() {
        let f = Fixture::new();
        let mut bytes = format!(
            "{}\n{{\"meta\":{{\"bad\":{}{}\n{{\"meta\":{{\"title\":\"",
            native(&record("normal")),
            native(&record("salvaged")),
            native(&record("glued"))
        )
        .into_bytes();
        bytes.extend([0xe2, 0x82]);
        f.write_journal(bytes);
        assert_eq!(
            f.load().unwrap()["messages"],
            json!([{"text":"snapshot"},{"text":"normal"},{"text":"salvaged"},{"text":"glued"}])
        );
    }
    #[test]
    fn rejects_bad_complete_records_and_malformed_shapes() {
        let f = Fixture::new();
        let mut malformed = record("bad");
        malformed["append_messages"] = Value::Null;
        let invalid_shape = malformed.to_string();
        for entry in [
            b"{\"meta\":\n".as_slice(),
            b"{\"meta\":{}}\n",
            b"{\"meta\":null}",
            b"\xff\n",
            invalid_shape.as_bytes(),
            b"{\"meta\":{},\"meta\":null}",
        ] {
            let mut input = format!("{}\n", record("before")).into_bytes();
            input.extend(entry);
            f.write_journal(input);
            assert!(
                f.load()
                    .unwrap_err()
                    .to_string()
                    .contains(".journal.jsonl:2")
            );
        }
    }

    #[test]
    fn unterminated_line_distinguishes_bad_constants_from_torn_json() {
        for token in ["NaN", "Infinity", "-Infinity"] {
            let line = format!("{{\"meta\":{{\"extra\":{token}");
            assert!(line_entries(line.as_bytes(), true).is_err(), "{token}");
        }
        assert!(
            line_entries(b"{\"meta\":{\"x\":1,\"x\":2", true)
                .unwrap()
                .is_empty()
        );
        assert!(line_entries(b"{\"meta\":{\"x\":1,\"x\":2}", true).is_err());
    }
    #[test]
    fn rejects_mismatched_and_unsafe_ids_and_duplicate_keys() {
        let f = Fixture::new();
        fs::write(&f.path, b"{\"id\":\"other\",\"messages\":[]}").unwrap();
        assert!(f.load().is_err());
        fs::write(
            &f.path,
            b"{\"id\":\"session_test\",\"messages\":[{\"x\":1,\"x\":2}]}",
        )
        .unwrap();
        assert!(format!("{:#}", f.load().unwrap_err()).contains("duplicate JSON key"));
        for id in ["", ".", "..", "../escaped", "a/b", "a\\b", "a\0b", "é"] {
            assert!(
                load(f.dir.path(), id)
                    .unwrap_err()
                    .to_string()
                    .contains("unsafe")
            );
            assert!(save(f.dir.path(), &json!({"id":id,"messages":[]})).is_err());
        }
    }
    #[test]
    fn rejects_checkpoint_window_but_allows_empty_stale_journal() {
        let f = Fixture::new();
        f.write_journal(record("old").to_string());
        set_later(&f.path, &f.journal);
        assert_eq!(errno(f.load().unwrap_err()), libc::EAGAIN);
        fs::write(&f.journal, b"").unwrap();
        set_later(&f.path, &f.journal);
        assert_eq!(f.load().unwrap(), snap());
    }
    #[test]
    fn rejects_journal_created_during_read() {
        let f = Fixture::new();
        let error = load_with(f.dir.path(), ID, |path, state| {
            let data = read_stable(path, state)?;
            f.write_journal(record("new").to_string());
            Ok(data)
        })
        .unwrap_err();
        assert_eq!(errno(error), libc::EAGAIN);
    }
    #[test]
    fn rejects_snapshot_replaced_during_read() {
        let f = Fixture::new();
        let error = load_with(f.dir.path(), ID, |path, state| {
            let data = read_stable(path, state)?;
            let replacement = path.with_extension("tmp");
            fs::write(&replacement, &data)?;
            fs::rename(replacement, path)?;
            Ok(data)
        })
        .unwrap_err();
        assert_eq!(errno(error), libc::EAGAIN);
    }
    #[test]
    fn no_clobber_if_destination_appears_while_publishing() {
        let f = Fixture::new();
        let target = f.path.with_file_name("race.json");
        let error = save_with(
            f.dir.path(),
            &json!({"id":"race","messages":[]}),
            |src, dst| {
                assert_eq!(fs::metadata(src)?.mode() & 0o777, 0o600);
                fs::write(dst, b"competing snapshot")?;
                fs::hard_link(src, dst)
            },
        )
        .unwrap_err();
        assert_eq!(errno(error), libc::EEXIST);
        assert_eq!(fs::read(&target).unwrap(), b"competing snapshot");
        assert_eq!(f.entries(), [target, f.path]);
    }
    #[test]
    fn rejects_orphan_journal_including_dangling_symlink() {
        let f = Fixture::new();
        let orphan = f.path.with_file_name("orphan.journal.jsonl");
        let snapshot = json!({"id":"orphan","messages":[]});
        fs::write(&orphan, b"orphan").unwrap();
        assert_eq!(
            errno(save(f.dir.path(), &snapshot).unwrap_err()),
            libc::EEXIST
        );
        assert_eq!(fs::read(&orphan).unwrap(), b"orphan");
        fs::remove_file(&orphan).unwrap();
        symlink("missing", &orphan).unwrap();
        assert_eq!(
            errno(save(f.dir.path(), &snapshot).unwrap_err()),
            libc::EEXIST
        );
        assert_eq!(f.entries(), [orphan, f.path]);
    }
    #[test]
    fn load_does_not_follow_storage_symlinks() {
        let f = Fixture::new();
        symlink(&f.path, &f.journal).unwrap();
        assert!(f.load().unwrap_err().to_string().contains("not a regular"));
        fs::remove_file(&f.journal).unwrap();
        let other = f.path.with_extension("other");
        fs::rename(&f.path, &other).unwrap();
        symlink(&other, &f.path).unwrap();
        assert!(f.load().unwrap_err().to_string().contains("not a regular"));
    }
}
