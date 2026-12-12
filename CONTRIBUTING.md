# Contributing

## The cycle

One issue, one branch, one PR.

1. The issue describes the problem, and the pull request updates the spec in
   [docs/specs/](docs/specs/README.md) that the change touches: a new or
   changed requirement with its `Test:` line, or an open deviation removed
   when a gap closes. For parity work the issue says what the reference does,
   where that behaviour lives in its source, and gives a reproduction both
   implementations can be run against. For a krab extension it says what the
   behaviour should be, since no reference decides it. Open work lives on the
   board (`docs/ROADMAP.md`).
2. The fixture case comes first. Add it to `tests/fixtures/inventory` and
   regenerate the expected output with the reference, so the test fails for the
   reason the issue describes before anything is implemented.
3. Implement, then run `cargo test --release`, plus the parity check below for
   anything that touches the engine.
4. A deliberate difference from the reference gets a row in
   `docs/DECISIONS.md` in the same PR. On the surfaces that must stay
   byte-identical (listed there), an unlisted difference is a bug.

## Build

`rust-toolchain.toml` pins the compiler; rustup installs it, `rustfmt` and
`clippy` on the first `cargo` command you run in the tree. The workspace
builds with no system dependencies.

`rust-version` in `Cargo.toml` is a different number: the oldest toolchain
krab still compiles on. It is not repeated in prose anywhere, so there is
nothing to keep in sync; cargo names the version it needs if yours is older.

```sh
cargo build --release            # target/release/krab
cargo fmt --all --check
cargo clippy --all-targets --locked
cargo test --locked
```

Put `target/release/krab` on your `PATH` (a symlink is fine). The name
does not collide with the Python `kapitan`, so both stay installed side by
side. A rebuilt binary uses a socket of its own, so there is nothing to stop
after `cargo build`; the previous daemon idles out (or `krab server stop`
stops every build's daemon for the inventory).

`tests/fixtures/kadet-output` is a one-target repository to try the binary
on. Inspecting it works in place; compile a copy, since compiling writes
`compiled/` next to the inventory:

```sh
cd tests/fixtures/kadet-output
krab --no-daemon inventory targets
krab --no-daemon inventory -t cm

cp -r tests/fixtures/kadet-output /tmp/krab-playground     # from the repository root
cd /tmp/krab-playground && krab compile --dry-run && krab compile
```

The compile builds krab's kadet venv on first use, which needs `python3`
and network access for pip.

## Tests

* `cargo test --locked` runs the unit tests and the fixture test.
  `tests/fixtures/inventory` is a small inventory exercising class
  resolution, list merging, merge-time dereferencing, most shipped
  resolvers, YAML 1.1 scalars and PyYAML emitter quirks;
  `tests/fixtures/expected/*.yaml` is what kapitan 0.36.3 prints for it, and
  `crates/krab-inventory/tests/fixture.rs` compares byte for byte. Add a
  case there for every engine behaviour you change or fix, then regenerate
  the expected output with the reference implementation
  (`tests/fixtures/README.md`). CI regenerates it too, with
  `kapitan[omegaconf]==0.36.3` and `omegaconf==2.4.0.dev3`, and fails if the
  committed files differ, so a hand-written expectation cannot pass.
* `crates/krab-compile/tests/kadet_runner.rs` evaluates the component in
  `tests/fixtures/kadet` through the kadet evaluator and its bundled
  `kapitan` package (`crates/krab-compile/runner/kapitan`), checking the
  output and the recorded dependencies. Extend the fixture when you add to
  the package's API.
* The Python resolver tests, the kadet tests and `helm_input.rs` need
  Python packages and a `helm` v3 binary. CI installs the packages into
  `python3` with

  ```sh
  pip install pyyaml "omegaconf==2.4.0.dev3" kadet jinja2 "python-box>=7.2.0,<8"
  ```

  Without them the tests pass without running and say why on stderr, which
  cargo prints only with `cargo test -- --nocapture`. With the `CI`
  environment variable set they fail instead; the helm test still skips on
  macOS, whose CI runner has no helm.
* `crates/krab/tests/readme_version.rs` checks that the install snippet in
  `README.md` names the version in the manifest, so the `curl` in it cannot
  go stale. It is the only version string in the documentation that has to
  be kept in step by hand.
* The corpus test (`crates/krab-inventory/tests/corpus.rs`) checks the
  emitters against a directory of compiled files written by the reference
  implementation. It runs only when `KRAB_CORPUS` and `KRAB_COMPILED`
  are set.

## Parity against the reference implementation

The rule for the engine is *byte-identical to kapitan 0.36.3 with the
omegaconf inventory backend*. After any change to loading, merging,
interpolation, resolvers, the emitters or compile, check a real inventory:

```sh
cd path/to/an/inventory/repo
krab inventory -t some.target > /tmp/new.yml
kapitan  inventory -t some.target > /tmp/ref.yml     # the Python kapitan
diff /tmp/ref.yml /tmp/new.yml                       # must be empty

krab compile --force && git status --short compiled   # must print nothing
```

`krab inventory check` renders every target and is the quickest way to
find a regression that only one target triggers. Where behaviour differs on
purpose, say so in `docs/DESIGN.md`.

## Language server

`scripts/lsp-smoke.py` drives `krab lsp` over stdio without an editor and
prints hover and definition results for the positions you give it;
`scripts/lsp-smoke-live.py` additionally exercises completion and live
diagnostics against the checked-in fixture inventory by editing a class on
disk and restoring it. Both expect a `krab` binary on `PATH`:

```sh
python3 scripts/lsp-smoke.py path/to/inventory/repo inventory/targets/some/target.yml 1:10 20:24
python3 scripts/lsp-smoke-live.py tests/fixtures
```

The VS Code extension lives in `editors/vscode`; its README explains how to
package and install it.

## CI and releases

`.github/workflows/ci.yml` runs on every pull request and push to `main`:
`cargo fmt --check` and `cargo clippy --all-targets` with warnings denied,
`cargo test` on Linux and macOS, the reference-parity job described under
Tests, a `cargo check` on the oldest toolchain `rust-version` claims,
`cargo deny`, a `zizmor` pass over the workflow files themselves, and
`npm run package` in `editors/vscode` (the `.vsix` is kept as a workflow
artifact). `CI passed` aggregates them, so branch protection can require one
check rather than a list that changes. On a pull request a job runs only
when the change touches a path it depends on;
[docs/specs/cli-and-release.md](docs/specs/cli-and-release.md#job-paths) lists
them. The corpus test does not run there; it
needs a real inventory and the reference implementation.

To release, bump `version` in the workspace `Cargo.toml` (and the extension's
`package.json` when it changed) and the install snippet in `README.md` with
it, merge, then tag `main`:

```sh
version=$(cargo metadata --no-deps --format-version 1 \
  | jq -r '.packages[] | select(.name == "krab") | .version')
git tag "v$version"
git push origin "v$version"
```

`.github/workflows/release.yml` refuses a tag that does not match the
workspace version, builds `krab` for Linux x86_64 and aarch64 (with
`cargo zigbuild` against glibc 2.17, failing if the binary needs a newer
glibc symbol) and for macOS Intel and Apple silicon, packages the
extension, and creates the GitHub release with
the four `krab-<version>-<target>.tar.gz` archives, the `.vsix` and a
`SHA256SUMS` file. After that it publishes the same four targets as
`kapicorp-krab` wheels to PyPI (`pyproject.toml`, version from Cargo.toml,
so `2.0.0-alpha.1` becomes `2.0.0a1`). A tag with a pre-release suffix (`-alpha.1`) becomes a
pre-release. If the release already exists (created from the GitHub UI, for
example) the assets are uploaded to it instead. Running the workflow by hand
from the Actions tab builds the same artifacts from any branch without
publishing anything.

The release notes come from `git-cliff`, grouped by the `area:` prefix of
each commit (`cliff.toml`). To see what the next tag would say:

```sh
git cliff --unreleased
```

Each archive carries a build provenance attestation, so anyone can check
which workflow and which commit produced the binary they downloaded:

```sh
gh attestation verify <the archive you downloaded> --repo kapicorp/krab
```

## Layout and conventions

* `krab-inventory` is the library entry point and must stay free of
  daemon, compile and CLI concerns. Everything the CLI prints is computed
  there or in `krab-compile`; the CLI only formats.
* The daemon and the local path run the same library code. A feature that
  works only with (or only without) the daemon is a bug.
* Inventory errors are a `Diagnostic` with a code, a message, origins and a
  `help` text, so they render the same with miette, as JSON lines and in the
  editor. A new code gets a row in `docs/diagnostics.md`.
* `vendor/saphyr-parser` is a copy of the crate with two small patches
  (`vendor/README.md`). Keep the diff against upstream minimal.
* Commit messages: `area: what changed` (`lsp: accept the --stdio flag`).

## Docs

`README.md` is the overview, `docs/GETTING-STARTED.md` the walkthrough,
`docs/CLI.md` the flag reference (keep it in sync with `--help`),
`docs/DESIGN.md` the semantics. Open work is tracked as issues on the
krab roadmap project board (https://github.com/orgs/kapicorp/projects/5);
`docs/ROADMAP.md` points there.

## Publishing

The crates are `publish = false` and cannot go to crates.io as they stand.
`[patch.crates-io]` replaces `saphyr-parser` with the patched copy in
`vendor/`, and cargo strips patch sections when it packages a crate: a
published `krab-inventory` would resolve against the unpatched crate on
crates.io and silently lose the PyYAML compatibility fixes. `cargo install
krab` needs the fork published under a name of its own, or the patches
upstream, first. Releases ship prebuilt binaries, which are unaffected.

PyPI gets the prebuilt binary as the `kapicorp-krab` wheel, which the patch
question does not touch. While releases are pre-releases, install it with
`pip install --pre kapicorp-krab`, then run `krab` or `python -m krab`.
Publishing uses trusted publishing, so the repository holds no PyPI token.
Before tagging, ensure the `kapicorp-krab` project on PyPI has a trusted
publisher with owner `kapicorp`, repository `krab`, workflow `release.yml`,
and environment `pypi`. For a new project, register these under Account
settings, Publishing, "Add a new pending publisher"; the first upload creates
the project.
