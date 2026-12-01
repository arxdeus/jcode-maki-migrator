mod jcode;
mod maki;
mod to_jcode;
mod to_maki;

use anyhow::{Context, Result, bail};
use clap::{Args, Parser, Subcommand};
use serde_json::Value;
use std::env;
use std::ffi::{OsStr, OsString};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use uuid::Uuid;

#[derive(Parser)]
#[command(version, about)]
struct Cli {
    #[command(subcommand)]
    direction: Direction,
}

#[derive(Subcommand)]
enum Direction {
    /// Export from Maki and create a new Jcode session.
    MakiToJcode(Options),
    /// Read a Jcode session and import it as a new Maki session.
    JcodeToMaki(Options),
}

enum Destination {
    Jcode(String),
    Maki,
}

#[derive(Args)]
struct Options {
    /// Full source session ID.
    session_id: String,
    /// Existing project directory to use in the destination.
    #[arg(long, value_name = "DIR")]
    cwd: Option<PathBuf>,
    /// Jcode home (default: JCODE_HOME or ~/.jcode).
    #[arg(long, value_name = "DIR")]
    jcode_home: Option<PathBuf>,
    /// Maki executable.
    #[arg(long, default_value = "maki", value_name = "EXECUTABLE")]
    maki: OsString,
    /// Convert and report without writing the destination or archive.
    #[arg(long)]
    dry_run: bool,
    /// Fail if the converter reports compatibility warnings.
    #[arg(long)]
    strict: bool,
    /// Save the source JSON privately, without replacing an existing file.
    #[arg(long, value_name = "FILE")]
    archive: Option<PathBuf>,
}

fn expand_home(path: &Path) -> Result<PathBuf> {
    if let Ok(rest) = path.strip_prefix("~") {
        return Ok(dirs::home_dir()
            .context("cannot determine the home directory")?
            .join(rest));
    }
    Ok(path.to_owned())
}

fn jcode_home(overridden: Option<&Path>) -> Result<(PathBuf, bool)> {
    let variable = env::var_os("JCODE_HOME").map(PathBuf::from);
    if let Some(path) = overridden.or(variable.as_deref()) {
        let path = if path.as_os_str().is_empty() {
            Path::new(".")
        } else {
            path
        };
        Ok((std::path::absolute(expand_home(path)?)?, true))
    } else {
        let home = dirs::home_dir().context("cannot determine the home directory")?;
        Ok((home.join(".jcode"), false))
    }
}

fn project_dir(overridden: Option<&Path>, recorded: Option<&str>) -> Result<PathBuf> {
    let path = if let Some(path) = overridden {
        expand_home(path)?
    } else if let Some(recorded) = recorded.filter(|path| !path.is_empty()) {
        let path = PathBuf::from(recorded);
        if !path.is_absolute() {
            bail!("source project directory is not absolute; specify --cwd");
        }
        path
    } else {
        env::current_dir()?
    };
    let resolved = path.canonicalize().with_context(|| {
        format!("cannot open project directory {path:?}; specify an existing --cwd",)
    })?;
    if !resolved.is_dir() {
        bail!("project path is not a directory: {path:?}; specify an existing --cwd",);
    }
    Ok(resolved)
}

fn write_archive(path: &Path, source: &Value) -> Result<()> {
    let path = std::path::absolute(expand_home(path)?)?;
    let parent = path.parent().context("archive must name a file")?;
    let mut temporary = tempfile::Builder::new()
        .prefix(".migration-")
        .tempfile_in(parent)?;
    serde_json::to_writer(&mut temporary, source)?;
    temporary.write_all(b"\n")?;
    temporary.as_file().sync_all()?;
    temporary
        .persist_noclobber(&path)
        .map_err(|error| error.error)
        .with_context(|| format!("cannot create archive {}", path.display()))?;
    Ok(())
}

fn command_path(value: &OsStr) -> Result<&str> {
    let path = value
        .to_str()
        .context("paths used in the resume command must be valid UTF-8")?;
    // Shell quoting does not protect control characters pasted into a terminal.
    if path.chars().any(char::is_control) {
        bail!("paths used in the resume command must not contain control characters");
    }
    Ok(path)
}

fn maki_executable(value: &OsStr) -> Result<OsString> {
    let path = Path::new(value);
    if value.as_encoded_bytes().contains(&b'/') {
        Ok(std::path::absolute(expand_home(path)?)?.into_os_string())
    } else {
        Ok(value.to_owned())
    }
}

fn migrate(cli: Cli, out: &mut impl Write, err: &mut impl Write) -> Result<()> {
    let (to_jcode, options) = match cli.direction {
        Direction::MakiToJcode(options) => (true, options),
        Direction::JcodeToMaki(options) => (false, options),
    };
    let (home, custom_home) = jcode_home(options.jcode_home.as_deref())?;
    let executable = maki_executable(&options.maki)?;
    let id = &options.session_id;

    let (source, destination, cwd, target, warnings) = if to_jcode {
        let source = maki::export(id, &executable)?;
        let description = maki::describe(id, &executable)?.unwrap_or(Value::Null);
        let cwd = project_dir(options.cwd.as_deref(), description["cwd"].as_str())?;
        command_path(cwd.as_os_str())?;
        let new_id = format!("imported_maki_{}", Uuid::new_v4().simple());
        let (destination, warnings) =
            to_jcode::convert(&source, &new_id, &cwd, description["updated_at"].as_i64())?;
        (
            source,
            destination,
            cwd,
            Destination::Jcode(new_id),
            warnings,
        )
    } else {
        let source = jcode::load(&home, id)?;
        let cwd = project_dir(options.cwd.as_deref(), source["working_dir"].as_str())?;
        let (destination, warnings) = to_maki::convert(&source)?;
        (source, destination, cwd, Destination::Maki, warnings)
    };

    for warning in &warnings {
        writeln!(err, "warning: {warning}")?;
    }
    if options.strict && !warnings.is_empty() {
        bail!("strict mode refused the migration because of compatibility warnings");
    }
    let cwd_text = command_path(cwd.as_os_str())?;
    if options.dry_run {
        let count = destination["messages"]
            .as_array()
            .context("invalid conversion result")?
            .len();
        writeln!(
            out,
            "Dry run: {count} destination messages, project {cwd_text}. No session or archive created.",
        )?;
        return Ok(());
    }

    match target {
        Destination::Jcode(id) => {
            let home_assignment;
            let mut command = Vec::new();
            if custom_home {
                home_assignment = format!("JCODE_HOME={}", command_path(home.as_os_str())?);
                command.extend(["env", home_assignment.as_str()]);
            }
            command.extend(["jcode", "-C", cwd_text, "--resume", &id]);
            let command = shlex::try_join(command)?;
            if let Some(path) = options.archive.as_deref() {
                write_archive(path, &source)?;
            }
            jcode::save(&home, &destination)?;
            writeln!(out, "{command}")?;
        }
        Destination::Maki => {
            let cwd_arg = shlex::try_quote(cwd_text)?;
            let binary_arg = shlex::try_quote(command_path(&executable)?)?;
            if let Some(path) = options.archive.as_deref() {
                write_archive(path, &source)?;
            }
            let new_id = maki::import_session(&destination, &cwd, &executable)?;
            writeln!(out, "cd {cwd_arg} && {binary_arg} -r {new_id}")?;
        }
    }
    Ok(())
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let mut err = io::stderr().lock();
    match migrate(cli, &mut io::stdout().lock(), &mut err) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            let _ = writeln!(err, "migration failed: {error:#}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resume_path_rejects_terminal_controls() {
        assert!(command_path(OsStr::new("/tmp/project\nother")).is_err());
        assert_eq!(
            command_path(OsStr::new("/tmp/project with spaces")).unwrap(),
            "/tmp/project with spaces"
        );
    }

    #[test]
    fn project_override_remaps_missing_source_directory() -> Result<()> {
        let root = tempfile::tempdir()?;
        let missing = root.path().join("missing");
        assert!(
            project_dir(None, missing.to_str())
                .unwrap_err()
                .to_string()
                .contains("--cwd")
        );
        assert_eq!(
            project_dir(Some(root.path()), missing.to_str())?,
            root.path().canonicalize()?
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn archive_is_private_and_never_replaces_files_or_links() -> Result<()> {
        use std::{
            fs,
            os::unix::fs::{PermissionsExt, symlink},
        };

        let root = tempfile::tempdir()?;
        let path = root.path().join("archive.json");
        let original = serde_json::json!({"title": "Session ☃"});
        write_archive(&path, &original)?;
        assert_eq!(
            serde_json::from_slice::<Value>(&fs::read(&path)?)?,
            original
        );
        assert_eq!(path.metadata()?.permissions().mode() & 0o777, 0o600);
        assert!(write_archive(&path, &Value::Null).is_err());
        let link = root.path().join("link.json");
        symlink(root.path().join("missing.json"), &link)?;
        assert!(write_archive(&link, &Value::Null).is_err());
        assert!(link.is_symlink() && !link.exists());
        assert_eq!(root.path().read_dir()?.count(), 2);
        Ok(())
    }
}
