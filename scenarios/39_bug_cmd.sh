#!/usr/bin/env bash
# Scenario 39 — `tomo bug` issue reporter (local, network-free).
# docs/TESTING.md row 39.
#
# `tomo bug` files an issue against github.com/jakequist/tomo. It never touches
# the network here: we drive it with a STUB `gh` on PATH and inspect the URL /
# argv it produces. Four things are asserted, all exit 0, and — critically —
# NONE of it creates a `.tomo/` (a bug report must work anywhere, with no
# project and no auto-init).
#
#   A. gh present + authenticated → `tomo bug -t T -m M` shells out to
#      `gh issue create -R jakequist/tomo --title T --body <body>` (argv logged
#      by the stub) and prints the fake URL gh returns. The body carries the
#      always-appended footer (`---` + `tomo <ver> · <triple>`).
#   B. gh present but `auth status` exits 1 → falls back to a prefilled
#      issues/new URL with the title AND body percent-encoded.
#   C. no gh on PATH + `--print` → the prefilled URL is printed, exit 0.
#
# PATH is scoped to a stub dir ONLY, so (1) `gh` resolves to our stub and (2) no
# real browser opener (xdg-open/open) exists — making the non-`--print` fallback
# in case B deterministically PRINT rather than launch a browser. `tomo` itself
# is invoked by absolute path ($TOMO_BIN), so it runs regardless of PATH; the gh
# stub uses an ABSOLUTE bash shebang so it too needs nothing from PATH.

source "$(dirname "$0")/lib/harness.sh"
scenario_init
require_cli

VER="$("$TOMO_BIN" --version | awk '{print $NF}')"
log "tomo version: $VER"

# A project dir that must stay project-less throughout.
PROJ="$WORK/proj"
mkdir -p "$PROJ"

STUB="$WORK/stubbin"
mkdir -p "$STUB"
GH_ARGV="$WORK/gh_argv.log"
FAKE_URL="https://github.com/jakequist/tomo/issues/4242"
BASH_ABS="$(command -v bash)"   # absolute shebang → stub needs nothing on PATH

# Write the gh stub. AUTH_RC controls the `gh auth status` exit code; on
# `issue create` it records argv (one per line) and prints the fake URL. The
# shebang is absolute so a stub-only PATH (no coreutils) still runs it.
write_gh_stub() { # AUTH_RC
  cat > "$STUB/gh" <<EOF
#!$BASH_ABS
if [[ "\$1" == "auth" && "\$2" == "status" ]]; then exit $1; fi
if [[ "\$1" == "issue" && "\$2" == "create" ]]; then
  printf '%s\n' "\$@" > "$GH_ARGV"
  echo "$FAKE_URL"
  exit 0
fi
exit 1
EOF
  chmod +x "$STUB/gh"
}

# run_bug PATHVAL -- <args...> : run `tomo bug` in $PROJ with a scoped PATH,
# capturing stdout and exit code without tripping `set -e`.
BUG_OUT=""; BUG_RC=0
run_bug() {
  local pathval="$1"; shift
  [[ "$1" == "--" ]] && shift
  BUG_RC=0
  BUG_OUT="$( cd "$PROJ" && PATH="$pathval" BROWSER= "$TOMO_BIN" bug "$@" 2>&1 )" || BUG_RC=$?
}

assert_no_tomo() {
  [[ ! -e "$PROJ/.tomo" ]] || fail "tomo bug created a .tomo/ (must never touch a project)"
}

# --- Case A: gh authenticated → create via gh, print its URL -----------------
write_gh_stub 0
rm -f "$GH_ARGV"
run_bug "$STUB" -- -t "T title" -m "M body line"
(( BUG_RC == 0 )) || fail "A: expected exit 0, got $BUG_RC (out: $BUG_OUT)"
[[ "$BUG_OUT" == *"$FAKE_URL"* ]] || fail "A: fake gh URL not printed (out: $BUG_OUT)"
[[ -f "$GH_ARGV" ]] || fail "A: gh stub was never invoked for 'issue create'"
argv="$(cat "$GH_ARGV")"
[[ "$argv" == *"-R"$'\n'"jakequist/tomo"* ]] || fail "A: gh not called with -R jakequist/tomo (argv: $argv)"
[[ "$argv" == *"--title"$'\n'"T title"* ]]   || fail "A: --title not passed through (argv: $argv)"
[[ "$argv" == *"--body"* ]]                  || fail "A: --body not passed (argv: $argv)"
# The always-appended footer must be present in the body argv.
[[ "$argv" == *"---"* && "$argv" == *"tomo $VER"* ]] \
  || fail "A: footer (--- + tomo $VER) missing from gh body (argv: $argv)"
assert_no_tomo
log "A ok: gh create path prints $FAKE_URL with footer in body"

# --- Case B: gh present but unauthenticated → prefilled URL, printed ----------
write_gh_stub 1
rm -f "$GH_ARGV"
run_bug "$STUB" -- -t T -m M
(( BUG_RC == 0 )) || fail "B: expected exit 0, got $BUG_RC (out: $BUG_OUT)"
[[ ! -f "$GH_ARGV" ]] || fail "B: gh issue create should NOT have run when unauthed"
[[ "$BUG_OUT" == *"issues/new?"* ]] || fail "B: no prefilled issues/new URL (out: $BUG_OUT)"
[[ "$BUG_OUT" == *"title=T"* ]]     || fail "B: title not in the URL (out: $BUG_OUT)"
# Body is percent-encoded: 'M' + footer → the '·' middle dot is %C2%B7, the
# newline separators are %0A, and the '---' rule survives verbatim.
[[ "$BUG_OUT" == *"body=M%0A"* ]]   || fail "B: body not percent-encoded (out: $BUG_OUT)"
[[ "$BUG_OUT" == *"%C2%B7"* ]]      || fail "B: footer middle-dot not percent-encoded (out: $BUG_OUT)"
assert_no_tomo
log "B ok: unauthed gh falls back to a percent-encoded prefilled URL"

# --- Case C: no gh on PATH + --print → URL printed ---------------------------
EMPTY="$WORK/emptybin"    # a PATH dir with no gh and no browser opener
mkdir -p "$EMPTY"
rm -f "$GH_ARGV"
run_bug "$EMPTY" -- -m "third case" --print
(( BUG_RC == 0 )) || fail "C: expected exit 0, got $BUG_RC (out: $BUG_OUT)"
[[ ! -f "$GH_ARGV" ]] || fail "C: no gh present, nothing should have been invoked"
[[ "$BUG_OUT" == *"issues/new?title=third%20case"* ]] \
  || fail "C: --print did not emit the prefilled URL (out: $BUG_OUT)"
[[ "$BUG_OUT" == *"open this to file the issue:"* ]] \
  || fail "C: missing the script-friendly one-liner (out: $BUG_OUT)"
assert_no_tomo
log "C ok: no gh + --print prints the prefilled URL"

pass
