# Tomo — Testing Strategy & Acceptance Roadmap

TDD is mandatory at two levels. A feature without tests does not exist.

## Level 1 — Unit & property tests (fast, deterministic, pure)

The sync engine (`tomo-engine`) is a pure state machine, so it is tested
exhaustively without touching a real filesystem, network, or clock:

- **Simulated event streams**: feed sequences of canonical change events and
  assert on emitted actions and index state.
- **Property tests (`proptest`)**: generate random event storms, interleavings,
  and partitions. Core properties:
  - *Convergence*: for any pair of event histories, applying both sides'
    actions leads both indices to identical roots.
  - *Echo idempotence*: applying an action and feeding back its own watcher
    echo produces no new actions.
  - *No lost final write*: for any burst under any pressure schedule, the last
    content of every file is versioned.
  - *Deterministic conflict winner*: both replicas independently pick the same
    winner for any concurrent pair.
  - *Monotonic pressure escalation / decay to purity* for the history
    controller, driven by deterministic simulated time (never `sleep`).
- Vector clock algebra gets its own exhaustive small-case tests plus
  properties (partial order laws, merge commutativity/associativity/idempotence).
- Adapter crates get narrow unit tests (e.g. atomic-save pattern
  canonicalization in `tomo-watch` using synthetic raw-event sequences; frame
  round-tripping in `tomo-proto`).

Rules: no sleeps, no real time, no network, no flakiness tolerated. Real
filesystems and processes belong to Level 2 only.

## Level 2 — Acceptance tests → executable scenarios

Every acceptance test below maps 1:1 to a script in `scenarios/` (same
numbering) using the **real CLI**, SSH to localhost, and temp directories —
two sandboxed "machines" on one VM. See `scenarios/README.md` and the
`scenario-testing` skill for the harness. A milestone is complete only when
its scenarios pass under `./scenarios/run-all.sh`.

### Cross-cutting invariants (asserted at every convergence point, every scenario)

- **Quiet network**: after convergence, zero further traffic and zero new
  history entries (no echo loops).
- **Equal roots**: both sides' index/merkle roots identical.
- **`.tomo/` isolation**: `.tomo/` never appears in the peer's synced tree.
- **History DB integrity check passes.**

### Tier 1 — Core loop (MVP gate)

| # | Scenario | Assertion sketch |
|---|---|---|
| 01 | Basic propagation | create/modify/delete on A → mirrored on B within bound; and B→A. |
| 02 | Echo suppression | full cycle, then quiet-network invariant holds over an observation window. |
| 03 | Atomic-save editors | simulate vim/VSCode save patterns (temp+rename, truncate+write) → exactly one coherent version on peer; never a zero-byte or partial intermediate visible. |
| 04 | Bootstrap | fresh remote → correct-arch binary pushed to `.tomo/bin`, SHA-256 verified, handshake OK. Matching binary → no push. Version off by one patch → re-push. Unsupported arch → clean explicit failure. Agent-context (§4.1): `.tomo/README.md` on both sides carries the version marker (serving side embeds the pushed binary's path); `status.json` peer block records the initiator's hostname + loopback client IP on the serving side and the target host on the initiator side; README never leaks to a synced tree root. |

### Tier 2 — History & conflicts

| # | Scenario | Assertion sketch |
|---|---|---|
| 05 | History fidelity | N sequential edits under light load → N versions retrievable via `tomo log`/`restore`, each byte-identical. |
| 06 | Adaptive degradation | synthetic storm (thousands of events/s) → process responsive, history shows coalesced checkpoints, final content of every file versioned. |
| 07 | Conflict convergence | suspend link, edit same file differently both sides, reconnect → identical winner both sides, loser retrievable, conflict visible in `tomo status --json`. |
| 08 | Delete-vs-edit | A deletes while B edits → deterministic outcome; edited content preserved in history regardless of winner. |

### Tier 3 — Robustness (the rsync-killer tier)

| # | Scenario | Assertion sketch |
|---|---|---|
| 09 | kill -9 recovery | murder either side mid-large-transfer → restart → no corruption, no partials at final paths (staging discipline), sync resumes and converges. |
| 10 | Offline queue | changes on both sides while disconnected → reconnect → full convergence. |
| 11 | Large file + churn | 1 GB file syncing while 10k small files spray → both complete; small-file latency stays bounded (no head-of-line blocking). |
| 12 | Ignore semantics | `target/` ignored → simulated build writes GBs → zero bytes on wire, zero history growth. Flip ignored→synced → picked up. |
| 13 | Clock skew immunity | set one side's wall clock years off (or fake via env/libfaketime) → everything still correct (vector clocks working). |

### Tier 4 — Later feature scenarios (14–23)

| # | Scenario | Assertion sketch |
|---|---|---|
| 22 | Adoption divergence | **Phase A (adoption):** build a tree on A, "clone" it to B with *fresh* mtimes (like `git clone`), then edit a subset on B and give A one differing file with a *newer* mtime than B's copy. First-ever link. Assert: identical files → zero conflict notes; every B-edited file → B's bytes win on **both** sides; A's newer-mtime file → A's bytes win on **both** sides; every losing version recoverable via `tomo log`/`tomo restore`; `tomo conflicts --json` lists the adoption conflicts; `assert_converged`. **Phase B (steady-state carve-out):** with the link established, stop it, edit the *same* file on both sides with `touch -d` arranged so the mtime rule and the standard (hash) rule pick *different* winners, restart → assert the **standard hash** winner prevailed on both sides (mtime never leaks past genesis). **Phase C (upgrade safety):** restart the link on the converged pair → quiet (no new conflicts, no reshipping). |
| 23 | Control channel | Link a pair; `tomo events --json` streams A's control socket (SPEC §13). Assert: a file created on B surfaces as a `synced` event with the right path (and converges); a `heartbeat` event carries recent, non-null `last_sync_ms_ago`; a concurrent conflict (partition idiom from 07) emits a `conflict` event whose numeric `id` matches `tomo conflicts list --json`; resolving that id via the **command channel** (`tomo dev ctl '{"type":"conflicts_resolve",…}'`) shows resolved in the CLI while the session stays connected and converged; a second concurrent events subscriber also receives events; the socket file is gone after a clean (SIGTERM) shutdown; and a `kill -9`'d session's stale socket does not break the next session's startup (removed + rebound). |
| 24 | Conflict UX (UX-V2 §4) | Produce a conflict (07's partition technique: part the link, write different bytes to the same path on both sides, heal, converge). Assert the command-level conflict UX layered on top: **§4.1** the live foreground watch log carries the *actionable* line `conflict <path> — kept …'s copy · …: tomo conflicts resolve <id> --take-loser` with the SAME id `tomo conflicts list --json` reports; **§4.3** `tomo conflicts show <path>` (and `<id>`) renders the §3b framing (`on disk now — …` / `in history — …`) plus the inline loser→winner diff, read-only against the live session; **§4.2** `tomo conflicts resolve <path> --keep-current` acknowledges that path's newest unresolved conflict and a conflict-free path errors naming it; **§4.4** `tomo conflicts resolve <path> --both` writes a `<path>.theirs` sidecar holding the preserved loser bytes (winner untouched), acknowledges the conflict, and the sidecar SYNCS to the peer like any file; **§4.5** `--interactive` from a non-tty stdin errors cleanly. The interactive tty loop itself is covered by Level-1 unit tests (pure loop logic with injected I/O). `assert_converged`. |
| 27 | History browser control commands (UX-V2 §3 TUI v2; SPEC §13.2) | Link a pair; drive the additive history ctl commands end-to-end with `tomo dev ctl` against a live session (the same socket the TUI history browser uses; its interaction logic is covered by the reducer/view unit tests). Build ≥2 versions of one path with different origins (A authors it → `local` on A; B authors it → `remote` on A). Assert: `history_paths` lists that path with a version count ≥ 2; `history_log` returns the timeline newest-first with the right origins (newest `remote`, an older one `local`); `version_diff` between the two version ids renders a real unified diff (old line removed, new line added); `restore` of the OLD version lands its bytes on A AND syncs to B (a restore is an ordinary local edit the session ships); and the conflict round-trip — create a concurrent conflict (07 partition idiom), `conflicts_resolve` it `keep` via ctl (it leaves the unresolved set), then `conflict_unresolve` it via ctl (it reappears unresolved, and the status count reflects it). Scenario 26 additionally pty-smokes that `h` opens the history browser and `esc esc q` unwinds it cleanly. `assert_converged`. |
| 28 | Pause / resume (UX-V2 §3; SPEC §13.5) | Link a pair (local mode); converge + settle. `tomo pause` on A → assert `status.json.paused` true on A and a `heartbeat` with `paused:true` on A's event feed, and B surfaces the peer-pause (`status.json.peer_paused` true + a "peer paused" note event). Edit the SAME file on both sides (different bytes) plus a disjoint file each → assert **nothing crosses** while paused (bounded quiet check via `assert_quiet_network` / frame count) yet BOTH sides' histories still capture their own local edits (history version counts climb). `tomo resume` on A → both directions drain and `assert_converged`; the concurrent same-file edit surfaces as an ordinary non-blocking conflict (recorded on both sides, loser preserved). Idempotence: a second `pause` says "already paused", a second `resume` "already syncing"; pausing via `tomo dev ctl '{"type":"pause"}'` matches the CLI. Crash: `kill -9` a paused session, restart → it comes up **unpaused** (`status.json.paused` false) and re-converges. `assert_converged`. |
| 29 | Self-update (`tomo update`; SPEC §9 self-update, §11 `ureq`) | No real network. Build a fake release dir — the freshly built binary copied under this platform's asset name (`tomo-<os>-<arch>`) plus a `sha256sum`-generated `SHA256SUMS` — served by `python3 -m http.server` on localhost; a pristine copy of the binary is the "installed" one, driven with `TOMO_UPDATE_BASE` at the server. Assert the four content-addressed paths: **(A)** `SHA256SUMS` matches the installed binary → `already up to date`, inode unchanged; **(B)** a genuinely different asset (same binary + one trailing NUL, still a runnable ELF) → `--check` reports `update available` without touching the binary, then `update` replaces it (hash now equals the served asset, exec bit set, no staging debris) and a second run is idempotent; **(C)** corrupt `SHA256SUMS` (a hash matching nothing) → hard error, binary untouched, no debris; **(D)** unreachable base → clean error, no partial files beside the binary. |

### Tier 5 — Seed hardening (regression nets for seed-perf work; docs/SEED-PERF.md §2)

These are the correctness/throughput nets that must stay green through the
seed-performance phases (Phase 1 de-cadencing, Phase 2 receiver batching, Phase 3
bulk mode). Seed size is env-tunable (`TOMO_SEED_FILES`, default sized for a
2-core CI runner in the debug profile; set 20000 for the full manual bench shape).

| # | Scenario | Assertion sketch |
|---|---|---|
| 30 | Seed correctness + throughput floor (**H1 + H12**, the master net) | Generate a deterministic seed tree (`TOMO_SEED_FILES`, default 2000 files across nested dirs, mixed sizes — inline, medium, and >1 MiB chunked — content an AES-CTR keystream keyed by index so the tree and its timing are reproducible). First-ever link (mode-agnostic: `TOMO_LINK_MODE=local` default or `ssh`), timing the seed with `now_ms`. FULL postconditions: every file byte-identical (`assert_converged` does a per-file `cmp` of all files); **exactly ONE history version per file per side** — waited-for on the repo-wide total (drains receiver-history lag) then asserted `== N` (catches duplicates), via `tomo db check --json` `versions_checked` AND repo-wide `tomo log --json` length, plus a per-file `tomo log` spot check on a sample; index roots equal; zero staging/chunk debris on **both** sides (polled); `tomo db check` green both sides. **H12:** measured seed duration ≤ `TOMO_SEED_BOUND_MS` (default `max(30000, files×15)` ms — ~3.3× the measured ~4.5 ms/file cadence, generous for CI, ratcheted down as Phase 1/2 land). |
| 31 | kill -9 mid-seed, both sides (**H2**) | Extends scenario 09's kill/restart idioms to the bulk-seed shape. **Part A:** kill -9 the RECEIVER (served peer) once B holds ~30% of the files → the driver auto-respawns it and resumes. **Part B:** kill -9 the SENDER (driving sync) at ~30% → the orphaned serve child EOFs and exits, restart the link. **Part C:** repeated receiver kills every ~5 s until the seed converges anyway. Each part HARD-asserts crash safety (invariant #8): full convergence, every file byte-identical, index roots equal, `tomo db check` green both sides, no staging debris. History integrity at the grain of *exactly one version per file per side* is checked and reported as a loud finding (WARN by default, hard under `TOMO_SEED_STRICT_HISTORY=1`): a settled total **above** N = duplicate crash-retry versions; **below** N = post-crash receiver history gap. *Current-engine findings (see the sp-scenarios report): receiver crash → permanent receiver-side history gap; sender crash+restart → duplicate sender-side versions. Trees still converge and `db check` stays green in both cases.* |
| 32 | Interrupt + live edits + adoption at scale (**H3 + H4 + H11**) | Local link only. **H3 (resume):** SIGSTOP the served peer mid-seed (07/17 partition idiom), hold, CONT → assert the seed RESUMES (receiver file count monotonic across the pause — no restart-from-zero) and COMPLETES within a bound; a pause is not a crash, so history stays complete (exactly N/side). Frame-count ceiling is not asserted (no principled baseline at this layer; the monotonic-count + completion-bound are the resume evidence). **H4 (invariant #3 under bulk):** while a seed streams — (a) edit an already-landed file on the source (HARD: it eventually converges; SOFT finding: it should ship within the normal latency bound while the bulk continues — *current engine queues it behind the whole seed, invariant #3 not upheld during bulk; WARN by default, hard under `TOMO_SEED_STRICT_LIVE=1`*); (b) edit a not-yet-seeded file on the source → its FINAL content lands; (c) concurrent same-path edit on both sides (brief partition to force determinism) → single deterministic winner both sides, a conflict recorded, sync never blocked. **H11 (adoption at scale):** both sides pre-populated with an identical 1k-file tree, then ~100 disjoint divergent files per side plus a 20-file overlap with crossed mtimes; first-ever link → the newer-mtime copy wins on BOTH sides for every overlap file (SPEC §5.3), disjoint edits merge silently (editor wins), losers preserved and retrievable via `tomo log`/`tomo restore`. `assert_converged` throughout. |

| 34 | `tomo ignore` command | Local link only (reload needs a session restart). `tomo ignore` on an uninitialized dir is refused and writes nothing (no auto-init). Seed a user comment into A's config; `tomo ignore scratch` while a session runs appends the built-ins' two-rule pairing (`scratch` + `scratch/**`), preserves the comment byte-for-byte, keeps the config parseable, and prints a restart hint. Restart A → a file under `scratch/` NEVER crosses to B (bounded 4 s quiet wait) and gains no history, while ordinary files still sync (the rule is load-bearing exactly like a hand-written one, cf. 12). `tomo ignore` (no arg) lists the user rule plus ≥1 `(default)` line, plain and as a well-formed `--json` array. An invalid glob (`foo[bar`) is rejected leaving config bytes unchanged. `assert_converged` (after removing the physical ignored tree so file sets match — it was never in the index). |
### Tier 6 — Peer switching / host swap (SPEC "Peer switching", 2026-07-27)

| # | Scenario | Assertion sketch |
|---|---|---|
| 36 | Peer switching round-trip (basic) | One driver A syncs sequentially to two different peer directories over self-SSH. **(a)** `sync <P1>` records P1, converges, stops (no adoption note on a clean first sync). **(b)** `sync <P2>` (a different dir) prints the loud one-line switch notice *before* connecting (`peer changed: was <P1> · now <P2>`), records P2, converges — no `--force`. **(c)** `sync <P1>` again switches back; because A and P1 share causal history the reconnection reconciles cleanly (P1 receives the file A made while away, the untouched file triggers NO genesis-adoption note, trees converge), `[remote]` is P1 again. Sequential-only (the single-session flock forbids concurrency — scenario 15). |
| 35 | Host-swap matrix (in depth) | Driver M ("laptop") swaps between hosts H1/H2 over self-SSH (SSH-only — peer switching is a property of the recorded `[remote]`; `ensure_self_ssh` skips if unavailable). **Phase 1 — genesis swap (the incident shape):** M↔H1 converge (incl. deleting a file → M holds a tombstone), stop; H2 is populated out-of-band, M switches to H2 (genesis). HARD: **(1a)** every H2-only new path arrives on M *regardless of mtime* (old- AND new-mtime — the incident core: new host files must never be lost); **(1b)** shared paths adopt the newer-mtime copy identically on both sides in BOTH directions, losers preserved+recoverable in both histories; **(1c)** present beats tombstone at genesis (disjoint support → the surviving file), `assert_converged` M↔H2, and an explicit zero-silent-loss sweep (every pre-swap H2 byte present on M as winner-on-disk or loser-in-history). **Phase 2 — disconnected-mutation matrix on the return swap to H1 (shared history):** the full cross-product below, applied while both are stopped, then reconnect. Exactly FOUR cells conflict; the seven one-sided cells must NOT over-conflict (conflict-count delta asserted `== 4`, exact paths checked). **Phase 3 — triangle:** H1 offline-edits, M carries H2's edits to H1 transitively (single-head transit — sound) and receives H1's offline edit; H2 left stale-but-consistent (db check only). Switch notice + `[remote]` asserted at every swap; no adoption notes on shared-history reconnects except the legitimate create×create cell. 3× standalone stability; tiny file counts keep it CI-sane.<br><br>**Cell table (M × H1), SPEC §5.3 rule each pins:** P1 `mod×none` → M's edit → H1 (M-clock dominates); P2 `none×mod` → H1's edit → M (H1 dominates; *incident class*); P3 `mod×mod` → concurrent hash-rule conflict, same winner both sides, both losers preserved; P4 `del×none` → M's delete → H1; P5 `none×del` → H1's delete → M (*incident class*); P6 `del×del` → converges deleted, NO conflict; P7 `del×mod` → **Present beats Tombstone**, H1's edit survives both, conflict; P8 `mod×del` → Present beats Tombstone, M's edit survives both, conflict; N1 `create×none` → M's new file → H1; N2 `none×create` → H1's new file → M (*incident class*); N3 `create×create` → **adoption** (disjoint support on a NEW path → mtime tiebreak, not hash), same winner both sides, both losers preserved. All direction-correctness is HARD and **holds on current code** — Jake's incident (Phase 1a/1b) does NOT reproduce. **Carried-head re-ship — FIXED 2026-07-27 (now HARD by default; `TOMO_SWAP_STRICT` defaults to 1, set `0` to downgrade to a warning while debugging):** a multi-value register (any conflicted/adopted path, ≥2 heads) is now fully re-shipped across a swap to a peer that lacks it or holds only one of its heads — the winner's bytes from disk, each preserved non-winner (loser) head's bytes from HISTORY (the content-addressed store). So the H2-copies M adopts at genesis ARE carried to H1 on the return swap: H1 keeps the preserved loser bytes and the index roots converge, matching the byte-identical disks. This upholds SPEC §8 (M5 reconnect head re-ship — "re-ships every head … winner from disk, losers from history") and invariant #5 (loser always preserved). The fix is a session byte-sourcing change (`resolve_outbound_bytes`): a head whose sig does not match the on-disk winner but is a genuine current index head is sourced from the CAS by content hash; a stale non-head sig is still dropped (invariant #3); a loser whose bytes are absent from local history (pre-v0.2.3 gap) ships the heads that remain and notes once (non-fatal). Files-identical + db + staging remain HARD; index-root equality and carried-loser durability are now HARD audits. |

### Tier 7 — Live-session UX: attach-state replay & transfer progress (2026-08-05)

| # | Scenario | Assertion sketch |
|---|---|---|
| 37 | Attach shows live state on a fresh connect (on-subscribe state replay) | Local link. Reproduces Jake's report: detach from a healthy connected session, `tomo attach`, and see "a mostly black screen … 'peer ○ reconnecting…'" though the session never dropped. Root cause: the TUI models connection + peer identity ONLY from `connected`/`disconnected` events, which fire at state CHANGES — a LATE subscriber never receives them. Fix (server-side, so every late client benefits): on each new events subscription the broadcaster replays the CURRENT sticky session-state (connection, then pause) **before** the live tail; the replayed records are byte-identical to live ones (a client cannot tell them apart), seeded under the same lock that publishes state changes so no live event is dropped or reordered relative to the snapshot. **(1)** A LATE `tomo events --json` subscriber's FIRST record is `connected` (schema-checked: has `peer_name`/`peer_addr`) with NO file activity provoked — pre-fix it would be a heartbeat, never a connected. **(2)** The real TUI under a **sized** pty (a python3 pty driver — `script` with piped stdin gives a 0x0 pty and blank frames) renders the "connected" segment and NEVER "reconnecting"; the neutral pre-first-event frame reads "connecting…", not the alarming "reconnecting…" (a minimal reducer `conn_known` gate). Detach (`q`) leaves the session connected + socket present. **(3)** Pause → a fresh late subscriber replays sticky `paused` (alongside `connected`); resume clears the slot so a later subscriber replays NO stale `paused`. **(4)** Stop → `tomo attach` (no tty → plain path) fails cleanly with "no running session" (no zombie-state synthesis). 3× standalone stability. Additive schema only; protocol v4 unchanged. |

| # | Scenario | Assertion sketch |
|---|---|---|
| 38 | Chunked transfer progress retires its pinned row | Local link only. Guards the TUI's in-flight `transfer` pinned row against orphaning (bug H-A): the row was retired only by a `synced`/`sent` for the path, but a completed inbound chunked assembly does not always apply-and-`synced` — a **conflict loser** (and the case-collision / content-unavailable refusals) completes assembly yet never applies, so no `synced` follows; and the last per-chunk `transfer` pulse always stops at `< total` (completion short-circuits the emit), stranding the row at ~99% forever. The fix emits a **terminal `transfer` done==total** at assembly completion — truthful (all bytes were received), independent of the apply outcome — which the reducer already treats as "retire". Over the real `tomo events --json` feed on A: **(1) H-B guard** — a chunked file *larger than the 16 MiB default send window* (many window/batch turns, exercising the SEED-PERF Phase 1 byte-window edge) lands byte-identical B→A, staging clean both sides, and a terminal `transfer` done==total appears (H-B — last-chunk/window-edge starvation — does NOT reproduce; data delivery is sound). **(2) H-A repro** — `tomo pause`, edit a >1 MiB chunked `img.bin` on BOTH sides (each versions a concurrent head), `resume` → the drain reconciles a genuine chunked conflict: A records the conflict (loser preserved in history, invariant #5), the trees converge to the one deterministic winner, and a terminal `transfer` done==total for `img.bin` STILL appears on A's feed even though the received losing manifest is never applied (no `synced`) — proving the row retires on the completion signal, not on the apply. `assert_converged` + staging clean throughout. 3× standalone stability. Unit coverage: `session::completed_assembly_emits_terminal_transfer_done_equals_total` (the emit), `tui::state::{terminal_transfer_retires_row_below_final_pulse, disconnect_clears_all_pending_transfers, sent_clears_pending_transfer}` (the reducer retirement rules). |

### Tier 8 — Bug reporter (2026-08-05)

| # | Scenario | Assertion sketch |
|---|---|---|
| 39 | `tomo bug` issue reporter | Local, network-free. `tomo bug` files against the hardcoded `jakequist/tomo` tracker; the scenario drives it with a **stub `gh`** on a scoped PATH (stub-only, absolute-shebang stub → no coreutils needed, and no real `xdg-open`/`open` exist there so the non-`--print` fallback deterministically PRINTS instead of launching a browser). **(A)** stub `gh auth status` exits `0` → `tomo bug -t T -m M` shells out to `gh issue create -R jakequist/tomo --title T --body <body>` (argv logged by the stub, asserted to carry the `---` + `tomo <version>` footer in the body) and prints the fake URL `gh` returns. **(B)** stub `auth status` exits `1` → NO `gh issue create`; falls back to a prefilled `issues/new?title=…&body=…` URL with title and body **percent-encoded** (`%0A` newlines, `%C2%B7` middle-dot footer), exit `0`. **(C)** no `gh` on PATH + `--print` → the prefilled URL is printed with the `open this to file the issue:` one-liner, exit `0`. Every case runs in a dir that **must stay project-less** — asserted no `.tomo/` is ever created (a bug report never auto-inits). Unit coverage in `bug_cmd::tests` (percent-encoding, `derive_title`, `build_issue_url`, footer, the gh-vs-URL decision ladder) and `cli::tests::bug_flag_combinations_parse`. |

### Latency/lag variants

The harness supports injecting network latency (`tc netem` on loopback, run
under the harness's netem helpers; fallback: a TCP proxy with delay). Tier 1
and Tier 2 scenarios should each also pass with 50 ms and 200 ms RTT applied.

## Definition of Done, per milestone

1. Unit/property tests written first and passing.
2. `cargo fmt --check`, `clippy -D warnings` clean.
3. The milestone's scenarios implemented and green, including lag variants
   where applicable.
4. `./scenarios/run-all.sh` fully green (no regressions).
5. `docs/SPEC.md` updated if any decision changed; dependency table updated.
