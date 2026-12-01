#!/bin/sh
# Local release handover acceptance test; no builds or public network access.
# shellcheck source-path=SCRIPTDIR
set -u
umask 077

TREE=$(CDPATH='' cd -- "$(dirname -- "$0")/.." && pwd)
HERE=$TREE/scripts/simulate-update
# shellcheck source=simulate-update/lib.sh
. "$HERE/lib.sh"
# shellcheck source=simulate-update/setup.sh
. "$HERE/setup.sh"
# shellcheck source=simulate-update/scenarios.sh
. "$HERE/scenarios.sh"

usage() {
    cat <<'USAGE'
Usage: make e2e-update OLD_ARCHON=/path ENTRY_ARCHON=/path TARGET_ARCHON=/path \
    OLD_AETHER=/path ENTRY_AETHER=/path AETHER_RELEASE_DIR=/path AETHER_TARGET_VERSION=1.4.4

AETHER_RELEASE_DIR is the release-server tree under /aether, including
latest/download/VERSION and download/vVERSION assets and checksums. TARGET_ARCHON
must report a version newer than ENTRY_ARCHON. OLD_ARCHON must be 1.4.12 and
OLD_AETHER must be 1.2.11. All binaries and assets must be supplied; no build
or network download is performed. Linux /proc, python3, git, tar and sha256sum
are required. Set KEEP=1 to retain the private fixture under .archon/evidence.
USAGE
}

binary() {
    if ! { [ -f "$1" ] && [ -x "$1" ]; }; then
        die "not an executable: $1"
    fi
    (CDPATH='' cd -- "$(dirname -- "$1")" && printf '%s/%s\n' "$PWD" "$(basename -- "$1")")
}

inputs() {
    for name in OLD_ARCHON ENTRY_ARCHON TARGET_ARCHON OLD_AETHER ENTRY_AETHER AETHER_RELEASE_DIR AETHER_TARGET_VERSION; do
        eval "value=\${$name:-}"
        [ -n "$value" ] || die "$name is required; run scripts/e2e-update.sh --help"
    done
    OLD_BIN=$(binary "$OLD_ARCHON")
    ENTRY_BIN=$(binary "$ENTRY_ARCHON")
    NEW_BIN=$(binary "$TARGET_ARCHON")
    OLD_AETHER=$(binary "$OLD_AETHER")
    ENTRY_AETHER=$(binary "$ENTRY_AETHER")
    [ -d "$AETHER_RELEASE_DIR" ] || die "missing Aether release directory: $AETHER_RELEASE_DIR"
    [ -f "$AETHER_RELEASE_DIR/latest/download/VERSION" ] || die "Aether release tree has no VERSION"
    [ "$(version_of "$OLD_BIN")" = 1.4.12 ] || die "OLD_ARCHON must be 1.4.12"
    [ "$("$OLD_AETHER" --version | awk '{print $2}')" = 1.2.11 ] || die "OLD_AETHER must be 1.2.11"
    NEW_VERSION=$(version_of "$NEW_BIN") || die "target Archon version failed"
    ENTRY_VERSION=$(version_of "$ENTRY_BIN") || die "entry Archon version failed"
    python3 - "$ENTRY_VERSION" "$NEW_VERSION" <<'PYVER' || die "target Archon must have a greater numeric version"
import sys

def version(value):
    parts = value.split(".")
    assert len(parts) == 3 and all(part.isdigit() for part in parts), value
    return tuple(map(int, parts))

assert version(sys.argv[2]) > version(sys.argv[1]), "target must be newer"
PYVER
    [ "$(cat "$AETHER_RELEASE_DIR/latest/download/VERSION")" = "v$AETHER_TARGET_VERSION" ] || die "Aether VERSION does not match AETHER_TARGET_VERSION"
}

make_private_sandbox() {
    ROOT=${ARCHON_E2E_ROOT:?run this fixture through its supervisor}
    mkdir -p "$ROOT/run" "$ROOT/bin" "$ROOT/home/.config/aether" "$ROOT/home/.local/share/aether" \
        "$ROOT/home/.local/state" "$ROOT/home/.cache" "$ROOT/tmp" "$ROOT/archon-data" \
        "$ROOT/archon-config" "$ROOT/www" "$ROOT/release" "$ROOT/out"
    # /proc keeps the socket address short while the socket itself stays in the workspace.
    exec 9<"$ROOT/run"
    RUN=/proc/$$/fd/9
    [ -d "$RUN" ] || die "Linux /proc is required"
    SUMMARY=$ROOT/out/summary.txt
    : >"$SUMMARY"
    EXTRA_ENV=
    sandbox_env
    TMPDIR=$ROOT/tmp
    export TMPDIR
    cp "$OLD_BIN" "$ROOT/bin/archon" || die "copying old Archon"
    cp "$OLD_AETHER" "$ROOT/bin/aether" || die "copying old Aether"
    printf 'installer=install.sh\n' >"$ROOT/bin/.aether-receipt"
    cat >"$ROOT/bin/systemd-run" <<'SCOPE'
#!/bin/sh
while [ "$1" != -- ]; do shift || exit 64; done
shift
exec "$@"
SCOPE
    chmod +x "$ROOT/bin/systemd-run" || die "making the fixture scope shim executable"
    say "fixture directory: $ROOT"
}

configure_fixture() {
    cat >"$ROOT/archon-config/config.toml" <<CONFIG
[aether]
mode = "dedicated"

[orchestrator]
model = "$FAKE_PROVIDER/$FAKE_MODEL"
wake_on_success = false

[limits]
min_free_gb = 0

[models]
allow = ["$FAKE_PROVIDER/$FAKE_MODEL"]

[update]
check_on_launch = true
cache_for = "1h"

[remote]
address = "127.0.0.1:0"
CONFIG
    repo=$ROOT/home/simrepo
    mkdir -p "$repo"
    name=$(git -C "$TREE" config --get user.name) || die "Git user.name is required"
    email=$(git -C "$TREE" config --get user.email) || die "Git user.email is required"
    if ! (sb git -C "$repo" init -q -b main && echo sim >"$repo/README" &&
        sb git -C "$repo" config --local user.name "$name" &&
        sb git -C "$repo" config --local user.email "$email" &&
        sb git -C "$repo" add README && sb git -C "$repo" commit -qm init); then
        die "creating fixture repository with configured git identity"
    fi
    bounded 60 sb archon --json setup >"$ROOT/out/setup.json" 2>"$ROOT/out/setup.log" || die "dedicated setup failed; see setup.log"
    [ -f "$ROOT/archon-config/aether/config.toml" ] || die "dedicated Aether configuration missing"
}

stage_record() {
    python3 "$TREE/scripts/e2e-update/read_state.py" stage "$ROOT/archon-data/archon.db" "$AGENT"
}

orchestrator_ready() {
    archon_json orchestrator status >"$ROOT/out/orchestrator.json" 2>/dev/null || return 1
    python3 "$TREE/scripts/e2e-update/read_state.py" orchestrator "$ROOT/out/orchestrator.json" "$1" "$2"
}

connected_aether() {
    archon_json status >"$ROOT/out/status.json" 2>/dev/null || return 1
    python3 "$TREE/scripts/e2e-update/read_state.py" aether "$ROOT/out/status.json" "$1"
}

remote_listens() {
    archon_json remote status >"$ROOT/out/remote.json" 2>/dev/null || return 1
    [ "$(json 'd["enabled"] and d["listening"].startswith("127.0.0.1:")' <"$ROOT/out/remote.json")" = True ]
}

feed_caught_up() {
    python3 "$TREE/scripts/e2e-update/read_state.py" feed "$ROOT/archon-data/archon.db" "$ROOT/archon-data/update-state.json"
}

run_fixture() {
    start_release_server
    publish_releases
    cp -R "$AETHER_RELEASE_DIR/." "$ROOT/www/aether/" || die "copying Aether release tree"
    start_engine
    configure_fixture
    start_stage handover || die "stage did not start"
    wait_until 60 'old Aether connection' connected_aether 1.2.11 || die "old Aether version not connected"
    wait_until 60 'old orchestrator' orchestrator_ready 0 '' || die "old orchestrator unavailable"
    OLD_GENERATION=$(json 'd["generation"]' <"$ROOT/out/orchestrator.json")
    OLD_ORCHESTRATOR=$(json 'd["agent"]' <"$ROOT/out/orchestrator.json")
    BEFORE=$(stage_record) || die "cannot read running stage attempt"
    archon_json remote enable >"$ROOT/out/remote-before.json" || die "cannot enable the old loopback listener"
    remote_listens || die "old archond did not open the loopback listener"
    cp "$ENTRY_AETHER" "$ROOT/bin/aether.part" || die "copying entry Aether"
    mv "$ROOT/bin/aether.part" "$ROOT/bin/aether" || die "installing entry Aether"
    install_archon "$ENTRY_BIN"
    bounded 300 sb archon update --yes >"$ROOT/out/update.log" 2>&1 || die "update failed; see update.log"
    [ "$(version_of "$ROOT/bin/archon")" = "$NEW_VERSION" ] || die "installed Archon has the wrong version"
    archive=archon-$(release_target).tar.gz
    grep -F "GET /archon/download/v$NEW_VERSION/$archive " "$ROOT/out/release-server.log" >/dev/null || die "target archive was not downloaded"
    grep -F "GET /archon/download/v$NEW_VERSION/$archive.sha256 " "$ROOT/out/release-server.log" >/dev/null || die "target checksum was not downloaded"
    wait_until 90 'new archond' daemon_on "$NEW_VERSION" || die "archond did not reach $NEW_VERSION"
    wait_until 90 'new Aether connection' connected_aether "$AETHER_TARGET_VERSION" || die "Aether daemon did not reach $AETHER_TARGET_VERSION"
    wait_until 90 'new orchestrator generation' orchestrator_ready "$OLD_GENERATION" "$NEW_VERSION" || die "new orchestrator generation unavailable"
    NEW_GENERATION=$(json 'd["generation"]' <"$ROOT/out/orchestrator.json")
    python3 "$TREE/scripts/e2e-update/read_state.py" briefing "$ROOT/archon-data/archon.db" "$NEW_GENERATION" "$ITEM" || die "new orchestrator has no briefing about the running item"
    NEW_ORCHESTRATOR=$(json 'd["agent"]' <"$ROOT/out/orchestrator.json")
    [ "$NEW_ORCHESTRATOR" != "$OLD_ORCHESTRATOR" ] || die "orchestrator agent did not change"
    remote_listens || die "archond did not restore its remote listener"
    wait_until 6 'update progress in the feed' feed_caught_up || die "the feed omitted update progress"
    [ "$(stage_record)" = "$BEFORE" ] || die "running stage attempt changed during update"
    finish_stage handover
    [ "$FAILED" = 0 ] || die "stage failed"
    python3 "$TREE/scripts/e2e-update/read_state.py" finished "$ROOT/archon-data/archon.db" "$AGENT" "$BEFORE" || die "original stage attempt did not finish"
    say "PASS: archond $NEW_VERSION; Aether $AETHER_TARGET_VERSION; orchestrator $OLD_ORCHESTRATOR -> $NEW_ORCHESTRATOR; original stage attempt finished"
}

[ "${1:-}" != --help ] || { usage; exit 0; }
[ "$#" -eq 0 ] || { usage >&2; exit 2; }

[ -n "${ARCHON_E2E_ROOT:-}" ] || exec python3 "$TREE/scripts/e2e-update/supervise.py" "$0"
FAILED=0
inputs
make_private_sandbox
run_fixture
