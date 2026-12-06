#!/bin/sh
# Exercise host CI slots against a private runtime directory.
set -eu
root=$(CDPATH='' cd -- "$(dirname -- "$0")/.." && pwd)
slot=${CI_SLOT_UNDER_TEST:-"$root/scripts/ci-slot.sh"}
aether="$root/scripts/testdata/aether-ci-slot-0a44372a.sh"
if ! command -v flock >/dev/null 2>&1 || ! command -v timeout >/dev/null 2>&1; then
    echo "SKIP: test-ci-slot.sh needs flock and timeout"
    exit 0
fi
if [ "${CI_SLOT_TEST_SHELL:-}" = '' ]; then
    # Exercise the fixtures with the same slot count a shared CI run exports.
    export CI_HOST_SLOTS=2
    tested=
    for test_shell in bash dash; do
        if ! command -v "$test_shell" >/dev/null 2>&1; then
            echo "SKIP: $test_shell is not installed"
            continue
        fi
        echo "test-ci-slot.sh: testing $test_shell"
        CI_SLOT_TEST_SHELL=$test_shell timeout 90 "$test_shell" "$0"
        tested=1
    done
    if [ -z "$tested" ]; then CI_SLOT_TEST_SHELL='sh' timeout 90 sh "$0"; fi
    exit 0
fi
shell=$CI_SLOT_TEST_SHELL
export CI_SLOT_TEST_SHELL

testdir=$(mktemp -d)
holder=
waiter1=
waiter2=
waiter3=
cleanup() {
    touch "$testdir/release" "$testdir/release-again" "$testdir/marker-release"
    for pid in $holder $waiter1 $waiter2 $waiter3; do kill "$pid" 2>/dev/null || true; done
    for pid in $holder $waiter1 $waiter2 $waiter3; do wait "$pid" 2>/dev/null || true; done
    rm -rf "$testdir"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
export XDG_RUNTIME_DIR="$testdir"
unset CI_SLOT_MEMINFO CI_SLOT_MEM_POLL_SECS CI_SLOT_MEM_PROGRESS_SECS CI_SLOT_MEM_WAIT_MAX_SECS
unset CI_MEMORY_HIGH CI_MEM_WAIT_MAX_MIN CI_TEST_THREADS AETHER_CI_SLOT_HELD
CARGO_BUILD_JOBS=2; export CARGO_BUILD_JOBS
CI_LOW_PRIORITY=0 CI_MIN_FREE_GIB=0; export CI_LOW_PRIORITY CI_MIN_FREE_GIB

fail() {
    echo "test-ci-slot.sh: $*" >&2
    exit 1
}

await_file() {
    tries=0
    until [ -e "$1" ]; do
        tries=$((tries + 1))
        [ "$tries" -le 200 ] || fail "timed out waiting for $1"
        sleep 0.1
    done
}

await_waiting() {
    tries=0
    until grep -q 'waiting for one to free' "$1" 2>/dev/null; do
        tries=$((tries + 1))
        [ "$tries" -le 200 ] || fail "timed out waiting for announcement in $1"
        sleep 0.1
    done
}

if [ "$(id -u)" -ne 0 ]; then
    blocked_runtime="$testdir/blocked"
    mkdir -p "$blocked_runtime/heavy-ci"
    blocked_policy="$blocked_runtime/heavy-ci/slots"
    printf '2\n' > "$blocked_policy"
    chmod 000 "$blocked_runtime/heavy-ci"
    status=0
    XDG_RUNTIME_DIR="$blocked_runtime" CI_HOST_SLOTS=0 timeout 5 "$shell" "$slot" \
        touch "$testdir/blocked-ran" 2>"$testdir/blocked.err" || status=$?
    chmod 700 "$blocked_runtime/heavy-ci"
    [ "$status" -eq 2 ] || fail "inaccessible host policy returned $status"
    grep -Fq "$blocked_policy" "$testdir/blocked.err" || fail "inaccessible host policy error did not name $blocked_policy"
    [ ! -e "$testdir/blocked-ran" ] || fail "command ran with an inaccessible host policy"

    chmod 000 "$blocked_runtime"
    status=0
    XDG_RUNTIME_DIR="$blocked_runtime" CI_HOST_SLOTS=0 timeout 5 "$shell" "$slot" \
        touch "$testdir/blocked-ran" 2>"$testdir/blocked.err" || status=$?
    chmod 700 "$blocked_runtime"
    [ "$status" -eq 2 ] || fail "unsearchable runtime ancestor returned $status"
    grep -Fq "$blocked_policy" "$testdir/blocked.err" || fail "unsearchable ancestor error did not name $blocked_policy"
    [ ! -e "$testdir/blocked-ran" ] || fail "command ran with an unsearchable ancestor"

    rm "$blocked_policy"
    chmod 300 "$blocked_runtime/heavy-ci"
    status=0
    XDG_RUNTIME_DIR="$blocked_runtime" CI_HOST_SLOTS=0 timeout 5 "$shell" "$slot" \
        true 2>"$testdir/blocked.err" || status=$?
    chmod 700 "$blocked_runtime/heavy-ci"
    [ "$status" -eq 0 ] || fail "searchable unlistable directory returned $status"
    [ ! -s "$testdir/blocked.err" ] || fail "missing policy warned in searchable unlistable directory"
fi

status=0
CI_HOST_SLOTS=1 "$shell" "$slot" "$shell" -c 'exit 3' || status=$?
[ "$status" -eq 3 ] || fail "the command's exit status $status is not passed on"
[ -e "$testdir/heavy-ci/slot-0.lock" ] || fail "no lock file for slot 0"
if CI_HOST_SLOTS=1 "$shell" "$slot" "$shell" -c 'echo >&9' 2>/dev/null; then
    fail "the command inherited the slot's lock descriptor"
fi
if CI_HOST_SLOTS=two "$shell" "$slot" true 2>/dev/null; then
    fail "a malformed CI_HOST_SLOTS was accepted"
fi

CI_HOST_SLOTS=1 "$shell" "$slot" timeout 30 "$shell" -c "touch '$testdir/held'; until [ -e '$testdir/release' ]; do sleep 0.1; done" &
holder=$!
await_file "$testdir/held"
CI_HOST_SLOTS=2 timeout 5 "$shell" "$slot" true 2>"$testdir/second.err" || fail "CI_HOST_SLOTS did not supply the free second slot"
[ ! -s "$testdir/second.err" ] || fail "a free second slot waited: $(cat "$testdir/second.err")"
CI_HOST_SLOTS=0 "$shell" "$slot" true

policy="$testdir/heavy-ci/slots"
printf '2\n' > "$policy"
CI_HOST_SLOTS=1 timeout 5 "$shell" "$slot" true 2>"$testdir/policy.err" || fail "host policy did not supply the free second slot"
printf '%s\n' 'ci-slot: host policy is 2 slots; ignoring CI_HOST_SLOTS=1' > "$testdir/policy.expected"
cmp -s "$testdir/policy.expected" "$testdir/policy.err" || fail "unexpected policy warning: $(cat "$testdir/policy.err")"

printf '2' > "$policy"
env -u CI_HOST_SLOTS timeout 5 "$shell" "$slot" true 2>"$testdir/policy.err" || fail "host policy without a final newline did not supply the free second slot"
[ ! -s "$testdir/policy.err" ] || fail "host policy warned with no environment override"
CI_HOST_SLOTS=2 timeout 5 "$shell" "$slot" true 2>"$testdir/policy.err" || fail "matching host policy failed"
[ ! -s "$testdir/policy.err" ] || fail "host policy warned with a matching environment value"

for invalid in '' two 0 02 9223372036854775808 '2\n\n' '2\n3' '2\000'; do
    printf '%b' "$invalid" > "$policy"
    status=0
    CI_HOST_SLOTS=2 timeout 5 "$shell" "$slot" true 2>"$testdir/policy.err" || status=$?
    [ "$status" -eq 2 ] || fail "invalid host policy '$invalid' returned $status"
    grep -Fq "$policy" "$testdir/policy.err" || fail "invalid host policy error did not name $policy"
done
rm "$policy"

# The first waiter exercises the wrapper's default of one slot.
# shellcheck disable=SC2016
env -u CI_HOST_SLOTS "$shell" "$slot" "$shell" -c 'echo first >> "$1"' sh "$testdir/order" 2>"$testdir/waiter1.err" &
waiter1=$!
await_waiting "$testdir/waiter1.err"
# shellcheck disable=SC2016
CI_HOST_SLOTS=1 "$shell" "$aether" "$shell" -c 'echo killed >> "$1"' sh "$testdir/order" 2>"$testdir/waiter2.err" &
waiter2=$!
await_waiting "$testdir/waiter2.err"
# shellcheck disable=SC2016
CI_HOST_SLOTS=1 "$shell" "$aether" "$shell" -c 'echo last >> "$1"' sh "$testdir/order" 2>"$testdir/waiter3.err" &
waiter3=$!
await_waiting "$testdir/waiter3.err"
[ ! -e "$testdir/order" ] || fail "a waiter ran while the only slot was held"

tries=0
while :; do
    CI_HOST_SLOTS=1 timeout 5 "$shell" "$slot" --status >"$testdir/status" || fail "--status failed"
    grep -q "slot 0 holder: pid $holder, command" "$testdir/status" && break
    tries=$((tries + 1))
    [ "$tries" -le 50 ] || fail "status omitted the holder PID"
    sleep 0.1
done
grep -q "$waiter1" "$testdir/status" || fail "status omitted a waiter PID"
grep -qi 'holder' "$testdir/status" || fail "status omitted the holder"
grep -qi 'waiting since' "$testdir/status" || fail "status omitted waiting since"
grep -q "$testdir/order" "$testdir/status" || fail "status omitted the waiting command"

mkdir "$testdir/mock-bin"
cat > "$testdir/mock-bin/lslocks" <<'MOCK_LSLOCKS'
#!/bin/sh
printf '999999999 %s\n' "$XDG_RUNTIME_DIR/heavy-ci/slot-0.lock"
MOCK_LSLOCKS
chmod +x "$testdir/mock-bin/lslocks"
cat > "$testdir/mock-bin/ps" <<'MOCK_PS'
#!/bin/sh
if [ "$1" = -eo ]; then
    printf '%s 1 00:00:00 0.0\n%s %s 00:00:01 %s\n' "$MOCK_HOLDER" "$((MOCK_HOLDER + 10000000))" "$MOCK_HOLDER" "${MOCK_CPU:-80.0}"
elif [ "$4" = etimes= ]; then
    echo 301
elif [ "$4" = lstart= ]; then
    echo 'test start'
else
    exit 1
fi
MOCK_PS
chmod +x "$testdir/mock-bin/ps"
MOCK_HOLDER=$holder PATH="$testdir/mock-bin:$PATH" CI_HOST_SLOTS=1 timeout 5 "$shell" "$slot" --status >"$testdir/busy-status" || fail "status failed for busy descendant"
grep -q "pid $holder, command" "$testdir/busy-status" || fail "mock status omitted holder"
if grep -q 'idle holder' "$testdir/busy-status"; then fail "busy descendant reported idle"; fi
MOCK_CPU=0.0 MOCK_HOLDER=$holder PATH="$testdir/mock-bin:$PATH" CI_HOST_SLOTS=1 timeout 5 "$shell" "$slot" --status >"$testdir/idle-status" || fail "status failed for idle tree"
grep -q 'idle holder' "$testdir/idle-status" || fail "idle process tree was not reported"
cat > "$testdir/mock-bin/tr" <<'MOCK_TR'
#!/bin/sh
if [ "$1" = '\000' ]; then exit 1; fi
exec /usr/bin/tr "$@"
MOCK_TR
chmod +x "$testdir/mock-bin/tr"
MOCK_HOLDER=$holder PATH="$testdir/mock-bin:$PATH" CI_HOST_SLOTS=1 timeout 5 "$shell" "$slot" --status >"$testdir/race-status" || fail "status failed when process details disappeared"
grep -q 'unknown holder' "$testdir/race-status" || fail "missing holder details were not reported"

kill "$waiter2"
status=0
wait "$waiter2" || status=$?
waiter2=
[ "$status" -ne 0 ] || fail "killed waiter exited successfully"
touch "$testdir/release"
wait "$holder"
holder=
wait "$waiter1"
waiter1=
wait "$waiter3"
waiter3=
[ "$(cat "$testdir/order")" = "$(printf 'first\nlast')" ] || fail "waiters did not run in FIFO order after a waiter was killed"
[ "$(grep -c 'waiting' "$testdir/waiter1.err")" -eq 1 ] || fail "waiting was announced more than once"

# shellcheck disable=SC2016
CI_HOST_SLOTS=1 timeout 10 "$shell" "$slot" "$shell" -c '"$CI_SLOT_TEST_SHELL" "$1" "$CI_SLOT_TEST_SHELL" -c "exit 7"' "$shell" "$slot" && status=0 || status=$?
[ "$status" -eq 7 ] || fail "nested invocation did not run and preserve its exit status: $status"
for outer in "$slot" "$aether"; do
    for inner in "$slot" "$aether"; do
        # shellcheck disable=SC2016
        CI_HOST_SLOTS=1 timeout 10 "$shell" "$outer" "$shell" -c '"$CI_SLOT_TEST_SHELL" "$1" "$CI_SLOT_TEST_SHELL" -c "exit 7"' test "$inner" && status=0 || status=$?
        [ "$status" -eq 7 ] || fail "cross-client nested invocation failed: $outer -> $inner ($status)"
    done
done
cat > "$testdir/check-marker.sh" <<'CHECK_MARKER'
#!/bin/sh
set -eu
slot=$1
marker=$AETHER_CI_SLOT_HELD
owner=${marker%%:*}; rest=${marker#*:}; ticks=${rest%%:*}; lock=${rest#*:}
reject() {
    result=0
    CI_HOST_SLOTS=1 AETHER_CI_SLOT_HELD=$1 timeout 1 "$CI_SLOT_TEST_SHELL" "$slot" true >/dev/null 2>&1 || result=$?
    [ "$result" -eq 124 ] || { echo "invalid marker bypassed the slot: $result" >&2; exit 1; }
}
reject "999999999:1:$lock"
reject "$owner:0:$lock"
reject "$owner:$ticks:$lock.foreign"
self_ticks=$(sed 's/.*) //' "/proc/$$/stat" | awk '{print $20}')
reject "$$:$self_ticks:$lock"
printf '%s\n' "$marker" > "$2"
until [ -e "$3" ]; do sleep 0.1; done
CHECK_MARKER
CI_HOST_SLOTS=1 "$shell" "$slot" timeout 15 "$shell" "$testdir/check-marker.sh" "$slot" "$testdir/marker" "$testdir/marker-release" &
holder=$!
await_file "$testdir/marker"
result=0
CI_HOST_SLOTS=1 AETHER_CI_SLOT_HELD=$(cat "$testdir/marker") timeout 1 "$CI_SLOT_TEST_SHELL" "$slot" true >/dev/null 2>&1 || result=$?
[ "$result" -eq 124 ] || fail "non-descendant reused another holder's marker"
touch "$testdir/marker-release"
wait "$holder"
holder=
# shellcheck disable=SC2016
XDG_RUNTIME_DIR="$testdir/" CI_HOST_SLOTS=1 timeout 5 "$shell" "$slot" "$shell" -c '"$CI_SLOT_TEST_SHELL" "$1" true' "$shell" "$slot" || fail "nested call with trailing slash deadlocked"

# shellcheck disable=SC2016
CI_HOST_SLOTS=1 "$shell" "$aether" timeout 15 "$shell" -c 'touch "$1"; while [ ! -e "$2" ]; do sleep 0.1; done' sh "$testdir/held-again" "$testdir/release-again" &
holder=$!
await_file "$testdir/held-again"
CI_HOST_SLOTS=1 "$shell" "$aether" true 2>"$testdir/head.err" &
waiter1=$!
await_waiting "$testdir/head.err"
CI_HOST_SLOTS=1 "$shell" "$slot" touch "$testdir/after-head" 2>"$testdir/after-head.err" &
waiter2=$!
await_waiting "$testdir/after-head.err"
kill -KILL "$waiter1"
wait "$waiter1" 2>/dev/null || :
waiter1=
touch "$testdir/release-again"
wait "$holder"; holder=
await_file "$testdir/after-head"
wait "$waiter2"; waiter2=
run_slot() { CI_HOST_SLOTS=1 "$shell" "$slot" "$@"; }

# Low priority: mock wrappers log their argv and exec the rest.
lpbin="$testdir/lp-bin"
mkdir "$lpbin"
for tool in nice ionice; do
    # shellcheck disable=SC2016
    printf '#!/bin/sh\necho "%s $*" >> "$LP_LOG"\nwhile [ "$#" -gt 0 ]; do case "$1" in -n|-c) shift 2 ;; *) break ;; esac; done\nexec "$@"\n' "$tool" > "$lpbin/$tool"
done
cat > "$lpbin/systemd-run" <<'MOCK_SD'
#!/bin/sh
[ "${MOCK_SD_FAIL:-0}" = 1 ] && exit 1
[ "${MOCK_SD_HANG:-0}" = 1 ] && exec sleep 60
echo "systemd-run $*" >> "$LP_LOG"
while [ "$#" -gt 0 ]; do case "$1" in --) shift; break ;; *) shift ;; esac; done
[ "$#" -gt 0 ] || exit 0
exec "$@"
MOCK_SD
chmod +x "$lpbin"/*
LP_LOG="$testdir/lp.log"; export LP_LOG
lp() { PATH="$lpbin:$PATH" CI_LOW_PRIORITY=1 run_slot "$@"; }

: > "$LP_LOG"
lp true 2>"$testdir/lp.err"
grep -q 'systemd-run --user --scope --quiet -p CPUWeight=20 -p IOWeight=20 -p MemoryHigh=6G -- nice -n 19 ionice -c 3 true' "$LP_LOG" || fail "default wrapping wrong: $(cat "$LP_LOG")"
: > "$LP_LOG"
CI_MEMORY_HIGH=2G lp true 2>/dev/null
grep -q 'MemoryHigh=2G' "$LP_LOG" || fail "CI_MEMORY_HIGH override ignored"
if grep -q MemoryMax "$LP_LOG"; then fail "MemoryMax must never be used"; fi
status=0
lp sh -c 'exit 5' 2>/dev/null || status=$?
[ "$status" -eq 5 ] || fail "exit status lost through wrappers: $status"
if lp sh -c 'echo >&9' 2>/dev/null; then fail "wrappers leaked the lock descriptor"; fi
: > "$LP_LOG"
MOCK_SD_FAIL=1 lp true 2>"$testdir/lp.err"
grep -q 'systemd-run --user unavailable or probe timed out' "$testdir/lp.err" || fail "no fallback message"
grep -q '^nice -n 19 ionice' "$LP_LOG" || grep -q '^nice -n 19' "$LP_LOG" || fail "fallback skipped nice"
grep -q '^ionice -c 3' "$LP_LOG" || fail "fallback skipped ionice"
if grep -q '^systemd-run' "$LP_LOG"; then fail "systemd-run ran after a failed probe"; fi
: > "$LP_LOG"
CI_HOST_SLOTS=1 MOCK_SD_HANG=1 PATH="$lpbin:$PATH" CI_LOW_PRIORITY=1 timeout 8 "$shell" "$slot" true 2>"$testdir/hang.err" || fail "hanging probe blocked the slot"
grep -q 'probe timed out' "$testdir/hang.err" || fail "hanging probe was not reported"
CI_HOST_SLOTS=1 CI_LOW_PRIORITY=0 timeout 5 "$shell" "$slot" true || fail "slot remained locked after hanging probe"
: > "$LP_LOG"
CI_LOW_PRIORITY=0 PATH="$lpbin:$PATH" run_slot true 2>"$testdir/lp.err"
[ ! -s "$LP_LOG" ] || fail "CI_LOW_PRIORITY=0 still wrapped"
[ ! -s "$testdir/lp.err" ] || fail "CI_LOW_PRIORITY=0 printed: $(cat "$testdir/lp.err")"

# Test threads.
# shellcheck disable=SC2016
show_threads='echo $NEXTEST_TEST_THREADS $RUST_TEST_THREADS'
threads=$(env -u NEXTEST_TEST_THREADS -u RUST_TEST_THREADS CI_HOST_SLOTS=1 "$shell" "$slot" sh -c "$show_threads" 2>/dev/null)
[ "$threads" = "4 4" ] || fail "default test threads '$threads'"
threads=$(env -u NEXTEST_TEST_THREADS -u RUST_TEST_THREADS CI_HOST_SLOTS=1 CI_TEST_THREADS=2 "$shell" "$slot" sh -c "$show_threads" 2>/dev/null)
[ "$threads" = "2 2" ] || fail "CI_TEST_THREADS override gave '$threads'"
threads=$(env -u RUST_TEST_THREADS CI_HOST_SLOTS=1 NEXTEST_TEST_THREADS=9 "$shell" "$slot" sh -c "$show_threads" 2>/dev/null)
[ "$threads" = "9 4" ] || fail "caller NEXTEST_TEST_THREADS not kept: '$threads'"
threads=$(env -u NEXTEST_TEST_THREADS CI_HOST_SLOTS=1 RUST_TEST_THREADS=7 "$shell" "$slot" sh -c "$show_threads" 2>/dev/null)
[ "$threads" = "4 7" ] || fail "caller RUST_TEST_THREADS not kept: '$threads'"

# Without a slot (none asked for, or no flock) the command keeps the priority and thread policy.
wrapped='systemd-run --user --scope --quiet -p CPUWeight=20 -p IOWeight=20 -p MemoryHigh=6G -- nice -n 19 ionice -c 3 true'
: > "$LP_LOG"
CI_HOST_SLOTS=0 PATH="$lpbin:$PATH" CI_LOW_PRIORITY=1 "$shell" "$slot" true 2>/dev/null
grep -q -- "$wrapped" "$LP_LOG" || fail "zero slots skipped low priority: $(cat "$LP_LOG")"
threads=$(env -u NEXTEST_TEST_THREADS -u RUST_TEST_THREADS CI_HOST_SLOTS=0 "$shell" "$slot" sh -c "$show_threads" 2>/dev/null)
[ "$threads" = "4 4" ] || fail "zero slots left test threads '$threads'"
status=0
CI_HOST_SLOTS=0 "$shell" "$slot" sh -c 'exit 6' 2>/dev/null || status=$?
[ "$status" -eq 6 ] || fail "zero slots lost the exit status: $status"
noflock="$testdir/noflock-bin"
mkdir "$noflock"
cp "$lpbin"/* "$noflock"/
ln -s "$(command -v sh)" "$noflock/sh"
ln -s "$(command -v timeout)" "$noflock/timeout"
printf '#!/bin/sh\nexit 0\n' > "$noflock/true"
chmod +x "$noflock/true"
shell_path=$(command -v "$shell")
: > "$LP_LOG"
CI_HOST_SLOTS=1 PATH="$noflock" CI_LOW_PRIORITY=1 "$shell_path" "$slot" true 2>"$testdir/noflock.err" || fail "no-flock run failed: $(cat "$testdir/noflock.err")"
grep -q 'no flock on PATH' "$testdir/noflock.err" || fail "no-flock run was not announced"
grep -q -- "$wrapped" "$LP_LOG" || fail "no-flock run skipped low priority: $(cat "$LP_LOG")"
no_timeout="$testdir/no-timeout-bin"
mkdir "$no_timeout"
cp "$lpbin"/* "$no_timeout"/
ln -s "$(command -v sh)" "$no_timeout/sh"
ln -s "$(command -v touch)" "$no_timeout/touch"
: > "$LP_LOG"
PATH="$no_timeout" CI_HOST_SLOTS=0 CI_LOW_PRIORITY=1 "$shell_path" "$slot" touch "$testdir/no-timeout-ran" 2>"$testdir/no-timeout.err" || fail "missing timeout blocked command"
[ -e "$testdir/no-timeout-ran" ] || fail "command did not run without timeout"
grep -q 'timeout missing' "$testdir/no-timeout.err" || fail "missing timeout was not reported"
if grep -q '^systemd-run' "$LP_LOG"; then fail "systemd-run ran without timeout"; fi
threads=$(env -u NEXTEST_TEST_THREADS -u RUST_TEST_THREADS CI_HOST_SLOTS=1 PATH="$noflock" "$shell_path" "$slot" sh -c "$show_threads" 2>/dev/null)
[ "$threads" = "4 4" ] || fail "no-flock run left test threads '$threads'"

# Job sizing against a fake meminfo, with a fixed CPU count.
jobsbin="$testdir/jobs-bin"
mkdir "$jobsbin"
printf '#!/bin/sh\necho 8\n' > "$jobsbin/getconf"
chmod +x "$jobsbin/getconf"
# shellcheck disable=SC2016
show_jobs='echo "$CARGO_BUILD_JOBS"'
for sizing in '0 2' '3774873 3' '25165820 8'; do
    available=${sizing% *}
    expected=${sizing#* }
    printf 'MemAvailable: %s kB\n' "$available" > "$testdir/jobs-meminfo"
    jobs=$(env -u CARGO_BUILD_JOBS PATH="$jobsbin:$PATH" CI_SLOT_MEMINFO="$testdir/jobs-meminfo" CI_HOST_SLOTS=1 "$shell" "$slot" sh -c "$show_jobs" 2>"$testdir/jobs.err")
    [ "$jobs" = "$expected" ] || fail "memory $available sized jobs as '$jobs', expected $expected"
done
printf 'MemTotal: 8388608 kB\n' > "$testdir/jobs-meminfo"
if env -u CARGO_BUILD_JOBS CI_SLOT_MEMINFO="$testdir/jobs-meminfo" CI_HOST_SLOTS=1 "$shell" "$slot" touch "$testdir/missing-memory-ran" 2>"$testdir/jobs.err"; then
    fail "missing MemAvailable silently sized jobs"
fi
grep -q 'no MemAvailable' "$testdir/jobs.err" || fail "missing memory error not reported"
[ ! -e "$testdir/missing-memory-ran" ] || fail "command ran without memory sizing data"
jobs=$(CI_SLOT_MEMINFO="$testdir/jobs-meminfo" CARGO_BUILD_JOBS=5 run_slot sh -c "$show_jobs")
[ "$jobs" = 5 ] || fail "caller CARGO_BUILD_JOBS not kept: '$jobs'"

# Memory wait against a fake meminfo.
printf 'MemAvailable: %s kB\n' 8388608 > "$testdir/meminfo"
export CI_SLOT_MEMINFO="$testdir/meminfo" CI_SLOT_MEM_POLL_SECS=1
CI_MIN_FREE_GIB=6 run_slot true 2>"$testdir/mem.err"
[ ! -s "$testdir/mem.err" ] || fail "enough memory still waited: $(cat "$testdir/mem.err")"
printf 'MemAvailable: %s kB\n' 3250586 > "$testdir/meminfo"
CI_MIN_FREE_GIB=0 run_slot true 2>"$testdir/mem.err"
[ ! -s "$testdir/mem.err" ] || fail "CI_MIN_FREE_GIB=0 waited"
(sleep 2; printf 'MemAvailable: 8388608 kB\n' > "$testdir/meminfo") &
bgmem=$!
CI_MIN_FREE_GIB=6 CI_SLOT_MEM_PROGRESS_SECS=1 run_slot true 2>"$testdir/mem.err"
wait "$bgmem"
grep -q 'ci-slot: waiting for 6 GiB of free memory (MemAvailable 3.1 GiB)' "$testdir/mem.err" || fail "no wait line: $(cat "$testdir/mem.err")"
[ "$(grep -c '^ci-slot: waiting for' "$testdir/mem.err")" -eq 1 ] || fail "wait line repeated"
grep -q 'still waiting' "$testdir/mem.err" || fail "no progress line"
if grep -q WARNING "$testdir/mem.err"; then fail "warned although memory recovered"; fi
printf 'MemAvailable: %s kB\n' 3250586 > "$testdir/meminfo"
CI_MIN_FREE_GIB=6 CI_MEM_WAIT_MAX_MIN=0 run_slot touch "$testdir/ran-anyway" 2>"$testdir/mem.err"
grep -q 'WARNING.*running anyway' "$testdir/mem.err" || fail "no cap warning"
[ -e "$testdir/ran-anyway" ] || fail "command did not run after the cap"
CI_MIN_FREE_GIB=6 CI_SLOT_MEM_WAIT_MAX_SECS=2 run_slot true 2>"$testdir/mem.err"
grep -q WARNING "$testdir/mem.err" || fail "no warning after timed cap"
printf 'MemAvailable: 8388608 kB\n' > "$testdir/meminfo"
CI_MIN_FREE_GIB=00008 CI_MEM_WAIT_MAX_MIN=00008 run_slot true 2>"$testdir/mem.err" || fail "leading zeros rejected"
CI_MIN_FREE_GIB=010 CI_MEM_WAIT_MAX_MIN=0 run_slot true 2>"$testdir/mem.err"
grep -q 'waiting for 10 GiB' "$testdir/mem.err" || fail "010 was not interpreted as decimal 10"
for bad in CI_MIN_FREE_GIB CI_MEM_WAIT_MAX_MIN; do
    status=0
    env CI_HOST_SLOTS=1 "$bad=999999999999999999999999999999" "$shell" "$slot" true 2>"$testdir/bad.err" || status=$?
    [ "$status" -eq 2 ] || fail "overflowing $bad exit status $status"
    grep -q "$bad must be at most" "$testdir/bad.err" || fail "no clear bound for $bad"
done
unset CI_SLOT_MEMINFO CI_SLOT_MEM_POLL_SECS
for bad in CI_MIN_FREE_GIB CI_MEM_WAIT_MAX_MIN CI_TEST_THREADS; do
    if env CI_HOST_SLOTS=1 "$bad=x1" "$shell" "$slot" true 2>/dev/null; then fail "malformed $bad accepted"; fi
done
status=0
CI_HOST_SLOTS=1 CI_MIN_FREE_GIB=-1 "$shell" "$slot" true 2>/dev/null || status=$?
[ "$status" -eq 2 ] || fail "malformed CI_MIN_FREE_GIB exit status $status, not 2"

CI_HOST_SLOTS=1 timeout 5 "$shell" "$slot" --status >"$testdir/empty-status" || fail "--status failed with no holders"
echo "test-ci-slot.sh: ok"
