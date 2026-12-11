#!/usr/bin/env bash
# Multi-agent loop (protocol Volt'Edge 2026-12-09, reused for Ardoise):
# the client tester writes its findings in /tmp/ardoisetest; this dev session
# watches that folder and wakes up when anything changes, so code fixes and
# test reports converge instead of drifting.
#
#   scripts/watch-tester-folder.sh [folder] [interval_seconds]
#
# Read-only: never writes into the watched folder (writing there would trigger
# the tester's own watcher and create a feedback loop). Prints one CHANGED line
# per detected change; launch it in the background with wake_on=CHANGED.
set -u
DIR="${1:-/tmp/ardoisetest}"
INTERVAL="${2:-30}"

fingerprint() {
  (cd "$DIR" 2>/dev/null && find . -type f -printf '%p %s %T@\n' | sort | md5sum) || echo missing
}

prev="$(fingerprint)"
echo "watching $DIR every ${INTERVAL}s (baseline captured)"
while true; do
  sleep "$INTERVAL"
  cur="$(fingerprint)"
  if [ "$cur" != "$prev" ]; then
    echo "CHANGED $DIR $(date -Is)"
    prev="$cur"
  fi
done