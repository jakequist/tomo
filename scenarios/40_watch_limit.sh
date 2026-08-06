#!/usr/bin/env bash
# Scenario 40 — Filesystem watch-limit exhaustion: guidance + persistent-error
# back-off (v0.2.8). Spec: docs/TESTING.md row 40.
#
# The incident: a remote `serve` died at watcher startup with
#   "filesystem watcher backend failed: OS file watch limit reached. about [...]"
# and the initiator reconnect-looped every ~4s FOREVER, re-printing the identical
# error each time and racing its own not-yet-dead serve ("already running").
#
# This scenario reproduces that deterministically WITHOUT touching a machine-
# global inotify sysctl (which would be unsafe under a concurrent suite): a
# debug-only hook forces the SERVE side's watcher to return the exact notify-
# shaped watch-limit error. It then asserts the fixed behavior:
#   1. the initiator surfaces platform-specific remediation (the copy-pasteable
#      `sudo sysctl fs.inotify.max_user_watches=…` line), generated on the side
#      that failed and carried back as captured stderr;
#   2. the full error+remedy prints ONCE, subsequent identical retries collapse
#      to compact `retrying (attempt N, next in Xs) — same error` lines;
#   3. the reconnect back-off GROWS (exponential climb, not a flat ~4s loop) —
#      it resets only after a real HANDSHAKE, never merely because the transport
#      came up;
#   4. clearing the fault and restarting recovers: the session handshakes,
#      connects, and syncs.
#
# Local-peer link only: the watcher failure is exercised identically whatever the
# transport, and the local link keeps the serve child on this machine where the
# test can force its watcher and reason about it deterministically.

source "$(dirname "$0")/lib/harness.sh"
scenario_init
require_cli
ensure_jq
[[ "${TOMO_LINK_MODE:-local}" == "ssh" ]] && skip "40 forces the local-peer serve watcher to fail; ssh link mode not applicable"

A="$(make_machine a)"
B="$(make_machine b)"

ALOG="$WORK/a.watch.log"

# Bounded, deterministic stop: SIGTERM then wait for exit (escalate to KILL).
stop_pid() {
  local p="$1" deadline
  [[ -n "$p" ]] || return 0
  kill "$p" 2>/dev/null || true
  deadline=$(( $(now_ms) + 8000 ))
  while kill -0 "$p" 2>/dev/null && (( $(now_ms) < deadline )); do sleep 0.1; done
  kill -9 "$p" 2>/dev/null || true
}

# Predicate (wait_for-friendly): FILE contains PATTERN.
log_has() { grep -q "$2" "$1" 2>/dev/null; }
# Predicate: at least N compact retry lines have been emitted.
retry_lines_at_least() { [[ "$(grep -c 'retrying (attempt' "$ALOG" 2>/dev/null || echo 0)" -ge "$1" ]]; }

( cd "$A" && "$TOMO_BIN" init >/dev/null 2>&1 ) || fail "tomo init on A"
( cd "$B" && "$TOMO_BIN" init >/dev/null 2>&1 ) || fail "tomo init on B"

# --- (1) force the SERVE side's watcher to fail with the watch-limit error. ---
# The hook travels ONLY to the serve child (transport::local_peer forwards
# TOMO_TEST_FORCE_PEER_WATCH_ERROR → TOMO_TEST_FORCE_WATCH_ERROR on the child,
# exactly as TOMO_PEER_NAME travels), so the initiator A's OWN watcher is
# unaffected and A reaches its reconnect loop.
log "CHECK 1: serve watcher forced to watch-limit; initiator surfaces guidance"
export TOMO_TEST_FORCE_PEER_WATCH_ERROR="watch-limit"
APID="$(start_sync "$A" --local-peer "$B")"

# The remedy travels back and is surfaced by the initiator (the copy-pasteable
# sysctl line is the load-bearing assertion).
wait_for 20 "A surfaces the watch-limit sysctl remedy" \
  log_has "$ALOG" "sudo sysctl fs.inotify.max_user_watches=524288"
log "1: A saw: $(grep 'OS file watch limit reached' "$ALOG" | head -1)"
# The current-limits readout and the persist line are part of the guidance.
log_has "$ALOG" "fs.inotify.max_user_watches   =" \
  || { cat "$ALOG" >&2; fail "1: guidance missing the current-limits readout"; }
log_has "$ALOG" "tee /etc/sysctl.d/60-tomo.conf" \
  || { cat "$ALOG" >&2; fail "1: guidance missing the persist line"; }
# The serve side never reaches connected while its watcher is dead.
[[ "$( ( cd "$A" && "$TOMO_BIN" status --json 2>/dev/null ) | jq -r '.connected // false')" != "true" ]] \
  || fail "1: A reported connected despite the serve watcher failing"

# --- (2) the full error+remedy prints ONCE; repeats dedupe to compact lines. ---
log "CHECK 2: error printed once, subsequent retries deduped"
# Wait until the reconnect loop has emitted several compact retry lines.
wait_for 60 "A emits >=3 compact retry lines" retry_lines_at_least 3
FULL_COUNT="$(grep -c 'sudo sysctl fs.inotify.max_user_watches=524288' "$ALOG")"
[[ "$FULL_COUNT" -eq 1 ]] \
  || { cat "$ALOG" >&2; fail "2: full remedy printed $FULL_COUNT times, expected exactly once"; }
grep -q 'retrying (attempt .*same error' "$ALOG" \
  || { cat "$ALOG" >&2; fail "2: no compact deduped retry line found"; }
log "2: remedy printed once; compact retries: $(grep -c 'retrying (attempt' "$ALOG")"

# --- (3) the back-off GROWS (exponential climb, not a flat ~4s loop). ---
log "CHECK 3: reconnect back-off grows across attempts"
# Parse the "next in Xs" value from each compact retry line, in order.
mapfile -t NEXTS < <(grep -oE 'next in [0-9]+s' "$ALOG" | grep -oE '[0-9]+')
[[ "${#NEXTS[@]}" -ge 3 ]] \
  || { cat "$ALOG" >&2; fail "3: fewer than 3 retry intervals parsed (${#NEXTS[@]})"; }
# Non-decreasing throughout, and strictly larger overall (a real climb, not flat).
prev=0
for v in "${NEXTS[@]}"; do
  (( v >= prev )) || { printf '%s\n' "${NEXTS[@]}" >&2; fail "3: back-off interval decreased ($prev → $v)"; }
  prev="$v"
done
(( ${NEXTS[-1]} > ${NEXTS[0]} )) \
  || { printf '%s\n' "${NEXTS[@]}" >&2; fail "3: back-off did not grow (first=${NEXTS[0]} last=${NEXTS[-1]})"; }
log "3: back-off intervals grew: ${NEXTS[*]}"

# --- (4) clear the fault + restart → the session recovers and syncs. ---
log "CHECK 4: clearing the fault and restarting recovers the session"
stop_pid "$APID"           # kills A and reaps its serve child.
unset TOMO_TEST_FORCE_PEER_WATCH_ERROR
ARETRY="$(start_sync "$A" --local-peer "$B")"
wait_for 20 "A recovers: reports connected" status_connected "$A"
wait_for 20 "B recovers: reports connected" status_connected "$B"
echo "recovered" > "$A/ok.txt"
wait_for 10 "post-recovery sync A→B" assert_file_content "$B/ok.txt" "recovered"

wait_for 10 "index roots converge (A↔B)" roots_equal "$A" "$B"
assert_converged "$A" "$B"
pass
