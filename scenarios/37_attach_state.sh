#!/usr/bin/env bash
# Scenario 37 — Attach shows live state on a fresh connect (docs/TESTING.md row 37)
# Spec: docs/SPEC.md §13.1 (control-channel event stream + on-subscribe state
# replay). Bug (Jake): detach from a healthy connected session, then `tomo
# attach` shows "a mostly black screen … 'peer ○ reconnecting…'" even though the
# session was connected the whole time. Root cause: the TUI models connection +
# peer identity ONLY from `connected`/`disconnected` events, which fire at state
# CHANGES — a LATE subscriber never receives them, so it renders connected:false
# (the reconnecting glyph) and an unnamed peer. Fix (server-side): on every new
# events subscription the broadcaster replays the CURRENT sticky session-state
# (connection, then pause) before the live tail, so every late client learns the
# truth immediately. The replayed records are byte-identical to live ones.
#
# PLAN:
#  1. Link A<->B, converge, settle. A LATE `tomo events --json` subscriber's
#     FIRST record must be `connected` (the replay) — with NO file activity
#     provoked. This is the reproduction: pre-fix it would be a heartbeat, never
#     a connected.
#  2. Attach the real TUI under a pty (scenario-26 idiom); once it has rendered
#     the connected state, quit with `q`. The typescript must NOT contain
#     "reconnecting" and MUST contain the "connected" segment.
#  3. Pause the session; a fresh late `events --json` subscriber's first records
#     include `paused` (sticky pause state). Resume.
#  4. Stop the session; `tomo attach` (no tty → plain path) fails cleanly with
#     the "no running session" message — no zombie-state synthesis.
#
# Deterministic: bounded reads (`head` + `timeout`), readiness polling on the
# rendered pty output (never a fixed sleep), and assertions on record shapes /
# fixed status text — never on timing.

source "$(dirname "$0")/lib/harness.sh"
scenario_init
require_cli
ensure_jq

# The TUI-render assertion needs a pty with a REAL window size. `script` with
# piped stdin yields a 0x0 pty (blank frames — which is why scenario 26 only
# checks escape sequences, never rendered text). A tiny python3 pty driver sets
# the winsize, waits for the connected frame, then quits — so we can assert on
# the actual status text a user sees.
command -v python3 >/dev/null 2>&1 || skip "python3 (pty driver) not available"
python3 -c 'import pty,fcntl,termios,struct,select' 2>/dev/null \
  || skip "python3 pty/termios support not available"

A="$(make_machine a)"
B="$(make_machine b)"

# Write the pty driver: fork `tomo attach` on a sized pty, poll its output for
# the rendered "connected" segment, send `q` to detach, drain to EOF, and dump
# the full rendered byte stream to a file for assertion.
PTY_DRIVER="$WORK/pty_attach.py"
cat > "$PTY_DRIVER" <<'PY'
import os, pty, sys, select, time, struct, fcntl, termios
cwd, tomo, outpath = sys.argv[1], sys.argv[2], sys.argv[3]
pid, fd = pty.fork()
if pid == 0:
    os.chdir(cwd)
    os.execv(tomo, [tomo, "attach"])
    os._exit(127)
# Give the child a real window size (a piped-stdin pty would be 0x0 → blank).
fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 80, 0, 0))
buf = bytearray()
sent_q = False
deadline = time.time() + 20
while time.time() < deadline:
    r, _, _ = select.select([fd], [], [], 0.2)
    if fd in r:
        try:
            data = os.read(fd, 4096)
        except OSError:
            break
        if not data:
            break
        buf += data
        # Quit only once the steady connected frame has rendered (readiness, not
        # a fixed sleep). "connected" is not a substring of "connecting" or
        # "reconnecting", so this fires on the real connected state.
        if not sent_q and b"connected" in buf:
            os.write(fd, b"q")
            sent_q = True
    if sent_q and select.select([fd], [], [], 0.5)[0] == []:
        break
try:
    os.waitpid(pid, 0)
except OSError:
    pass
with open(outpath, "wb") as f:
    f.write(buf)
PY

if [[ -n "${TOMO_SCENARIO_LAG:-}" ]]; then
  netem_delay "$TOMO_SCENARIO_LAG" || skip "netem unavailable for lag variant"
fi

# jq predicate over line-delimited JSON (slurp; tolerate a partial trailing line).
ev_has() { jq -e -s "any(.[]; $2)" "$1" >/dev/null 2>&1; }

# Capture the FIRST N records of a fresh late `events --json` subscriber, bounded
# by a timeout so heartbeats (~1/s) can never make it hang. `head -N` closes the
# pipe after N lines, which SIGPIPEs the streamer; the timeout is the backstop.
capture_first() { # DIR OUTFILE N
  ( cd "$1" && timeout 8 "$TOMO_BIN" events --json 2>/dev/null | head -n "$3" ) >"$2" || true
}

# --- 1. link, converge, settle ----------------------------------------------
WATCH="$(link_machines "$A" "$B")"
wait_for 15 "seed converged" converged_and_settled "$A" "$B"
settle_status "$A" "$B"
wait_for 10 "A stays connected" status_connected "$A"

# A LATE subscriber (attaches long after the handshake) must replay `connected`
# as its FIRST record — the reproduction of Jake's bug. No file activity is
# provoked, so pre-fix the ONLY records would be heartbeats.
CAP1="$WORK/a.late1.jsonl"
capture_first "$A" "$CAP1" 5
[[ -s "$CAP1" ]] || fail "late events subscriber produced no records"
first="$(head -n 1 "$CAP1")"
log "late subscriber first record: $first"
jq -e '.event=="connected" and has("peer_name") and has("peer_addr")' <<<"$first" >/dev/null 2>&1 \
  || fail "first record was not a replayed 'connected' (schema): $first"
log "confirmed: a late subscriber replays 'connected' first (bug fixed at the server)"

# --- 2. the real TUI attach shows connected, never 'reconnecting' ------------
# Under a pty the default `tomo attach` is the TUI. The driver quits (`q` → detach,
# exit 0) once the connected frame has rendered.
OUT="$WORK/attach.rendered"
python3 "$PTY_DRIVER" "$A" "$TOMO_BIN" "$OUT" || fail "pty attach driver failed"
[[ -s "$OUT" ]] || fail "pty attach produced no rendered output"
grep -qaF $'\x1b[?1049h' "$OUT" || fail "attach never entered the alternate screen"
grep -qaF $'\x1b[?1049l' "$OUT" || fail "attach did not restore the terminal on exit"
grep -qa "connected" "$OUT" || fail "attach never rendered the connected segment"
grep -qa "reconnecting" "$OUT" && fail "attach wrongly showed 'reconnecting' on a connected session"
log "TUI attach rendered 'connected' and never 'reconnecting' (Jake's report resolved)"

# The session is undisturbed by the attach/detach (quitting attach is not a stop).
status_connected "$A" || fail "session dropped after the attach detached"
[[ -S "$A/.tomo/state/ctl.sock" ]] || fail "control socket vanished after attach detached"

# --- 3. sticky pause state replays to a late subscriber ----------------------
out="$( cd "$A" && "$TOMO_BIN" pause )"
log "pause: $out"
[[ "$out" == *"paused syncing"* ]] || fail "pause message unexpected: $out"
wait_for 10 "A reports paused in status.json" bash -c \
  "[[ \"\$( ( cd '$A' && '$TOMO_BIN' status --json 2>/dev/null ) | jq -r '.paused // false')\" == true ]]"

# A fresh late subscriber now replays connection AND pause state up front.
CAP2="$WORK/a.late2.jsonl"
capture_first "$A" "$CAP2" 6
[[ -s "$CAP2" ]] || fail "paused-session late subscriber produced no records"
ev_has "$CAP2" '.event=="paused"' \
  || fail "a paused session's late subscriber did not replay 'paused': $(cat "$CAP2")"
# Connection state is still replayed alongside pause.
ev_has "$CAP2" '.event=="connected"' \
  || fail "a paused session's late subscriber did not replay 'connected': $(cat "$CAP2")"
log "confirmed: a paused session replays sticky 'paused' to a late subscriber"

out="$( cd "$A" && "$TOMO_BIN" resume )"
log "resume: $out"
[[ "$out" == *"resumed syncing"* ]] || fail "resume message unexpected: $out"
wait_for 10 "A reports unpaused after resume" bash -c \
  "[[ \"\$( ( cd '$A' && '$TOMO_BIN' status --json 2>/dev/null ) | jq -r '.paused // false')\" == false ]]"

# After resume the pause slot is cleared: a brand-new subscriber must NOT replay
# a stale 'paused' (the connection slot still replays).
CAP3="$WORK/a.late3.jsonl"
capture_first "$A" "$CAP3" 3
ev_has "$CAP3" '.event=="connected"' \
  || fail "post-resume late subscriber did not replay 'connected': $(cat "$CAP3")"
if ev_has "$CAP3" '.event=="paused"'; then
  fail "post-resume late subscriber replayed a stale 'paused': $(cat "$CAP3")"
fi
log "confirmed: resume clears the sticky pause slot (no stale replay)"

# --- 4. a stopped session: attach fails cleanly, no zombie synthesis ---------
( cd "$A" && "$TOMO_BIN" stop ) >/dev/null 2>&1 || fail "tomo stop failed"
wait_for 10 "session stopped (socket gone)" bash -c \
  "! test -S '$A/.tomo/state/ctl.sock'"
# No tty here → attach falls to the plain path, whose connect fails cleanly.
# (Capture with `|| rc=$?` so the expected nonzero exit doesn't trip `set -e`.)
rc=0
out="$( cd "$A" && "$TOMO_BIN" attach 2>&1 )" || rc=$?
[[ "$rc" -ne 0 ]] || fail "attach to a stopped session unexpectedly succeeded: $out"
[[ "$out" == *"no running session"* ]] \
  || fail "attach to a stopped session gave the wrong error: $out"
log "confirmed: a stopped session's attach is a clean error, no zombie state"

kill -TERM "$WATCH" 2>/dev/null || true
pass
