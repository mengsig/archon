#!/bin/sh
set -eu
cmp "$BENCH_TASK_DIR/hidden/expected.txt" "$BENCH_RESULT_SAMPLE_NOTE/message.txt"
