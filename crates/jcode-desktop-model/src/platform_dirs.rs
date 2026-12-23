//! Per-user directories that resolve correctly on every desktop platform.
//!
//! Windows does not set `HOME`, so `$HOME/.local/state` style lookups returned
//! nothing (or a relative path) there. Diagnostics then landed in
//! `%TEMP%\.local\state\...` and other state silently went missing (#5).
//! Every Desktop path that means "the user's home" or "Desktop's durable
//! state" goes through these helpers instead of reading `HOME` directly.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// The user's home directory: `HOME` when set and non-empty (Unix, and
/// MSYS/Cygwin shells on Windows), otherwise `USERPROFILE` on Windows, and
/// finally the platform's own lookup.
pub fn home_dir() -> Option<PathBuf> {
    home_dir_from(
        std::env::var_os("HOME"),
        std::env::var_os("USERPROFILE"),
        cfg!(windows),
    )
    .or_else(std::env::home_dir)
    .filter(|path| !path.as_os_str().is_empty())
}

fn home_dir_from(
    home: Option<OsString>,
    user_profile: Option<OsString>,
    windows: bool,
) -> Option<PathBuf> {
    let non_empty = |value: Option<OsString>| value.filter(|value| !value.is_empty());
    non_empty(home)
        .or_else(|| windows.then(|| non_empty(user_profile)).flatten())
        .map(PathBuf::from)
}

/// The home directory as a UTF-8 string, for shortening displayed paths.
pub fn home_string() -> Option<String> {
    home_dir()?.into_os_string().into_string().ok()
}

fn non_empty(value: Option<OsString>) -> Option<OsString> {
    value.filter(|value| !value.is_empty())
}

fn env_non_empty(name: &str) -> bool {
    std::env::var_os(name).is_some_and(|value| !value.is_empty())
}

/// Only auto-migrate the home pair when neither explicit home variable is
/// set: an explicit `OIIO_HOME` or `JCODE_HOME` means a test or a deliberate
/// user override, and copying the real `~/.jcode` then could break isolation.
fn should_migrate_home(oiio_home_set: bool, jcode_home_set: bool) -> bool {
    !oiio_home_set && !jcode_home_set
}

/// OiiO's home, shared with the kernel CLI (which only knows `JCODE_HOME`):
/// `$OIIO_HOME`, else `$JCODE_HOME`, else `~/.oiio`.
pub fn jcode_home() -> Option<PathBuf> {
    jcode_home_from(
        std::env::var_os("OIIO_HOME"),
        std::env::var_os("JCODE_HOME"),
        home_dir(),
    )
}

fn jcode_home_from(
    oiio_home: Option<OsString>,
    jcode_home: Option<OsString>,
    home: Option<PathBuf>,
) -> Option<PathBuf> {
    non_empty(oiio_home)
        .or_else(|| non_empty(jcode_home))
        .map(PathBuf::from)
        .or_else(|| home.map(|home| home.join(".oiio")))
}

/// The pre-OiiO default home (`~/.jcode`), kept only as the migration source.
pub fn legacy_jcode_home() -> Option<PathBuf> {
    home_dir().map(|home| home.join(".jcode"))
}

/// Desktop's durable state directory.
///
/// - `$XDG_STATE_HOME/oiio` when set (also used by isolated tests),
/// - `%LOCALAPPDATA%\OiiO` on Windows,
/// - `~/Library/Application Support/OiiO` on macOS,
/// - `~/.local/state/oiio` elsewhere.
pub fn state_dir() -> Option<PathBuf> {
    state_dir_from(
        std::env::var_os("XDG_STATE_HOME"),
        std::env::var_os("LOCALAPPDATA"),
        home_dir(),
        Platform::current(),
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Platform {
    Windows,
    MacOs,
    Unix,
}

impl Platform {
    fn current() -> Self {
        if cfg!(windows) {
            Self::Windows
        } else if cfg!(target_os = "macos") {
            Self::MacOs
        } else {
            Self::Unix
        }
    }
}

fn state_dir_from(
    xdg_state: Option<OsString>,
    local_app_data: Option<OsString>,
    home: Option<PathBuf>,
    platform: Platform,
) -> Option<PathBuf> {
    if let Some(base) = xdg_state.filter(|value| !value.is_empty()) {
        return Some(PathBuf::from(base).join("oiio"));
    }
    match platform {
        Platform::Windows => local_app_data
            .filter(|value| !value.is_empty())
            .map(|base| PathBuf::from(base).join("OiiO"))
            .or_else(|| home.map(|home| home.join("AppData/Local/OiiO"))),
        Platform::MacOs => home.map(|home| home.join("Library/Application Support/OiiO")),
        Platform::Unix => home.map(|home| home.join(".local/state/oiio")),
    }
}

/// The pre-OiiO default state directory, kept only as the migration source.
pub fn legacy_state_dir() -> Option<PathBuf> {
    legacy_state_dir_from(
        std::env::var_os("XDG_STATE_HOME"),
        std::env::var_os("LOCALAPPDATA"),
        home_dir(),
        Platform::current(),
    )
}

fn legacy_state_dir_from(
    xdg_state: Option<OsString>,
    local_app_data: Option<OsString>,
    home: Option<PathBuf>,
    platform: Platform,
) -> Option<PathBuf> {
    if let Some(base) = xdg_state.filter(|value| !value.is_empty()) {
        return Some(PathBuf::from(base).join("jcode-desktop"));
    }
    match platform {
        Platform::Windows => local_app_data
            .filter(|value| !value.is_empty())
            .map(|base| PathBuf::from(base).join("Jcode Desktop"))
            .or_else(|| home.map(|home| home.join("AppData/Local/Jcode Desktop"))),
        Platform::MacOs => home.map(|home| home.join("Library/Application Support/Jcode")),
        Platform::Unix => home.map(|home| home.join(".local/state/jcode-desktop")),
    }
}

/// Transient/runtime entry names never copied during migration. Matching
/// extension checks are case-insensitive (Windows file systems are).
fn is_transient_entry(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower == "restart"
        || lower == "daemon.sock"
        || lower.starts_with(".jcode-old-")
        || lower.starts_with(".oiio-old-")
        || lower.starts_with("active_pids")
        || [".sock", ".lock", ".pid", ".tmp"]
            .iter()
            .any(|suffix| lower.ends_with(suffix))
}

fn copy_tree_skipping_transient(source: &Path, destination: &Path) {
    let Ok(entries) = std::fs::read_dir(source) else {
        eprintln!("oiio migration: cannot read {}", source.display());
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            eprintln!(
                "oiio migration: skipping non-UTF8 entry in {}",
                source.display()
            );
            continue;
        };
        if is_transient_entry(name) {
            continue;
        }
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        let from = entry.path();
        let to = destination.join(name);
        if file_type.is_symlink() {
            eprintln!("oiio migration: skipping symlink {}", from.display());
        } else if file_type.is_dir() {
            if std::fs::create_dir(&to).is_ok() {
                copy_tree_skipping_transient(&from, &to);
            } else {
                eprintln!("oiio migration: cannot create {}", to.display());
            }
        } else if file_type.is_file() {
            // A locked file (e.g. a log held by a running CLI on Windows)
            // is skipped with a warning, never fatal to the whole copy.
            if let Err(error) = std::fs::copy(&from, &to) {
                eprintln!(
                    "oiio migration: skipping unreadable {} ({error})",
                    from.display()
                );
            }
        }
    }
}

/// Staging directory prefix for `target_name`: `<target>.migrating-`, with
/// a leading dot added only when the target name has none (hidden sibling
/// for e.g. `OiiO`, plain for dotted names like `.oiio`).
fn migrating_prefix(stem: &str) -> String {
    if stem.starts_with('.') {
        format!("{stem}.migrating-")
    } else {
        format!(".{stem}.migrating-")
    }
}

/// Staging directories older than this are treated as orphans from a
/// crashed migration and may be cleaned up. Ten minutes is far longer than
/// any legitimate copy, so an actively migrating peer is never disturbed.
const MIGRATING_STALE_AFTER: std::time::Duration = std::time::Duration::from_secs(600);

/// Best-effort cleanup of stale `<stem>.migrating-*` sibling staging
/// directories left behind by a crashed/interrupted migration. Failures
/// only warn; a fresh staging directory of a concurrently running instance
/// (modified within `max_age`) is always kept, as are non-directories and
/// symlinks (never followed).
fn cleanup_stale_migrating_dirs(parent: &Path, stem: &str) {
    cleanup_stale_migrating_dirs_at(
        parent,
        stem,
        std::time::SystemTime::now(),
        MIGRATING_STALE_AFTER,
    );
}

fn cleanup_stale_migrating_dirs_at(
    parent: &Path,
    stem: &str,
    now: std::time::SystemTime,
    max_age: std::time::Duration,
) {
    let prefix = migrating_prefix(stem);
    let Ok(entries) = std::fs::read_dir(parent) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if !name.starts_with(&prefix) {
            continue;
        }
        let path = entry.path();
        let Ok(metadata) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if !metadata.is_dir() || metadata.file_type().is_symlink() {
            continue;
        }
        let Ok(modified) = metadata.modified() else {
            continue;
        };
        // A future mtime (clock skew) yields Err and is kept: only
        // demonstrably old directories are removed.
        let stale = now.duration_since(modified).is_ok_and(|age| age > max_age);
        if !stale {
            continue;
        }
        if let Err(error) = std::fs::remove_dir_all(&path) {
            eprintln!(
                "oiio migration: cannot clean stale staging {} ({error})",
                path.display()
            );
        }
    }
}

/// Copy `legacy` to `target` on first run only, atomically via a sibling
/// staging directory. Returns `true` when a migration happened.
///
/// Idempotent: an existing `target` (file, dir or symlink) is left alone.
/// `legacy` is never modified, moved or deleted: it stays as the backup.
/// Transient entries (sockets, locks, pids, tmp files, `restart/`, updater
/// leftovers) and symlinks are skipped; unreadable files warn and skip.
/// Stale `.migrating-*` orphans in the target's parent directory are
/// cleaned up first (best-effort), even when `target` already exists.
pub fn migrate_dir_if_needed(legacy: &Path, target: &Path) -> bool {
    let parent = target
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    let stem = target
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("oiio");
    cleanup_stale_migrating_dirs(&parent, stem);
    if std::fs::symlink_metadata(target).is_ok() || legacy == target {
        return false;
    }
    let Ok(metadata) = std::fs::metadata(legacy) else {
        return false;
    };
    // `metadata` follows links; refuse a symlinked legacy root as well.
    if !metadata.is_dir()
        || std::fs::symlink_metadata(legacy).is_ok_and(|meta| meta.file_type().is_symlink())
    {
        return false;
    }
    if std::fs::create_dir_all(&parent).is_err() {
        eprintln!("oiio migration: cannot create {:?}", parent.display());
        return false;
    }
    let staging = parent.join(format!(
        "{}{}-{}",
        migrating_prefix(stem),
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    if std::fs::create_dir(&staging).is_err() {
        return false;
    }
    copy_tree_skipping_transient(legacy, &staging);
    // Another instance may have won the race while we copied.
    if std::fs::symlink_metadata(target).is_ok() {
        let _ = std::fs::remove_dir_all(&staging);
        return false;
    }
    match std::fs::rename(&staging, target) {
        Ok(()) => true,
        Err(error) => {
            eprintln!(
                "oiio migration: rename to {} failed ({error}); cleaning staging",
                target.display()
            );
            let _ = std::fs::remove_dir_all(&staging);
            false
        }
    }
}

/// First-run copy migration for both OiiO directories. Safe to call on every
/// host startup: after the first success (or when targets already exist) it
/// is a no-op. The home pair only migrates when neither `OIIO_HOME` nor
/// `JCODE_HOME` is explicitly set (see `should_migrate_home`).
pub fn ensure_oiio_dirs_migrated() {
    if should_migrate_home(env_non_empty("OIIO_HOME"), env_non_empty("JCODE_HOME"))
        && let (Some(legacy), Some(target)) = (legacy_jcode_home(), jcode_home())
    {
        migrate_dir_if_needed(&legacy, &target);
    }
    if let (Some(legacy), Some(target)) = (legacy_state_dir(), state_dir())
        && legacy != target
    {
        migrate_dir_if_needed(&legacy, &target);
    }
}

/// Replace a leading home directory with `~`, for compact path labels.
/// Accepts either separator after the home prefix, so Windows paths shorten.
pub fn tilde(path: &str) -> String {
    match home_string() {
        Some(home) => tilde_with(path, &home),
        None => path.to_owned(),
    }
}

fn tilde_with(path: &str, home: &str) -> String {
    let home = home.trim_end_matches(['/', '\\']);
    if home.is_empty() {
        return path.to_owned();
    }
    match path.strip_prefix(home) {
        Some("") => "~".to_owned(),
        Some(rest) if rest.starts_with(['/', '\\']) => format!("~{rest}"),
        _ => path.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn os(value: &str) -> Option<OsString> {
        Some(value.into())
    }

    #[test]
    fn windows_home_falls_back_to_user_profile() {
        assert_eq!(
            home_dir_from(None, os(r"C:\Users\ada"), true),
            Some(PathBuf::from(r"C:\Users\ada"))
        );
        assert_eq!(
            home_dir_from(os(""), os(r"C:\Users\ada"), true),
            Some(PathBuf::from(r"C:\Users\ada"))
        );
        // MSYS shells export HOME, which wins.
        assert_eq!(
            home_dir_from(os("/c/Users/ada"), os(r"C:\Users\ada"), true),
            Some(PathBuf::from("/c/Users/ada"))
        );
        // USERPROFILE is meaningless off Windows.
        assert_eq!(home_dir_from(None, os("/x"), false), None);
    }

    #[test]
    fn state_dir_per_platform() {
        let home = Some(PathBuf::from("/h"));
        assert_eq!(
            state_dir_from(os("/xdg"), None, home.clone(), Platform::Windows),
            Some(PathBuf::from("/xdg/oiio"))
        );
        assert_eq!(
            state_dir_from(None, os(r"C:\L"), home.clone(), Platform::Windows),
            Some(PathBuf::from(r"C:\L").join("OiiO"))
        );
        assert_eq!(
            state_dir_from(None, None, home.clone(), Platform::Windows),
            Some(PathBuf::from("/h/AppData/Local/OiiO"))
        );
        assert_eq!(
            state_dir_from(None, os("/ignored"), home.clone(), Platform::Unix),
            Some(PathBuf::from("/h/.local/state/oiio"))
        );
        assert_eq!(
            state_dir_from(None, None, home, Platform::MacOs),
            Some(PathBuf::from("/h/Library/Application Support/OiiO"))
        );
        assert_eq!(state_dir_from(None, None, None, Platform::Unix), None);
    }

    #[test]
    fn legacy_state_dir_keeps_old_locations() {
        let home = Some(PathBuf::from("/h"));
        assert_eq!(
            legacy_state_dir_from(os("/xdg"), None, home.clone(), Platform::Windows),
            Some(PathBuf::from("/xdg/jcode-desktop"))
        );
        assert_eq!(
            legacy_state_dir_from(None, os(r"C:\L"), home.clone(), Platform::Windows),
            Some(PathBuf::from(r"C:\L").join("Jcode Desktop"))
        );
        assert_eq!(
            legacy_state_dir_from(None, None, home, Platform::Unix),
            Some(PathBuf::from("/h/.local/state/jcode-desktop"))
        );
    }

    #[test]
    fn jcode_home_precedence_is_oiio_then_jcode_then_dot_oiio() {
        let home = Some(PathBuf::from("/h"));
        assert_eq!(
            jcode_home_from(os("/oiio"), os("/jcode"), home.clone()),
            Some(PathBuf::from("/oiio"))
        );
        assert_eq!(
            jcode_home_from(os(""), os("/jcode"), home.clone()),
            Some(PathBuf::from("/jcode"))
        );
        assert_eq!(
            jcode_home_from(None, os("/jcode"), home.clone()),
            Some(PathBuf::from("/jcode"))
        );
        assert_eq!(
            jcode_home_from(None, None, home),
            Some(PathBuf::from("/h/.oiio"))
        );
        assert_eq!(jcode_home_from(None, None, None), None);
    }

    #[test]
    fn home_migration_only_without_explicit_home_env() {
        assert!(should_migrate_home(false, false));
        assert!(!should_migrate_home(true, false));
        assert!(!should_migrate_home(false, true));
        assert!(!should_migrate_home(true, true));
    }

    #[test]
    fn transient_entries_are_recognised_case_insensitively() {
        for name in [
            "daemon.sock",
            "x.lock",
            "Y.PID",
            "z.tmp",
            "a.SOCK",
            "restart",
            ".jcode-old-1",
            ".oiio-old-2",
            "active_pids.json",
        ] {
            assert!(is_transient_entry(name), "{name}");
        }
        for name in ["config.toml", "sessions", "restart-notes.md"] {
            assert!(!is_transient_entry(name), "{name}");
        }
    }

    #[test]
    fn migration_copies_tree_skips_transient_and_keeps_legacy() {
        let root = tempfile::tempdir().unwrap();
        let legacy = root.path().join(".jcode");
        let target = root.path().join(".oiio");
        std::fs::create_dir_all(legacy.join("sessions")).unwrap();
        std::fs::create_dir_all(legacy.join("restart")).unwrap();
        std::fs::write(legacy.join("config.toml"), "k=1").unwrap();
        std::fs::write(legacy.join("sessions/a.json"), "{}").unwrap();
        for name in ["daemon.sock", "x.lock", "y.pid", "z.tmp"] {
            std::fs::write(legacy.join(name), "t").unwrap();
        }
        std::fs::write(legacy.join("restart/flag"), "t").unwrap();
        std::fs::write(legacy.join(".jcode-old-9"), "t").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(legacy.join("config.toml"), legacy.join("link.toml")).unwrap();

        assert!(migrate_dir_if_needed(&legacy, &target));
        assert_eq!(
            std::fs::read_to_string(target.join("config.toml")).unwrap(),
            "k=1"
        );
        assert_eq!(
            std::fs::read_to_string(target.join("sessions/a.json")).unwrap(),
            "{}"
        );
        for name in [
            "daemon.sock",
            "x.lock",
            "y.pid",
            "z.tmp",
            "restart",
            ".jcode-old-9",
        ] {
            assert!(!target.join(name).exists(), "{name} must be skipped");
        }
        #[cfg(unix)]
        assert!(
            !target.join("link.toml").exists(),
            "symlink must be skipped"
        );
        // Legacy untouched, as the backup.
        assert_eq!(
            std::fs::read_to_string(legacy.join("config.toml")).unwrap(),
            "k=1"
        );
        assert!(legacy.join("daemon.sock").exists());
        // No staging leftovers beside the target.
        let leftovers: Vec<_> = std::fs::read_dir(root.path())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().contains(".migrating-"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
        // Idempotent: a second run changes nothing.
        std::fs::write(target.join("config.toml"), "k=2").unwrap();
        assert!(!migrate_dir_if_needed(&legacy, &target));
        assert_eq!(
            std::fs::read_to_string(target.join("config.toml")).unwrap(),
            "k=2"
        );
    }

    #[test]
    fn migration_is_noop_without_legacy_or_for_file_legacy() {
        let root = tempfile::tempdir().unwrap();
        let target = root.path().join(".oiio");
        assert!(!migrate_dir_if_needed(
            &root.path().join("missing"),
            &target
        ));
        assert!(!target.exists());
        let file = root.path().join("afile");
        std::fs::write(&file, "x").unwrap();
        assert!(!migrate_dir_if_needed(&file, &target));
        assert!(!target.exists());
    }

    #[test]
    fn stale_migrating_orphans_are_cleaned_fresh_ones_kept() {
        assert_eq!(migrating_prefix(".oiio"), ".oiio.migrating-");
        assert_eq!(migrating_prefix("OiiO"), ".OiiO.migrating-");
        let root = tempfile::tempdir().unwrap();
        let parent = root.path();
        let stale = parent.join(".oiio.migrating-111-1");
        let fresh = parent.join(".oiio.migrating-222-2");
        let other = parent.join(".other.migrating-333-3");
        let plain_file = parent.join(".oiio.migrating-444-file");
        for dir in [&stale, &fresh, &other] {
            std::fs::create_dir_all(dir).unwrap();
            std::fs::write(dir.join("partial"), "x").unwrap();
        }
        std::fs::write(&plain_file, "x").unwrap();
        // Pretend "now" is an hour later: the just-created dirs are stale
        // against the 10-minute threshold, so the matching orphan goes.
        let future = std::time::SystemTime::now() + std::time::Duration::from_secs(3600);
        cleanup_stale_migrating_dirs_at(parent, ".oiio", future, MIGRATING_STALE_AFTER);
        assert!(!stale.exists(), "stale orphan must be cleaned");
        assert!(!fresh.exists(), "aged-out staging must be cleaned");
        assert!(other.exists(), "different stem must be untouched");
        assert!(plain_file.exists(), "non-directory must be untouched");
        // A fresh staging dir (a live peer's) survives the real-clock pass.
        let live = parent.join(".oiio.migrating-555-5");
        std::fs::create_dir_all(&live).unwrap();
        cleanup_stale_migrating_dirs(parent, ".oiio");
        assert!(live.exists(), "fresh staging must not be deleted");
    }

    #[test]
    fn migrate_entry_cleans_stale_orphans_even_when_target_exists() {
        let root = tempfile::tempdir().unwrap();
        let legacy = root.path().join(".jcode");
        let target = root.path().join(".oiio");
        std::fs::create_dir_all(&legacy).unwrap();
        std::fs::create_dir_all(&target).unwrap();
        let orphan = root.path().join(".oiio.migrating-999-9");
        std::fs::create_dir_all(&orphan).unwrap();
        std::fs::write(orphan.join("partial"), "x").unwrap();
        let future = std::time::SystemTime::now() + std::time::Duration::from_secs(3600);
        cleanup_stale_migrating_dirs_at(root.path(), ".oiio", future, MIGRATING_STALE_AFTER);
        assert!(!orphan.exists());
        // The public entry also runs cleanup, and a fresh peer staging
        // directory created afterwards must survive it.
        let live_peer = root.path().join(".oiio.migrating-555-5");
        std::fs::create_dir_all(&live_peer).unwrap();
        assert!(!migrate_dir_if_needed(&legacy, &target));
        assert!(live_peer.exists(), "entry cleanup must keep fresh staging");
        assert!(target.is_dir());
    }

    #[test]
    fn tilde_handles_both_separators() {
        assert_eq!(tilde_with("/home/a/src", "/home/a"), "~/src");
        assert_eq!(tilde_with("/home/a", "/home/a/"), "~");
        assert_eq!(tilde_with("/home/ab", "/home/a"), "/home/ab");
        assert_eq!(tilde_with(r"C:\Users\a\src", r"C:\Users\a"), r"~\src");
        assert_eq!(tilde_with("/x", ""), "/x");
    }

    #[test]
    fn live_home_resolves() {
        assert!(home_dir().is_some());
        assert!(state_dir().is_some());
    }
}
