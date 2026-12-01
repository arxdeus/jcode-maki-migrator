# Changelog

## v0.1.0

Initial release of the Rust CLI `jcode-maki-migrator`.

- Copy saved sessions between Maki and Jcode in either direction and print a command to resume the new session.
- Preview migrations with `--dry-run`, stop on compatibility warnings with `--strict`, or save the source JSON with `--archive`.
- Apply Jcode JSONL journal entries when reading a session and carry over compatible messages, images, and tool call and result pairs.
