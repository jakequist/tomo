//! Byte transport for the sync session.
//!
//! The engine and session are transport-agnostic; this module supplies the
//! three transports and the shared plumbing:
//! - **local peer** (`watch --local-peer <path>`): spawn `<self> serve --stdio`
//!   with its working directory at the peer project root and speak frames over
//!   the child's stdin/stdout (roadmap M1).
//! - **stdio** (`serve --stdio`): our *own* stdin/stdout is the channel.
//! - **ssh** (`watch` with a `[remote]`): connect over SSH, bootstrap the remote
//!   binary, spawn `serve --stdio` on it, and frame over the tunneled channel
//!   (roadmap M2). The async russh machinery is confined to `tomo-transport`
//!   behind a blocking `Read`/`Write` facade, so this module treats it exactly
//!   like the local child.
//!
//! A background reader thread reassembles frames with a
//! [`tomo_proto::FrameDecoder`] and forwards decoded [`Message`]s (and terminal
//! conditions) to the session's unified channel.

use std::io::{Read, Write};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use tomo_proto::{encode, FrameDecoder, Message};

use crate::buildinfo;
use crate::error::CliError;
use crate::session::Incoming;
use crate::status::Net;

/// Live, atomically-updated network counters shared between the writer (session
/// thread) and the reader thread.
#[derive(Debug, Default)]
pub struct Counters {
    frames_sent: AtomicU64,
    frames_recv: AtomicU64,
    bytes_sent: AtomicU64,
    bytes_recv: AtomicU64,
}

impl Counters {
    /// A point-in-time snapshot for the status file.
    pub fn snapshot(&self) -> Net {
        Net {
            frames_sent: self.frames_sent.load(Ordering::Relaxed),
            frames_recv: self.frames_recv.load(Ordering::Relaxed),
            bytes_sent: self.bytes_sent.load(Ordering::Relaxed),
            bytes_recv: self.bytes_recv.load(Ordering::Relaxed),
        }
    }
}

/// The bytes-in-flight window shared between a transport's reader thread and the
/// session pump (SEED-PERF Phase 1's flow control).
///
/// The reader [`acquire`](InFlight::acquire)s a content frame's byte cost before
/// forwarding it and blocks once the outstanding total would exceed the window;
/// the pump [`release`](InFlight::release)s that cost after applying the frame.
/// A stalled receiver therefore stops draining the transport, the OS pipe / SSH
/// channel fills, and the sender's write backpressures — so the sender holds its
/// bulk backlog in `pending_sends` and a live edit shipped through the priority
/// lane reaches the peer after only a window's worth of bulk, not the whole seed
/// (invariant #3, bug B3). Non-content frames (handshake, liveness, control,
/// index exchange) cost zero and are never throttled.
///
/// A single frame larger than the window is admitted when nothing else is in
/// flight, so an oversized frame can never deadlock the stream. The window is a
/// backpressure bound, never a correctness one: the pump releases exactly what
/// the reader acquired (both sides compute the cost from the same message), and
/// [`reset`](InFlight::reset) zeroes it when a transport is abandoned.
#[derive(Debug)]
pub struct InFlight {
    outstanding: Mutex<u64>,
    freed: Condvar,
    window: u64,
}

impl InFlight {
    /// A window admitting up to `window_bytes` of outstanding content at once.
    #[must_use]
    pub fn new(window_bytes: u64) -> Self {
        Self {
            outstanding: Mutex::new(0),
            freed: Condvar::new(),
            window: window_bytes.max(1),
        }
    }

    /// Reserve `cost` bytes, blocking while the window is full (unless nothing is
    /// in flight, so an oversized single frame always proceeds). A poisoned lock
    /// is recovered in place — the counter is advisory backpressure, not state
    /// whose invariants a panicking thread could have broken.
    pub fn acquire(&self, cost: u64) {
        if cost == 0 {
            return;
        }
        let mut n = self
            .outstanding
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while *n > 0 && *n + cost > self.window {
            n = self
                .freed
                .wait(n)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
        *n += cost;
    }

    /// Return `cost` bytes to the window and wake the blocked reader. Exactly one
    /// reader thread waits on a given window, so `notify_one` suffices and avoids
    /// a thundering-herd wake on the per-frame release hot path.
    pub fn release(&self, cost: u64) {
        if cost == 0 {
            return;
        }
        let mut n = self
            .outstanding
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *n = n.saturating_sub(cost);
        drop(n);
        self.freed.notify_one();
    }

    /// Zero the counter and wake any waiter — used when a transport is abandoned
    /// (offline / pause) so a retired reader thread never blocks forever and the
    /// fresh transport starts from an empty window.
    pub fn reset(&self) {
        let mut n = self
            .outstanding
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *n = 0;
        self.freed.notify_all();
    }
}

/// The in-flight byte cost of a message for the [`InFlight`] window: the content
/// payload it carries, or zero for a control/handshake/liveness frame. The
/// reader acquires this before forwarding a frame and the pump releases the same
/// amount after applying it, so the two always agree without threading the value
/// through the channel.
#[must_use]
pub fn inflight_cost(msg: &Message) -> u64 {
    match msg {
        Message::Change {
            bytes: Some(bytes), ..
        }
        | Message::ChunkData { bytes, .. } => bytes.len() as u64,
        _ => 0,
    }
}

/// The writable half of a transport plus its counters. Owned by the session
/// thread, which is the only writer.
pub struct FrameWriter {
    writer: Box<dyn Write + Send>,
    counters: Arc<Counters>,
}

impl FrameWriter {
    /// Frame and write `msg` to the peer, updating the sent counters.
    ///
    /// # Errors
    /// [`CliError::Proto`] if the message cannot be encoded, or [`CliError::Io`]
    /// if the write or flush fails.
    pub fn send(&mut self, msg: &Message) -> Result<(), CliError> {
        let frame = encode(msg)?;
        self.writer
            .write_all(&frame)
            .map_err(|s| CliError::io("write frame", "<peer>", s))?;
        self.writer
            .flush()
            .map_err(|s| CliError::io("flush frame", "<peer>", s))?;
        self.counters.frames_sent.fetch_add(1, Ordering::Relaxed);
        self.counters
            .bytes_sent
            .fetch_add(frame.len() as u64, Ordering::Relaxed);
        Ok(())
    }

    /// Frame and write a whole batch of messages as a **single** coalesced
    /// write + flush, returning the total wire bytes emitted.
    ///
    /// De-cadencing the bulk seed path (SEED-PERF Phase 1): trickling one frame
    /// per write/flush turned every seeded file into its own syscall and — over
    /// SSH — its own channel-data packet, and on a pipe transport into its own
    /// cross-thread wakeup on the receiver. Coalescing the frames of one
    /// pump-iteration into one buffer collapses that per-file rhythm into a
    /// per-batch one. An empty batch is a no-op (no flush).
    ///
    /// # Errors
    /// [`CliError::Proto`] if any message cannot be encoded, or [`CliError::Io`]
    /// if the write or flush fails.
    pub fn send_batch(&mut self, msgs: &[Message]) -> Result<u64, CliError> {
        if msgs.is_empty() {
            return Ok(0);
        }
        let mut buf = Vec::new();
        for msg in msgs {
            buf.extend_from_slice(&encode(msg)?);
        }
        self.writer
            .write_all(&buf)
            .map_err(|s| CliError::io("write frame batch", "<peer>", s))?;
        self.writer
            .flush()
            .map_err(|s| CliError::io("flush frame batch", "<peer>", s))?;
        self.counters
            .frames_sent
            .fetch_add(msgs.len() as u64, Ordering::Relaxed);
        self.counters
            .bytes_sent
            .fetch_add(buf.len() as u64, Ordering::Relaxed);
        Ok(buf.len() as u64)
    }
}

/// A lifetime guard for a transport's underlying process/session. Dropping it
/// tears the connection down; some guards can surface a captured stderr tail.
trait Guard: Send {
    /// The remote process's captured stderr, if this transport has one.
    fn stderr_tail(&self) -> Option<String> {
        None
    }

    /// Host-key policy notes gathered during connect (SSH transport only).
    fn notes(&self) -> Vec<String> {
        Vec::new()
    }
}

/// A live transport: the send half, the reader thread handle, the liveness flag
/// that lets us retire a stale reader silently, and the connection guard whose
/// `Drop` tears the peer down.
pub struct Transport {
    /// The send half (owned by the session thread).
    pub tx: FrameWriter,
    /// Shared counters, also read by the status writer.
    pub counters: Arc<Counters>,
    reader: Option<JoinHandle<()>>,
    /// Set by the reader thread just before it exits. Joining is only safe
    /// when this is true: a reader blocked in a blocking `read()` (e.g. serve
    /// mode's stdin while the parent still holds the pipe open) never returns,
    /// and joining it deadlocks shutdown forever — turning a fatal session
    /// error into a zombie process whose error report is never printed (found
    /// via storm-test gdb stacks).
    reader_done: Arc<AtomicBool>,
    /// When cleared, the reader thread exits without emitting a terminal
    /// [`Incoming`] — used to retire a superseded transport during the SSH
    /// re-push retry without injecting a stale `PeerEof` into the new session.
    alive: Arc<AtomicBool>,
    guard: Option<Box<dyn Guard>>,
}

impl Transport {
    /// Join the reader thread if it has already finished; otherwise deactivate
    /// it and detach (process exit reaps it). NEVER blocks on a reader that is
    /// still inside a blocking `read()`.
    pub fn join_reader(&mut self) {
        if let Some(handle) = self.reader.take() {
            if self.reader_done.load(Ordering::Relaxed) {
                let _ = handle.join();
            } else {
                self.deactivate();
                drop(handle);
            }
        }
    }

    /// Mark this transport dead so its reader thread stops forwarding events.
    /// Call before dropping a transport that is being replaced.
    pub fn deactivate(&self) {
        self.alive.store(false, Ordering::Relaxed);
    }

    /// The remote process's captured stderr tail, if any (SSH transport only).
    pub fn stderr_tail(&self) -> Option<String> {
        self.guard.as_ref().and_then(|g| g.stderr_tail())
    }

    /// Host-key policy notes gathered during connect (SSH transport only).
    pub fn notes(&self) -> Vec<String> {
        self.guard.as_ref().map(|g| g.notes()).unwrap_or_default()
    }
}

/// Build a [`Transport`] from a raw reader/writer pair, spawning the reader
/// thread that forwards decoded messages to `incoming`, throttled by `inflight`.
fn build(
    reader: Box<dyn Read + Send>,
    writer: Box<dyn Write + Send>,
    guard: Option<Box<dyn Guard>>,
    incoming: &Sender<Incoming>,
    inflight: &Arc<InFlight>,
) -> Transport {
    let counters = Arc::new(Counters::default());
    let alive = Arc::new(AtomicBool::new(true));
    let reader_done = Arc::new(AtomicBool::new(false));
    let reader_handle = spawn_reader(
        reader,
        Arc::clone(&counters),
        Arc::clone(&alive),
        Arc::clone(&reader_done),
        incoming.clone(),
        Arc::clone(inflight),
    );
    Transport {
        tx: FrameWriter {
            writer,
            counters: Arc::clone(&counters),
        },
        counters,
        reader: Some(reader_handle),
        reader_done,
        alive,
        guard,
    }
}

/// The stdio transport used by `serve --stdio`: our own stdin/stdout is the wire.
pub fn stdio(incoming: &Sender<Incoming>, inflight: &Arc<InFlight>) -> Transport {
    build(
        Box::new(std::io::stdin()),
        Box::new(std::io::stdout()),
        None,
        incoming,
        inflight,
    )
}

/// The local-peer transport used by `watch --local-peer <path>`: spawn
/// `<self> serve --stdio` rooted at `peer_path` and frame over its stdio.
///
/// # Errors
/// [`CliError::Message`] if the current executable cannot be located or the
/// child's pipes cannot be captured; [`CliError::Io`] if the spawn fails.
pub fn local_peer(
    peer_path: &std::path::Path,
    incoming: &Sender<Incoming>,
    inflight: &Arc<InFlight>,
) -> Result<Transport, CliError> {
    let exe = std::env::current_exe()
        .map_err(|e| CliError::msg(format!("cannot locate the tomo executable: {e}")))?;

    let mut cmd = Command::new(&exe);
    cmd.arg("serve")
        .arg("--stdio")
        .current_dir(peer_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        // Capture (not inherit) the child's stderr so a startup failure — e.g.
        // watch-limit exhaustion, or a held session lock — can be surfaced and
        // deduped by the session exactly like the SSH transport's stderr tail.
        // In normal operation `serve` writes nothing to stderr (it logs to
        // `.tomo/logs/serve.log`), so nothing is lost.
        .stderr(Stdio::piped());
    // Debug-only test hook: forward `TOMO_TEST_FORCE_PEER_WATCH_ERROR` to the
    // serve child as `TOMO_TEST_FORCE_WATCH_ERROR` (mirroring how TOMO_PEER_NAME
    // travels to the served process) so a scenario can force the SERVE side's
    // watcher to fail without also tripping this initiator's own watcher.
    #[cfg(debug_assertions)]
    if let Some(v) = std::env::var_os("TOMO_TEST_FORCE_PEER_WATCH_ERROR") {
        cmd.env("TOMO_TEST_FORCE_WATCH_ERROR", v);
    }

    let mut child = cmd
        .spawn()
        .map_err(|s| CliError::io("spawn local peer", &exe, s))?;

    let child_stdin = child
        .stdin
        .take()
        .ok_or_else(|| CliError::msg("failed to capture local peer stdin"))?;
    let child_stdout = child
        .stdout
        .take()
        .ok_or_else(|| CliError::msg("failed to capture local peer stdout"))?;
    let child_stderr = child
        .stderr
        .take()
        .ok_or_else(|| CliError::msg("failed to capture local peer stderr"))?;
    let stderr_tail = spawn_stderr_drain(child_stderr);

    Ok(build(
        Box::new(child_stdout),
        Box::new(child_stdin),
        Some(Box::new(ChildGuard { child, stderr_tail })),
        incoming,
        inflight,
    ))
}

/// The captured tail of a local-peer child's stderr, drained on a background
/// thread. `done` flips true when the child closes stderr (i.e. it exited); a
/// reader blocks on `cv` until then so a disconnect surfacing path sees the
/// child's *complete* dying words, not a partial racy snapshot (which otherwise
/// makes a persistent startup failure alternate between "captured" and "missed"
/// across reconnect cycles, defeating the print-once dedup).
#[derive(Default)]
struct StderrCapture {
    inner: Mutex<StderrState>,
    cv: Condvar,
}

#[derive(Default)]
struct StderrState {
    buf: Vec<u8>,
    done: bool,
}

/// How long [`StderrCapture::tail`] waits for the child's stderr to reach EOF
/// before returning what it has. A local child that closed stdout (the trigger
/// for reading this) is exiting, so EOF is imminent and this bound is only a
/// safety net against a wedged shutdown.
const STDERR_EOF_WAIT: Duration = Duration::from_secs(2);

impl StderrCapture {
    /// The captured tail as a lossy string once stderr has reached EOF (bounded
    /// wait), or `None` when nothing was captured.
    fn tail(&self) -> Option<String> {
        let deadline = Instant::now() + STDERR_EOF_WAIT;
        let mut g = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while !g.done {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            let (ng, timed_out) = self
                .cv
                .wait_timeout(g, remaining)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            g = ng;
            if timed_out.timed_out() {
                break;
            }
        }
        let tail = String::from_utf8_lossy(&g.buf).into_owned();
        if tail.trim().is_empty() {
            None
        } else {
            Some(tail)
        }
    }
}

/// Drain a local-peer child's stderr into a bounded, shared [`StderrCapture`] on
/// a background thread, signalling EOF so a reader can wait for the complete
/// tail. Mirrors the SSH transport's captured stderr tail so the session's
/// disconnect surfacing/dedup path is uniform across transports.
fn spawn_stderr_drain(mut stderr: std::process::ChildStderr) -> Arc<StderrCapture> {
    /// Cap the retained stderr so a chatty child cannot grow this unbounded.
    const CAP: usize = 16 * 1024;
    let cap = Arc::new(StderrCapture::default());
    let sink = Arc::clone(&cap);
    std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        loop {
            match stderr.read(&mut buf) {
                Ok(0) | Err(_) => {
                    let mut g = sink
                        .inner
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    g.done = true;
                    drop(g);
                    sink.cv.notify_all();
                    break;
                }
                Ok(n) => {
                    let mut g = sink
                        .inner
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    g.buf.extend_from_slice(&buf[..n]);
                    if g.buf.len() > CAP {
                        let start = g.buf.len() - CAP;
                        g.buf.drain(..start);
                    }
                }
            }
        }
    });
    cap
}

/// Everything needed to (re)establish the SSH transport, kept so the session can
/// re-run the bootstrap with `force_push` on a version-mismatch retry.
#[derive(Debug, Clone)]
pub struct SshParams {
    /// The `user@host[:port]` target.
    pub target: String,
    /// The remote project-root path.
    pub remote_path: String,
    /// SSH auth / host-key options.
    pub opts: tomo_transport::SshOpts,
    /// The effective local version (feeds both bootstrap naming and `Hello`).
    pub version: String,
}

impl SshParams {
    /// Build the SSH parameters for a configured `[remote]`, resolving the local
    /// user's `~/.ssh` (keys, `known_hosts`) and login name from the environment.
    ///
    /// Identity keys are tried after ssh-agent in this order: the recorded
    /// `--identity` (if any), then the `IdentityFile`s that `~/.ssh/config`
    /// declares for the target host, then the built-in `id_ed25519`/`id_rsa`
    /// defaults. This lets `tomo` authenticate wherever the user's own `ssh`
    /// already can (e.g. a global or `Host`-scoped `IdentityFile`), instead of
    /// only the two default names — the common reason `tomo connect` failed on a
    /// machine where `ssh` succeeded.
    ///
    /// # Errors
    /// [`CliError::Message`] if `$HOME` is unset (there is nowhere to find SSH
    /// keys or `known_hosts`).
    pub fn from_remote(remote: &tomo_config::Remote) -> Result<Self, CliError> {
        let home = std::env::var_os("HOME")
            .map(std::path::PathBuf::from)
            .ok_or_else(|| {
                CliError::msg(
                    "cannot locate the home directory ($HOME is unset) to find SSH keys and \
                     known_hosts",
                )
            })?;
        // Falls back to an empty name; it is only consulted when the target
        // omits `user@`, and an empty user makes russh use the login default.
        let user = std::env::var("USER")
            .or_else(|_| std::env::var("LOGNAME"))
            .unwrap_or_default();
        let mut opts = tomo_transport::SshOpts::new(&home, &user);
        opts.identity_files = Self::resolve_identity_files(remote, &home, &opts.identity_files);
        Ok(SshParams {
            target: remote.host.clone(),
            remote_path: remote.path.clone(),
            opts,
            version: buildinfo::binary_version(),
        })
    }

    /// Assemble the ordered, de-duplicated identity-file list: the recorded
    /// `--identity` first, then any `~/.ssh/config` `IdentityFile`s for the
    /// target host, then the built-in `defaults`. Reading `~/.ssh/config` is
    /// best-effort — a missing or unreadable file simply contributes nothing, so
    /// auth still falls back to agent + defaults.
    fn resolve_identity_files(
        remote: &tomo_config::Remote,
        home: &std::path::Path,
        defaults: &[std::path::PathBuf],
    ) -> Vec<std::path::PathBuf> {
        // The config `Host` patterns match on the bare hostname; strip any
        // `user@`/`:port`. If the target does not parse, match on it verbatim.
        let host = tomo_transport::HostSpec::parse(&remote.host)
            .map_or_else(|_| remote.host.clone(), |spec| spec.host);

        let mut ordered: Vec<std::path::PathBuf> = Vec::new();
        if let Some(id) = &remote.identity {
            ordered.push(expand_tilde(id, home));
        }
        let config_path = home.join(".ssh").join("config");
        if let Ok(content) = std::fs::read_to_string(&config_path) {
            ordered.extend(tomo_transport::identity_files_for(&content, &host, home));
        }
        ordered.extend_from_slice(defaults);

        // De-duplicate, preserving first-seen order (agent-then-keys semantics
        // mean the first working key wins, so order matters).
        let mut seen = std::collections::HashSet::new();
        ordered.retain(|p| seen.insert(p.clone()));
        ordered
    }
}

/// Describe the endpoint the target resolves to through `~/.ssh/config`, for the
/// connect log line — e.g. `vm1 (10.0.0.71 via p1)`, or just `vm1` when nothing
/// was rewritten and there are no jumps. Resolution failures fall back to the
/// bare target (the connect attempt then surfaces the real error).
pub fn describe_route(params: &SshParams) -> String {
    tomo_transport::resolve_route(&params.target, &params.opts)
        .map_or_else(|_| params.target.clone(), |r| r.describe())
}

/// This machine's hostname, for the `TOMO_PEER_NAME` prepended to the remote
/// `serve` command (agent-context feature). Dependency-free and best-effort,
/// tried in order: the `HOSTNAME` environment variable, then Linux's
/// `/proc/sys/kernel/hostname`, then the `hostname` command (covers macOS). Any
/// candidate is run through [`sanitize_hostname`]; `None` is returned when none
/// yields a usable name.
fn local_hostname() -> Option<String> {
    // 1. The environment (exported by many interactive shells).
    if let Some(name) = std::env::var("HOSTNAME")
        .ok()
        .and_then(|s| sanitize_hostname(&s))
    {
        return Some(name);
    }
    // 2. Linux kernel hostname (no subprocess).
    if let Some(name) = std::fs::read_to_string("/proc/sys/kernel/hostname")
        .ok()
        .and_then(|s| sanitize_hostname(&s))
    {
        return Some(name);
    }
    // 3. The `hostname` command (portable fallback, e.g. macOS).
    if let Ok(out) = std::process::Command::new("hostname").output() {
        if out.status.success() {
            if let Some(name) = sanitize_hostname(&String::from_utf8_lossy(&out.stdout)) {
                return Some(name);
            }
        }
    }
    None
}

/// Trim and validate a raw hostname candidate: strip surrounding whitespace and
/// reject it entirely if any character is a control character or would be unsafe
/// in a shell word. Hostnames are alphanumerics, dots, and hyphens (RFC 1123)
/// plus, defensively, `_` and `:` (IPv6-ish), so anything else means the source
/// gave us garbage and we prefer `None` to a mangled value. Belt-and-suspenders:
/// the value is `shell_quote`d before it reaches the wire regardless.
fn sanitize_hostname(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 253 {
        return None;
    }
    let ok = trimmed
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ':'));
    ok.then(|| trimmed.to_owned())
}

/// Expand a leading `~/` (or a bare `~`) in a user-supplied path against `home`.
/// Other paths are returned unchanged.
fn expand_tilde(path: &str, home: &std::path::Path) -> std::path::PathBuf {
    if let Some(rest) = path.strip_prefix("~/") {
        home.join(rest)
    } else if path == "~" {
        home.to_path_buf()
    } else {
        std::path::PathBuf::from(path)
    }
}

/// Connect over SSH, bootstrap the remote binary (pushing when needed), spawn
/// `serve --stdio`, and wrap the tunneled channel as a [`Transport`].
///
/// `force_push` re-pushes even on an exact version match (used by the retry).
/// Returns the transport and the bootstrap report so the caller can summarize
/// what happened (pushed vs reused, triple, dev substitution).
///
/// # Errors
/// Any [`CliError::Transport`] from connect, auth, host-key verification,
/// bootstrap, or the remote spawn.
pub fn ssh(
    params: &SshParams,
    incoming: &Sender<Incoming>,
    inflight: &Arc<InFlight>,
    force_push: bool,
) -> Result<(Transport, tomo_transport::BootstrapReport), CliError> {
    let session = tomo_transport::SshSession::connect(&params.target, &params.opts)?;
    // Resolve a leading `~` in the remote path against the remote home (SFTP
    // realpath) before any mkdir/bootstrap/serve-spawn. A non-`~` path is
    // returned unchanged with no extra round-trip.
    let remote_path = session.expand_remote_path(&params.remote_path)?;
    let report = session.bootstrap(
        &remote_path,
        buildinfo::BUILD_TARGET,
        &params.version,
        force_push,
        buildinfo::DEV_BUILD,
    )?;
    // Export this machine's hostname to the remote `serve` as TOMO_PEER_NAME so
    // it can record who is on the other end (agent-context feature). Best-effort:
    // an undeterminable hostname simply leaves the serving side's peer.name null.
    let peer_name = local_hostname();
    let channel = session.spawn_remote(&remote_path, report.binary_rel(), peer_name.as_deref())?;
    let (reader, writer, guard) = channel.into_parts();
    let transport = build(
        Box::new(reader),
        Box::new(writer),
        Some(Box::new(SshGuard(guard))),
        incoming,
        inflight,
    );
    Ok((transport, report))
}

/// Spawn the reader thread: read bytes, reassemble frames, forward each decoded
/// [`Message`] as [`Incoming::Message`]; on EOF send [`Incoming::PeerEof`], and
/// on a fatal framing error send [`Incoming::ProtoError`]. A cleared `alive`
/// flag suppresses the terminal signal so a retired transport stays silent.
fn spawn_reader(
    reader: Box<dyn Read + Send>,
    counters: Arc<Counters>,
    alive: Arc<AtomicBool>,
    reader_done: Arc<AtomicBool>,
    incoming: Sender<Incoming>,
    inflight: Arc<InFlight>,
) -> JoinHandle<()> {
    std::thread::spawn(move || {
        read_loop(reader, &counters, &alive, &incoming, &inflight);
        // Joining is only safe once this is set (see Transport::join_reader).
        reader_done.store(true, Ordering::Relaxed);
    })
}

fn read_loop(
    mut reader: Box<dyn Read + Send>,
    counters: &Counters,
    alive: &AtomicBool,
    incoming: &Sender<Incoming>,
    inflight: &InFlight,
) {
    {
        let mut decoder = FrameDecoder::new();
        // Heap-allocated read buffer (a large on-stack array trips clippy and
        // needlessly grows the thread's stack frame).
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            let n = match reader.read(&mut buf) {
                Ok(0) => {
                    if alive.load(Ordering::Relaxed) {
                        let _ = incoming.send(Incoming::PeerEof);
                    }
                    return;
                }
                Ok(n) => n,
                Err(e) => {
                    if alive.load(Ordering::Relaxed) {
                        let _ = incoming.send(Incoming::ProtoError(format!("transport read: {e}")));
                    }
                    return;
                }
            };
            counters.bytes_recv.fetch_add(n as u64, Ordering::Relaxed);
            decoder.push(&buf[..n]);
            loop {
                match decoder.next() {
                    Ok(Some(msg)) => {
                        counters.frames_recv.fetch_add(1, Ordering::Relaxed);
                        // Reserve this content frame's bytes in the window BEFORE
                        // forwarding it: once a slow receiver has a window's worth
                        // un-applied, this blocks, the reader stops draining the
                        // transport, and the sender backpressures (SEED-PERF Phase
                        // 1, bug B3). The pump releases the same bytes after apply.
                        inflight.acquire(inflight_cost(&msg));
                        if !alive.load(Ordering::Relaxed)
                            || incoming.send(Incoming::Message(msg)).is_err()
                        {
                            return; // retired or session gone
                        }
                    }
                    Ok(None) => break,
                    Err(e) => {
                        if alive.load(Ordering::Relaxed) {
                            let _ = incoming.send(Incoming::ProtoError(e.to_string()));
                        }
                        return;
                    }
                }
            }
        }
    }
}

/// Owns the spawned local-peer child and reaps it on drop (invariant: `watch`
/// kills its child when it exits). Also holds the bounded tail of the child's
/// captured stderr, so a startup failure is surfaced to the session.
struct ChildGuard {
    child: Child,
    stderr_tail: Arc<StderrCapture>,
}

impl Guard for ChildGuard {
    fn stderr_tail(&self) -> Option<String> {
        self.stderr_tail.tail()
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        // The child may already have exited; ignore errors.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Owns the SSH session, runtime, and bridge tasks for the SSH transport;
/// dropping it tears the session down (its own `Drop`). Also surfaces the
/// remote process's captured stderr for error reporting.
struct SshGuard(tomo_transport::RemoteGuard);

impl Guard for SshGuard {
    fn stderr_tail(&self) -> Option<String> {
        let tail = self.0.stderr_tail();
        if tail.trim().is_empty() {
            None
        } else {
            Some(tail)
        }
    }

    fn notes(&self) -> Vec<String> {
        self.0.notes().to_vec()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_hostname_accepts_normal_names() {
        assert_eq!(sanitize_hostname("  mac-01  ").as_deref(), Some("mac-01"));
        assert_eq!(
            sanitize_hostname("build.example.com\n").as_deref(),
            Some("build.example.com")
        );
        assert_eq!(sanitize_hostname("host_1").as_deref(), Some("host_1"));
    }

    #[test]
    fn sanitize_hostname_rejects_empty_and_hostile() {
        assert!(sanitize_hostname("").is_none());
        assert!(sanitize_hostname("   ").is_none());
        // A shell-metacharacter payload is rejected outright (and would be quoted
        // anyway before reaching the wire).
        assert!(sanitize_hostname("a b'; rm -rf /").is_none());
        assert!(sanitize_hostname("has space").is_none());
        assert!(sanitize_hostname("bad$(cmd)").is_none());
        // Absurdly long → rejected.
        assert!(sanitize_hostname(&"x".repeat(300)).is_none());
    }
}
