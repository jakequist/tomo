//! The live watcher adapter: `notify` → [`RawEvent`] → canonicalize → resolve.
//!
//! This module is deliberately **thin**. All the interesting logic lives in the
//! pure [`crate::canon`] canonicalizer and the [`crate::sig`] resolver; here we
//! only translate `notify`'s event vocabulary into [`RawEvent`]s, plumb them
//! through, and forward the results on a channel. The one piece of real logic —
//! the `notify::Event` → [`RawEvent`] mapping — is itself a pure function
//! ([`map_event`]) and is unit-tested with constructed events. The live watcher
//! end-to-end is covered by `scenarios/`, never by unit tests against a real
//! filesystem (per `CLAUDE.md`).

use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;

use crate::canon::{Canonicalizer, PendingChange, RawEvent, RawKind};
use crate::error::WatchError;
use notify::event::{CreateKind, MetadataKind, ModifyKind, RemoveKind, RenameMode};
use notify::{Event, EventKind, RecursiveMode, Watcher as _};
use tomo_config::{Config, PathClass};

/// What the watcher delivers to its consumer.
///
/// A stream of [`WatchSignal::Change`]s interrupted, on watcher overflow, by a
/// [`WatchSignal::NeedsRescan`] the caller answers with [`crate::scan_diff`].
/// Making the "rescan" a first-class signal (rather than a returned error) is
/// what lets the sync loop recover from dropped events without tearing down the
/// watch (`docs/SPEC.md` §5.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WatchSignal {
    /// A filtered, canonicalized change whose content has NOT been hashed yet.
    ///
    /// The consumer resolves it (stat + hash via [`crate::resolve`]) on its own
    /// thread at processing time. Resolving here, on the watcher thread, would
    /// capture a signature that races the consumer's own subsequent writes: a
    /// stale sig arriving after the consumer's echo journal has moved on is
    /// indistinguishable from a genuine local edit, and fabricated phantom
    /// versions + spurious conflicts under apply storms (storm-test finding).
    /// Deferring the hash to the consumer's thread makes "sig reflects every
    /// write processed so far" a thread-ordering guarantee, not a race.
    Pending(PendingChange),
    /// The event stream lost integrity (overflow, or a backend error); the
    /// caller should run a full [`crate::scan_diff`] to reconcile.
    NeedsRescan,
}

/// A running filesystem watch. Dropping it stops watching cleanly.
///
/// Start one with [`Watcher::start`].
///
/// # Backend asymmetry (why this type is `cfg`-split)
/// The two supported backends establish watches on fundamentally different cost
/// models, so Tomo drives them differently:
///
/// - **Linux / inotify**: a recursive watch costs **one kernel watch per
///   directory** in the subtree, and `notify`'s recursive mode walks *every*
///   descendant unconditionally — so a single `node_modules` (100k+ dirs) can
///   exhaust `fs.inotify.max_user_watches`, even though every event from it is
///   later discarded as ignored. `notify` offers no recursion filter (verified
///   against notify 8.2's `add_watch`, which `WalkDir`s the whole tree). Tomo
///   therefore manages its **own** walk here: it watches each non-ignored
///   directory *non-recursively* and never descends into an [`PathClass::Ignored`]
///   subtree ([`should_watch_dir`]). New directories are watched (and rescanned)
///   as they appear unless ignored; a fresh `node_modules` is pruned on the spot,
///   so no watch is ever spent on it. Because `notify` will **not** auto-recurse
///   under a non-recursive watch, a dedicated manager thread owns the backend and
///   adds the new-directory watches itself (calling `watch()` from inside the
///   event callback would deadlock inotify's single event-loop thread).
///
/// - **macOS / `FSEvents`**: a recursive subtree watch is a single, subtree-cheap
///   registration with **no per-directory cost**, so there is nothing to gain
///   from a manual walk. Tomo keeps the recursive mode there and filters the
///   (already cheap) event stream downstream in the canonicalizer.
///
/// Both backends deliver the identical [`WatchSignal`] stream; only the
/// establishment strategy differs.
#[derive(Debug)]
pub struct Watcher {
    // Linux: the manager thread owns the `notify` backend (so it can add
    // per-directory watches as new dirs appear). `shutdown` tells it to stop —
    // it then drops the backend (unregistering every watch, joining the backend
    // thread) and exits. `Drop` sends the signal and joins the manager.
    #[cfg(target_os = "linux")]
    shutdown: std::sync::mpsc::Sender<ManagerMsg>,
    #[cfg(target_os = "linux")]
    manager: Option<std::thread::JoinHandle<()>>,
    // Non-Linux (macOS/FSEvents): the recursive backend is held directly. When
    // dropped, `notify`'s own `Drop` unregisters the watch and joins its thread.
    #[cfg(not(target_os = "linux"))]
    _inner: notify::RecommendedWatcher,
    /// Directories watched at startup. On Linux this is the ignore-aware
    /// established count; on macOS it is `1` (the single recursive subtree watch).
    watched_dirs: usize,
    /// Directories skipped at startup because they classified
    /// [`PathClass::Ignored`] (Linux only; `0` on macOS, which filters events
    /// downstream instead).
    skipped_dirs: usize,
}

impl Watcher {
    /// Begin watching `root`, sending [`WatchSignal`]s on `tx`.
    ///
    /// `root` is canonicalized to an absolute path up front so that every event
    /// path shares that prefix (the canonicalizer strips it to derive
    /// repo-relative paths). `config` drives ignore classification — on Linux it
    /// additionally decides which directories are watched at all (see the
    /// [`Watcher`] backend-asymmetry note).
    ///
    /// `normalize_unicode` reflects the local filesystem's Unicode behavior
    /// (probed at session startup): true for a normalizing FS such as APFS,
    /// which canonicalizes every ingress path name to NFC (see [`crate::norm`]).
    ///
    /// # Errors
    /// [`WatchError::Io`] if `root` cannot be canonicalized (or, on Linux, its
    /// top-level listing fails or the manager thread cannot spawn);
    /// [`WatchError::Backend`] if the platform watcher cannot start or register
    /// the root watch.
    pub fn start(
        root: &Path,
        config: Config,
        normalize_unicode: bool,
        tx: Sender<WatchSignal>,
    ) -> Result<Watcher, WatchError> {
        let root = root.canonicalize().map_err(|source| WatchError::Io {
            path: root.to_path_buf(),
            source,
        })?;
        start_impl(root, config, normalize_unicode, tx)
    }

    /// Number of directories watched at startup. On Linux this is the
    /// ignore-aware established count (the whole point of the fix); on macOS it
    /// is `1` (a single recursive subtree watch). Used for the startup
    /// diagnostics line rendered by the `tomo` CLI.
    #[must_use]
    pub fn watched_dirs(&self) -> usize {
        self.watched_dirs
    }

    /// Number of directories pruned at startup for classifying
    /// [`PathClass::Ignored`] (Linux only; `0` on macOS).
    #[must_use]
    pub fn skipped_dirs(&self) -> usize {
        self.skipped_dirs
    }
}

/// Whether a directory at repo-relative `rel` should be watched **and descended
/// into** on Linux: everything except an [`PathClass::Ignored`] classification.
///
/// This is the entire ignore-aware-establishment policy, isolated as a pure
/// function of `(rel, config)` so it is unit-testable against simulated trees
/// with no real filesystem (`CLAUDE.md`: watcher logic is tested with simulated
/// inputs, never a real FS in unit tests). The real establishment walk applies
/// it per directory; [`plan_watched_dirs`] applies it over a whole simulated
/// tree.
///
/// The default ignore rules use the two-pattern convention (`node_modules` **and**
/// `node_modules/**` both classify Ignored), so an ignored directory *and* every
/// path beneath it are Ignored — pruning at the directory is sound.
#[must_use]
pub fn should_watch_dir(rel: &str, config: &Config) -> bool {
    config.classify(rel).class != PathClass::Ignored
}

/// Given the repo-relative paths of a set of directories (a simulated tree) and
/// a `config`, return the subset the Linux ignore-aware walk would actually
/// watch, preserving input order.
///
/// A directory is watched only when it **and every ancestor directory** is
/// non-ignored: an ignored ancestor prunes the descend before the walk ever
/// reaches the descendant (so a lone re-include of a deep directory whose parent
/// stays ignored is *not* watched — the real walk never gets there). This models
/// the descend-pruning walk exactly, which is what makes it a faithful,
/// filesystem-free test oracle for establishment.
///
/// ```
/// use tomo_config::Config;
/// use tomo_watch::plan_watched_dirs;
///
/// let cfg = Config::default(); // built-in node_modules / .git ignores
/// let dirs = ["src", "src/api", "node_modules", "node_modules/react"];
/// assert_eq!(plan_watched_dirs(&dirs, &cfg), vec!["src", "src/api"]);
/// ```
#[must_use]
pub fn plan_watched_dirs<'a>(dirs: &[&'a str], config: &Config) -> Vec<&'a str> {
    dirs.iter()
        .copied()
        .filter(|dir| ancestors_and_self(dir).all(|ancestor| should_watch_dir(ancestor, config)))
        .collect()
}

/// Iterator over a repo-relative directory path's ancestor directories and
/// itself, shallowest first: `"a/b/c"` → `"a"`, `"a/b"`, `"a/b/c"`.
fn ancestors_and_self(rel: &str) -> impl Iterator<Item = &str> {
    rel.match_indices('/')
        .map(|(i, _)| &rel[..i])
        .chain(std::iter::once(rel))
}

/// Whether an event signals a directory *appearing* (created, or renamed/moved
/// into place). Pure so it is unit-testable with constructed events.
///
/// A directory appearing is a correctness hazard, not a no-op: with inotify
/// there is a window between the directory's creation (or rename-in) and a watch
/// being established on it, during which files landing inside emit NO events and
/// would be silently lost (scenario 02 caught this as a ~50% flake). Both
/// backends answer it with a reconciling rescan; on Linux the manager
/// additionally establishes the new watch. `Create(Folder)` is explicit; the
/// ambiguous rename/`Any` kinds need a stat (`is_dir`) to know a directory
/// arrived.
#[must_use]
fn dir_appeared(event: &Event) -> bool {
    matches!(event.kind, EventKind::Create(CreateKind::Folder))
        || (matches!(
            event.kind,
            EventKind::Create(_)
                | EventKind::Modify(ModifyKind::Name(
                    RenameMode::To | RenameMode::Both | RenameMode::Any
                ))
                | EventKind::Any
        ) && event.paths.iter().any(|p| p.is_dir()))
}

/// Map a trusted (non-overflow) event to zero or more [`WatchSignal::Pending`]
/// and forward them. Shared by both backends. Overflow/rescan and dir-appeared
/// handling happen at the call site.
fn forward_pending(canon: &mut Canonicalizer, event: &Event, tx: &Sender<WatchSignal>) {
    for raw in map_event(event) {
        for pending in canon.ingest(raw) {
            let _ = tx.send(WatchSignal::Pending(pending));
        }
    }
}

// ---------------------------------------------------------------------------
// macOS / FSEvents: keep the subtree-cheap recursive watch.
// ---------------------------------------------------------------------------
#[cfg(not(target_os = "linux"))]
// Signature parity with the Linux variant, which MOVES `root` into the manager
// thread (so the by-value parameter is load-bearing there); here it is only
// cloned/borrowed, but both `cfg` arms must present one signature to `start`.
#[allow(clippy::needless_pass_by_value)]
fn start_impl(
    root: PathBuf,
    config: Config,
    normalize_unicode: bool,
    tx: Sender<WatchSignal>,
) -> Result<Watcher, WatchError> {
    let mut canon = Canonicalizer::new(root.clone(), config, normalize_unicode);

    let handler = move |res: notify::Result<Event>| {
        // A backend error means we can no longer trust the stream; ask for a
        // reconciling rescan rather than dropping the event silently.
        let Ok(event) = res else {
            let _ = tx.send(WatchSignal::NeedsRescan);
            return;
        };
        if event.need_rescan() {
            let _ = tx.send(WatchSignal::NeedsRescan);
            return;
        }
        if dir_appeared(&event) {
            let _ = tx.send(WatchSignal::NeedsRescan);
        }
        forward_pending(&mut canon, &event, &tx);
    };

    let mut inner = notify::recommended_watcher(handler)?;
    inner.watch(&root, RecursiveMode::Recursive)?;
    Ok(Watcher {
        _inner: inner,
        watched_dirs: 1,
        skipped_dirs: 0,
    })
}

// ---------------------------------------------------------------------------
// Linux / inotify: manage our own ignore-aware, per-directory watch set.
// ---------------------------------------------------------------------------

/// Messages driving the Linux watch-manager thread.
#[cfg(target_os = "linux")]
enum ManagerMsg {
    /// A raw result forwarded from `notify`'s event callback.
    Event(notify::Result<Event>),
    /// The [`Watcher`] was dropped: stop the loop and drop the backend.
    Shutdown,
}

/// Running tally of an establishment walk.
#[cfg(target_os = "linux")]
#[derive(Default)]
struct WatchStats {
    watched: usize,
    skipped: usize,
}

#[cfg(target_os = "linux")]
fn start_impl(
    root: PathBuf,
    config: Config,
    normalize_unicode: bool,
    tx: Sender<WatchSignal>,
) -> Result<Watcher, WatchError> {
    // The event callback must never block (it runs on inotify's single event-loop
    // thread, and calling `watch()` from it would deadlock — verified against
    // notify 8.2). So it only forwards raw results to the manager thread, which
    // owns the backend and does all the real work: canonicalizing events and
    // establishing watches on newly-appeared, non-ignored directories.
    let (msg_tx, msg_rx) = std::sync::mpsc::channel::<ManagerMsg>();
    let handler = {
        let msg_tx = msg_tx.clone();
        move |res: notify::Result<Event>| {
            let _ = msg_tx.send(ManagerMsg::Event(res));
        }
    };

    let mut inner = notify::recommended_watcher(handler)?;
    // Establish the initial watch set: the root plus every non-ignored
    // descendant directory, each watched NON-recursively. Ignored subtrees
    // (`.tomo`, `node_modules`, `.git`, …) are pruned and never cost a watch.
    let stats = establish_initial(&mut inner, &root, &config, normalize_unicode)?;

    let canon = Canonicalizer::new(root.clone(), config.clone(), normalize_unicode);
    let manager = std::thread::Builder::new()
        .name("tomo-watch-manager".to_owned())
        .spawn(move || manager_loop(inner, msg_rx, canon, config, root, normalize_unicode, &tx))
        .map_err(|source| WatchError::Io {
            path: PathBuf::from("tomo-watch-manager"),
            source,
        })?;

    Ok(Watcher {
        shutdown: msg_tx,
        manager: Some(manager),
        watched_dirs: stats.watched,
        skipped_dirs: stats.skipped,
    })
}

/// Establish the initial watch set under `root`: watch `root` itself (fatal on
/// failure — the session cannot proceed without it) and every non-ignored
/// descendant directory.
#[cfg(target_os = "linux")]
fn establish_initial(
    inner: &mut notify::RecommendedWatcher,
    root: &Path,
    config: &Config,
    normalize_unicode: bool,
) -> Result<WatchStats, WatchError> {
    let mut stats = WatchStats::default();
    // The root is always watched; a failure here (backend start, or the very
    // watch-limit exhaustion this fix prevents) is fatal.
    inner.watch(root, RecursiveMode::NonRecursive)?;
    stats.watched += 1;
    establish_tree(
        inner,
        root,
        config,
        normalize_unicode,
        root,
        &mut stats,
        true,
    )?;
    Ok(stats)
}

/// Watch a newly-appeared directory and its (non-ignored) subtree, best-effort.
///
/// Called from the manager when a directory is created or moved into the tree.
/// An ignored or already-vanished directory is a no-op; failures never abort the
/// session (the reconciling rescan is the safety net).
#[cfg(target_os = "linux")]
fn establish_new_dir(
    inner: &mut notify::RecommendedWatcher,
    root: &Path,
    config: &Config,
    normalize_unicode: bool,
    dir: &Path,
    stats: &mut WatchStats,
) {
    // Classify the appeared directory itself; prune ignored / unrepresentable
    // (`.tomo`) ones without watching or descending.
    let Some(rel) = crate::scan::relativize(root, dir, normalize_unicode) else {
        stats.skipped += 1;
        return;
    };
    if !should_watch_dir(rel.as_str(), config) {
        stats.skipped += 1;
        return;
    }
    if inner.watch(dir, RecursiveMode::NonRecursive).is_err() {
        return;
    }
    stats.watched += 1;
    let _ = establish_tree(inner, root, config, normalize_unicode, dir, stats, false);
}

/// List `dir` (assumed already watched) and, for every non-ignored subdirectory,
/// watch it non-recursively and recurse. Symlinks are never followed (their
/// `file_type` is not a directory), matching the scan walk and avoiding cycles.
///
/// `fatal_io` makes a listing failure a hard error (used for the root only); for
/// descendants a vanished/inaccessible directory is silently skipped — the
/// reconciling rescan reconciles anything missed.
#[cfg(target_os = "linux")]
fn establish_tree(
    inner: &mut notify::RecommendedWatcher,
    root: &Path,
    config: &Config,
    normalize_unicode: bool,
    dir: &Path,
    stats: &mut WatchStats,
    fatal_io: bool,
) -> Result<(), WatchError> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(source) if fatal_io => {
            return Err(WatchError::Io {
                path: dir.to_path_buf(),
                source,
            })
        }
        // A descendant directory vanished or is unreadable mid-walk: skip it.
        Err(_) => return Ok(()),
    };
    for entry in entries.flatten() {
        // `file_type` uses readdir's `d_type` (or an lstat) and does NOT follow
        // symlinks: a symlinked directory reports `is_symlink`, so `is_dir` is
        // false and we neither watch nor descend it (no cycles).
        let is_dir = matches!(entry.file_type(), Ok(ft) if ft.is_dir());
        if !is_dir {
            continue;
        }
        let path = entry.path();
        // Prune ignored subtrees AND unrepresentable ones (`.tomo`, non-UTF-8):
        // `relativize` returns `None` for those, so they are never watched —
        // invariant #1 enforced at establishment, not just at event ingress.
        let Some(rel) = crate::scan::relativize(root, &path, normalize_unicode) else {
            stats.skipped += 1;
            continue;
        };
        if !should_watch_dir(rel.as_str(), config) {
            stats.skipped += 1;
            continue;
        }
        match inner.watch(&path, RecursiveMode::NonRecursive) {
            Ok(()) => stats.watched += 1,
            // Raced deletion or a transient backend error: skip this dir. Do not
            // abort — the rescan safety net covers anything genuinely missed.
            Err(_) => continue,
        }
        establish_tree(inner, root, config, normalize_unicode, &path, stats, false)?;
    }
    Ok(())
}

/// The Linux watch-manager loop: owns the `notify` backend, canonicalizes
/// events into [`WatchSignal`]s, and establishes watches on new directories as
/// they appear.
///
/// # Rename / move handling (deliberate)
/// - **In-tree rename** of a watched directory: `notify` removes the moved-away
///   watch on `MOVED_FROM` and, because our watches are non-recursive, does NOT
///   re-add one at the destination — the manager re-establishes it here from the
///   `RenameTo`/`Create` (`dir_appeared`) side. Net: the watch follows the move.
/// - **Rename into an ignored subtree** (e.g. `mv build junk` where `junk` is
///   ignored): the destination's own events are then dropped by the canonicalizer
///   (it re-classifies every event path), so nothing incorrectly syncs. The
///   moved subtree's descendant inode-watches persist until those inodes are
///   deleted — `notify` does not re-prefix a moved subtree (its `MOVE_SELF` TODO),
///   the same limitation the recursive backend has. This leak is bounded by rare
///   manual moves, never by `node_modules`-scale churn, and is reclaimed on
///   delete (below).
/// - **Deletion**: inotify auto-removes the watch (kernel `IN_IGNORED`), and
///   `notify` drops its bookkeeping — the watch is reclaimed with no action here.
#[cfg(target_os = "linux")]
// This is a thread entry point: it must OWN `msg_rx`/`config`/`root` for the
// spawned thread's whole life (they cannot be borrowed across the spawn), so
// clippy's "take a reference" suggestion does not apply here.
#[allow(clippy::needless_pass_by_value)]
fn manager_loop(
    mut inner: notify::RecommendedWatcher,
    msg_rx: std::sync::mpsc::Receiver<ManagerMsg>,
    mut canon: Canonicalizer,
    config: Config,
    root: PathBuf,
    normalize_unicode: bool,
    tx: &Sender<WatchSignal>,
) {
    while let Ok(msg) = msg_rx.recv() {
        let event = match msg {
            ManagerMsg::Shutdown => break,
            // A backend error means we can no longer trust the stream.
            ManagerMsg::Event(Err(_)) => {
                let _ = tx.send(WatchSignal::NeedsRescan);
                continue;
            }
            ManagerMsg::Event(Ok(event)) => event,
        };
        if event.need_rescan() {
            let _ = tx.send(WatchSignal::NeedsRescan);
            continue;
        }
        if dir_appeared(&event) {
            // Establish a watch on each newly-appeared directory so events from
            // files created inside it are not lost. Ignored new dirs (a fresh
            // `node_modules`) are pruned by `establish_new_dir` — never watched.
            let mut stats = WatchStats::default();
            for path in event.paths.iter().filter(|p| p.is_dir()) {
                establish_new_dir(
                    &mut inner,
                    &root,
                    &config,
                    normalize_unicode,
                    path,
                    &mut stats,
                );
            }
            let _ = tx.send(WatchSignal::NeedsRescan);
        }
        forward_pending(&mut canon, &event, tx);
    }
    // `inner` drops here → `notify` unregisters every watch and joins its thread.
}

#[cfg(target_os = "linux")]
impl Drop for Watcher {
    fn drop(&mut self) {
        // Tell the manager to stop; it drops the backend (unregistering watches,
        // joining the backend thread) and returns. Then join it so shutdown is
        // synchronous and no stray signal races a restarting session.
        let _ = self.shutdown.send(ManagerMsg::Shutdown);
        if let Some(handle) = self.manager.take() {
            let _ = handle.join();
        }
    }
}

/// Map one `notify::Event` into zero or more [`RawEvent`]s.
///
/// This is the entire platform-specific surface of the crate, isolated as a
/// pure function so it can be unit-tested with hand-built events. Overflow /
/// rescan events are handled by the caller (via `Event::need_rescan`) *before*
/// this is called, so they never appear here.
///
/// # Mapping
/// | `notify` `EventKind`            | `RawEvent`(s)                         |
/// |---------------------------------|---------------------------------------|
/// | `Create(Folder)`                | *(none here — but the live handler emits `NeedsRescan`: see below)* |
/// | `Create(_)`                     | `Create` per path                     |
/// | `Modify(Data(_))`               | `Modify` per path                     |
/// | `Modify(Metadata(Permissions\|Any))` | `Modify` per path (re-stat — a chmod may flip the exec bit) |
/// | `Modify(Metadata(_))`           | *(none — atime/mtime/ownership/xattr don't affect tracked content)* |
/// | `Modify(Name(From))`            | `RenameFrom` per path                 |
/// | `Modify(Name(To))`              | `RenameTo` per path                   |
/// | `Modify(Name(Both))`            | `RenameFrom(first)` + `RenameTo(last)`|
/// | `Modify(Name(Any\|Other))`      | `Modify` per path (re-stat)           |
/// | `Modify(Any\|Other)`            | `Modify` per path (re-stat)           |
/// | `Remove(Folder)`                | *(none — per-file removes cover it)*  |
/// | `Remove(_)`                     | `Remove` per path                     |
/// | `Access(_)` / `Other`           | *(none)*                              |
/// | `Any` (imprecise backends)      | `Modify` per path (re-stat)           |
///
/// Ambiguous kinds map to `Modify` (a "re-stat this" `Dirty`) because the
/// resolver self-corrects to a removal if the path turns out to be gone — so an
/// imprecise, coalesced macOS `FSEvents` notification still does the right thing.
/// A permission change (`chmod`) or an unspecified metadata change re-stats too,
/// because either may flip the Unix execute bit — part of the content signature
/// (git's model). The other metadata kinds (access time from a mere read, write
/// time, ownership, extended attributes) are dropped: they never affect the
/// bytes Tomo tracks or the exec bit, and re-hashing on every file access would
/// be wasteful.
///
/// NOTE: this pure mapping intentionally yields nothing for a directory
/// creation, but the live path additionally emits [`WatchSignal::NeedsRescan`]
/// whenever a directory appears (create or rename-in) — and, on Linux,
/// establishes a watch on it — because inotify cannot deliver events for files
/// created inside a new directory before a watch is established on it.
#[must_use]
pub fn map_event(event: &Event) -> Vec<RawEvent> {
    let each = |kind: RawKind| -> Vec<RawEvent> {
        event
            .paths
            .iter()
            .map(|p| RawEvent {
                path: p.clone(),
                kind,
            })
            .collect()
    };

    match event.kind {
        // No file-content change and no exec-bit change: directory
        // create/remove (their children emit their own events), access, meta
        // "Other", and the metadata kinds that never touch content or the
        // executable bit (atime, write-time, ownership, xattrs). A chmod's
        // `Permissions` metadata (and the unspecified `Any` kind, which may be a
        // permission change) is deliberately NOT dropped here — it falls through
        // to the re-stat catch-all below so the executable bit is observed.
        EventKind::Create(CreateKind::Folder)
        | EventKind::Remove(RemoveKind::Folder)
        | EventKind::Access(_)
        | EventKind::Other
        | EventKind::Modify(ModifyKind::Metadata(
            MetadataKind::AccessTime
            | MetadataKind::WriteTime
            | MetadataKind::Ownership
            | MetadataKind::Extended
            | MetadataKind::Other,
        )) => Vec::new(),

        EventKind::Create(_) => each(RawKind::Create),
        EventKind::Remove(_) => each(RawKind::Remove),

        EventKind::Modify(ModifyKind::Name(RenameMode::From)) => each(RawKind::RenameFrom),
        EventKind::Modify(ModifyKind::Name(RenameMode::To)) => each(RawKind::RenameTo),
        EventKind::Modify(ModifyKind::Name(RenameMode::Both)) => rename_both(&event.paths),

        // Content writes, ambiguous renames, other/imprecise modifications, and
        // the imprecise `Any` catch-all (coalesced FSEvents): re-stat the path.
        EventKind::Modify(_) | EventKind::Any => each(RawKind::Modify),
    }
}

/// Expand a correlated rename (`Name(Both)`) carrying `[from, to]` into a
/// `RenameFrom(from)` + `RenameTo(to)` pair. Degenerate shapes (fewer than two
/// paths) fall back to treating each path as a destination.
fn rename_both(paths: &[PathBuf]) -> Vec<RawEvent> {
    match (paths.first(), paths.last()) {
        (Some(from), Some(to)) if paths.len() >= 2 => vec![
            RawEvent {
                path: from.clone(),
                kind: RawKind::RenameFrom,
            },
            RawEvent {
                path: to.clone(),
                kind: RawKind::RenameTo,
            },
        ],
        _ => paths
            .iter()
            .map(|p| RawEvent {
                path: p.clone(),
                kind: RawKind::RenameTo,
            })
            .collect(),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)] // panics are fine in tests
mod tests {
    use super::*;
    use notify::event::{DataChange, MetadataKind};

    fn evk(kind: EventKind, paths: &[&str]) -> Event {
        let mut e = Event::new(kind);
        for p in paths {
            e = e.add_path(PathBuf::from(p));
        }
        e
    }

    #[test]
    fn create_file_maps_to_create() {
        let out = map_event(&evk(EventKind::Create(CreateKind::File), &["/r/a"]));
        assert_eq!(
            out,
            vec![RawEvent {
                path: PathBuf::from("/r/a"),
                kind: RawKind::Create
            }]
        );
    }

    #[test]
    fn create_folder_is_dropped() {
        assert!(map_event(&evk(EventKind::Create(CreateKind::Folder), &["/r/d"])).is_empty());
    }

    #[test]
    fn data_modify_maps_to_modify() {
        let out = map_event(&evk(
            EventKind::Modify(ModifyKind::Data(DataChange::Content)),
            &["/r/a"],
        ));
        assert_eq!(out[0].kind, RawKind::Modify);
    }

    #[test]
    fn write_time_metadata_is_dropped() {
        let out = map_event(&evk(
            EventKind::Modify(ModifyKind::Metadata(MetadataKind::WriteTime)),
            &["/r/a"],
        ));
        assert!(out.is_empty());
    }

    #[test]
    fn ownership_metadata_is_dropped() {
        // chown does not touch the exec bit or content — stays dropped.
        let out = map_event(&evk(
            EventKind::Modify(ModifyKind::Metadata(MetadataKind::Ownership)),
            &["/r/a"],
        ));
        assert!(out.is_empty());
    }

    #[test]
    fn permission_metadata_maps_to_modify() {
        // chmod may flip the exec bit → re-stat via a Dirty Modify.
        let out = map_event(&evk(
            EventKind::Modify(ModifyKind::Metadata(MetadataKind::Permissions)),
            &["/r/a"],
        ));
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].kind, RawKind::Modify);
    }

    #[test]
    fn any_metadata_maps_to_modify() {
        // An unspecified metadata change might be a permission change → re-stat.
        let out = map_event(&evk(
            EventKind::Modify(ModifyKind::Metadata(MetadataKind::Any)),
            &["/r/a"],
        ));
        assert_eq!(out[0].kind, RawKind::Modify);
    }

    #[test]
    fn rename_from_and_to() {
        let from = map_event(&evk(
            EventKind::Modify(ModifyKind::Name(RenameMode::From)),
            &["/r/a"],
        ));
        assert_eq!(from[0].kind, RawKind::RenameFrom);
        let to = map_event(&evk(
            EventKind::Modify(ModifyKind::Name(RenameMode::To)),
            &["/r/b"],
        ));
        assert_eq!(to[0].kind, RawKind::RenameTo);
    }

    #[test]
    fn rename_both_expands_to_pair() {
        let out = map_event(&evk(
            EventKind::Modify(ModifyKind::Name(RenameMode::Both)),
            &["/r/a", "/r/b"],
        ));
        assert_eq!(
            out,
            vec![
                RawEvent {
                    path: PathBuf::from("/r/a"),
                    kind: RawKind::RenameFrom
                },
                RawEvent {
                    path: PathBuf::from("/r/b"),
                    kind: RawKind::RenameTo
                },
            ]
        );
    }

    #[test]
    fn remove_file_maps_to_remove() {
        let out = map_event(&evk(EventKind::Remove(RemoveKind::File), &["/r/a"]));
        assert_eq!(out[0].kind, RawKind::Remove);
    }

    #[test]
    fn remove_folder_is_dropped() {
        assert!(map_event(&evk(EventKind::Remove(RemoveKind::Folder), &["/r/d"])).is_empty());
    }

    #[test]
    fn access_is_dropped() {
        use notify::event::AccessKind;
        assert!(map_event(&evk(EventKind::Access(AccessKind::Read), &["/r/a"])).is_empty());
    }

    #[test]
    fn imprecise_any_maps_to_modify() {
        let out = map_event(&evk(EventKind::Any, &["/r/a"]));
        assert_eq!(out[0].kind, RawKind::Modify);
    }

    #[test]
    fn multi_path_create_maps_each() {
        let out = map_event(&evk(EventKind::Create(CreateKind::File), &["/r/a", "/r/b"]));
        assert_eq!(out.len(), 2);
    }

    // ---- ignore-aware establishment policy (pure, simulated trees) ---------

    #[test]
    fn should_watch_dir_prunes_default_ignored_trees() {
        let cfg = Config::default();
        // Ordinary source directories are watched.
        assert!(should_watch_dir("src", &cfg));
        assert!(should_watch_dir("src/api", &cfg));
        // The built-in dependency/VCS/cache ignores prune the walk — both the
        // bare directory (two-pattern convention) and anything under it.
        for ignored in [
            "node_modules",
            "node_modules/react",
            "app/node_modules",
            ".git",
            ".git/objects",
            ".next",
            ".venv/bin",
        ] {
            assert!(
                !should_watch_dir(ignored, &cfg),
                "{ignored} must be pruned from the watch set"
            );
        }
    }

    #[test]
    fn user_trailing_slash_ignore_prunes_contents_not_the_bare_dir() {
        // A `target/` rule expands to `target/**`: it ignores the CONTENTS but
        // not the bare `target` directory. So the walk watches `target` itself
        // (one cheap watch) yet prunes every subdirectory under it — the huge
        // build output never costs a watch. This mirrors `classify` exactly.
        let cfg = Config::from_toml_str("[[rules]]\npattern = \"target/\"\nclass = \"ignored\"\n")
            .unwrap();
        assert!(should_watch_dir("target", &cfg)); // bare dir: still watched
        assert!(!should_watch_dir("target/debug", &cfg)); // contents: pruned
        assert!(!should_watch_dir("target/debug/incremental", &cfg));
        assert!(should_watch_dir("src", &cfg));
    }

    #[test]
    fn user_two_pattern_ignore_prunes_the_bare_dir_too() {
        // The two-pattern convention (bare dir + `/**`) — how the built-in
        // defaults spell `node_modules`/`.git` — prunes the directory ITSELF, so
        // not even one watch is spent on it. This is what keeps a fat
        // `node_modules` entirely off the watch set.
        let cfg = Config::from_toml_str(
            "[[rules]]\npattern = \"build\"\nclass = \"ignored\"\n\
             [[rules]]\npattern = \"build/**\"\nclass = \"ignored\"\n",
        )
        .unwrap();
        assert!(!should_watch_dir("build", &cfg));
        assert!(!should_watch_dir("build/deep", &cfg));
        assert!(should_watch_dir("src", &cfg));
    }

    #[test]
    fn plan_watched_dirs_prunes_ignored_subtrees_over_a_simulated_tree() {
        // A JS-project-shaped tree: a small real tree plus a fat node_modules.
        // The plan must keep only the real directories — the whole point of the
        // fix, proved without touching a real filesystem.
        let cfg = Config::default();
        let dirs = [
            "src",
            "src/api",
            "src/api/v1",
            "tests",
            "node_modules",
            "node_modules/react",
            "node_modules/react/lib",
            "node_modules/left-pad",
            ".git",
            ".git/objects",
        ];
        assert_eq!(
            plan_watched_dirs(&dirs, &cfg),
            vec!["src", "src/api", "src/api/v1", "tests"]
        );
    }

    #[test]
    fn plan_watched_dirs_reinclude_two_rules_grows_the_set() {
        // Re-including a default-ignored tree takes two rules (git-style, last
        // match wins): the bare dir un-ignores the directory, `<dir>/**` its
        // contents. With both, the whole node_modules tree is watched again.
        let cfg = Config::from_toml_str(
            "[[rules]]\npattern = \"node_modules\"\nclass = \"synced+versioned\"\n\
             [[rules]]\npattern = \"node_modules/**\"\nclass = \"synced+versioned\"\n",
        )
        .unwrap();
        let dirs = ["src", "node_modules", "node_modules/react"];
        assert_eq!(
            plan_watched_dirs(&dirs, &cfg),
            vec!["src", "node_modules", "node_modules/react"]
        );
    }

    #[test]
    fn plan_watched_dirs_requires_every_ancestor_non_ignored() {
        // Re-including only a DEEP directory while its parent stays ignored does
        // NOT get it watched: the descend prunes at the ignored parent before it
        // ever reaches the child. Ancestor-aware planning models that exactly.
        let cfg = Config::from_toml_str(
            "[[rules]]\npattern = \"node_modules/keep\"\nclass = \"synced+versioned\"\n\
             [[rules]]\npattern = \"node_modules/keep/**\"\nclass = \"synced+versioned\"\n",
        )
        .unwrap();
        // `node_modules` itself is still default-ignored, so the walk never
        // descends into it — `node_modules/keep` is unreachable and unwatched.
        let dirs = ["src", "node_modules", "node_modules/keep"];
        assert_eq!(plan_watched_dirs(&dirs, &cfg), vec!["src"]);
    }

    #[test]
    fn ancestors_and_self_yields_each_prefix() {
        assert_eq!(
            ancestors_and_self("a/b/c").collect::<Vec<_>>(),
            vec!["a", "a/b", "a/b/c"]
        );
        assert_eq!(ancestors_and_self("solo").collect::<Vec<_>>(), vec!["solo"]);
    }

    // ---- dir_appeared detection (pure, constructed events) -----------------

    #[test]
    fn create_folder_is_a_dir_appearing() {
        assert!(dir_appeared(&evk(
            EventKind::Create(CreateKind::Folder),
            &["/r/newdir"]
        )));
    }

    #[test]
    fn create_file_is_not_a_dir_appearing() {
        // A bare file create carries no directory: `is_dir()` on a nonexistent
        // path is false, so this is not treated as a directory appearing.
        assert!(!dir_appeared(&evk(
            EventKind::Create(CreateKind::File),
            &["/r/does-not-exist"]
        )));
    }
}
