#!/bin/sh
set -eu
cat "$BENCH_RESULT_LEFT/color.txt" "$BENCH_RESULT_RIGHT/color.txt" | cmp - "$BENCH_ANSWER"
