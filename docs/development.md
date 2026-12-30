# Development Notes

Practical notes for building, testing, and releasing `pitlane-mcp` locally.

## Stale binaries after `cargo publish`

`cargo publish` (including `--dry-run` and `cargo package`) compiles the crate
from the **packaged snapshot** in `target/package/pitlane-mcp-<version>/`, and
the resulting fingerprint can poison subsequent local builds: `cargo build`
tracks the *packaged* copies of the sources instead of the workspace `src/`,
reports `Finished` instantly, and silently keeps serving an old binary. The
giveaway is a dep-info file pointing into `target/package/`:

```console
$ head -1 target/debug/pitlane.d
/home/eresende/projects/pitlane-mcp/target/package/pitlane-mcp-0.13.1/src/bin/pitlane.rs ...
```

If your changes "are not taking effect" after running `cargo publish`, clean
the package artifacts and rebuild:

```console
$ cargo clean -p pitlane-mcp
$ cargo build
```

Verify the rebuilt binary actually contains your change before drawing
conclusions from end-to-end runs (`pitlane --version`, or check a behaviour
that only exists in your working tree).

## Branches, commits, and pull requests

- Name branches `<type>/<short-kebab-description>`, using a Conventional Commit type such as `feat`, `fix`, `docs`, `chore`, `perf`, `refactor`, or `test`. For example: `fix/compact-analyze-impact-evidence` or `feat/add-json-output`. Do not use tool- or vendor-specific prefixes such as `codex/`.
- Write commit subjects using Conventional Commits: `<type>(<optional-scope>): <concise imperative description>`. Keep the type and scope lowercase. Once a pull request exists, append its number as `(#<pr-number>)`, matching the repository's existing history.
- Use the same Conventional Commit subject for the pull request title, but omit `(#<pr-number>)`; GitHub adds the pull request number when squash-merging.

## Releasing

1. Make sure `main` is synced with `origin` and CI is green on it, then bump
   `version` in `Cargo.toml` (and `Cargo.lock` via a build). Write the release
   notes in `docs/releases/vX.Y.Z.md`, add the version to
   [`docs/releases/README.md`](releases/README.md), and commit to `main`.
2. Push a tag `vX.Y.Z` — `.github/workflows/release.yml` builds five platform
   binaries, runs tests in the release profile before uploading each platform's
   artifacts, creates the GitHub release, and updates the Homebrew tap.
   Watch the run to completion (`gh run list`, then `gh run view <id>`);
   all five build jobs plus the Homebrew update must succeed.
3. Replace the generated GitHub release notes with the contents of
   `docs/releases/vX.Y.Z.md`, matching the format of previous releases (title
   with hook, intro paragraph, themed sections, validation, compare link).
   Update the archive index with the publication date and keep the repository
   copy aligned with any later edits to the GitHub release description.
4. `cargo publish` to crates.io. `--dry-run` verifies the package but needs
   no token, so it cannot validate registry auth — confirm `cargo` can read
   your credentials (e.g. `head -c 20 ~/.cargo/credentials.toml`) before
   tagging, especially if you run a credential-protection tool that may
   deny access. Note the quirk above if you keep building locally afterwards.
5. Smoke-test the published artifact and refresh your local install — see
   [Post-release verification](#post-release-verification).

## Post-release verification

The release workflow builds from tagged source on five platforms, but a quick
check of what agents will actually download is worth one minute per release:

1. Fetch the pre-built artifact for your platform and unpack it (plain `curl`
   needs no auth; `gh release download vX.Y.Z --pattern 'pitlane-mcp-<os>-<arch>'`
   also works, but only from inside a checkout of this repo):

   ```console
   $ mkdir /tmp/pitlane-check && cd /tmp/pitlane-check
   $ curl -fsSL -O https://github.com/eresende/pitlane-mcp/releases/download/vX.Y.Z/pitlane-mcp-linux-x86_64.tar.gz
   $ tar xzf pitlane-mcp-*.tar.gz
   ```

2. The artifact ships both `pitlane` and `pitlane-mcp`. Check the CLI version:

   ```console
   $ ./pitlane --version
   pitlane vX.Y.Z
   ```

3. Probe the MCP server over stdio: an initialize round-trip plus one
   `tools/call` exercising a behavior new in this release (for v0.15+, omitting
   project-path must return the friendly error, not raw serde noise):

   ```console
   $ printf '%s\n' \
       '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"check","version":"0"}}}' \
       '{"jsonrpc":"2.0","method":"notifications/initialized"}' \
       '{"jsonrpc":"2.0","id":9,"method":"tools/call","params":{"name":"locate_code","arguments":{}}}' | ./pitlane-mcp
   ```

   The `id: 1` response completes the handshake, and for v0.15+ the `id: 9`
   result carries `isError: true` with "Missing required project-path parameter.
   Use either 'project' or 'path'. Example...".

4. Refresh the local install from source so `~/.cargo/bin` — which other agent
   harnesses reference directly — runs what you just shipped, and confirm it:

   ```console
   $ cargo install --path . --locked
   $ command -v pitlane && pitlane --version
   /home/eresende/.cargo/bin/pitlane
   pitlane vX.Y.Z
   ```

Already-running MCP server processes keep serving the previous build until they
are restarted; only new launches pick up the fresh binary.

## Python benchmark harness

CI checks all Python files under `bench/harness` with Ruff 0.14.10.
The settings in `bench/harness/ruff.toml` target Python 3.10 and use
an 88-column line length. From the repository root, run these commands
in a virtual environment to format, check and test the harness offline
after installing the dependencies.

```console
python -m pip install ruff==0.14.10 -r bench/harness/tests/requirements.txt
ruff format bench/harness
ruff format --check bench/harness
python -m pytest -q bench/harness/tests
```

The navigation experiment records a hash of each Python file in
`harness_sources`. The formatting pass in #157 changed 39 hashes,
including those for `experiments/navigation_skill.py` and
`framework/agentic_loop.py`. Pilot admission compares the execution
source hashes, so smoke results from before this pass cannot admit a
pilot on the formatted harness. Run a fresh smoke before starting the pilot.

## Tests

- `cargo test --lib` runs the unit and integration suite; property tests are
  included and run by default.
- Clippy (`--all-targets`) and `cargo fmt --check` must be clean; CI enforces
  both alongside test runs on Linux x86_64, Linux ARM64, and macOS Apple Silicon
  for pull requests and pushes to `main`. Windows x86_64 and macOS x86_64 are
  built and tested only by the release workflow; release artifacts remain
  available for all five platforms.
- Test fixtures must live under `tests/`. `Cargo.toml` excludes `bench/`, `docs/`,
  and `.kiro/` from the crate, so `include_str!`/`include_bytes!` into those paths
  produces a crate whose tests cannot compile even though `cargo publish`
  succeeds — verification only builds the library and binaries. The
  `package-verify` CI job builds the packaged crate's tests to catch this.
- The `ripgrep_analyze_impact_response_baseline` test is `#[ignore]`d because it
  needs the cloned `bench/repos/ripgrep` fixture, so CI only compiles it. Run it
  by hand with `cargo test --test analyze_impact_baseline -- --ignored --nocapture`
  after setting up fixtures with `bash bench/setup.sh`; see
  [`tests/baselines/README.md`](../tests/baselines/README.md).
