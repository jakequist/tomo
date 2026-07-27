#!/usr/bin/env bash
# Scenario 34 — `tomo ignore` adds a load-bearing ignore rule (v0.2.5)
# Spec: docs/TESTING.md row 34; docs/SPEC.md §7 (path classes), §9 (CLI).
#
# `tomo ignore <pattern>` appends an `ignored` rule to `.tomo/config.toml`,
# comment-preservingly, and a bare directory name expands to the two rules the
# built-in defaults use (`<name>` + `<name>/**`) so BOTH the directory and its
# contents are ignored per-path. This scenario proves, through the real CLI only:
#
#   1. `tomo ignore scratch` on A appends the rule (and its /** pair), keeps the
#      user's existing config comment byte-for-byte, and — because config loads
#      at session STARTUP — tells the user to restart the running session.
#   2. After restarting A's session, a file created under scratch/ NEVER crosses
#      to B (bounded quiet wait), while an ordinary file still syncs — the rule
#      is load-bearing exactly like a hand-written one (cf. scenario 12).
#   3. `tomo ignore` (no arg) lists the effective ignore rules: the new user rule
#      plus at least one built-in `(default)` line. `--json` is a well-formed array.
#   4. An invalid glob is rejected and writes NOTHING (config bytes unchanged).
#
# Config reload requires restarting the affected side's session; ssh link mode
# re-bootstraps a remote peer on restart, so (like scenario 12) this runs in the
# local link only.

source "$(dirname "$0")/lib/harness.sh"
scenario_init
require_cli
[[ "${TOMO_LINK_MODE:-local}" == "ssh" ]] && skip "34 restarts A's local-peer session to reload config; ssh link mode not supported"
ensure_jq

A="$(make_machine a)"
B="$(make_machine b)"

if [[ -n "${TOMO_SCENARIO_LAG:-}" ]]; then
  netem_delay "$TOMO_SCENARIO_LAG" || skip "netem unavailable for lag variant"
fi

# --- 1. init both; seat a user comment in A's config to prove it survives ------
( cd "$A" && "$TOMO_BIN" init >/dev/null 2>&1 ) || fail "init A"
( cd "$B" && "$TOMO_BIN" init >/dev/null 2>&1 ) || fail "init B"

COMMENT_MARKER="# scenario-34 user comment — must survive tomo ignore"
printf '\n%s\n' "$COMMENT_MARKER" >> "$A/.tomo/config.toml"

# `tomo ignore` on an UNINITIALIZED dir is refused (no auto-init): an ignore rule
# without a project is meaningless.
C_UNINIT="$(make_machine c)"
set +e
uninit_out="$( cd "$C_UNINIT" && "$TOMO_BIN" ignore foo 2>&1 )"; uninit_rc=$?
set -e
(( uninit_rc != 0 )) || fail "tomo ignore in an uninitialized dir should exit non-zero"
grep -q "not a Tomo project" <<<"$uninit_out" || fail "uninit ignore message changed: $uninit_out"
[[ ! -d "$C_UNINIT/.tomo" ]] || fail "tomo ignore must not create .tomo/ (no auto-init)"
log "uninit: tomo ignore refused, wrote nothing"

# --- 2. bring the local link up; sanity that an ordinary file syncs ------------
WATCH="$(start_sync "$A" --local-peer "$B")"
wait_for 15 "A connected" status_connected "$A"
wait_for 15 "B connected" status_connected "$B"

echo "ordinary" > "$A/normal.txt"
wait_for 10 "ordinary file syncs A→B" assert_file_content "$B/normal.txt" "ordinary"
wait_for 15 "converged and settled" converged_and_settled "$A" "$B"

# --- 3. `tomo ignore scratch` while a session runs -----------------------------
# Bare name → two rules; the running session cannot have reloaded config, so the
# command must tell the user to restart.
ig_out="$( cd "$A" && "$TOMO_BIN" ignore scratch )" || fail "tomo ignore scratch failed"
grep -q 'scratch/\*\*' <<<"$ig_out" || fail "add output did not mention the scratch/** pair: $ig_out"
grep -q 'restart' <<<"$ig_out"      || fail "add output did not note a running-session restart: $ig_out"
log "add output: $ig_out"

# The two rules landed, class ignored, and BOTH the seeded comment and the
# provenance comment are present (comment-preserving append).
grep -q '^pattern = "scratch"$'    "$A/.tomo/config.toml" || fail "scratch rule not appended"
grep -q '^pattern = "scratch/\*\*"$' "$A/.tomo/config.toml" || fail "scratch/** pair not appended"
grep -Fq "$COMMENT_MARKER"         "$A/.tomo/config.toml" || fail "user comment did not survive tomo ignore"
grep -q 'added by `tomo ignore`'   "$A/.tomo/config.toml" || fail "provenance comment missing"
# The config still parses (the CLI would have restored it otherwise; assert directly).
( cd "$A" && "$TOMO_BIN" status >/dev/null 2>&1 ) || fail "config unparseable after tomo ignore"
log "add: two rules appended, comments preserved, config still valid"

# --- 4. restart A's session so the new ignore rule takes effect ----------------
kill "$WATCH" 2>/dev/null || true
wait_for 15 "A's session exits before restart" bash -c "! kill -0 $WATCH 2>/dev/null"
WATCH="$(start_sync "$A" --local-peer "$B")"
wait_for 15 "A reconnected after restart" status_connected "$A"
wait_for 15 "B reconnected after restart" status_connected "$B"

# --- 5. the ignored tree never crosses; ordinary files still do ----------------
mkdir -p "$A/scratch"
echo "throwaway" > "$A/scratch/junk.txt"
echo "second"    > "$A/normal2.txt"

# An ordinary file created alongside the ignored one still syncs (sync is alive).
wait_for 10 "a second ordinary file syncs A→B" assert_file_content "$B/normal2.txt" "second"
wait_for 15 "converged and settled after restart" converged_and_settled "$A" "$B"
settle_status "$A" "$B"

# Bounded quiet wait: scratch/ must never materialize on B. junk.txt is matched by
# the scratch/** pair, so A never ships it — proving the two-rule convention.
deadline=$(( $(now_ms) + 4000 ))
while (( $(now_ms) < deadline )); do
  assert_absent "$B/scratch" || fail "scratch/ leaked onto B despite the ignore rule"
  sleep 0.2
done
# And history recorded no version for the ignored path.
( cd "$A" && "$TOMO_BIN" log scratch/junk.txt --json >/dev/null 2>&1 ) \
  && fail "history recorded a version for an ignored scratch/ file"
log "ignored: scratch/ absent on B over a 4s window, no history; ordinary files synced"

# --- 6. list mode: the new rule plus a built-in (default) line -----------------
list_out="$( cd "$A" && "$TOMO_BIN" ignore )" || fail "tomo ignore (list) failed"
grep -qx 'scratch' <<<"$list_out"          || fail "list did not show the user rule 'scratch': $list_out"
grep -qx 'scratch/\*\*' <<<"$list_out"      || fail "list did not show 'scratch/**': $list_out"
grep -q '(default)$' <<<"$list_out"        || fail "list did not show any '(default)' built-in line"
# --json is a well-formed array carrying both defaults and the user rule.
list_json="$( cd "$A" && "$TOMO_BIN" ignore --json )" || fail "tomo ignore --json failed"
jq -e 'type == "array" and (map(select(.default == true)) | length > 0)' <<<"$list_json" >/dev/null \
  || fail "list --json missing default entries: $list_json"
jq -e 'any(.[]; .pattern == "scratch" and .default == false)' <<<"$list_json" >/dev/null \
  || fail "list --json missing the user 'scratch' rule: $list_json"
log "list: shows the user rule and built-in (default) lines, plain and --json"

# --- 7. an invalid glob is rejected and writes NOTHING -------------------------
BEFORE="$(cat "$A/.tomo/config.toml")"
set +e
bad_out="$( cd "$A" && "$TOMO_BIN" ignore 'foo[bar' 2>&1 )"; bad_rc=$?
set -e
(( bad_rc != 0 )) || fail "an invalid glob should exit non-zero (got 0)"
grep -qi "glob" <<<"$bad_out" || fail "invalid-glob error message changed: $bad_out"
[[ "$(cat "$A/.tomo/config.toml")" == "$BEFORE" ]] \
  || fail "config was modified by a rejected invalid pattern"
log "invalid glob rejected; config bytes unchanged"

# --- 8. final convergence ------------------------------------------------------
# Remove the physical (ignored) scratch tree so A's and B's file sets match; the
# rule kept it out of the index the whole time, so this changes no synced state.
rm -rf "$A/scratch"
wait_for 20 "converged and settled (final)" converged_and_settled "$A" "$B"
assert_converged "$A" "$B"
pass
