//! `tomo ignore [<pattern>]`: add an ignore rule to `.tomo/config.toml`, or list
//! the effective ignore rules.
//!
//! With a `<pattern>`, appends an `ignored` `[[rules]]` block to the config,
//! preserving every existing byte (comments and formatting are sacred — we
//! *append*, never parse-and-rewrite) via the crash-safe staging+rename path
//! ([`crate::fsutil::atomic_write`]). With no argument, lists the effective
//! ignore rules — the built-in defaults first (marked `(default)`), then the
//! user's `ignored` rules — read-only.
//!
//! Pattern validation, classification, and the two-rule tree convention all
//! reuse `tomo-config`'s public API read-only (this crate never writes through
//! `tomo-config`, which is a read-only crate): a bare directory name expands to
//! the same *two* rules the built-in defaults use (`<name>` prunes the walk at
//! the directory, `<name>/**` covers its contents — a single bare pattern does
//! not, because ingress enforcement matches per-path). See CLAUDE.md invariant
//! #1 (`.tomo/**` is always ignored) and docs/SPEC.md §7 (path classes).

use std::fmt::Write as _;

use tomo_config::{Config, PathClass, DEFAULT_IGNORE_PATTERNS, TOMO_DIR};

use crate::error::CliError;
use crate::fsutil::atomic_write;
use crate::layout::Layout;
use crate::out::outln;

/// The glob metacharacters that make a pattern "power-user" (appended verbatim
/// as a single rule) rather than a bare name (expanded to the two-rule tree
/// convention). Mirrors the set the design treats as glob syntax.
const GLOB_META: &[char] = &['*', '?', '[', ']', '{', '}'];

/// Whether `s` contains any glob metacharacter.
fn has_glob_meta(s: &str) -> bool {
    s.contains(GLOB_META)
}

/// The shape a raw `tomo ignore` argument takes, which decides how many rules
/// are appended.
#[derive(Debug, Clone, PartialEq, Eq)]
enum PatternShape {
    /// A bare directory/file name — no glob metacharacters and no interior `/`
    /// (a single trailing `/` is stripped first). Carries the stripped name.
    /// Expands to the two-rule tree convention (`<name>` + `<name>/**`).
    Bare(String),
    /// A pattern carrying glob metacharacters or an interior slash. Appended
    /// exactly as given, as a single rule (power-user mode).
    Glob,
}

/// Classify a raw argument into its [`PatternShape`]. A single trailing slash on
/// an otherwise-bare name is stripped and the name treated as a bare directory.
fn pattern_shape(input: &str) -> PatternShape {
    let stripped = input.strip_suffix('/').unwrap_or(input);
    if !stripped.is_empty() && !stripped.contains('/') && !has_glob_meta(stripped) {
        PatternShape::Bare(stripped.to_owned())
    } else {
        PatternShape::Glob
    }
}

/// The `pattern` strings that `tomo ignore <input>` will append, in order, and
/// whether the bare-name two-rule expansion was used (for messaging).
///
/// A bare name appends TWO rules (`<name>` and `<name>/**`) — the same pairing
/// the built-in `DEFAULT_IGNORE_PATTERNS` use for directory ignores, because a
/// bare dir pattern alone does not cover its contents under per-path ingress
/// enforcement. A glob/slashed pattern appends a single verbatim rule.
fn planned_patterns(input: &str) -> (Vec<String>, bool) {
    match pattern_shape(input) {
        PatternShape::Bare(name) => (vec![name.clone(), format!("{name}/**")], true),
        PatternShape::Glob => (vec![input.to_owned()], false),
    }
}

/// Whether `pattern` targets the project-root `.tomo/` state directory, which is
/// *always* ignored at the constant layer (CLAUDE.md invariant #1) and so needs
/// no rule. Matches `.tomo`, `.tomo/`, and anything under `.tomo/`.
fn targets_tomo(pattern: &str) -> bool {
    let p = pattern.strip_suffix('/').unwrap_or(pattern);
    p == TOMO_DIR || p.starts_with(&format!("{TOMO_DIR}/"))
}

/// Render `s` as a TOML basic (double-quoted) string with the required escapes,
/// so any pattern — including one containing quotes, backslashes, or control
/// characters — round-trips through the appended config unchanged.
fn toml_basic_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            // Other C0 control characters must be `\uXXXX`-escaped in TOML.
            c if (c as u32) < 0x20 => {
                // Writing to a String is infallible.
                let _ = write!(out, "\\u{:04X}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Render the `[[rules]]` block appended to `config.toml` for `patterns`, each
/// class `"ignored"`. Begins with a blank line and a provenance comment; the
/// blocks are blank-line separated. Designed to append cleanly to a
/// newline-terminated config (the `tomo init` template always ends in one).
fn render_block(patterns: &[String]) -> String {
    let mut s = String::from("\n# added by `tomo ignore`\n");
    for (i, pattern) in patterns.iter().enumerate() {
        if i > 0 {
            s.push('\n');
        }
        s.push_str("[[rules]]\n");
        // Writing to a String is infallible.
        let _ = writeln!(s, "pattern = {}", toml_basic_string(pattern));
        s.push_str("class = \"ignored\"\n");
    }
    s
}

/// Validate that `pattern` compiles as a glob, reusing `tomo-config`'s public
/// parser (which runs the same `globset` compilation the live classifier uses),
/// read-only. An invalid glob surfaces as [`CliError::Config`] carrying the
/// underlying globset error.
///
/// # Errors
/// [`CliError::Config`] if the pattern is not a valid glob (or the synthetic
/// document fails to parse, which cannot happen for an escaped string).
fn validate_pattern(pattern: &str) -> Result<(), CliError> {
    let doc = format!(
        "[[rules]]\npattern = {}\nclass = \"ignored\"\n",
        toml_basic_string(pattern)
    );
    Config::from_toml_str(&doc)
        .map(|_| ())
        .map_err(CliError::from)
}

/// Derive one concrete path that `pattern`'s glob matches, for the "already
/// ignored by default" probe. Best-effort: `**/` collapses to nothing (it
/// matches zero directories, giving a top-level sample), a trailing `/**`
/// becomes one child segment, and the remaining single-segment metacharacters
/// are replaced with representative literals. Verified against a rules-only
/// config by the caller, so an imperfect sample only ever suppresses the note,
/// never produces a wrong one.
fn sample_for(pattern: &str) -> String {
    let collapsed = pattern.replace("**/", "").replace("/**", "/x");
    let mut out = String::with_capacity(collapsed.len());
    let mut chars = collapsed.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '*' | '?' => out.push('x'),
            '[' => {
                // A character class matches one character: emit a literal and
                // skip to the closing bracket.
                out.push('a');
                for d in chars.by_ref() {
                    if d == ']' {
                        break;
                    }
                }
            }
            '{' => {
                // A brace group matches one alternative: take the first, up to
                // the next comma or closing brace.
                for d in chars.by_ref() {
                    if d == ',' || d == '}' {
                        break;
                    }
                    out.push(d);
                }
            }
            other => out.push(other),
        }
    }
    out
}

/// Build a config carrying ONLY `patterns` as `ignored` rules, with the built-in
/// default ignores disabled, so classifying a path against it isolates whether
/// the *user's* rule matched (not a default). `None` if the synthetic document
/// fails to compile (an invalid glob is rejected earlier).
fn rules_only_config(patterns: &[String]) -> Option<Config> {
    let mut doc = String::from("[sync]\ndefault_ignores = false\n");
    for pattern in patterns {
        // Writing to a String is infallible.
        let _ = write!(
            doc,
            "\n[[rules]]\npattern = {}\nclass = \"ignored\"\n",
            toml_basic_string(pattern)
        );
    }
    Config::from_toml_str(&doc).ok()
}

/// Whether the built-in default ignores ALONE already classify a representative
/// path for `patterns` as [`PathClass::Ignored`].
///
/// For each pattern we derive a representative sample, confirm the user's rule
/// actually matches it (a rules-only config, defaults off), and then ask the
/// defaults-only config ([`Config::default`]) whether it too ignores that
/// sample. Both must hold, so the note is never claimed on a sample the user's
/// rule does not even cover.
fn already_default_ignored(patterns: &[String]) -> bool {
    let defaults = Config::default();
    let Some(rules_only) = rules_only_config(patterns) else {
        return false;
    };
    patterns.iter().any(|pattern| {
        let sample = sample_for(pattern);
        rules_only.classify(&sample).class == PathClass::Ignored
            && defaults.classify(&sample).class == PathClass::Ignored
    })
}

/// Run `tomo ignore [<pattern>]`.
///
/// With `pattern`, adds an ignore rule; without, lists the effective ignore
/// rules. Both require an initialized project — an ignore rule without a project
/// is meaningless, and we never auto-init here.
///
/// # Errors
/// [`CliError::Message`] if the project is not initialized;
/// [`CliError::Config`] on an invalid pattern; [`CliError::Io`] if the config
/// cannot be read or written.
pub fn run(layout: &Layout, pattern: Option<String>, json: bool) -> Result<(), CliError> {
    if !layout.is_initialized() {
        return Err(CliError::msg(
            "not a Tomo project (no .tomo/ here) — run `tomo init` first",
        ));
    }
    match pattern {
        None => run_list(layout, json),
        Some(pattern) => run_add(layout, &pattern, json),
    }
}

/// List the effective ignore rules: the built-in defaults (when enabled) marked
/// `(default)`, then the user's `ignored`-class rules, in precedence order.
fn run_list(layout: &Layout, json: bool) -> Result<(), CliError> {
    let cfg = Config::load(layout.root())?;
    let mut rows: Vec<(String, bool)> = Vec::new();
    if cfg.sync.default_ignores {
        for pattern in DEFAULT_IGNORE_PATTERNS {
            rows.push(((*pattern).to_owned(), true));
        }
    }
    for rule in &cfg.rules {
        if rule.class == PathClass::Ignored {
            rows.push((rule.pattern.clone(), false));
        }
    }

    if json {
        let arr: Vec<_> = rows
            .iter()
            .map(|(pattern, is_default)| {
                serde_json::json!({ "pattern": pattern, "default": is_default })
            })
            .collect();
        outln!("{}", to_pretty(&serde_json::Value::Array(arr))?);
    } else {
        for (pattern, is_default) in &rows {
            if *is_default {
                outln!("{pattern} (default)");
            } else {
                outln!("{pattern}");
            }
        }
    }
    Ok(())
}

/// Add an ignore rule for `input`: validate, honor the `.tomo/` always-ignored
/// carve-out, expand a bare name to the two-rule tree convention, append
/// atomically preserving all prior bytes, then re-load as a self-check.
fn run_add(layout: &Layout, input: &str, json: bool) -> Result<(), CliError> {
    if input.trim().is_empty() {
        return Err(CliError::msg(
            "empty ignore pattern — pass a path or glob, e.g. `tomo ignore node_modules`",
        ));
    }

    // Validate before touching the config: an invalid glob writes nothing.
    validate_pattern(input)?;

    // `.tomo/**` is always ignored at the constant layer (invariant #1): note it
    // and write nothing.
    if targets_tomo(input) {
        emit_always_ignored(input, json);
        return Ok(());
    }

    let (patterns, paired) = planned_patterns(input);
    let already = already_default_ignored(&patterns);

    // Comment-preserving atomic append: read the prior bytes, append the block,
    // write through staging+rename (invariant #8). We never parse-and-rewrite —
    // the user's comments and formatting survive intact.
    let path = layout.config();
    let prior = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(err) => return Err(CliError::io("read config", &path, err)),
    };
    let mut updated = prior.clone();
    updated.extend_from_slice(render_block(&patterns).as_bytes());
    atomic_write(&layout.staging(), &path, &updated)?;

    // Self-check: re-load the config. On the (should-be-impossible) chance the
    // append broke parsing, restore the prior bytes and surface the error — belt
    // and braces, since the pattern already validated in isolation.
    if let Err(err) = Config::load(layout.root()) {
        let _ = atomic_write(&layout.staging(), &path, &prior);
        return Err(CliError::msg(format!(
            "appending the ignore rule broke config parsing (restored the previous config): {err}"
        )));
    }

    let report = AddReport {
        input,
        patterns: &patterns,
        paired,
        already,
        session_running: crate::lockfile::session_running(layout),
    };
    emit_added(&report, json);
    Ok(())
}

/// The outcome of a successful `tomo ignore <pattern>` add, for rendering.
struct AddReport<'a> {
    /// The raw argument the user passed.
    input: &'a str,
    /// The `pattern` values actually appended (one, or two for a bare name).
    patterns: &'a [String],
    /// Whether the bare-name two-rule expansion was used.
    paired: bool,
    /// Whether the built-in defaults already ignored a representative path.
    already: bool,
    /// Whether a live session is holding this project's session lock.
    session_running: bool,
}

/// Emit the "added" confirmation (JSON object or human lines).
fn emit_added(report: &AddReport, json: bool) {
    if json {
        let value = serde_json::json!({
            "pattern": report.input,
            "added": report.patterns,
            "class": "ignored",
            "already_ignored_by_default": report.already,
            "session_running": report.session_running,
        });
        // A serialize failure on this plain object is unreachable; fall back to
        // the compact form rather than panicking.
        match to_pretty(&value) {
            Ok(text) => outln!("{text}"),
            Err(_) => outln!("{value}"),
        }
        return;
    }

    let style = crate::style::current();
    let head = if report.paired {
        // patterns == [name, name/**]; name is patterns[0].
        format!(
            "added ignore rule `{}` (+ `{}` for its contents)",
            report.patterns.first().map_or(report.input, String::as_str),
            report.patterns.get(1).map_or("", String::as_str),
        )
    } else {
        format!("added ignore rule `{}`", report.input)
    };
    if style.enabled() {
        outln!("{} {head}", style.ok(style.g_ok()));
    } else {
        outln!("{head}");
    }
    if report.already {
        outln!("already ignored by default — rule added anyway (yours survives a default change)");
    }
    if report.session_running {
        outln!("a running session applies this on its next start — restart with `tomo stop && tomo sync`");
    }
}

/// Emit the `.tomo/` always-ignored note (JSON object or a human line); no rule
/// is written.
fn emit_always_ignored(input: &str, json: bool) {
    const MSG: &str = "`.tomo/` is always ignored (it is Tomo's own state) — nothing to add";
    if json {
        let value = serde_json::json!({
            "pattern": input,
            "added": [],
            "always_ignored": true,
            "message": MSG,
        });
        match to_pretty(&value) {
            Ok(text) => outln!("{text}"),
            Err(_) => outln!("{value}"),
        }
        return;
    }
    let style = crate::style::current();
    if style.enabled() {
        outln!("{} {MSG}", style.dim(style.g_dot_off()));
    } else {
        outln!("{MSG}");
    }
}

/// Pretty-print a JSON value, mapping a serialization failure to a
/// [`CliError::Message`] rather than panicking (unreachable for plain data).
fn to_pretty(value: &serde_json::Value) -> Result<String, CliError> {
    serde_json::to_string_pretty(value)
        .map_err(|e| CliError::msg(format!("could not serialize JSON: {e}")))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn glob_meta_detection() {
        assert!(has_glob_meta("*.log"));
        assert!(has_glob_meta("foo?"));
        assert!(has_glob_meta("a[0-9]"));
        assert!(has_glob_meta("a{b,c}"));
        assert!(!has_glob_meta("node_modules"));
        assert!(!has_glob_meta("a/b/c"));
    }

    #[test]
    fn bare_names_expand_to_two_rules() {
        // Bare directory name → the two-rule tree convention.
        let (p, paired) = planned_patterns("node_modules");
        assert!(paired);
        assert_eq!(
            p,
            vec!["node_modules".to_owned(), "node_modules/**".to_owned()]
        );

        // Dot-prefixed bare name behaves identically.
        let (p, paired) = planned_patterns(".direnv");
        assert!(paired);
        assert_eq!(p, vec![".direnv".to_owned(), ".direnv/**".to_owned()]);
    }

    #[test]
    fn trailing_slash_on_a_bare_name_is_stripped_then_paired() {
        let (p, paired) = planned_patterns("node_modules/");
        assert!(paired);
        assert_eq!(
            p,
            vec!["node_modules".to_owned(), "node_modules/**".to_owned()]
        );
    }

    #[test]
    fn glob_and_slashed_patterns_are_single_verbatim_rules() {
        // A pattern with glob metacharacters (power-user mode).
        let (p, paired) = planned_patterns("*.log");
        assert!(!paired);
        assert_eq!(p, vec!["*.log".to_owned()]);

        let (p, paired) = planned_patterns("build/**");
        assert!(!paired);
        assert_eq!(p, vec!["build/**".to_owned()]);

        // No glob meta but an interior slash → still a single verbatim rule.
        let (p, paired) = planned_patterns("logs/debug.log");
        assert!(!paired);
        assert_eq!(p, vec!["logs/debug.log".to_owned()]);

        // A char class / brace group.
        assert_eq!(planned_patterns("foo[0-9]").0, vec!["foo[0-9]".to_owned()]);
        assert_eq!(planned_patterns("a{b,c}").0, vec!["a{b,c}".to_owned()]);
    }

    #[test]
    fn tomo_targeting_is_detected() {
        assert!(targets_tomo(".tomo"));
        assert!(targets_tomo(".tomo/"));
        assert!(targets_tomo(".tomo/**"));
        assert!(targets_tomo(".tomo/state/index.bin"));
        // Not the .tomo state directory.
        assert!(!targets_tomo(".tomodachi"));
        assert!(!targets_tomo("src/.tomo"));
        assert!(!targets_tomo("node_modules"));
    }

    #[test]
    fn toml_basic_string_escapes() {
        assert_eq!(toml_basic_string("node_modules"), "\"node_modules\"");
        assert_eq!(toml_basic_string("a\"b"), "\"a\\\"b\"");
        assert_eq!(toml_basic_string("a\\b"), "\"a\\\\b\"");
        assert_eq!(toml_basic_string("a\tb"), "\"a\\tb\"");
        assert_eq!(toml_basic_string("a\u{0001}b"), "\"a\\u0001b\"");
    }

    #[test]
    fn rendered_block_matches_the_two_rule_shape() {
        let (patterns, _) = planned_patterns("node_modules");
        let block = render_block(&patterns);
        assert_eq!(
            block,
            "\n# added by `tomo ignore`\n\
             [[rules]]\n\
             pattern = \"node_modules\"\n\
             class = \"ignored\"\n\
             \n\
             [[rules]]\n\
             pattern = \"node_modules/**\"\n\
             class = \"ignored\"\n"
        );
    }

    #[test]
    fn rendered_single_block() {
        let block = render_block(&["*.log".to_owned()]);
        assert_eq!(
            block,
            "\n# added by `tomo ignore`\n\
             [[rules]]\n\
             pattern = \"*.log\"\n\
             class = \"ignored\"\n"
        );
    }

    #[test]
    fn appended_block_reloads_cleanly_and_classifies() {
        // The rendered block must parse when appended to a real config, and the
        // resulting config must classify the ignored path as Ignored.
        let base = "[history]\nmode = \"adaptive\"\n";
        let (patterns, _) = planned_patterns("scratch");
        let doc = format!("{base}{}", render_block(&patterns));
        let cfg = Config::from_toml_str(&doc).unwrap();
        assert_eq!(cfg.classify("scratch").class, PathClass::Ignored);
        assert_eq!(cfg.classify("scratch/junk.txt").class, PathClass::Ignored);
        // An unrelated path stays the default class.
        assert_eq!(
            cfg.classify("src/main.rs").class,
            PathClass::SyncedVersioned
        );
    }

    #[test]
    fn already_default_ignored_true_for_a_default_name() {
        // node_modules IS a built-in default ignore.
        let (p, _) = planned_patterns("node_modules");
        assert!(already_default_ignored(&p));
        // As is a default glob equivalent.
        assert!(already_default_ignored(&["**/*.swp".to_owned()]));
        // And a top-level `*.swp` is covered by the `**/*.swp` default too.
        assert!(already_default_ignored(&["*.swp".to_owned()]));
    }

    #[test]
    fn already_default_ignored_false_for_a_novel_name() {
        let (p, _) = planned_patterns("scratch");
        assert!(!already_default_ignored(&p));
        assert!(!already_default_ignored(&["*.log".to_owned()]));
        assert!(!already_default_ignored(&["build/**".to_owned()]));
    }

    #[test]
    fn valid_patterns_accepted_invalid_rejected() {
        assert!(validate_pattern("node_modules").is_ok());
        assert!(validate_pattern("**/*.log").is_ok());
        assert!(validate_pattern("src/*.tmp").is_ok());
        // An unclosed character class is not a valid glob.
        assert!(validate_pattern("foo[bar").is_err());
    }

    #[test]
    fn sample_for_produces_a_matching_path() {
        // A generated sample must actually be matched by a rules-only config for
        // that pattern (the representativeness guarantee the note relies on).
        for pat in ["node_modules", "*.log", "**/*.swp", "src/*.tmp", "a/**"] {
            let sample = sample_for(pat);
            let cfg = rules_only_config(&[pat.to_owned()]).unwrap();
            assert_eq!(
                cfg.classify(&sample).class,
                PathClass::Ignored,
                "sample {sample:?} did not match rule {pat:?}"
            );
        }
    }
}
