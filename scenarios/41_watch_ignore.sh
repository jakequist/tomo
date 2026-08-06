#!/usr/bin/env bash
# Scenario 41 — Ignore-aware watch establishment (Tier 2, Linux/inotify)
# docs/TESTING.md row 41.
#
# The bug (v0.2.8): the Linux watcher used notify's RecursiveMode::Recursive,
# which establishes ONE inotify watch per directory in the subtree — walking
# EVERY descendant unconditionally, `node_modules` and `.git` included. A JS
# project's `node_modules` (100k+ dirs) therefore burned a kernel watch per
# directory and could exhaust `fs.inotify.max_user_watches`, even though every
# event from that tree is later discarded as ignored. notify offers no recursion
# filter, so the fix makes tomo-watch manage its OWN walk: it watches each
# non-ignored directory NON-recursively and never descends into an ignored
# subtree. macOS/FSEvents keeps its subtree-cheap recursive watch (asymmetry
# documented on `tomo_watch::Watcher`).
#
# PLAN:
#  1. Build A's tree BEFORE the link: a small real tree (~9 dirs) plus a FAT
#     fake `node_modules` (~500 ignored dirs). Bring up the local link.
#  2. Measurable outcome: parse the startup line
#       "watching N directories (skipped M ignored)"
#     and assert the watch set is real-tree-sized (< 100), NOT node_modules-sized
#     (500+). Corroborate against the kernel via A's inotify fdinfo watch count.
#  3. Sanity: an ordinary real file still syncs A→B.
#  4. A write inside `node_modules` NEVER syncs (bounded by a later real sentinel)
#     AND grows no watch (kernel count unchanged).
#  5. A NEW real directory is watched dynamically → files created inside it sync
#     (both the appearance rescan and the live post-establishment watch).
#  6. Re-include `node_modules` (config edit on BOTH sides + restart A's watch):
#     the walk now descends into it, the watch set grows past node_modules-size,
#     and the previously-ignored `node_modules` content flows to B.
#  7. assert_converged.

source "$(dirname "$0")/lib/harness.sh"
scenario_init
require_cli

# This scenario asserts inotify per-directory establishment and restarts A's
# LOCAL watch to reload config — neither applies to the SSH link mode, and the
# fdinfo assertion is Linux-only (macOS/FSEvents uses a single recursive watch).
[[ "${TOMO_LINK_MODE:-local}" == "ssh" ]] && skip "41 inspects the local session's inotify fd + restarts A's watch; ssh link mode not applicable"
[[ "$(uname -s)" == "Linux" ]] || skip "41 asserts inotify per-directory establishment; Linux only"
ensure_jq

A="$(make_machine a)"
B="$(make_machine b)"

if [[ -n "${TOMO_SCENARIO_LAG:-}" ]]; then
  netem_delay "$TOMO_SCENARIO_LAG" || skip "netem unavailable for lag variant"
fi

# --- helpers ---------------------------------------------------------------
# Count the kernel inotify watches a process holds: find its inotify fd(s) and
# sum the `inotify wd:` lines in the matching fdinfo. The served peer B runs in a
# SEPARATE process (spawned `serve --stdio`), so A's fd count reflects A's tree
# only.
count_inotify_watches() { # PID
  local pid="$1" total=0 fd ln n c
  for fd in /proc/"$pid"/fd/*; do
    ln="$(readlink "$fd" 2>/dev/null)" || continue
    [[ "$ln" == *inotify* ]] || continue
    n="$(basename "$fd")"
    c="$(grep -c '^inotify ' /proc/"$pid"/fdinfo/"$n" 2>/dev/null || echo 0)"
    total=$(( total + c ))
  done
  printf '%s\n' "$total"
}
# The most-recent startup watch-count line from A's session log.
watch_line()         { grep -oE 'watching [0-9]+ directories \(skipped [0-9]+ ignored\)' "$WORK/a.watch.log" | tail -1; }
watch_line_present() { grep -qE 'watching [0-9]+ directories' "$WORK/a.watch.log"; }

# --- 1. build A's tree BEFORE the link: small real tree + FAT node_modules ---
mkdir -p "$A/src/api/v1" "$A/src/util" "$A/tests" "$A/docs"
echo 'fn main(){}'  > "$A/src/api/v1/main.rs"
echo 'test'         > "$A/tests/t.rs"
echo '# docs'       > "$A/docs/README.md"

# ~500 ignored directories under node_modules — the watch-exhaustion shape.
NM_DIRS=500
for i in $(seq 1 "$NM_DIRS"); do
  mkdir -p "$A/node_modules/pkg$i"
  echo 'module.exports={}' > "$A/node_modules/pkg$i/index.js"
done

( cd "$A" && "$TOMO_BIN" init >/dev/null 2>&1 ) || fail "init A"
( cd "$B" && "$TOMO_BIN" init >/dev/null 2>&1 ) || fail "init B"

APID="$(start_sync "$A" --local-peer "$B")"
wait_for 15 "A connected" status_connected "$A"
wait_for 15 "B connected" status_connected "$B"
wait_for 15 "A startup watch line present" watch_line_present

# --- 2. the measurable outcome: watch set is real-tree-sized, NOT nm-sized ---
LINE="$(watch_line)"
log "startup: $LINE"
WATCHED="$(sed -E 's/watching ([0-9]+) .*/\1/'          <<<"$LINE")"
SKIPPED="$(sed -E 's/.*skipped ([0-9]+) ignored.*/\1/'  <<<"$LINE")"
[[ -n "$WATCHED" && -n "$SKIPPED" ]] || fail "could not parse watch-count line: '$LINE'"
# The real tree is ~9 dirs (root + src + src/api + src/api/v1 + src/util + tests
# + docs). node_modules alone is 500 dirs and must NOT be in the watch set.
(( WATCHED < 100 )) || fail "watch set not bounded: watched=$WATCHED (node_modules leaked into the watch set?)"
# node_modules is pruned at its top (the walk never descends), so it counts as a
# single skipped subtree — the whole point is we DON'T pay a walk per nm dir.
(( SKIPPED >= 1 )) || fail "expected the pruned node_modules to be counted as skipped, got $SKIPPED"
log "watch set bounded: watched=$WATCHED skipped=$SKIPPED (node_modules pruned, not walked)"

KWATCH="$(count_inotify_watches "$APID")"
[[ -n "$KWATCH" ]] || fail "could not read inotify watches for A pid $APID"
(( KWATCH > 0 && KWATCH < 100 )) || fail "kernel inotify watch count not bounded: $KWATCH (expected ~$WATCHED, well under node_modules-size)"
log "kernel inotify watches on A = $KWATCH (bounded, not node_modules-sized)"

# --- 3. sanity: an ordinary real file syncs A→B ---
echo "ordinary" > "$A/src/util/helper.rs"
wait_for 10 "ordinary real file syncs A→B" assert_file_content "$B/src/util/helper.rs" "ordinary"

# --- 4. a write inside node_modules NEVER syncs, and grows NO watch ---
# New nested directories under the (unwatched) node_modules — an `npm install`
# adding more deps — must generate no events and establish no watch.
mkdir -p "$A/node_modules/pkg1/lib/deeper"
echo "new-dep-bytes" > "$A/node_modules/pkg1/lib/extra.js"
echo "deep-dep"      > "$A/node_modules/pkg1/lib/deeper/x.js"
# Bound the negative with a later real sentinel: once IT lands on B, the earlier
# node_modules writes have had at least as long to (wrongly) propagate.
echo "sentinel-1" > "$A/src/api/v1/sentinel1.txt"
wait_for 10 "sentinel1 syncs A→B" assert_file_content "$B/src/api/v1/sentinel1.txt" "sentinel-1"
assert_absent "$B/node_modules" || fail "node_modules leaked onto B despite being ignored"
KWATCH2="$(count_inotify_watches "$APID")"
(( KWATCH2 < 100 )) || fail "watch count grew on node_modules churn: $KWATCH → $KWATCH2 (a new ignored dir was wrongly watched)"
log "node_modules write: never synced, watch count still bounded ($KWATCH2)"

# --- 5. a NEW real directory is watched dynamically → its files sync ---
mkdir -p "$A/src/newmod"
echo "brand new" > "$A/src/newmod/mod.rs"
wait_for 10 "new real dir's first file syncs A→B" assert_file_content "$B/src/newmod/mod.rs" "brand new"
# A file created AFTER the new dir is watched also syncs — proving the live watch
# was established, not merely the appearance rescan.
echo "second" > "$A/src/newmod/second.rs"
wait_for 10 "second file in new dir syncs (live watch established)" assert_file_content "$B/src/newmod/second.rs" "second"
log "new real dir watched dynamically: files sync"

wait_for 15 "converge before re-include" converged_and_settled "$A" "$B"

# --- 6. re-include node_modules (config edit + restart) → watched AND synced ---
# Ignore classes are enforced on RECEIVE as well as send, so BOTH sides must
# re-include node_modules. Re-including a default-ignored TREE takes two rules
# (git-style, last match wins): the bare `node_modules` un-ignores the directory
# so the walk descends + establishes watches, and `node_modules/**` un-ignores
# its contents so they cross the wire.
reinclude_node_modules() { # DIR
  { printf '\n[[rules]]\npattern = "node_modules"\nclass = "synced+versioned"\n'
    printf '\n[[rules]]\npattern = "node_modules/**"\nclass = "synced+versioned"\n'
  } >> "$1/.tomo/config.toml"
}
log "re-including node_modules on BOTH sides; restarting A's watch"
kill "$APID" 2>/dev/null || true
wait_for 15 "A's watch exits before restart" bash -c "! kill -0 $APID 2>/dev/null"
reinclude_node_modules "$A"
reinclude_node_modules "$B"

APID2="$(start_sync "$A" --local-peer "$B")"
wait_for 15 "A reconnected" status_connected "$A"
wait_for 15 "B reconnected" status_connected "$B"
wait_for 15 "A restart watch line present" watch_line_present

LINE2="$(watch_line)"
log "after re-include: $LINE2"
WATCHED2="$(sed -E 's/watching ([0-9]+) .*/\1/' <<<"$LINE2")"
[[ -n "$WATCHED2" ]] || fail "could not parse post-restart watch-count line: '$LINE2'"
# The walk now descends into node_modules: the watch set is node_modules-sized.
(( WATCHED2 > 400 )) || fail "re-include did not grow the watch set: watched=$WATCHED2 (expected node_modules-sized > 400)"
KWATCH3="$(count_inotify_watches "$APID2")"
(( KWATCH3 > 400 )) || fail "kernel watch count did not grow after re-include: $KWATCH3 (expected > 400)"
log "re-include grew the watch set: watched=$WATCHED2 kernel=$KWATCH3"

# The previously-ignored node_modules content now flows to B.
wait_for 30 "node_modules content syncs after re-include" \
  assert_file_content "$B/node_modules/pkg1/index.js" "module.exports={}"
wait_for 30 "node_modules/pkg1/lib/extra.js (written while ignored) syncs after re-include" \
  assert_file_content "$B/node_modules/pkg1/lib/extra.js" "new-dep-bytes"

wait_for 30 "index roots converge after re-include" roots_equal "$A" "$B"
assert_converged "$A" "$B"
pass
