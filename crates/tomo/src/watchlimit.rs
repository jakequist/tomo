//! Detection and remediation guidance for filesystem watch-limit exhaustion.
//!
//! When the OS refuses to register more filesystem watches — on Linux the
//! inotify backend maps `ENOSPC` (per-user `max_user_watches` /
//! `max_user_instances` exhausted) to `notify::ErrorKind::MaxFilesWatch`, which
//! renders as `"OS file watch limit reached."` — a bare error is not actionable.
//! This module turns that failure into platform-specific, copy-pasteable
//! remediation.
//!
//! Two detection surfaces exist, both here so the policy lives in one place:
//! - **Serving/local side**, where the watcher actually failed: a *typed* check
//!   over [`tomo_watch::WatchError`] (primary: `notify::ErrorKind::MaxFilesWatch`;
//!   fallback: a Display string-match) drives [`guidance_for_watch_error`], which
//!   generates the remedy for *this* machine's platform (the side that failed
//!   knows its own OS). The text then travels to the initiator as captured
//!   stderr, exactly like any other remote startup error.
//! - **Initiator side**, which only sees the peer's failure as captured text:
//!   [`classify_remote_failure`] recognises a *persistent* startup failure so the
//!   session can dedupe the repeated report and climb its reconnect back-off
//!   instead of storming the peer every few seconds.
//!
//! The formatting is a pure function ([`watch_limit_guidance`]); the only I/O is
//! the thin [`read_inotify_limits`] shim, so the guidance is unit-tested without
//! touching the real OS or a machine-global sysctl.

use tomo_watch::WatchError;

/// The rendered substring `notify` uses for an exhausted watch limit
/// (`notify::ErrorKind::MaxFilesWatch`). Matched as a fallback when the typed
/// kind is unavailable — e.g. the error already crossed the wire as text, or a
/// backend surfaced the same condition as an opaque `Generic`.
const WATCH_LIMIT_MARKER: &str = "OS file watch limit reached";

/// The watch count we recommend raising to — the community-standard value, and
/// the one `notify`'s own docs cite.
const RECOMMENDED_WATCHES: u64 = 524_288;

/// The host platform whose watch-limit remedy applies. Kept small and explicit
/// so [`watch_limit_guidance`] stays a pure function of its inputs.
// `Platform::current` constructs `Macos`/`Other` only under their target-OS
// `cfg`, so a Linux build (which cannot exercise those arms) sees them as dead;
// they are live on the respective targets and in the pure unit tests.
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Platform {
    /// Linux — inotify, with `/proc/sys/fs/inotify/*` limits to raise.
    Linux,
    /// macOS — `FSEvents` (rarely per-watch-limited) or kqueue file descriptors.
    Macos,
    /// Any other platform — a generic message.
    Other,
}

impl Platform {
    /// The platform this binary was built for (the thin `cfg` shim over the pure
    /// guidance function).
    #[must_use]
    pub fn current() -> Self {
        #[cfg(target_os = "linux")]
        {
            Platform::Linux
        }
        #[cfg(target_os = "macos")]
        {
            Platform::Macos
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            Platform::Other
        }
    }
}

/// Whether a [`WatchError`] is filesystem watch-limit exhaustion.
///
/// The primary signal is the **typed** `notify::ErrorKind::MaxFilesWatch`
/// (robust across path and locale rendering); a Display string-match on
/// [`WATCH_LIMIT_MARKER`] is the fallback for a backend that surfaces the same
/// condition without the typed kind.
#[must_use]
pub fn is_watch_limit(err: &WatchError) -> bool {
    match err {
        WatchError::Backend(e) => {
            matches!(e.kind, notify::ErrorKind::MaxFilesWatch)
                || e.to_string().contains(WATCH_LIMIT_MARKER)
        }
        _ => false,
    }
}

/// If `err` is watch-limit exhaustion, return the full user-facing message — the
/// backend error followed by this platform's remedy — for the CLI to render.
///
/// On the serving side the CLI's rendered stderr is captured by the initiator's
/// transport, so this guidance travels back to the operator unchanged; locally
/// it prints directly. Returns `None` for any other watcher error (which
/// propagates unchanged).
#[must_use]
pub fn guidance_for_watch_error(err: &WatchError) -> Option<String> {
    if !is_watch_limit(err) {
        return None;
    }
    let platform = Platform::current();
    let (watches, instances) = match platform {
        Platform::Linux => read_inotify_limits(),
        Platform::Macos | Platform::Other => (None, None),
    };
    // `err` already renders as "filesystem watcher backend failed: OS file watch
    // limit reached. about [...]", so we do not re-prefix it.
    Some(format!(
        "{err}\n\n{}",
        watch_limit_guidance(platform, watches, instances)
    ))
}

/// Produce the platform-specific remediation for a watch-limit failure.
///
/// Pure: the current-limit numbers are read by [`read_inotify_limits`] and
/// passed in, so this renders deterministically and is unit-tested without
/// touching `/proc`. `None` limits render as `unknown`.
#[must_use]
pub fn watch_limit_guidance(
    platform: Platform,
    current_watches: Option<u64>,
    current_instances: Option<u64>,
) -> String {
    match platform {
        Platform::Linux => linux_guidance(current_watches, current_instances),
        Platform::Macos => MACOS_GUIDANCE.to_owned(),
        Platform::Other => OTHER_GUIDANCE.to_owned(),
    }
}

/// The Linux inotify remedy: show the current limits, then copy-pasteable
/// commands to raise the per-user watch limit immediately and persist it.
fn linux_guidance(current_watches: Option<u64>, current_instances: Option<u64>) -> String {
    let show = |v: Option<u64>| v.map_or_else(|| "unknown".to_owned(), |n| n.to_string());
    format!(
        "the filesystem watch limit was reached: the OS ran out of inotify watches, so Tomo \
         cannot watch this tree for changes.\n\
         \n\
         current limits on this machine:\n  \
         fs.inotify.max_user_watches   = {watches}\n  \
         fs.inotify.max_user_instances = {instances}\n\
         \n\
         raise the per-user watch limit (takes effect immediately):\n  \
         sudo sysctl fs.inotify.max_user_watches={rec}\n\
         \n\
         persist it across reboots:\n  \
         echo 'fs.inotify.max_user_watches={rec}' | sudo tee /etc/sysctl.d/60-tomo.conf\n\
         \n\
         note: large dependency trees (e.g. node_modules) consume watches even when ignored \
         from sync — a fix for that is landing separately.",
        watches = show(current_watches),
        instances = show(current_instances),
        rec = RECOMMENDED_WATCHES,
    )
}

/// The macOS remedy — one honest sentence. `FSEvents` (the default backend) rarely
/// hits a per-watch limit; a limit failure there is almost always a
/// file-descriptor cap surfaced via kqueue, so we point at `ulimit`/launchctl.
const MACOS_GUIDANCE: &str =
    "the filesystem watch limit was reached: on macOS Tomo watches via FSEvents, which rarely \
     hits a per-watch limit — if this was instead a file-descriptor limit (\"too many open \
     files\"), raise it for this shell with `ulimit -n 4096`, or set a persistent \
     `limit maxfiles` via launchctl.";

/// The fallback remedy for any other platform.
const OTHER_GUIDANCE: &str =
    "the filesystem watch limit was reached: the OS refused to register more file watches. \
     Consult your platform's documentation for raising the per-process/user file-watch or \
     file-descriptor limit.";

/// Read the current inotify limits from `/proc` (Linux).
///
/// Best-effort and thin by design: any read or parse failure yields `None` for
/// that value so the guidance still renders (as `unknown`). All formatting lives
/// in the pure [`watch_limit_guidance`].
#[must_use]
pub fn read_inotify_limits() -> (Option<u64>, Option<u64>) {
    (
        read_proc_u64("/proc/sys/fs/inotify/max_user_watches"),
        read_proc_u64("/proc/sys/fs/inotify/max_user_instances"),
    )
}

/// Read a single unsigned integer from a `/proc` file, or `None` on any failure.
fn read_proc_u64(path: &str) -> Option<u64> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
}

/// A peer's serve-startup failure, as classified from its captured stderr on the
/// initiator side (which has only the rendered text, not the typed error).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteFailure {
    /// Watch-limit exhaustion — persistent until the operator raises the limit.
    WatchLimit,
    /// The peer refused because its own session lock is held (a not-yet-dead
    /// previous serve, or a genuine second session) — persistent until that
    /// process exits.
    LockHeld,
    /// Anything else — treated as transient (a fresh reconnect may succeed).
    Transient,
}

impl RemoteFailure {
    /// Whether repeated fast reconnects are futile — warranting a printed remedy,
    /// a deduped repeat, and a climbing back-off rather than storming the peer.
    #[must_use]
    pub fn is_persistent(self) -> bool {
        matches!(self, RemoteFailure::WatchLimit | RemoteFailure::LockHeld)
    }
}

/// Classify a peer's captured startup-failure text (its rendered stderr).
#[must_use]
pub fn classify_remote_failure(text: &str) -> RemoteFailure {
    if text.contains(WATCH_LIMIT_MARKER) {
        RemoteFailure::WatchLimit
    } else if text.contains("already running") {
        RemoteFailure::LockHeld
    } else {
        RemoteFailure::Transient
    }
}

/// Construct the exact `notify`-shaped watch-limit error the inotify backend
/// produces on `ENOSPC` (`ErrorKind::MaxFilesWatch` with the offending path).
///
/// Used only by the `TOMO_TEST_FORCE_WATCH_ERROR` debug hook so scenario 40 can
/// exercise the real detection + guidance + back-off path without exhausting a
/// machine-global inotify sysctl. Compiled out of release builds entirely.
#[cfg(debug_assertions)]
#[must_use]
pub fn forced_watch_limit_error() -> WatchError {
    let err = notify::Error::new(notify::ErrorKind::MaxFilesWatch).add_path(
        std::path::PathBuf::from("<forced by TOMO_TEST_FORCE_WATCH_ERROR>"),
    );
    WatchError::Backend(err)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn linux_guidance_shows_both_limits_and_commands() {
        let g = watch_limit_guidance(Platform::Linux, Some(8192), Some(128));
        assert!(g.contains("fs.inotify.max_user_watches   = 8192"));
        assert!(g.contains("fs.inotify.max_user_instances = 128"));
        // The immediate raise and the persist line, copy-pasteable and verbatim.
        assert!(g.contains("sudo sysctl fs.inotify.max_user_watches=524288"));
        assert!(g.contains(
            "echo 'fs.inotify.max_user_watches=524288' | sudo tee /etc/sysctl.d/60-tomo.conf"
        ));
        // The ignored-tree caveat, phrased as agreed.
        assert!(g.contains("consume watches even when ignored"));
    }

    #[test]
    fn linux_guidance_renders_unknown_for_missing_limits() {
        let g = watch_limit_guidance(Platform::Linux, None, None);
        assert!(g.contains("fs.inotify.max_user_watches   = unknown"));
        assert!(g.contains("fs.inotify.max_user_instances = unknown"));
        // Still emits the actionable command even without the current numbers.
        assert!(g.contains("sudo sysctl fs.inotify.max_user_watches=524288"));
    }

    #[test]
    fn macos_guidance_is_one_honest_sentence() {
        let g = watch_limit_guidance(Platform::Macos, None, None);
        assert!(g.contains("FSEvents"));
        assert!(g.contains("ulimit -n"));
        // Exactly one sentence-ending period (no inotify commands).
        assert!(!g.contains("sysctl"));
        assert_eq!(g.matches(". ").count() + usize::from(g.ends_with('.')), 1);
    }

    #[test]
    fn other_guidance_is_generic() {
        let g = watch_limit_guidance(Platform::Other, Some(1), Some(2));
        assert!(!g.contains("sysctl"));
        assert!(!g.contains("FSEvents"));
        assert!(g.contains("file watches"));
    }

    #[test]
    fn detects_watch_limit_by_typed_kind() {
        let err = WatchError::Backend(notify::Error::new(notify::ErrorKind::MaxFilesWatch));
        assert!(is_watch_limit(&err));
        // A different backend kind is not a watch-limit failure.
        let other = WatchError::Backend(notify::Error::generic("some other backend error"));
        assert!(!is_watch_limit(&other));
        // Non-backend variants are never watch-limit.
        assert!(!is_watch_limit(&WatchError::Overflow));
    }

    #[test]
    fn detects_watch_limit_by_string_fallback() {
        // A backend that renders the marker without the typed kind still matches.
        let err = WatchError::Backend(notify::Error::generic(
            "OS file watch limit reached. about [\"/x\"]",
        ));
        assert!(is_watch_limit(&err));
    }

    #[test]
    fn guidance_for_watch_error_wraps_backend_message() {
        let err = WatchError::Backend(
            notify::Error::new(notify::ErrorKind::MaxFilesWatch)
                .add_path(std::path::PathBuf::from("/proj/node_modules")),
        );
        let msg = guidance_for_watch_error(&err).expect("watch-limit yields guidance");
        // The original backend rendering is preserved ahead of the remedy.
        assert!(msg.contains("filesystem watcher backend failed"));
        assert!(msg.contains("OS file watch limit reached"));
        // A non-watch-limit error yields no guidance.
        assert!(guidance_for_watch_error(&WatchError::Overflow).is_none());
    }

    #[test]
    fn classifies_remote_failures() {
        assert_eq!(
            classify_remote_failure("error: filesystem watcher backend failed: OS file watch limit reached. about [\"/x\"]"),
            RemoteFailure::WatchLimit
        );
        assert_eq!(
            classify_remote_failure(
                "error: another tomo session is already running for this project"
            ),
            RemoteFailure::LockHeld
        );
        assert_eq!(
            classify_remote_failure("error: connection refused"),
            RemoteFailure::Transient
        );
        assert!(RemoteFailure::WatchLimit.is_persistent());
        assert!(RemoteFailure::LockHeld.is_persistent());
        assert!(!RemoteFailure::Transient.is_persistent());
    }

    #[cfg(debug_assertions)]
    #[test]
    fn forced_error_is_detected_as_watch_limit() {
        assert!(is_watch_limit(&forced_watch_limit_error()));
        assert!(guidance_for_watch_error(&forced_watch_limit_error()).is_some());
    }
}
