#!/usr/bin/env bash
# Scenario 38 — Chunked transfer progress retires its pinned row (Tier 6)
# Spec: docs/TESTING.md row 38; docs/SPEC.md §8 (chunked transfer) + §13 (event
# stream). The TUI pins an in-flight `transfer` row and retires it on a terminal
# record. Bug (H-A): a completed inbound assembly whose content is NOT applied
# (a conflict loser, a refusal) emitted no `synced`, and the last per-chunk
# `transfer` pulse always stops at < total — so the row hung at ~99% forever.
# The fix emits a terminal `transfer` done==total at assembly completion (bytes
# transferred, truthful regardless of the apply outcome).
#
# This scenario asserts, over the REAL event stream:
#   (H-B guard) a chunked file LARGER than the send window (many window/batch
#     turns, hitting the byte-window edge) lands byte-identical, no staging
#     debris, and emits a terminal `transfer` done==total.
#   (H-A repro) a concurrent conflict on a >1 MiB (chunked) file converges to the
#     deterministic winner, records a conflict, and STILL yields a terminal
#     `transfer` done==total for the path on the receiver's feed — so the pinned
#     row retires even though the losing manifest is never applied (no `synced`).
#
# The conflict is forced with `tomo pause`/`resume` (deterministic queue-then-
# reconcile, no serve-child race). Local-mode only: the throughput/timeout budget
# here is tuned for the local stdio link, not the SSH transport.

source "$(dirname "$0")/lib/harness.sh"
scenario_init
require_cli
ensure_jq
[[ "${TOMO_LINK_MODE:-local}" == "ssh" ]] && skip "38's pause/resume conflict timing is tuned for the local link; ssh not covered here"

A="$(make_machine a)"
B="$(make_machine b)"
SCRATCH="$WORK/scratch"; mkdir -p "$SCRATCH"

if [[ -n "${TOMO_SCENARIO_LAG:-}" ]]; then
  netem_delay "$TOMO_SCENARIO_LAG" || skip "netem unavailable for lag variant"
fi

# jq predicate over the line-delimited JSON event log (slurp; tolerate a partial
# trailing line — wait_for retries).
ev_has() { jq -e -s "any(.[]; $2)" "$1" >/dev/null 2>&1; }

staging_clean() { [[ -z "$(find "$1/.tomo/staging" -type f 2>/dev/null)" ]]; }

# ---- 1. link A↔B and attach an events subscriber to A -----------------------
WATCH="$(link_machines "$A" "$B")"
EVLOG="$WORK/a.events.jsonl"
( cd "$A" && exec "$TOMO_BIN" events --json ) >"$EVLOG" 2>&1 &
register_pid "$!"
wait_for 10 "events subscriber attached (socket present)" \
  test -S "$A/.tomo/state/ctl.sock"

# ===========================================================================
# Part 1 — H-B guard: a chunked file LARGER than the 16 MiB default send window,
# B→A. It spans multiple window/batch turns (hitting the byte-window edge that
# SEED-PERF Phase 1 governs); it must arrive whole and emit a terminal transfer
# done==total (the record that retires the pinned row).
# ===========================================================================
BND=$(( 17 * 1024 * 1024 ))     # > the 16 MiB DEFAULT_SEND_WINDOW_BYTES
head -c "$BND" /dev/urandom > "$SCRATCH/edge.build"
mv "$SCRATCH/edge.build" "$B/edge.bin"

wait_for 90 "edge.bin lands byte-identical on A" \
  assert_same_content "$A/edge.bin" "$B/edge.bin"
wait_for 15 "terminal transfer done==total for edge.bin on A's feed" \
  ev_has "$EVLOG" '.event=="transfer" and .path=="edge.bin" and .done==.total and .total>0'
wait_for 15 "staging clean on A after edge.bin" staging_clean "$A"
wait_for 15 "staging clean on B after edge.bin" staging_clean "$B"
log "part 1 ok: over-window chunked file whole; terminal transfer emitted; staging clean"

# ===========================================================================
# Part 2 — H-A repro: concurrent conflict on a >1 MiB (chunked) file.
# The receiver of the LOSING manifest completes its assembly but never applies
# it (no `synced`); the terminal `transfer` done==total must still retire its row.
#
# `tomo pause` queues both directions deterministically (no serve-child race):
# edit img.bin on BOTH sides while paused, then `resume` drains and reconciles,
# producing a genuine concurrent conflict on a chunked file.
# ===========================================================================
wait_for 20 "settle before conflict" converged_and_settled "$A" "$B"
settle_status "$A" "$B"

BIG=$(( 3 * 1024 * 1024 / 2 ))   # 1.5 MiB — comfortably chunked

# Seed a chunked base file and converge it.
head -c "$BIG" /dev/urandom > "$SCRATCH/img.base"
mv "$SCRATCH/img.base" "$A/img.bin"
wait_for 60 "img base converges A→B" assert_same_content "$B/img.bin" "$A/img.bin"
wait_for 20 "img base settled" converged_and_settled "$A" "$B"
settle_status "$A" "$B"

# Pause, edit BOTH sides with distinct >1 MiB content, resume → conflict.
( cd "$A" && "$TOMO_BIN" pause >/dev/null 2>&1 ) || fail "tomo pause failed"
wait_for 10 "session reports paused" bash -c \
  "[[ \"\$( cd '$A' && '$TOMO_BIN' status --json | jq -r '.paused // false' )\" == true ]]"
head -c "$BIG" /dev/urandom > "$SCRATCH/img.fromB"; mv "$SCRATCH/img.fromB" "$B/img.bin"
head -c "$BIG" /dev/urandom > "$SCRATCH/img.fromA"; mv "$SCRATCH/img.fromA" "$A/img.bin"
# Both sides must observe+version their local edit (a 2nd version) before resume,
# so the drain reconciles two genuinely concurrent heads.
wait_for 25 "both sides versioned their paused edit" bash -c \
  "( cd '$A' && '$TOMO_BIN' log img.bin --json | jq -e 'length>=2' >/dev/null ) && ( cd '$B' && '$TOMO_BIN' log img.bin --json | jq -e 'length>=2' >/dev/null )"
( cd "$A" && "$TOMO_BIN" resume >/dev/null 2>&1 ) || fail "tomo resume failed"

# A records the conflict (loser preserved in history, invariant #5).
wait_for 60 "conflict event for img.bin on A's feed" \
  ev_has "$EVLOG" '.event=="conflict" and .path=="img.bin" and (.id != null)'

# The load-bearing assertion: A received the peer's chunked manifest for img.bin
# and completed the assembly, so a terminal `transfer` done==total appears for
# it — retiring the pinned row whether or not the losing content was applied.
wait_for 60 "terminal transfer done==total for img.bin on A's feed" \
  ev_has "$EVLOG" '.event=="transfer" and .path=="img.bin" and .done==.total and .total>0'

# Both sides converge to the single deterministic winner; nothing hangs.
wait_for 60 "trees converge after the chunked conflict" \
  converged_and_settled "$A" "$B"
wait_for 15 "staging clean on A after conflict" staging_clean "$A"
wait_for 15 "staging clean on B after conflict" staging_clean "$B"
log "part 2 ok: chunked conflict converged; terminal transfer emitted for the received manifest; staging clean"

# ---- final convergence + integrity ------------------------------------------
assert_converged "$A" "$B"
pass
