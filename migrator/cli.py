"""Command line entry point. Migration never resumes either agent."""

import argparse
import json
import os
from pathlib import Path
import shlex
import sys
import tempfile
from uuid import uuid4

from . import jcode, maki, to_jcode, to_maki


def _parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        prog="python3 -m migrator",
        description="Copy a saved conversation between Maki and Jcode.",
    )
    directions = parser.add_subparsers(dest="direction", required=True)
    for direction, description in (
        ("maki-to-jcode", "Export from Maki and create a new Jcode session."),
        ("jcode-to-maki", "Read a Jcode session and import it as a new Maki session."),
    ):
        command = directions.add_parser(direction, help=description)
        command.add_argument("session_id", help="full source session ID")
        command.add_argument("--cwd", type=Path, help="existing project directory to use in the destination")
        command.add_argument("--jcode-home", type=Path, help="Jcode home (default: JCODE_HOME or ~/.jcode)")
        command.add_argument("--maki", default="maki", metavar="EXECUTABLE", help="Maki executable (default: maki on PATH)")
        command.add_argument("--dry-run", action="store_true", help="convert and report, without writing the destination or archive")
        command.add_argument("--strict", action="store_true", help="fail if the converter reports any compatibility warnings")
        command.add_argument("--archive", type=Path, metavar="FILE", help="save the source JSON privately, without replacing an existing file")
    return parser


def _project_dir(override: Path | None, recorded: object) -> Path:
    if override is not None:
        path = override.expanduser().resolve()
    elif isinstance(recorded, str) and recorded:
        path = Path(recorded)
        if not path.is_absolute():
            raise ValueError("source project directory is not absolute; specify --cwd")
        path = path.resolve()
    else:
        path = Path.cwd()
    if not path.is_dir():
        raise ValueError(f"project directory does not exist: {path}; specify an existing --cwd")
    return path


def _write_archive(path: Path, source: dict) -> None:
    # tempfile starts with mode 0600. Linking to the final name is an atomic
    # no-clobber publication, even if another process creates that name first.
    path = path.expanduser().absolute()
    with tempfile.NamedTemporaryFile(
        mode="w", encoding="utf-8", dir=path.parent, prefix=".migration-", delete=False,
    ) as handle:
        temporary = Path(handle.name)
        try:
            json.dump(source, handle, ensure_ascii=False, allow_nan=False)
            handle.write("\n")
            handle.flush()
            os.fsync(handle.fileno())
            handle.close()
            os.link(temporary, path)
        finally:
            temporary.unlink(missing_ok=True)


def _migrate(args: argparse.Namespace) -> None:
    configured_home = os.environ.get("JCODE_HOME")
    default_home = "~/.jcode" if configured_home is None else configured_home
    home = (args.jcode_home or Path(default_home)).expanduser().resolve()
    executable = args.maki
    if os.sep in executable or (os.altsep and os.altsep in executable):
        executable = str(Path(executable).expanduser().absolute())

    if args.direction == "maki-to-jcode":
        source = maki.export(args.session_id, binary=executable)
        summary = maki.describe(args.session_id, binary=executable) or {}
        cwd = _project_dir(args.cwd, summary.get("cwd"))
        updated_at = summary.get("updated_at")
        destination_id = f"imported_maki_{uuid4().hex}"
        destination, warnings = to_jcode.convert(
            source, session_id=destination_id, cwd=cwd,
            updated_at=updated_at if type(updated_at) is int else None,
        )
    else:
        source = jcode.load(home, args.session_id)
        cwd = _project_dir(args.cwd, source.get("working_dir"))
        destination, warnings = to_maki.convert(source)

    for warning in warnings:
        print(f"warning: {warning}", file=sys.stderr)
    if args.strict and warnings:
        raise ValueError("strict mode refused the migration because of compatibility warnings")
    if args.dry_run:
        print(f"Dry run: {len(destination['messages'])} destination messages, project {cwd}. No session or archive created.")
        return

    if args.archive is not None:
        _write_archive(args.archive, source)

    if args.direction == "maki-to-jcode":
        jcode.save(home, destination)
        use_custom_home = args.jcode_home is not None or configured_home is not None
        prefix = ["env", f"JCODE_HOME={home}"] if use_custom_home else []
        print(shlex.join([*prefix, "jcode", "-C", str(cwd), "--resume", destination_id]))
    else:
        target_id = maki.import_session(destination, cwd=cwd, binary=executable)
        print(f"cd {shlex.quote(str(cwd))} && {shlex.join([executable, '-r', target_id])}")


def main(argv: list[str] | None = None) -> int:
    args = _parser().parse_args(argv)
    try:
        _migrate(args)
    except (OSError, ValueError, RuntimeError) as error:
        print(f"migration failed: {error}", file=sys.stderr)
        return 1
    return 0
