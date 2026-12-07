# Contributing to Archon

Thank you for helping. Bug reports, fixes, documentation and new pipelines
are all welcome.

## Before you start

- **Small changes** (a bug fix, a typo, a clearer error): open a pull request.
- **Large changes** (a new command, a protocol or schema change, a new
  dependency, a change in behaviour users rely on): open an issue first and
  agree on the direction, so your work is not wasted.
- **Security problems**: do not open an issue. See [SECURITY.md](SECURITY.md).

Everyone taking part follows the [Code of Conduct](CODE_OF_CONDUCT.md).

## Build and test

You need `git`, `make` and [rustup](https://rustup.rs/). `rust-toolchain.toml`
pins the toolchain, and rustup installs it on first use. The benchmark's
tests also run its Python and Node fixtures, so `python3` and `node` must be
on `PATH`. The tests need no Aether daemon, no model and no account.

```sh
git clone https://github.com/mengsig/archon
cd archon
make build   # cargo build --workspace
make fmt     # cargo fmt --all
make pr-test       # pull-request tier: fmt check, clippy -D warnings, unit tests
make release-test  # release tier: fmt check, lint, rustdoc -D warnings, all tests
```

### Check tiers

- **Pull-request tier**, `make pr-test`: every change and every merge into
  `next`. The format check, clippy over all targets (so integration tests
  still compile), and `make test`: the unit tests in each crate's `src/`,
  through [cargo-nextest](https://nexte.st/) when it is installed.
- **Release tier**, `make release-test` (`make ci` is an alias): today's full
  check, before `next` is released into `main`. It adds the shell script
  lint and tests, rustdoc, and the whole suite (`make test-all`): every
  integration test under a crate's `tests/`, the doctests and the
  benchmark's tests. These are the slow tests: process-spawning, end-to-end,
  packaging and fake-server tests.

So a test that must run on every change goes in `src/` as a unit test; one
that spawns processes, builds release packages or drives a whole daemon goes
under `tests/`. GitHub CI runs the pull-request tier for pull requests into
`next`, and the release tier (`make fmt-check lint doc` and `make
test-nextest`) for pushes to `next` and `main`, pull requests into `main` and
manual runs. The release tier must pass before anything reaches `main`.

The Makefile caps parallel jobs with `CARGO_BUILD_JOBS=4`; override it on
the command line if you have cores to spare (`make release-test
CARGO_BUILD_JOBS=16`).

A passing `make release-test` holds for any later commit with the same tree
(`git rev-parse HEAD^{tree}`). After it passed, a change touching only prose
or raster images that no build or test loads (`*.md`, `*.markdown`, `*.rst`,
`*.adoc`, `CHANGELOG*`, PNG, JPEG, GIF, WebP) needs only the link check
(`cargo test -p archon --test docs_links`) and the notice check
(`cargo test -p archon --test release_scripts`, which packs `LICENSE` and
`THIRD-PARTY-NOTICES`). Pipeline prompts (`pipelines/`,
`docs/examples/pipelines/`), scripts and JavaScript under `docs/assets/`, and
any file another test reads keep the full `make release-test`: `docs_consistency`,
`docs_troubleshooting`, `upgrade_notes` and `release_check` read
`README.md`, `CHANGELOG.md` and several pages of `docs/`.

`make pr-test` and `make release-test` share the host with other heavy CI
runs, such as Aether's `make ci` and every Archon stage's: each first takes one of the host-wide
slots, a `flock` on
`${XDG_RUNTIME_DIR:-/tmp}/heavy-ci/slot-<i>.lock` for `i` in `0..N-1`.
Set `N` for the host in `${XDG_RUNTIME_DIR:-/tmp}/heavy-ci/slots`.
The file must contain one positive whole number in shell integer range,
without leading zeros and with an optional final newline. Invalid policy
files fail the command. If `CI_HOST_SLOTS` differs from the file, the file
wins and the wrapper prints a warning. With no file, `CI_HOST_SLOTS` sets
the count and defaults to 1.
When all are taken it says once that it waits, and waits until one frees.
The slot is released when the command ends, whether it passes, fails or is
interrupted. With no policy file, `CI_HOST_SLOTS=0 make pr-test` skips the slots.
`make pr-checks` and `make release-checks` (alias `make ci-checks`) run the
same checks without one. Without `flock` (util-linux) it runs
without a slot and says so. GitHub CI runs one job per runner and is
unaffected.

The slot also keeps a run light on a shared machine, with the same knobs as
Aether's `scripts/ci_slot.sh`:

- `CI_MIN_FREE_GIB` (default 6; 0 disables): once it holds a slot, it waits
  until `MemAvailable` in `/proc/meminfo` reaches this many GiB, saying so
  once and then every 60 seconds. After `CI_MEM_WAIT_MAX_MIN` minutes
  (default 30) it runs anyway with a warning. Both values are decimal; the
  maximum is 1024 GiB and 10080 minutes, respectively.
- The command runs at low priority: in a `systemd-run --user --scope` with
  `CPUWeight=20`, `IOWeight=20` and `MemoryHigh=$CI_MEMORY_HIGH` (default
  `6G`), under `nice -n 19` and `ionice -c 3` where they exist. Without
  `systemd-run --user`, or if its three-second probe times out or `timeout` is
  unavailable, it says so and uses only `nice` and `ionice`.
  `CI_LOW_PRIORITY=0` runs the command as is.
- `CI_TEST_THREADS` (default 4) sets `NEXTEST_TEST_THREADS` and
  `RUST_TEST_THREADS` for the command, unless they are already set.

The priority and thread settings also hold when the wrapper runs without a
slot. Only the memory wait needs one.

Any command can take a slot: `sh scripts/ci-slot.sh cargo test -p archon-pipeline`.

Archon's phone app is served by archond. Its unit and Playwright tests live
in `crates/archon-remote/web`; see its [README](crates/archon-remote/web/README.md)
for browser checks and screenshot generation. `crates/archon-remote/tests/listener.rs`
and `crates/archon/tests/remote.rs` also cover pairing and listener authority.

### CI on the release branch

Maintainers gather fixes on `next` and release it to `main` in one pull
request. A pull request into `next` runs only the pull-request tier. The
release tier runs on every push to `next`, so after each merge, and again on
the pull request from `next` into `main`, which must pass before anything
reaches `main`. archond's integration check and `archon promote` read the
push run on `next` as the full check.

The trade-off: a merge into `next` can break an integration test, which the
push run reports before any release. In exchange each fix merges
after a few minutes of checks rather than the whole suite. So before you
open a pull request into `next`, run `make pr-test`. Run `make
release-test` for the pull request from `next` into `main`, when you prepare
a release, or when a change's brief asks for it. Archon's stage agents
follow the same rule: they run the pull-request tier, and their reviewers
read that evidence rather than rerun it.

More on the layout, the benchmark and local installs is in
[`docs/development.md`](docs/development.md).

## Live tests

Tests that need a live `aetherd`, real models or money are `#[ignore]`d and
gated on `ARCHON_LIVE=1`. CI never runs them. Run one on purpose, for example:

```sh
ARCHON_LIVE=1 cargo test -p archon-aether --test live -- --ignored
```

Point them at a sandbox Aether, never the daemon you work with.

## Benchmark

`bench/` compares Archon with plain Aether and other arms on hidden-graded
tasks. A dry run costs nothing:

```sh
cargo run -p archon-bench -- verify
cargo run -p archon-bench -- run --dry-run
```

See [`bench/README.md`](bench/README.md) for the method, isolation rules and
how to reproduce the published results.

## Code rules

- Keep functions under 60 lines, each with one clear responsibility.
- Give every non-trivial function at least two meaningful assertions or
  invariants, more at boundaries and state changes.
- Never swallow an error. Handle one only for a stated reason (add context,
  recover into a known-safe state, retry a transient failure), and keep the
  cause.
- `unsafe` is forbidden in this workspace.
- Keep dependencies few, well known and permissively licensed; add new ones
  to `[workspace.dependencies]`.
- Comment only what the code does not already say.
- Add tests that fail without your change. Test through public interfaces.

## Commits

- Use [Conventional Commits](https://www.conventionalcommits.org/) with a
  crate scope where it helps: `fix(daemon): ...`, `feat(cli): ...`,
  `docs(bench): ...`, `chore: ...`. Write the subject in the imperative
  and in lowercase, and explain the why in the body.
- Commit with your own git identity. Add no AI or tool attribution.

## Pull requests

Fork the repository, work on a branch, and open a pull request against
`main`. The pull request template asks for the same things as this list:

- **What and why.** Say what changed and why, and link the issue with
  `Fixes #<n>` when there is one.
- **Tests.** New behaviour and bug fixes come with tests. Say how you
  verified the change.
- **Green CI.** `make pr-test` passes, and `make release-test` for a pull
  request into `main`. The first workflow run of a new
  contributor waits for a maintainer to approve it.
- **Review.** A maintainer looks at every pull request and is the one who
  merges it. Expect questions and requested changes; push follow-up commits
  to the same branch instead of force-pushing over reviewed work.
- Leave `CHANGELOG.md` to the maintainers, who write it at release time.

## Licence

Archon is released under the [MIT License](LICENSE). By submitting a
contribution you agree that it is licensed under the same terms (inbound =
outbound). There is no contributor licence agreement to sign.
