# Maki ↔ Jcode Session Migrator

`jcode-maki-migrator` copies a saved conversation to a new session in the other agent and prints the command to resume it. It leaves the original session intact. Migration runs locally: the migrator does not call a model or replay tool calls from the conversation.

## Install

### Prebuilt binaries

With access to the repository, open [GitHub Releases](https://github.com/arxdeus/jcode-maki-migrator/releases) and download the archive for your platform and the shared `SHA256SUMS` file from the same release. Archives are named `jcode-maki-migrator-vVERSION-TARGET.tar.gz`. The initial version is `v0.1.0`.

| System | Architecture | `TARGET` |
| --- | --- | --- |
| Linux | x86_64 | `x86_64-unknown-linux-gnu` |
| Linux | arm64 | `aarch64-unknown-linux-gnu` |
| macOS | x86_64 (Intel) | `x86_64-apple-darwin` |
| macOS | arm64 (Apple Silicon) | `aarch64-apple-darwin` |

From the download directory, verify the checksum before extracting and installing. Replace `archive` with the name of the file you downloaded:

```sh
archive=jcode-maki-migrator-v0.1.0-aarch64-apple-darwin.tar.gz
awk -v file="$archive" '$2 == file || $2 == "*" file' SHA256SUMS |
  shasum -a 256 -c &&
  tar -xzf "$archive" &&
  mkdir -p "$HOME/.local/bin" &&
  install -m 755 jcode-maki-migrator "$HOME/.local/bin/"
```

On Linux, you can use `sha256sum -c` instead of `shasum -a 256 -c`. Make sure `$HOME/.local/bin` is on your `PATH`, or run the binary by its full path.

### Build from source

You need Rust 1.89 or newer. From the repository root, run:

```sh
cargo install --locked --path .
```

To run without installing, replace `jcode-maki-migrator` in the examples with `cargo run --locked --`. Python is not required.

## Usage

Migration requires `maki` with `session export`, `session import`, and `session list --json`. You also need the destination agent's CLI to resume the conversation. Close the source session before migrating so the source agent does not change the history while it is being read.

```sh
# Maki → Jcode: find the source session, preview, then migrate
maki session list --global --json
jcode-maki-migrator maki-to-jcode MAKI_ID --dry-run
jcode-maki-migrator maki-to-jcode MAKI_ID

# Jcode → Maki: preview, then migrate
jcode-maki-migrator jcode-to-maki JCODE_ID --dry-run
jcode-maki-migrator jcode-to-maki JCODE_ID
```

Replace `MAKI_ID` and `JCODE_ID` with the full source session IDs. For Jcode, use the filename in `$JCODE_HOME/sessions/` (default: `~/.jcode/sessions/`) without the `.json` suffix. After a successful migration, run the printed command to resume the conversation. Each successful migration creates a new session ID, even when you migrate the same source again.

Both commands accept:

- `--dry-run`: preview the conversion without creating a destination session or archive.
- `--strict`: stop if the converter reports compatibility warnings. You can combine this with `--dry-run`.
- `--cwd DIR`: choose an existing project directory, for example if the project moved. Otherwise, the migrator uses the recorded project directory or, if none was recorded, the current directory.
- `--jcode-home DIR`: override the Jcode data directory. Maki uses the XDG environment variables inherited by the process.
- `--maki EXECUTABLE`: choose the Maki executable (default: `maki` from `PATH`).
- `--archive FILE`: save the source data in a separate JSON file before importing.

For help, run `jcode-maki-migrator --help`, `jcode-maki-migrator maki-to-jcode --help`, or `jcode-maki-migrator jcode-to-maki --help`.

## History and privacy

- Migration preserves user and assistant message order, text, supported images, compatible tool call and result pairs, the title, and the project directory. When reading Jcode, it also applies JSONL journal entries not yet incorporated into the snapshot.
- Internal agent settings, permission modes, hidden reasoning, swarm plans, and provider state do not carry over. The converter may transform or skip incompatible blocks and report warnings. The native Maki CLI sets the import date. The migrator cannot recover older messages that Maki's export no longer includes after compaction.
- `--archive` saves the Maki export or the Jcode snapshot after applying the journal, not just the messages that survived conversion. It creates a file with restricted permissions, never overwrites an existing file, and leaves the archive in place if import fails. Both archives and destination sessions may contain private conversations and tool results. Do not commit them or attach them to issue reports.

## Development

See [CONTRIBUTING.md](CONTRIBUTING.md) for local checks and the release process, and [CHANGELOG.md](CHANGELOG.md) for changes by version.
