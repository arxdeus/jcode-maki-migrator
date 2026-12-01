# Contributing and releasing

For local development, use Rust 1.89 or newer with the `rustfmt` and `clippy` components. Run these checks from the repository root:

```sh
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
```

To include integration tests that run the real `maki` and `jcode` executables, put both on your `PATH` and run the following. The tests use isolated directories:

```sh
cargo test --locked -- --include-ignored
```

When changing the converter, add tests with synthetic data. Do not include private history, session exports, tokens, or tool results containing secrets in tests, issues, or pull requests. To report a bug, include the CLI versions, migration direction, and a minimal example with sensitive data removed.

## Release `vX.Y.Z`

1. Update `version` in `Cargo.toml`, run `cargo update --workspace` to update the package version in `Cargo.lock`, and review the diff of both files. For the initial `v0.1.0` release, verify both files already specify `0.1.0`.
2. Add a version entry to [CHANGELOG.md](CHANGELOG.md) and run the local checks above. If the CLI changed, update the README examples and compare them with `--help` for both subcommands.
3. Commit the version and changelog changes. Confirm that [CI](.github/workflows/ci.yml) passes on the commit you intend to release.
4. From that commit, create and push an annotated tag. Replace `X.Y.Z` with the package version:

   ```sh
   git tag -a vX.Y.Z -m 'Release vX.Y.Z'
   git push origin refs/tags/vX.Y.Z
   ```

5. Pushing the tag triggers the [release workflow](.github/workflows/release.yml). When it finishes, check that GitHub Releases contains four archives (Linux and macOS, x86_64 and arm64) and a shared `SHA256SUMS` file. Download the archive for your platform, verify its checksum, and run the installed binary with `--version` and `--help`. A manual workflow run builds artifacts but does not publish a release.
