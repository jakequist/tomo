#!/usr/bin/env bash
# Scenario 34 — Peer switching (v0.2.5)
# Spec: docs/SPEC.md "Peer switching" (remote-recording §, decided 2026-07-27).
#
# A single driver machine A syncs sequentially to two DIFFERENT peer directories
# over self-SSH, exercising the new switch-don't-refuse semantics:
#
#   a. A `tomo sync <P1>` records P1, converges, then stops.
#   b. A `tomo sync <P2>` (a DIFFERENT dir) prints the loud one-line switch
#      notice BEFORE connecting, records P2 as the new [remote], and converges
#      with P2. No `--force` needed.
#   c. A `tomo sync <P1>` again switches BACK. Because A and P1 already share
#      causal history, the reconnection reconciles cleanly: P1 receives the file
#      A created while away, the untouched file triggers NO genesis-adoption
#      note (their clocks order everything), and the trees converge. [remote] is
#      P1 again.
#
# Peer switching is strictly sequential (the single-session flock still forbids
# two concurrent sessions); that invariant is covered by scenario 15.

source "$(dirname "$0")/lib/harness.sh"
scenario_init
require_cli
ensure_jq
ensure_self_ssh

USER_AT="$(whoami)@localhost"

A="$(make_machine a)"
P1="$(make_machine p1)"
P2="$(make_machine p2)"
( cd "$A"  && "$TOMO_BIN" init >/dev/null ) || fail "init A"
( cd "$P1" && "$TOMO_BIN" init >/dev/null ) || fail "init P1"
( cd "$P2" && "$TOMO_BIN" init >/dev/null ) || fail "init P2"

# The path recorded in A's [remote] (host is identical for both peers over
# self-SSH — only the path distinguishes them, so we assert on the path).
recorded_remote_path() {
  grep -A3 '^\[remote\]' "$A/.tomo/config.toml" 2>/dev/null \
    | sed -n 's/^path = "\(.*\)"$/\1/p' | head -1
}

# Predicate (wait_for-friendly): no live `serve --stdio` has DIR as its cwd, i.e.
# the peer's serve process has fully exited and released its session lock. The
# pushed remote binary is named `tomo-<ver>-<triple>` (not `tomo`), so we match
# the serve argv and compare /proc cwd rather than the process name.
peer_serve_gone() { # DIR
  local pid want
  want="$(readlink -f "$1")"
  for pid in $(pgrep -f 'serve --stdio' 2>/dev/null); do
    [[ "$(readlink -f "/proc/$pid/cwd" 2>/dev/null)" == "$want" ]] && return 1
  done
  return 0
}

stop_session() { # PID PEER_DIR
  local pid="$1" peer="$2"
  kill "$pid" 2>/dev/null || true
  wait "$pid" 2>/dev/null || true # A's process gone → its session flock released
  wait_for 15 "peer serve at $peer exits after stop" peer_serve_gone "$peer"
}

# ===========================================================================
# (a) Record P1, sync, converge, stop.
# ===========================================================================
log "CHECK a: sync to P1, converge, stop"
printf 'hello from A\n' > "$A/shared.txt"
L1="$WORK/a.p1.log"
( cd "$A" && exec "$TOMO_BIN" sync "$USER_AT:$P1" ) >"$L1" 2>&1 &
PID1=$!
register_pid "$PID1"
wait_for 25 "a: A connected to P1"      status_connected "$A"
wait_for 25 "a: P1 connected"           status_connected "$P1"
wait_for 25 "a: shared.txt reaches P1"  test -f "$P1/shared.txt"
wait_for 25 "a: A/P1 converge"          converged_and_settled "$A" "$P1"
assert_converged "$A" "$P1"
[[ "$(recorded_remote_path)" == "$P1" ]] \
  || fail "a: [remote] path is '$(recorded_remote_path)', expected P1 ($P1)"
# A clean first sync (P1 had no shared.txt) must not read as a genesis adoption.
! grep -q 'adopted newer copy' "$L1" \
  || { cat "$L1" >&2; fail "a: unexpected adoption note on first sync"; }
stop_session "$PID1" "$P1"
log "  a OK: converged with P1, [remote]=P1"

# ===========================================================================
# (b) Switch to a DIFFERENT dir P2 — loud notice, no --force, converge.
# ===========================================================================
log "CHECK b: switch to P2 — notice printed, [remote] becomes P2, converge"
# A file created while pointed at P2 (P1 has never seen it); used in (c) to prove
# the shared-history reconnection ships it back to P1.
printf 'made while at P2\n' > "$A/note2.txt"
L2="$WORK/a.p2.log"
( cd "$A" && exec "$TOMO_BIN" sync "$USER_AT:$P2" ) >"$L2" 2>&1 &
PID2=$!
register_pid "$PID2"
# The loud switch notice prints BEFORE connecting: `peer changed: was <P1> · now <P2>`.
wait_for 10 "b: switch notice (was P1 · now P2)" \
  grep -qE "peer changed: was .*${P1}.*now.*${P2}" "$L2"
log "  b: notice: $(grep 'peer changed' "$L2" | head -1)"
wait_for 25 "b: A connected to P2"     status_connected "$A"
wait_for 25 "b: P2 connected"          status_connected "$P2"
wait_for 25 "b: shared.txt reaches P2" test -f "$P2/shared.txt"
wait_for 25 "b: note2.txt reaches P2"  test -f "$P2/note2.txt"
wait_for 25 "b: A/P2 converge"         converged_and_settled "$A" "$P2"
assert_converged "$A" "$P2"
[[ "$(recorded_remote_path)" == "$P2" ]] \
  || fail "b: [remote] path is '$(recorded_remote_path)', expected P2 ($P2)"
stop_session "$PID2" "$P2"
log "  b OK: switched to P2 (notice printed), converged, [remote]=P2"

# ===========================================================================
# (c) Switch BACK to P1 — shared history reconciles, no adoption noise.
# ===========================================================================
log "CHECK c: switch back to P1 — reconcile via shared history, converge"
L3="$WORK/a.p1.again.log"
( cd "$A" && exec "$TOMO_BIN" sync "$USER_AT:$P1" ) >"$L3" 2>&1 &
PID3=$!
register_pid "$PID3"
wait_for 10 "c: switch notice (was P2 · now P1)" \
  grep -qE "peer changed: was .*${P2}.*now.*${P1}" "$L3"
wait_for 25 "c: A connected to P1 again" status_connected "$A"
wait_for 25 "c: P1 connected again"      status_connected "$P1"
# P1 receives the file A created while away (shared-history fast-forward).
wait_for 25 "c: note2.txt reaches P1"    test -f "$P1/note2.txt"
wait_for 25 "c: A/P1 converge again"     converged_and_settled "$A" "$P1"
assert_converged "$A" "$P1"
# The unchanged shared.txt shares a clock across A and P1, so returning must NOT
# manufacture a genesis-adoption conflict for it (that is the crux of soundness).
! grep -q 'adopted newer copy' "$L3" \
  || { cat "$L3" >&2; fail "c: unexpected adoption note on shared-history reconnect"; }
! grep -q 'conflict shared.txt' "$L3" \
  || { cat "$L3" >&2; fail "c: unexpected conflict on the unchanged shared.txt"; }
[[ "$(recorded_remote_path)" == "$P1" ]] \
  || fail "c: [remote] path is '$(recorded_remote_path)', expected P1 ($P1)"
stop_session "$PID3" "$P1"
log "  c OK: switched back to P1, reconciled via shared history (no adoption), [remote]=P1"

log "all three peer-switch sub-checks held"
pass
