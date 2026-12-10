.PHONY: fmt fmt-check lint clippy shell doc test test-all test-nextest build install pr-test pr-checks release-test release-checks ci ci-checks e2e e2e-update
export CARGO_BUILD_JOBS ?= 4

fmt:       ; cargo fmt --all
fmt-check: ; cargo fmt --all -- --check
SHELL_SCRIPTS := install.sh scripts/package-release.sh scripts/release-notes.sh scripts/build-release-local.sh scripts/test-build-release-local.sh scripts/simulate-update.sh scripts/e2e-update.sh scripts/ci-slot.sh scripts/test-ci-slot.sh
# The shell scripts are linted with the Rust code, so CI's lint job covers them too.
lint:      shell clippy
clippy:    ; cargo clippy --workspace --all-targets --locked -- -D warnings
shell:     ; for script in $(SHELL_SCRIPTS); do sh -n "$$script" || exit 1; done; shellcheck -x $(SHELL_SCRIPTS) && sh scripts/test-build-release-local.sh && sh scripts/test-ci-slot.sh
doc:       ; RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --locked
# The pull-request tier's tests: the unit tests in each crate's `src/`.
# Integration tests (`tests/`), doctests and the benchmark are release tier.
test:
	if cargo nextest --version >/dev/null 2>&1; then \
		cargo nextest run --workspace --exclude archon-bench --lib --bins --locked --no-fail-fast; \
	else \
		cargo test --workspace --exclude archon-bench --lib --bins --locked --no-fail-fast; \
	fi
# The whole suite, for the release tier.
test-all:  ; cargo test --workspace --locked --no-fail-fast
# The tests of `test-all` through cargo-nextest, which runs the test binaries
# in parallel; it skips doctests, so those run after. Release CI uses this.
test-nextest:
	cargo nextest run --workspace --locked --no-fail-fast
	cargo test --workspace --locked --doc
build:     ; cargo build --workspace --locked
install:   ; cargo install --locked --path crates/archon
# Two tiers, each holding a host-wide slot (heavy-ci/slots, then
# CI_HOST_SLOTS); the `-checks` targets run the same without one.
# Pull-request tier: every change and merge into `next`.
pr-test:        ; sh scripts/ci-slot.sh $(MAKE) --no-print-directory pr-checks
pr-checks:      fmt-check clippy test
# Release tier: the full check, before `next` is released into `main`.
release-test:   ; sh scripts/ci-slot.sh $(MAKE) --no-print-directory release-checks
release-checks: fmt-check lint doc test-all
ci:             release-test
ci-checks:      release-checks
# The mobile web app in headless Chromium against a real archond; installs its
# npm packages and the browser first. Run for releases; not part of `release-test`.
e2e:
	cargo build -p archon --locked
	ARCHON_BIN="$${CARGO_TARGET_DIR:-$(CURDIR)/target}/debug/archon" node crates/archon-remote/web/scripts/e2e.js

# Real private release-handover fixture; binaries and release assets are explicit.
e2e-update:
	sh scripts/e2e-update.sh
