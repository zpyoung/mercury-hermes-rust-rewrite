#!/bin/bash
# Runs one exec tracer and stops exactly that process when its stdin closes.
#
#   exec-trace.sh <grace-seconds> <tracer> [args...]
#
# The smoke runs this as root from a root-owned copy. It reports "wrapper-pid <pid> tracer-pid
# <pid>" on stderr, signals only that tracer, SIGTERM first and SIGKILL after the grace period, and
# exits 0 when the tracer stopped on SIGTERM, 3 when it had to be killed, 4 when it had already exited.
set -euo pipefail
grace=$1
shift
"$@" &
tracer=$!
echo "wrapper-pid $$ tracer-pid $tracer" >&2
while IFS= read -r _; do :; done || true
if ! kill -0 "$tracer" 2>/dev/null; then
  wait "$tracer" || true
  echo "tracer-exited-early $tracer" >&2
  exit 4
fi
# SIGTERM, not SIGINT: a background command of a script starts with SIGINT ignored
kill -TERM "$tracer"
(sleep "$grace"; kill -KILL "$tracer" 2>/dev/null) </dev/null >/dev/null 2>&1 &
watchdog=$!
wait "$tracer" && status=0 || status=$?
kill "$watchdog" 2>/dev/null || true
if ((status == 128 + 9)); then
  echo "tracer-killed $tracer" >&2
  exit 3
fi
echo "tracer-stopped $tracer status $status" >&2
