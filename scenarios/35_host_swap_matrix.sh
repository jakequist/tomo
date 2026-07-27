#!/usr/bin/env bash
# Scenario 35 — Host-swap matrix (peer switching, in depth)
# Spec: docs/SPEC.md "Peer switching" (2026-07-27) + §5.3 (multi-value
# registers; genesis adoption: Present>Tombstone, then larger mtime; the
# clone-mtime caveat); CLAUDE.md invariants #5 and #7.
#
# This is the EXHAUSTIVE regression net for one driver machine M (the "laptop")
# swapping between two hosts H1 and H2 over self-SSH. Scenario 34 pins the basic
# round-trip; THIS scenario pins the direction-correctness of every host-swap
# permutation as HARD assertions.
#
# NORTH STAR (a real user incident): Jake synced his laptop to a NEW host that
# held new files he wanted pulled locally; instead his laptop's copies won.
# Phase 1(a) reproduces the exact incident shape (new host files must never be
# lost to the laptop) and Phase 1(b) pins the genesis mtime tiebreak in BOTH
# directions. If any permutation fails on current code, that is potentially his
# live bug — the assertions are HARD by design; do not soften them.
#
# LINK MODE: peer switching is a property of the recorded [remote], which only
# SSH-mode sync records — `--local-peer` never writes [remote] and cannot
# exercise the switch notice. So this scenario is SSH-only by nature; if
# self-SSH is genuinely unavailable, ensure_self_ssh skips (77), which is the
# harness's sanctioned fallback here (there is no meaningful local-mode variant
# of a host swap).
#
# ---------------------------------------------------------------------------
# PHASE / CELL LAYOUT
# ---------------------------------------------------------------------------
# Phase 1 — genesis swap (H2 fresh-but-populated; the incident shape).
#   M syncs H1, converges (and deletes a file → M holds a tombstone), stops.
#   H2 is pre-populated OUT-OF-BAND. M switches to H2 (genesis M↔H2). Assert:
#     (a) ALL H2-only new paths arrive on M regardless of mtime (no competition).
#     (b) shared paths adopt the newer-mtime copy, identical on both sides,
#         losers preserved+recoverable in BOTH histories.
#     (c) present-beats-tombstone at genesis: the file survives on both sides.
#     + convergence + explicit zero-silent-loss sweep.
#
# Phase 2 — disconnected-mutation matrix on re-switch (SHARED history M↔H1).
#   M switches back to H1; while BOTH are stopped, apply the mutation
#   cross-product, reconnect, assert. Cells (path fate on M × on H1), SPEC rule:
#     P1 mod ×none  → M's edit propagates to H1        (vclock: M dominates)
#     P2 none×mod   → H1's edit propagates to M        (INCIDENT class; H1 dom.)
#     P3 mod ×mod   → CONFLICT, same winner both sides, both losers preserved
#     P4 del ×none  → M's delete propagates to H1      (one-sided delete)
#     P5 none×del   → H1's delete propagates to M      (INCIDENT class)
#     P6 del ×del   → converges deleted, NO conflict
#     P7 del ×mod   → Present beats Tombstone: H1's edit survives both; CONFLICT
#     P8 mod ×del   → Present beats Tombstone: M's edit survives both;  CONFLICT
#     N1 create×none  → M's new file propagates to H1
#     N2 none×create  → H1's new file propagates to M  (INCIDENT class)
#     N3 create×create→ ADOPTION (disjoint support on a NEW path → mtime rule,
#                       not hash): same winner both sides, both losers preserved
#   Exactly FOUR cells conflict (P3,P7,P8,N3); the other seven MUST NOT
#   over-conflict. Conflict-count delta asserted == 4.
#
# Phase 3 — triangle. M (sharing history with both H1 and H2) carries H2's edits
#   to H1 transitively and receives H1's offline edits; H2 is left stale but
#   internally consistent (db check only).
#
# CARRIED-HEAD RE-SHIP (fixed 2026-07-27; this scenario is its regression net):
# a multi-value register (any conflicted or genesis-adopted path, ≥2 heads) now
# fully re-ships across a host swap to a peer that lacks it or holds only one of
# its heads — the winner's bytes from disk, each preserved non-winner (loser)
# head's bytes from HISTORY (the content-addressed store). So the H2-copies M
# adopts at genesis (Phase 1) ARE carried to H1 on the return swap: H1 keeps the
# preserved loser bytes and the index roots converge, matching the byte-identical
# disks. This upholds SPEC §8 (M5 reconnect head re-ship) and invariant #5 (loser
# always preserved). The audit is HARD by default (TOMO_SWAP_STRICT defaults to 1;
# set 0 to downgrade to a warning while debugging). Direction-correctness — the
# incident's north star — is asserted HARD and holds everywhere.
#
# 3× standalone stability required; runtime kept CI-sane (tiny file counts).

source "$(dirname "$0")/lib/harness.sh"
scenario_init
require_cli
ensure_jq
ensure_self_ssh

USER_AT="$(whoami)@localhost"

M="$(make_machine m)"    # the "laptop" (driver)
H1="$(make_machine h1)"  # host 1
H2="$(make_machine h2)"  # host 2

# Deterministic mtimes, all safely in the past (well before the 2026 clock, so
# the scan's recent-write guard is inactive and >1y old). Ordered so genesis
# adoption is fully determined: MT_OLD < MT_MID < MT_NEW < MT_NEWER.
MT_OLD=1577836800    # 2020-01-01
MT_MID=1640995200    # 2022-01-01
MT_NEW=1704067200    # 2024-01-01
MT_NEWER=1735689600  # 2025-01-01
stamp() { touch -d "@$2" "$1"; } # GNU touch: @N = seconds since epoch

# The path recorded in M's [remote] (host is identical for both hosts over
# self-SSH — only the path distinguishes them, so we assert on the path).
recorded_remote_path() {
  grep -A3 '^\[remote\]' "$M/.tomo/config.toml" 2>/dev/null \
    | sed -n 's/^path = "\(.*\)"$/\1/p' | head -1
}

# wait_for-friendly: no live `serve --stdio` has DIR as its cwd (peer's serve
# fully exited + released its lock). Matches scenario 34's helper exactly.
peer_serve_gone() { # DIR
  local pid want
  want="$(readlink -f "$1")"
  for pid in $(pgrep -f 'serve --stdio' 2>/dev/null); do
    [[ "$(readlink -f "/proc/$pid/cwd" 2>/dev/null)" == "$want" ]] && return 1
  done
  return 0
}

stop_session() { # PID HOST_DIR
  local pid="$1" host="$2"
  kill "$pid" 2>/dev/null || true
  wait "$pid" 2>/dev/null || true # M's process gone → its session flock released
  wait_for 15 "serve at $host exits after stop" peer_serve_gone "$host"
}

# Start an M-driven sync session to HOST_DIR over self-SSH; echo the pid.
start_m_session() { # HOST_DIR LOGFILE
  local host="$1" logf="$2"
  ( cd "$M" && exec "$TOMO_BIN" sync "$USER_AT:$host" ) >"$logf" 2>&1 &
  local pid=$!
  register_pid "$pid"
  printf '%s\n' "$pid"
}

# Bytes of PATH exist SOMEWHERE on DIR: as the on-disk winner, or as any
# recoverable version in DIR's history. The zero-silent-loss oracle.
bytes_present_on() { # DIR PATH EXPECTED
  local dir="$1" path="$2" want="$3" id got
  if [[ -f "$dir/$path" && "$(cat "$dir/$path")" == "$want" ]]; then return 0; fi
  for id in $( ( cd "$dir" && "$TOMO_BIN" log "$path" --json 2>/dev/null ) \
                 | jq -r '.[].id' 2>/dev/null ); do
    got="$( ( cd "$dir" && "$TOMO_BIN" restore "$path" --version "$id" --stdout 2>/dev/null ) || true )"
    [[ "$got" == "$want" ]] && return 0
  done
  return 1
}

# M's current unresolved-conflict count (integer).
m_conflicts() { ( cd "$M" && "$TOMO_BIN" status --json 2>/dev/null ) | jq -r '.conflicts_unresolved'; }

# ---------------------------------------------------------------------------
# Loud finding channel for the CARRIED-ADOPTION CONVERGENCE BUG surfaced by this
# scenario (see the report + repro_carried_loser.sh). Current engine: a
# multi-value register (a path with ≥2 concurrent heads — any conflicted or
# genesis-adopted path) does NOT fully propagate to a peer that has never seen it
# or that already holds only one of its heads. Single-head paths transit fine.
# When M adopts H2's copies at genesis (Phase 1) and swaps back to H1, those
# adoption registers therefore fail to fully re-ship: the H2-authored loser
# sibling is dropped, so H1 loses those bytes and the index roots diverge — even
# though every file is byte-identical on disk. This VIOLATES SPEC §8 (M5
# reconnect: "re-ships every head … the peer does not already cover") and
# invariant #5 (the loser is always preserved in history).
#
# FIXED 2026-07-27: the engine+session now re-ship every head across a swap — the
# winner's bytes from disk, each preserved non-winner (loser) head's bytes from
# HISTORY (the content-addressed store) — so a multi-value register fully
# propagates to a peer that lacked it or held only one of its heads. The audit is
# therefore HARD by default: TOMO_SWAP_STRICT defaults to 1, so any residual
# finding fails the scenario. Set TOMO_SWAP_STRICT=0 only to temporarily downgrade
# a finding to a loud warning while debugging.
: "${TOMO_SWAP_STRICT:=1}"
SWAP_FINDINGS=0
finding() { # MSG
  SWAP_FINDINGS=$((SWAP_FINDINGS + 1))
  if [[ "${TOMO_SWAP_STRICT}" != "0" ]]; then fail "swap convergence audit (carried head not re-shipped): $*"; fi
  log "  ⚠ FINDING (TOMO_SWAP_STRICT=0 — downgraded to warning): $*"
}

# HARD user-visible convergence: identical file SETS + byte-identical CONTENTS on
# both sides, clean staging, db integrity, no .tomo leak. This is everything
# assert_converged checks EXCEPT index-root equality (which the carried-adoption
# bug breaks; that is audited separately as a loud finding). Files ARE identical
# on disk in every phase — the bug is purely in history/index metadata.
assert_files_identical() { # DIR_A DIR_B LABEL
  local a="$1" b="$2" label="$3" la lb f
  la="$(cd "$a" && find . -name .tomo -prune -o -type f -print | sort)"
  lb="$(cd "$b" && find . -name .tomo -prune -o -type f -print | sort)"
  [[ "$la" == "$lb" ]] \
    || { diff <(printf '%s\n' "$la") <(printf '%s\n' "$lb") | head -20 >&2; fail "$label: file sets differ"; }
  while IFS= read -r f; do
    [[ -z "$f" ]] && continue
    cmp -s "$a/$f" "$b/$f" || fail "$label: content differs after convergence: $f"
  done <<< "$la"
  db_check_ok "$a" || fail "$label: history db check failed on A"
  db_check_ok "$b" || fail "$label: history db check failed on B"
  [[ -z "$(ls -A "$b/.tomo/staging" 2>/dev/null)" ]] || { ls -l "$b/.tomo/staging" >&2; fail "$label: staging not empty"; }
  ! find "$b" -path "$b/.tomo" -prune -o -name '.tomo' -print | grep -q . || fail "$label: .tomo leaked into peer tree"
}

# HARD audit of the two internal convergence promises a swap must keep (fixed
# 2026-07-27): (1) equal index roots; (2) the H2-authored loser of a path M won
# at genesis is still preserved in the target host's history. The carried head
# re-ship can trail the per-cell reconcile, so give it bounded time to complete
# before the check (a slow re-ship must not read as a finding), then settle.
swap_convergence_audit() { # DIR_M DIR_H
  local rm rh
  for _ in $(seq 1 30); do converged_and_settled "$1" "$2" && break; sleep 1; done
  settle_status "$1" "$2"
  rm="$(status_root "$1")"; rh="$(status_root "$2")"
  if [[ -n "$rm" && "$rm" == "$rh" ]]; then
    log "  audit: index roots EQUAL across the swap (carried heads fully re-shipped)"
  else
    finding "index roots differ across swap (M=${rm:0:8} H=${rh:0:8}) — carried H2-adoption sibling heads not fully re-shipped"
  fi
  # both_mwins: M won the genesis tiebreak, so H2's copy is the preserved loser.
  # It must survive in H1's history (invariant #5) — re-shipped from history.
  if bytes_present_on "$2" both_mwins.txt "H2-both-mwins"; then
    log "  audit: both_mwins.txt loser (H2's copy) preserved on $(basename "$2")"
  else
    finding "both_mwins.txt: H2's losing bytes are LOST on $(basename "$2") (absent from its history) — invariant #5 violated across swap"
  fi
}

( cd "$M"  && "$TOMO_BIN" init >/dev/null ) || fail "init M"
( cd "$H1" && "$TOMO_BIN" init >/dev/null ) || fail "init H1"

# ===========================================================================
# PHASE 1 — genesis swap (the incident shape).
# ===========================================================================
log "=================== PHASE 1: genesis swap M: H1 → H2 ==================="

# --- M's baseline (authored on M, stamped OLD unless noted). ----------------
# keep.txt: M-only, absent on H2 → one-sided M→H2 create at genesis.
printf 'M keep\n'            > "$M/keep.txt"
# Shared-with-H2 competitors (H2 gives them different bytes + crossed mtimes):
printf 'M-both-h2wins\n'     > "$M/both_h2wins.txt"; stamp "$M/both_h2wins.txt" "$MT_MID"
printf 'M-both-mwins\n'      > "$M/both_mwins.txt";  stamp "$M/both_mwins.txt"  "$MT_NEW"
# deadfile: seeded, converged to H1, then DELETED on M (M holds a tombstone).
printf 'M-deadfile\n'        > "$M/deadfile.txt";    stamp "$M/deadfile.txt"    "$MT_OLD"
# Phase-2 pre-existing matrix paths (converged M↔H1 here; absent on H2).
for n in p_mod_none p_none_mod p_mod_mod p_del_none p_none_del p_del_del p_del_mod p_mod_del; do
  printf 'base-%s\n' "$n" > "$M/$n.txt"
done
# Phase-3 pre-existing path (H1 offline-edits it in Phase 3).
printf 'tri-base\n' > "$M/tri_h1.txt"
for f in keep.txt tri_h1.txt p_mod_none.txt p_none_mod.txt p_mod_mod.txt \
         p_del_none.txt p_none_del.txt p_del_del.txt p_del_mod.txt p_mod_del.txt; do
  stamp "$M/$f" "$MT_OLD"
done

# --- Session S1: M ⟷ H1. Baseline propagates; then M deletes deadfile. ------
log "S1: M syncs H1 (first sync — one-sided, no switch notice, no adoption)"
L_S1="$WORK/m.h1.first.log"
PID_S1="$(start_m_session "$H1" "$L_S1")"
wait_for 25 "S1: M connected"                status_connected "$M"
wait_for 25 "S1: H1 connected"               status_connected "$H1"
wait_for 25 "S1: baseline keep.txt on H1"    test -f "$H1/keep.txt"
wait_for 25 "S1: deadfile on H1"             test -f "$H1/deadfile.txt"
wait_for 25 "S1: M/H1 converge"              converged_and_settled "$M" "$H1"
assert_converged "$M" "$H1"
# A clean first sync must not read as a genesis adoption or a peer switch.
! grep -q 'adopted newer copy' "$L_S1" || { cat "$L_S1" >&2; fail "S1: unexpected adoption note on first sync"; }
! grep -q 'peer changed'       "$L_S1" || { cat "$L_S1" >&2; fail "S1: unexpected switch notice on first sync"; }
[[ "$(recorded_remote_path)" == "$H1" ]] || fail "S1: [remote] is '$(recorded_remote_path)', expected H1"
# Delete deadfile on M → tombstone propagates to H1.
rm "$M/deadfile.txt"
wait_for 25 "S1: deadfile deletion reaches H1" bash -c "[[ ! -e '$H1/deadfile.txt' ]]"
wait_for 25 "S1: M/H1 reconverge post-delete"  converged_and_settled "$M" "$H1"
stop_session "$PID_S1" "$H1"
log "  S1 OK: M↔H1 converged; deadfile tombstoned on both; [remote]=H1"

# --- Populate H2 OUT-OF-BAND (no tomo yet), then init it. -------------------
# (a) new paths M has never seen, with OLD and NEW mtimes:
printf 'H2-new-old\n' > "$H2/h2new_old.txt"; stamp "$H2/h2new_old.txt" "$MT_OLD"
printf 'H2-new-new\n' > "$H2/h2new_new.txt"; stamp "$H2/h2new_new.txt" "$MT_NEWER"
# (b) shared paths with different content; one where H2 is newer, one where M is:
printf 'H2-both-h2wins\n' > "$H2/both_h2wins.txt"; stamp "$H2/both_h2wins.txt" "$MT_NEW"  # > M's MID → H2 wins
printf 'H2-both-mwins\n'  > "$H2/both_mwins.txt";  stamp "$H2/both_mwins.txt"  "$MT_MID"  # < M's NEW → M wins
# (c) a path M tombstoned that H2 has PRESENT:
printf 'H2-deadfile\n'    > "$H2/deadfile.txt";    stamp "$H2/deadfile.txt"    "$MT_OLD"
( cd "$H2" && "$TOMO_BIN" init >/dev/null ) || fail "init H2"

# --- Session S2: M SWITCHES to H2 (genesis M↔H2). --------------------------
log "S2: M switches H1 → H2 (genesis; the incident shape)"
L_S2="$WORK/m.h2.genesis.log"
PID_S2="$(start_m_session "$H2" "$L_S2")"
# Loud switch notice BEFORE connecting.
wait_for 10 "S2: switch notice (was H1 · now H2)" \
  grep -qE "peer changed: was .*${H1}.*now.*${H2}" "$L_S2"
log "  S2 notice: $(grep 'peer changed' "$L_S2" | head -1)"
wait_for 25 "S2: M connected to H2"  status_connected "$M"
wait_for 25 "S2: H2 connected"       status_connected "$H2"
wait_for 40 "S2: M/H2 converge"      converged_and_settled "$M" "$H2"
[[ "$(recorded_remote_path)" == "$H2" ]] || fail "S2: [remote] is '$(recorded_remote_path)', expected H2"

# (a) INCIDENT CORE — every H2-only new path arrives on M regardless of mtime.
wait_for 20 "1a: h2new_old.txt (OLD mtime) reaches M" \
  bash -c "[[ -f '$M/h2new_old.txt' ]] && [[ \"\$(cat '$M/h2new_old.txt')\" == 'H2-new-old' ]]"
wait_for 20 "1a: h2new_new.txt (NEW mtime) reaches M" \
  bash -c "[[ -f '$M/h2new_new.txt' ]] && [[ \"\$(cat '$M/h2new_new.txt')\" == 'H2-new-new' ]]"
log "  1a OK: BOTH new H2 files reached M (old- AND new-mtime) — incident core holds"

# (b) shared paths adopt the newer-mtime copy, IDENTICAL on both sides.
wait_for 20 "1b: both_h2wins agrees" cmp -s "$M/both_h2wins.txt" "$H2/both_h2wins.txt"
wait_for 20 "1b: both_mwins  agrees" cmp -s "$M/both_mwins.txt"  "$H2/both_mwins.txt"
[[ "$(cat "$M/both_h2wins.txt")" == "H2-both-h2wins" ]] || fail "1b: both_h2wins on M is '$(cat "$M/both_h2wins.txt")', expected H2's (newer mtime)"
[[ "$(cat "$H2/both_h2wins.txt")" == "H2-both-h2wins" ]] || fail "1b: both_h2wins on H2 wrong"
[[ "$(cat "$M/both_mwins.txt")" == "M-both-mwins" ]] || fail "1b: both_mwins on M is '$(cat "$M/both_mwins.txt")', expected M's (newer mtime) — Jake's incident if this is H2's copy"
[[ "$(cat "$H2/both_mwins.txt")" == "M-both-mwins" ]] || fail "1b: both_mwins on H2 wrong"
log "  1b OK: newer-mtime copy won on both sides in BOTH directions"

# (c) present-beats-tombstone at genesis (SPEC §5.3: adoption mode is triggered
#     by disjoint replica support; M's tombstone {m,h1} vs H2's present {h2} are
#     disjoint, so the ordering Present>Tombstone applies → the file SURVIVES).
wait_for 20 "1c: deadfile agrees" cmp -s "$M/deadfile.txt" "$H2/deadfile.txt"
[[ -f "$M/deadfile.txt" && "$(cat "$M/deadfile.txt")" == "H2-deadfile" ]] \
  || fail "1c: present-beats-tombstone VIOLATED — deadfile absent/wrong on M ('$(cat "$M/deadfile.txt" 2>/dev/null)')"
[[ -f "$H2/deadfile.txt" && "$(cat "$H2/deadfile.txt")" == "H2-deadfile" ]] \
  || fail "1c: deadfile wrong on H2"
log "  1c OK: present beat tombstone at genesis — deadfile survives on both"

wait_for 20 "1: M/H2 converged+settled" converged_and_settled "$M" "$H2"
assert_converged "$M" "$H2"

# (b) losers preserved + recoverable in BOTH histories.
settle_status "$M" "$H2"
list_m="$( cd "$M" && "$TOMO_BIN" conflicts list --json )"
has_conflict() { jq -e --arg p "$1" 'any(.[]; .path == $p)' <<<"$list_m" >/dev/null; }
for f in both_h2wins.txt both_mwins.txt deadfile.txt; do
  has_conflict "$f" || fail "1: expected an adoption conflict for $f on M"
done
# both_h2wins loser = M's copy; both_mwins loser = H2's copy — each restorable on M.
row_h2w="$( jq -c '[.[] | select(.path=="both_h2wins.txt")][0]' <<<"$list_m" )"
loser_h2w="$( jq -r '.loser.id' <<<"$row_h2w" )"
[[ "$( ( cd "$M" && "$TOMO_BIN" restore both_h2wins.txt --version "$loser_h2w" --stdout ) )" == "M-both-h2wins" ]] \
  || fail "1: both_h2wins loser (M's copy) not recoverable on M"
row_mw="$( jq -c '[.[] | select(.path=="both_mwins.txt")][0]' <<<"$list_m" )"
loser_mw="$( jq -r '.loser.id' <<<"$row_mw" )"
[[ "$( ( cd "$M" && "$TOMO_BIN" restore both_mwins.txt --version "$loser_mw" --stdout ) )" == "H2-both-mwins" ]] \
  || fail "1: both_mwins loser (H2's copy) not recoverable on M"
log "  1b losers recoverable via restore --stdout on M"

# Zero-silent-loss sweep: EVERY pre-swap H2 file's bytes exist in SOME form on M.
for pair in "h2new_old.txt:H2-new-old" "h2new_new.txt:H2-new-new" \
            "both_h2wins.txt:H2-both-h2wins" "both_mwins.txt:H2-both-mwins" \
            "deadfile.txt:H2-deadfile"; do
  f="${pair%%:*}"; want="${pair#*:}"
  bytes_present_on "$M" "$f" "$want" \
    || fail "SILENT LOSS: H2's pre-swap bytes for $f ('$want') exist nowhere on M"
done
log "  zero-silent-loss sweep OK: all 5 pre-swap H2 files' bytes present on M"
stop_session "$PID_S2" "$H2"
log "=== PHASE 1 PASSED ==="

# ===========================================================================
# PHASE 2 — disconnected-mutation matrix on re-switch (SHARED history M↔H1).
# ===========================================================================
log "=================== PHASE 2: matrix re-switch M: H2 → H1 ==============="
# Seed the two NEW-path cells' pre-state: nothing (they are created below).
C_BEFORE="$(m_conflicts)"
log "  conflicts before Phase 2 mutation: $C_BEFORE"

# --- Apply the mutation cross-product while BOTH are stopped (out of band). --
# Pre-existing paths (converged M↔H1 in Phase 1):
#  P1 mod ×none
printf 'M-edit-p1\n' > "$M/p_mod_none.txt"
#  P2 none×mod   (H1-only edit — must land on M)
printf 'H1-edit-p2\n' > "$H1/p_none_mod.txt"
#  P3 mod ×mod   (concurrent → conflict)
printf 'M-edit-p3\n'  > "$M/p_mod_mod.txt"
printf 'H1-edit-p3\n' > "$H1/p_mod_mod.txt"
#  P4 del ×none
rm "$M/p_del_none.txt"
#  P5 none×del   (H1-only delete — must land on M)
rm "$H1/p_none_del.txt"
#  P6 del ×del
rm "$M/p_del_del.txt"; rm "$H1/p_del_del.txt"
#  P7 del ×mod   (Present beats Tombstone → H1's edit survives)
rm "$M/p_del_mod.txt"; printf 'H1-edit-p7\n' > "$H1/p_del_mod.txt"
#  P8 mod ×del   (Present beats Tombstone → M's edit survives)
printf 'M-edit-p8\n' > "$M/p_mod_del.txt"; rm "$H1/p_mod_del.txt"
# New paths:
#  N1 create×none
printf 'M-new-n1\n' > "$M/n_create_none.txt"
#  N2 none×create  (H1-only new file — must land on M)
printf 'H1-new-n2\n' > "$H1/n_none_create.txt"
#  N3 create×create (both create same path, different bytes). Independent
#  creates of a brand-NEW path have pairwise-disjoint replica support, which is
#  the exact signature of ADOPTION mode (SPEC §5.3) — so this cell is resolved by
#  the mtime tiebreak, not the hash rule. Crossed mtimes make the winner (H1's,
#  newer) deterministic across runs.
printf 'M-new-n3\n'  > "$M/n_create_create.txt";  stamp "$M/n_create_create.txt"  "$MT_MID"
printf 'H1-new-n3\n' > "$H1/n_create_create.txt"; stamp "$H1/n_create_create.txt" "$MT_NEW"

# --- Session S3: M switches back to H1; reconcile the whole matrix. ---------
log "S3: M switches H2 → H1 (shared history — vector clocks decide)"
L_S3="$WORK/m.h1.matrix.log"
PID_S3="$(start_m_session "$H1" "$L_S3")"
wait_for 10 "S3: switch notice (was H2 · now H1)" \
  grep -qE "peer changed: was .*${H2}.*now.*${H1}" "$L_S3"
wait_for 25 "S3: M connected to H1"  status_connected "$M"
wait_for 25 "S3: H1 connected"       status_connected "$H1"
# The carried-adoption re-ship is FIXED (2026-07-27): the swap now re-ships every
# head, so the index roots DO converge across it. Each cell's own wait_for still
# drives its part of the reconcile; the audit below settles the full status and
# asserts root equality + carried-loser durability HARD.
[[ "$(recorded_remote_path)" == "$H1" ]] || fail "S3: [remote] is '$(recorded_remote_path)', expected H1"

# --- Assert every cell's DIRECTION-correct outcome. ------------------------
# One-sided propagations:
wait_for 20 "P1 mod×none: M's edit → H1"  assert_file_content "$H1/p_mod_none.txt" "M-edit-p1"
wait_for 20 "P2 none×mod: H1's edit → M"  assert_file_content "$M/p_none_mod.txt"  "H1-edit-p2"
wait_for 20 "P4 del×none: M's delete → H1" bash -c "[[ ! -e '$H1/p_del_none.txt' ]]"
wait_for 20 "P5 none×del: H1's delete → M" bash -c "[[ ! -e '$M/p_none_del.txt' ]]"
wait_for 20 "P6 del×del: gone on M"        bash -c "[[ ! -e '$M/p_del_del.txt' ]]"
wait_for 20 "P6 del×del: gone on H1"       bash -c "[[ ! -e '$H1/p_del_del.txt' ]]"
wait_for 20 "N1 create×none: M's new → H1" assert_file_content "$H1/n_create_none.txt" "M-new-n1"
wait_for 20 "N2 none×create: H1's new → M" assert_file_content "$M/n_none_create.txt"  "H1-new-n2"
log "  one-sided cells (P1,P2,P4,P5,P6,N1,N2) propagate in the correct direction"

# Present-beats-Tombstone (SPEC §5.3 delete-vs-edit; the EDIT survives both):
for side in "$M" "$H1"; do
  wait_for 20 "P7 del×mod: H1's edit survives on $(basename "$side")" \
    bash -c "[[ -f '$side/p_del_mod.txt' ]] && [[ \"\$(cat '$side/p_del_mod.txt')\" == 'H1-edit-p7' ]]"
  wait_for 20 "P8 mod×del: M's edit survives on $(basename "$side")" \
    bash -c "[[ -f '$side/p_mod_del.txt' ]] && [[ \"\$(cat '$side/p_mod_del.txt')\" == 'M-edit-p8' ]]"
done
log "  P7/P8 (delete-vs-edit): the EDIT survived a concurrent delete on both sides"

# Concurrent cells (P3, N3): same winner both sides, both writes are the winner
# candidates (nothing invented), losers preserved in BOTH histories.
for pair in "p_mod_mod.txt:M-edit-p3:H1-edit-p3" "n_create_create.txt:M-new-n3:H1-new-n3"; do
  f="${pair%%:*}"; rest="${pair#*:}"; wa="${rest%%:*}"; wb="${rest#*:}"
  wait_for 20 "$f agrees on both sides" cmp -s "$M/$f" "$H1/$f"
  w="$(cat "$M/$f")"
  [[ "$w" == "$wa" || "$w" == "$wb" ]] || fail "$f winner '$w' is neither concurrent write"
  # Both writes recoverable on BOTH sides (winner on disk + loser in history).
  for side in "$M" "$H1"; do
    bytes_present_on "$side" "$f" "$wa" || fail "$f: M's write missing on $(basename "$side")"
    bytes_present_on "$side" "$f" "$wb" || fail "$f: H1's write missing on $(basename "$side")"
  done
done
log "  P3/N3 (concurrent): identical winner both sides, both losers preserved+recoverable"

# The four Phase-2 conflict registers are built by BOTH replicas during this same
# reconcile, so — unlike the H2-carried adoptions — they fully converge: equal
# per-path version counts on both sides (a hard check the carried-adoption bug
# does NOT trip, proving the matrix itself is sound).
for f in p_mod_mod.txt p_del_mod.txt p_mod_del.txt n_create_create.txt; do
  mv="$(hist_count "$M" "$f")"; hv="$(hist_count "$H1" "$f")"
  [[ "$mv" == "$hv" && "$mv" -ge 2 ]] \
    || fail "$f version counts differ across the matrix reconcile (M=$mv H1=$hv) — matrix register did not converge"
done
log "  matrix conflict registers converge fully (equal per-path version counts both sides)"

# Conflict COUNT is EXACT: precisely the four concurrent cells conflicted; the
# seven one-sided cells must NOT manufacture phantom conflicts.
wait_for 25 "M's conflict count settles at +4" \
  bash -c "[[ \"\$( ( cd '$M' && '$TOMO_BIN' status --json ) | jq -r .conflicts_unresolved )\" == \"$((C_BEFORE + 4))\" ]]"
C_AFTER="$(m_conflicts)"
[[ "$C_AFTER" == "$((C_BEFORE + 4))" ]] \
  || fail "conflict count is $C_AFTER, expected $((C_BEFORE + 4)) (exactly P3,P7,P8,N3) — phantom/over-conflict"
# And the four conflicting paths are exactly the expected ones.
list_after="$( cd "$M" && "$TOMO_BIN" conflicts list --json )"
conf_on() { jq -e --arg p "$1" 'any(.[]; .path == $p)' <<<"$list_after" >/dev/null; }
for f in p_mod_mod.txt p_del_mod.txt p_mod_del.txt n_create_create.txt; do
  conf_on "$f" || fail "expected a conflict for $f"
done
for f in p_mod_none.txt p_none_mod.txt p_del_none.txt p_none_del.txt p_del_del.txt \
         n_create_none.txt n_none_create.txt; do
  conf_on "$f" && fail "one-sided cell $f must NOT be a conflict" || true
done
log "  conflict count == +4 (exactly P3,P7,P8,N3); zero phantom conflicts"

# Hygiene: on a shared-history reconnect, the ONLY path that may legitimately
# adopt is the create×create cell (independent creates of a new path → disjoint
# support → adoption mode). Every UNTOUCHED path and every one-sided cell must be
# ordered by the vector clocks alone — no adoption note may name them (that would
# mean mtime leaked past genesis, invariant #7).
adopted_paths="$(grep 'adopted newer copy' "$L_S3" 2>/dev/null \
  | sed -n 's/.*adopted newer copy: \([^ ·]*\).*/\1/p' | sort -u)"
[[ -z "$adopted_paths" || "$adopted_paths" == "n_create_create.txt" ]] \
  || { cat "$L_S3" >&2; fail "Phase 2: unexpected adoption note(s) on shared-history reconnect: $adopted_paths (only create×create may adopt)"; }
log "  hygiene: no adoption notes except the legitimate create×create cell"
# HARD: every file byte-identical on both hosts (+ db/staging/leak). Then the
# loud audit of index-root equality + carried-loser durability (the known bug).
assert_files_identical "$M" "$H1" "Phase 2"
swap_convergence_audit "$M" "$H1"
stop_session "$PID_S3" "$H1"
log "=== PHASE 2 PASSED (files identical on both hosts; convergence audit above) ==="

# ===========================================================================
# PHASE 3 — triangle. Transitive propagation H2 → M → H1 and H1 → M.
# ===========================================================================
log "=================== PHASE 3: triangle M↔H2 then M↔H1 =================="
# H1 offline edit (H1 stopped) — must reach M after the round-trip.
printf 'H1-offline-tri\n' > "$H1/tri_h1.txt"
# H2 offline create (H2 stopped) — must reach H1 transitively via M.
printf 'H2-tri\n' > "$H2/tri_h2.txt"

# --- Session S4: M switches to H2; M picks up H2's offline file and authors one.
log "S4: M switches H1 → H2 (shared history via Phase 1)"
L_S4="$WORK/m.h2.tri.log"
PID_S4="$(start_m_session "$H2" "$L_S4")"
wait_for 10 "S4: switch notice (was H1 · now H2)" \
  grep -qE "peer changed: was .*${H1}.*now.*${H2}" "$L_S4"
wait_for 25 "S4: M connected to H2" status_connected "$M"
wait_for 25 "S4: H2 connected"      status_connected "$H2"
# M authors tri_m while connected to H2 — must reach H1 transitively too.
printf 'M-tri\n' > "$M/tri_m.txt"
# The freshly-involved paths are single-head, so they transit correctly (that is
# the control: single-head propagation is sound). We do NOT assert full M↔H2
# convergence — M carries Phase-2's multi-head registers here, which the
# carried-adoption bug leaves stale on H2; H2 is a soon-to-be-stale third party.
wait_for 25 "S4: H2's tri_h2 reaches M"  assert_file_content "$M/tri_h2.txt" "H2-tri"
wait_for 25 "S4: M's tri_m reaches H2"   assert_file_content "$H2/tri_m.txt" "M-tri"
! grep -q 'adopted newer copy' "$L_S4" \
  || { cat "$L_S4" >&2; fail "Phase 3 S4: adoption note on a shared-history reconnect"; }
stop_session "$PID_S4" "$H2"
log "  S4 OK: M carries tri_h2 (from H2) and authored tri_m"

# --- Session S5: M switches back to H1; reconcile the triangle. -------------
log "S5: M switches H2 → H1 (shared history)"
L_S5="$WORK/m.h1.tri.log"
PID_S5="$(start_m_session "$H1" "$L_S5")"
wait_for 10 "S5: switch notice (was H2 · now H1)" \
  grep -qE "peer changed: was .*${H2}.*now.*${H1}" "$L_S5"
wait_for 25 "S5: M connected to H1" status_connected "$M"
wait_for 25 "S5: H1 connected"      status_connected "$H1"
# H1's offline edit lands on M (H1 → M).
wait_for 30 "S5: H1's offline tri_h1 reaches M" assert_file_content "$M/tri_h1.txt" "H1-offline-tri"
# Transitive propagation: what M carried from H2 lands on H1 (H2 → M → H1).
wait_for 30 "S5: tri_h2 (from H2) reaches H1" assert_file_content "$H1/tri_h2.txt" "H2-tri"
wait_for 30 "S5: tri_m reaches H1"            assert_file_content "$H1/tri_m.txt"  "M-tri"
! grep -q 'adopted newer copy' "$L_S5" \
  || { cat "$L_S5" >&2; fail "Phase 3 S5: adoption note on a shared-history reconnect"; }
[[ "$(recorded_remote_path)" == "$H1" ]] || fail "S5: [remote] is '$(recorded_remote_path)', expected H1"
# HARD: files byte-identical on both hosts; then the loud carried-adoption audit.
assert_files_identical "$M" "$H1" "Phase 3"
swap_convergence_audit "$M" "$H1"
stop_session "$PID_S5" "$H1"
log "  S5 OK: H1's offline edit reached M; H2's edits reached H1 transitively (single-head transit sound)"

# H2 is a disconnected third party: only assert it is internally consistent.
db_check_ok "$H2" || fail "Phase 3: H2's history db check failed (stale but must be consistent)"
log "  H2 left stale-but-internally-consistent (db check green)"
log "=== PHASE 3 PASSED ==="

log "host-swap matrix held across all three phases (direction-correctness HARD; carried-head re-ship HARD)"
if (( SWAP_FINDINGS > 0 )); then
  # Only reachable with TOMO_SWAP_STRICT=0 (findings are hard failures by default).
  log "⚠⚠ $SWAP_FINDINGS carried-head convergence finding(s) surfaced but were DOWNGRADED by TOMO_SWAP_STRICT=0 — the swap did not fully re-ship every head; investigate before relying on this run."
fi
pass
