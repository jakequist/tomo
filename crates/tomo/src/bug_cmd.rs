//! `tomo bug [-t <title>] [-m <message>]` — file an issue against Tomo's own
//! GitHub tracker (`github.com/jakequist/tomo`, a hardcoded slug: this is
//! Tomo's self-reporter, not a general-purpose issue filer).
//!
//! Three shapes, all exit `0`:
//!
//! - **No arguments** → open the browser at the blank new-issue page.
//! - **A `-m` message** (title optional) → if a working, authenticated `gh` CLI
//!   is on `PATH`, create the issue through it and print the URL it returns;
//!   otherwise build a prefilled `issues/new?title=…&body=…` URL and open it.
//! - **A `-t` title only** → a title-only prefilled URL.
//!
//! Every filed body carries a small, non-private footer — a `---` rule then
//! `tomo <version> · <target-triple>`; nothing else about the machine is
//! included. The opener
//! tries `$BROWSER`, then `xdg-open`, then `open`, spawning detached; on a
//! headless box (no opener, or `--print`) it prints the URL on stdout as a
//! clean, script-friendly fallback.
//!
//! The pure pieces — percent-encoding, title derivation, URL assembly, the
//! footer, and the gh-vs-URL decision ladder — live here as small functions so
//! they are unit-tested without touching the environment; only the probing and
//! spawning are I/O.

use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::buildinfo;
use crate::out;

/// The hardcoded repository this reporter files against (Tomo's own tracker).
const REPO_SLUG: &str = "jakequist/tomo";

/// The blank new-issue page (used bare, and as the prefill base).
const NEW_ISSUE_URL: &str = "https://github.com/jakequist/tomo/issues/new";

/// Maximum length of a title derived from a message's first line.
const TITLE_MAX: usize = 72;

/// The title used when a message has no usable first line.
const FALLBACK_TITLE: &str = "bug report";

/// How long to wait for `gh auth status` before giving up on a wedged `gh`.
const GH_PROBE_TIMEOUT: Duration = Duration::from_secs(5);

/// The probed state of the `gh` CLI, an input to [`choose_channel`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GhState {
    /// `gh` is on `PATH` and `gh auth status` exited `0`.
    Ready,
    /// `gh` ran but is not authenticated (or the probe timed out).
    Unauthed,
    /// `gh` is not on `PATH`.
    Absent,
}

/// Where a filed report should go, the output of the decision ladder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Channel {
    /// Create the issue through the `gh` CLI.
    Gh,
    /// Open (or print) a prefilled `issues/new` URL.
    Url,
}

/// The gh-vs-URL decision ladder, as a pure function of the probed inputs.
///
/// `gh` is used only when there is a message to file, `gh` is authenticated,
/// and `--print` was not passed. `--print` always forces the URL path (skipping
/// the opener downstream); a title-only report (`has_message == false`) is a
/// prefill by design and never shells out to `gh`.
fn choose_channel(has_message: bool, gh: GhState, print: bool) -> Channel {
    if print || !has_message {
        return Channel::Url;
    }
    match gh {
        GhState::Ready => Channel::Gh,
        GhState::Unauthed | GhState::Absent => Channel::Url,
    }
}

/// Percent-encode `s` for a URL query value: every byte outside the unreserved
/// set `A-Z a-z 0-9 - _ . ~` becomes `%XX` (uppercase hex), encoding the UTF-8
/// bytes so spaces, newlines, `&`, `=`, `#`, and non-ASCII all survive.
fn percent_encode(s: &str) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(s.len());
    for &b in s.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(char::from(b));
            }
            // Writing to a `String` cannot fail.
            _ => {
                let _ = write!(out, "%{b:02X}");
            }
        }
    }
    out
}

/// Derive an issue title from a message: its first non-empty-trimmed line,
/// truncated to [`TITLE_MAX`] characters with a trailing ellipsis when cut.
/// A message that is empty after trimming falls back to [`FALLBACK_TITLE`].
fn derive_title(message: &str) -> String {
    let first = message.lines().next().unwrap_or("").trim();
    if first.is_empty() {
        return FALLBACK_TITLE.to_owned();
    }
    truncate_ellipsis(first, TITLE_MAX)
}

/// Truncate `s` to at most `max` characters (Unicode scalar values); when cut,
/// the result is `max` characters ending in a single `…`. Never splits a char.
fn truncate_ellipsis(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_owned();
    }
    let kept: String = s.chars().take(max.saturating_sub(1)).collect();
    format!("{kept}…")
}

/// The always-appended body footer: a blank line, a `---` rule, then the tool
/// version and target triple. Nothing private — version and platform only.
fn footer(version: &str, triple: &str) -> String {
    format!("\n\n---\ntomo {version} · {triple}")
}

/// The full issue body: the message (empty for a title-only report) followed by
/// the [`footer`].
fn issue_body(message: Option<&str>, version: &str, triple: &str) -> String {
    let base = message.unwrap_or("");
    format!("{base}{}", footer(version, triple))
}

/// Build the `issues/new` URL, prefilling `title` and/or `body` when present.
/// With neither, returns the bare page. Values are percent-encoded.
fn build_issue_url(title: Option<&str>, body: Option<&str>) -> String {
    let mut params: Vec<String> = Vec::new();
    if let Some(t) = title {
        params.push(format!("title={}", percent_encode(t)));
    }
    if let Some(b) = body {
        params.push(format!("body={}", percent_encode(b)));
    }
    if params.is_empty() {
        NEW_ISSUE_URL.to_owned()
    } else {
        format!("{NEW_ISSUE_URL}?{}", params.join("&"))
    }
}

/// Run `tomo bug`. Infallible by design: a missing browser or a `gh` hiccup
/// falls back to printing the URL, and the command always exits `0` (the
/// dispatch wraps this in the uniform `Result` the CLI expects).
pub fn run(title: Option<String>, message: Option<String>, print: bool) {
    let version = env!("CARGO_PKG_VERSION");
    let triple = buildinfo::BUILD_TARGET;

    // No content at all → the bare new-issue page (no footer, no prefill).
    if title.is_none() && message.is_none() {
        deliver_url(&build_issue_url(None, None), print);
        return;
    }

    // We have something to file. Move `message` into the derived title and the
    // body; nothing borrows it afterward. `Some("")` and `None` yield the same
    // footer-only body, so a footer-only prefill covers the title-only case.
    let has_message = message.is_some();
    let base = message.unwrap_or_default();
    let title = title.unwrap_or_else(|| derive_title(&base));
    let body = issue_body(Some(&base), version, triple);

    // Probe `gh` only when it could actually be chosen: a title-only report is a
    // prefill by design, and `--print` forces the URL path — both skip the probe.
    let channel = if has_message && !print {
        choose_channel(has_message, probe_gh(), print)
    } else {
        Channel::Url
    };

    if channel == Channel::Gh {
        if let Some(url) = create_via_gh(&title, &body) {
            out::outln!("{}", url.trim());
            return;
        }
        // Auth was fine but the create failed: fall back to the URL path.
        out::outln!("note: `gh issue create` failed — falling back to a browser URL");
    }
    deliver_url(&build_issue_url(Some(&title), Some(&body)), print);
}

/// Deliver a URL to the user: unless `--print` forces the printed fallback, try
/// to open it in a browser; if no opener exists or the spawn fails (a headless
/// server), print it on stdout with a one-line prompt.
fn deliver_url(url: &str, print: bool) {
    if !print && try_open(url) {
        out::outln!("opening your browser to file the issue…");
        return;
    }
    out::outln!("open this to file the issue:");
    out::outln!("{url}");
}

/// Try to open `url` in a browser, spawning detached and not waiting. Tries, in
/// order, `$BROWSER`, `xdg-open`, then `open` (macOS). Returns `true` on the
/// first successful spawn, `false` if none exists or every spawn fails.
fn try_open(url: &str) -> bool {
    if let Ok(browser) = std::env::var("BROWSER") {
        if !browser.trim().is_empty() && spawn_detached(browser.trim(), url) {
            return true;
        }
    }
    for opener in ["xdg-open", "open"] {
        if spawn_detached(opener, url) {
            return true;
        }
    }
    false
}

/// Spawn `program url` fully detached from our stdio, not waiting for it.
/// Returns whether the spawn itself succeeded (the child's own exit is ignored;
/// a browser stays running after we exit).
fn spawn_detached(program: &str, url: &str) -> bool {
    Command::new(program)
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .is_ok()
}

/// Probe the `gh` CLI: run `gh auth status` quietly with a bounded timeout so a
/// wedged `gh` can never hang `tomo bug`. A spawn failure means `gh` is absent;
/// a non-zero exit or a timeout means present-but-unauthenticated.
fn probe_gh() -> GhState {
    let mut cmd = Command::new("gh");
    cmd.args(["auth", "status"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let Ok(mut child) = cmd.spawn() else {
        return GhState::Absent;
    };
    match wait_with_timeout(&mut child, GH_PROBE_TIMEOUT) {
        Some(status) if status.success() => GhState::Ready,
        _ => GhState::Unauthed,
    }
}

/// Wait for `child` up to `timeout`, killing it (and reaping) on expiry. Returns
/// the exit status, or `None` if it was killed for exceeding the timeout or the
/// wait itself errored. Polls the child; there is no event to await on a plain
/// subprocess, so a short poll is the sanctioned wait (cf. `logs.rs` follow).
fn wait_with_timeout(
    child: &mut std::process::Child,
    timeout: Duration,
) -> Option<std::process::ExitStatus> {
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(_) => return None,
        }
    }
}

/// Create the issue through `gh issue create`, returning the URL it prints on
/// success. Any failure (non-zero exit, unspawnable, non-UTF-8 output) yields
/// `None` so the caller falls back to the URL path.
fn create_via_gh(title: &str, body: &str) -> Option<String> {
    let output = Command::new("gh")
        .args([
            "issue", "create", "-R", REPO_SLUG, "--title", title, "--body", body,
        ])
        .stdin(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let url = String::from_utf8(output.stdout).ok()?.trim().to_owned();
    (!url.is_empty()).then_some(url)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn percent_encodes_reserved_and_unicode() {
        // Unreserved characters pass through untouched.
        assert_eq!(percent_encode("abcXYZ012-_.~"), "abcXYZ012-_.~");
        // Spaces, newlines, and query metacharacters are all encoded.
        assert_eq!(percent_encode("a b"), "a%20b");
        assert_eq!(percent_encode("a\nb"), "a%0Ab");
        assert_eq!(percent_encode("a&b=c#d"), "a%26b%3Dc%23d");
        // Non-ASCII is encoded as its UTF-8 bytes: `·` = U+00B7 → C2 B7.
        assert_eq!(percent_encode("·"), "%C2%B7");
        // `…` = U+2026 → E2 80 A6.
        assert_eq!(percent_encode("…"), "%E2%80%A6");
    }

    #[test]
    fn derive_title_single_line() {
        assert_eq!(derive_title("crash on startup"), "crash on startup");
    }

    #[test]
    fn derive_title_takes_first_line_only() {
        assert_eq!(derive_title("first line\nsecond line\nthird"), "first line");
    }

    #[test]
    fn derive_title_truncates_over_72_with_ellipsis() {
        let long = "x".repeat(100);
        let title = derive_title(&long);
        assert_eq!(title.chars().count(), TITLE_MAX);
        assert!(title.ends_with('…'));
        assert_eq!(title, format!("{}…", "x".repeat(TITLE_MAX - 1)));
    }

    #[test]
    fn derive_title_exactly_72_is_untouched() {
        let exact = "y".repeat(TITLE_MAX);
        assert_eq!(derive_title(&exact), exact);
    }

    #[test]
    fn derive_title_empty_after_trim_falls_back() {
        assert_eq!(derive_title(""), FALLBACK_TITLE);
        assert_eq!(derive_title("   \n\t "), FALLBACK_TITLE);
        assert_eq!(derive_title("\n\nlater text"), FALLBACK_TITLE);
    }

    #[test]
    fn truncate_never_splits_a_char() {
        // Multi-byte chars are counted as one scalar each, never split.
        let s = "é".repeat(80);
        let t = truncate_ellipsis(&s, TITLE_MAX);
        assert_eq!(t.chars().count(), TITLE_MAX);
        assert!(t.ends_with('…'));
    }

    #[test]
    fn footer_format_is_stable() {
        assert_eq!(
            footer("0.2.7", "x86_64-unknown-linux-gnu"),
            "\n\n---\ntomo 0.2.7 · x86_64-unknown-linux-gnu"
        );
    }

    #[test]
    fn issue_body_appends_footer_to_message_and_to_nothing() {
        assert_eq!(
            issue_body(Some("it broke"), "1.0.0", "trip"),
            "it broke\n\n---\ntomo 1.0.0 · trip"
        );
        // Title-only (no message) still carries the footer.
        assert_eq!(
            issue_body(None, "1.0.0", "trip"),
            "\n\n---\ntomo 1.0.0 · trip"
        );
    }

    #[test]
    fn build_issue_url_exact_cases() {
        // Bare: no query.
        assert_eq!(build_issue_url(None, None), NEW_ISSUE_URL);
        // Title only.
        assert_eq!(
            build_issue_url(Some("a b"), None),
            format!("{NEW_ISSUE_URL}?title=a%20b")
        );
        // Body only.
        assert_eq!(
            build_issue_url(None, Some("x=y")),
            format!("{NEW_ISSUE_URL}?body=x%3Dy")
        );
        // Both, in order, `&`-joined.
        assert_eq!(
            build_issue_url(Some("t t"), Some("b\nb")),
            format!("{NEW_ISSUE_URL}?title=t%20t&body=b%0Ab")
        );
    }

    #[test]
    fn decision_ladder_covers_every_rung() {
        // gh present + authed, message present, no --print → gh.
        assert_eq!(choose_channel(true, GhState::Ready, false), Channel::Gh);
        // gh present but unauthed → url.
        assert_eq!(choose_channel(true, GhState::Unauthed, false), Channel::Url);
        // no gh → url.
        assert_eq!(choose_channel(true, GhState::Absent, false), Channel::Url);
        // --print forces url even with a ready gh.
        assert_eq!(choose_channel(true, GhState::Ready, true), Channel::Url);
        // title-only (no message) never uses gh, even when ready.
        assert_eq!(choose_channel(false, GhState::Ready, false), Channel::Url);
    }
}
