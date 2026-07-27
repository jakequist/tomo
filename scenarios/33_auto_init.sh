#!/usr/bin/env bash
# Scenario 33 — Auto-initialize on explicit intent (v0.2.4)
#
# `tomo init` is no longer a mandatory first step. This scenario asserts the
# three faces of that change through the real CLI only:
#
#   1. `tomo sync --local-peer <peer>` in a FRESH (uninitialized) directory
#      auto-initializes it (.tomo/ at 0o700, config present) and syncs a file —
#      no prior `tomo init`.
#   2. A bare `tomo sync` (no target, no --local-peer) in a fresh directory
#      keeps a clear error ("not a Tomo project and no peer given …") and
#      creates NO state.
#   3. `tomo connect <host:/path>` in a fresh directory auto-initializes it
#      before validating (SSH sub-check; skipped in place if self-SSH is not
#      reachable, so parts 1–2 still gate).
#
# The $HOME / filesystem-root refusal is unit-tested in the product
# (crates/tomo/src/init.rs::decide_auto_init) — never mutate $HOME here.

source "$(dirname "$0")/lib/harness.sh"
scenario_init
require_cli
ensure_jq

# 0o700 predicate, portable across GNU and BSD stat.
tomo_dir_is_private() { # DIR
  local m
  m="$(stat -c '%a' "$1/.tomo" 2>/dev/null || stat -f '%Lp' "$1/.tomo" 2>/dev/null)"
  [[ "$m" == "700" ]]
}
is_dir() { [[ -d "$1" ]]; }

# ---------------------------------------------------------------------------
# Part 1 — `tomo sync --local-peer` auto-inits a fresh directory and syncs.
# ---------------------------------------------------------------------------
A="$(make_machine a)"       # initiator — deliberately NOT initialized
B="$(make_machine b)"       # local peer — served side

echo "hello from a" > "$A/file.txt"
[[ ! -d "$A/.tomo" ]] || fail "A must start uninitialized (no prior tomo init)"

# Explicit intent (--local-peer) → auto-init A in place, then sync.
start_sync "$A" --local-peer "$B" >/dev/null

wait_for 15 "sync auto-inits A (.tomo/ appears)" is_dir "$A/.tomo"
wait_for 15 "A reports connected" status_connected "$A"

tomo_dir_is_private "$A" || fail "auto-init did not create a private (0o700) .tomo/ on A"
[[ -f "$A/.tomo/config.toml" ]] || fail "auto-init did not write config.toml on A"
[[ -f "$A/.tomo/replica" ]]     || fail "auto-init did not mint a replica id on A"

wait_for 10 "file syncs A→B after auto-init" \
  assert_file_content "$B/file.txt" "hello from a"

log "part 1 OK — sync --local-peer auto-initialized a fresh dir and synced"

# ---------------------------------------------------------------------------
# Part 2 — bare `tomo sync` in a fresh directory errors and creates no state.
# ---------------------------------------------------------------------------
C="$(make_machine c)"       # fresh, no init, no peer
set +e
bare_out="$( cd "$C" && "$TOMO_BIN" sync 2>&1 )"
bare_rc=$?
set -e

(( bare_rc != 0 )) || fail "bare `tomo sync` in a fresh dir should exit non-zero (got 0)"
grep -q "not a Tomo project and no peer given" <<<"$bare_out" \
  || fail "bare sync error message changed — got: $bare_out"
[[ ! -d "$C/.tomo" ]] || fail "bare `tomo sync` must not create .tomo/ (footgun-free)"

log "part 2 OK — bare sync errors cleanly and writes nothing"

# ---------------------------------------------------------------------------
# Part 3 — `tomo connect` auto-inits (SSH). Skipped in place without self-SSH.
# ---------------------------------------------------------------------------
if ssh -o BatchMode=yes -o ConnectTimeout=3 localhost true 2>/dev/null; then
  ensure_self_ssh
  D="$(make_machine d)"     # fresh initiator
  E="$(make_machine e)"     # fresh remote project (served side auto-inits too)
  [[ ! -d "$D/.tomo" ]] || fail "D must start uninitialized"

  ( cd "$D" && "$TOMO_BIN" connect "$(whoami)@localhost:$E" ) \
    || fail "tomo connect failed against self-SSH localhost peer"

  [[ -d "$D/.tomo" ]]                       || fail "connect did not auto-init D"
  tomo_dir_is_private "$D"                  || fail "connect auto-init left .tomo/ non-private on D"
  grep -q '\[remote\]' "$D/.tomo/config.toml" || fail "connect did not record the [remote]"
  log "part 3 OK — connect auto-initialized a fresh dir and recorded the peer"
else
  log "part 3 SKIPPED IN PLACE — self-SSH not reachable (connect auto-init is SSH-only)"
fi

pass
