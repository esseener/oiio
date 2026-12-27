//! Lightweight, non-invasive Git snapshots for fearless vibe coding.
//!
//! Snapshots are stored under `refs/oiio-snapshots/<unix_ms>-<tree8>` using an
//! isolated temporary `GIT_INDEX_FILE`. Capturing never touches `HEAD`,
//! `.git/index`, staged changes, or `git stash`. Restoring snapshots creates an
//! automatic safety backup first, removes only non-ignored files added after the
//! target snapshot (never touching `.gitignore`d directories like `target/`,
//! `node_modules/`, or `.env`), and restores tracked file contents without
//! moving `HEAD`.

use anyhow::{Context, Result, bail};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{SystemTime, UNIX_EPOCH};

pub const SNAPSHOT_REF_PREFIX: &str = "refs/oiio-snapshots/";
pub const MAX_SNAPSHOTS: usize = 20;
const SUBJECT_PREFIX: &str = "oiio-snapshot: ";
const MAX_LABEL_CHARS: usize = 60;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitSnapshot {
    pub id: String,
    pub ref_name: String,
    pub commit_sha: String,
    pub tree_sha: String,
    pub created_at_unix: i64,
    pub label: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CaptureOutcome {
    Created(GitSnapshot),
    Unchanged(GitSnapshot),
    NotAGitRepo,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreReport {
    pub restored: GitSnapshot,
    pub backup: Option<GitSnapshot>,
    pub removed_files: usize,
}

fn git_cmd(repo_root: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.current_dir(repo_root);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

fn run_git(repo_root: &Path, args: &[&str]) -> Result<Output> {
    git_cmd(repo_root)
        .args(args)
        .output()
        .with_context(|| format!("failed to run git {}", args.join(" ")))
}

fn run_git_checked(repo_root: &Path, args: &[&str]) -> Result<String> {
    let out = run_git(repo_root, args)?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
        let detail = if !stderr.is_empty() { stderr } else { stdout };
        bail!("git {} failed: {detail}", args.join(" "));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn resolve_repo_root(working_dir: &Path) -> Option<PathBuf> {
    let out = run_git(working_dir, &["rev-parse", "--show-toplevel"]).ok()?;
    if !out.status.success() {
        return None;
    }
    let root = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if root.is_empty() {
        return None;
    }
    Some(PathBuf::from(root))
}

fn resolve_git_dir(repo_root: &Path) -> Option<PathBuf> {
    let out = run_git(repo_root, &["rev-parse", "--git-dir"]).ok()?;
    if !out.status.success() {
        return None;
    }
    let raw = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if raw.is_empty() {
        return None;
    }
    let p = PathBuf::from(&raw);
    Some(if p.is_absolute() {
        p
    } else {
        repo_root.join(p)
    })
}

fn sanitize_label(label: &str) -> String {
    let single_line = label
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let trimmed = single_line.trim();
    if trimmed.is_empty() {
        return "手动快照".to_string();
    }
    let mut chars = trimmed.chars();
    let prefix: String = chars.by_ref().take(MAX_LABEL_CHARS).collect();
    if chars.next().is_some() {
        format!("{prefix}…")
    } else {
        prefix
    }
}

fn parse_snapshot_row(line: &str) -> Option<GitSnapshot> {
    let mut parts = line.splitn(5, '\0');
    let ref_name = parts.next()?.trim();
    let commit_sha = parts.next()?.trim();
    let tree_sha = parts.next()?.trim();
    let created_raw = parts.next()?.trim();
    let subject = parts.next().unwrap_or("").trim();
    let id = ref_name.strip_prefix(SNAPSHOT_REF_PREFIX)?;
    if id.is_empty() || commit_sha.is_empty() || tree_sha.is_empty() {
        return None;
    }
    let created_at_unix = created_raw.parse::<i64>().unwrap_or(0);
    let label = subject
        .strip_prefix(SUBJECT_PREFIX)
        .unwrap_or(subject)
        .trim()
        .to_string();
    Some(GitSnapshot {
        id: id.to_string(),
        ref_name: ref_name.to_string(),
        commit_sha: commit_sha.to_string(),
        tree_sha: tree_sha.to_string(),
        created_at_unix,
        label,
    })
}

/// List snapshots stored under `refs/oiio-snapshots/`, newest first.
pub fn list_snapshots(working_dir: &Path) -> Result<Vec<GitSnapshot>> {
    let Some(repo_root) = resolve_repo_root(working_dir) else {
        return Ok(Vec::new());
    };
    let out = run_git(
        &repo_root,
        &[
            "for-each-ref",
            "--sort=-refname",
            "--format=%(refname)%00%(objectname)%00%(tree)%00%(creatordate:unix)%00%(subject)",
            SNAPSHOT_REF_PREFIX,
        ],
    )?;
    if !out.status.success() {
        return Ok(Vec::new());
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let snapshots = text.lines().filter_map(parse_snapshot_row).collect();
    Ok(snapshots)
}

/// Capture a working-tree snapshot into `refs/oiio-snapshots/` using an
/// isolated temp index. Never modifies `HEAD`, `.git/index`, or `git stash`.
pub fn capture_snapshot(working_dir: &Path, label: &str) -> Result<CaptureOutcome> {
    let Some(repo_root) = resolve_repo_root(working_dir) else {
        return Ok(CaptureOutcome::NotAGitRepo);
    };
    let head_out = run_git(&repo_root, &["rev-parse", "--verify", "HEAD"])?;
    if !head_out.status.success() {
        return Ok(CaptureOutcome::NotAGitRepo);
    }
    let head_sha = String::from_utf8_lossy(&head_out.stdout).trim().to_string();
    let Some(git_dir) = resolve_git_dir(&repo_root) else {
        return Ok(CaptureOutcome::NotAGitRepo);
    };

    // Git expects a nonexistent or valid index path — never a 0-byte file.
    let tmp_dir = tempfile::tempdir_in(&git_dir)
        .or_else(|_| tempfile::tempdir())
        .context("failed to create temp directory for snapshot index")?;
    let temp_index = tmp_dir.path().join("oiio-index");

    let run_with_index = |args: &[&str]| -> Result<String> {
        let out = git_cmd(&repo_root)
            .env("GIT_INDEX_FILE", &temp_index)
            .args(args)
            .output()
            .with_context(|| format!("failed to run git {}", args.join(" ")))?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            bail!("git {} failed: {stderr}", args.join(" "));
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    };

    run_with_index(&["read-tree", &head_sha])?;
    run_with_index(&["add", "-A"])?;
    let tree_sha = run_with_index(&["write-tree"])?;

    let existing = list_snapshots(&repo_root)?;
    if let Some(latest) = existing.first()
        && latest.tree_sha == tree_sha
    {
        return Ok(CaptureOutcome::Unchanged(latest.clone()));
    }

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let unix_ms = now.as_millis();
    let created_at_unix = now.as_secs() as i64;
    let short_tree = &tree_sha[..tree_sha.len().min(8)];
    let id = format!("{unix_ms}-{short_tree}");
    let ref_name = format!("{SNAPSHOT_REF_PREFIX}{id}");
    let clean_label = sanitize_label(label);
    let message = format!("{SUBJECT_PREFIX}{clean_label}");

    let commit_out = git_cmd(&repo_root)
        .env("GIT_AUTHOR_NAME", "OiiO Snapshot")
        .env("GIT_AUTHOR_EMAIL", "snapshot@oiio.local")
        .env("GIT_COMMITTER_NAME", "OiiO Snapshot")
        .env("GIT_COMMITTER_EMAIL", "snapshot@oiio.local")
        .args(["commit-tree", &tree_sha, "-p", &head_sha, "-m", &message])
        .output()
        .context("failed to run git commit-tree")?;
    if !commit_out.status.success() {
        let stderr = String::from_utf8_lossy(&commit_out.stderr).trim().to_string();
        bail!("git commit-tree failed: {stderr}");
    }
    let commit_sha = String::from_utf8_lossy(&commit_out.stdout).trim().to_string();
    run_git_checked(&repo_root, &["update-ref", &ref_name, &commit_sha])?;

    let snapshot = GitSnapshot {
        id,
        ref_name,
        commit_sha,
        tree_sha,
        created_at_unix,
        label: clean_label,
    };
    prune_old_snapshots(&repo_root, MAX_SNAPSHOTS);
    Ok(CaptureOutcome::Created(snapshot))
}

fn prune_old_snapshots(repo_root: &Path, keep: usize) {
    if let Ok(all) = list_snapshots(repo_root)
        && all.len() > keep
    {
        for stale in &all[keep..] {
            let _ = run_git(repo_root, &["update-ref", "-d", &stale.ref_name]);
        }
    }
}

fn select_snapshot<'a>(snapshots: &'a [GitSnapshot], selector: &str) -> Result<&'a GitSnapshot> {
    if snapshots.is_empty() {
        bail!("当前仓库暂无可用快照。");
    }
    let trimmed = selector.trim();
    if trimmed.is_empty() || trimmed == "latest" || trimmed == "1" {
        return Ok(&snapshots[0]);
    }
    if let Ok(index) = trimmed.parse::<usize>()
        && index >= 1
    {
        return snapshots
            .get(index - 1)
            .with_context(|| format!("快照序号 #{index} 超出范围（共 {} 个）。", snapshots.len()));
    }
    snapshots
        .iter()
        .find(|s| s.id == trimmed || s.id.starts_with(trimmed) || s.tree_sha.starts_with(trimmed))
        .with_context(|| format!("未找到匹配 `{trimmed}` 的快照。"))
}

fn split_nul_paths(bytes: &[u8]) -> Vec<String> {
    bytes
        .split(|&b| b == 0)
        .filter(|slice| !slice.is_empty())
        .map(|slice| String::from_utf8_lossy(slice).into_owned())
        .collect()
}

/// Restore the selected snapshot (`""`/`"1"` = latest, 1-based index, or ID
/// prefix). Automatically creates a safety backup snapshot first so any
/// rollback can itself be undone.
pub fn restore_snapshot(working_dir: &Path, selector: &str) -> Result<RestoreReport> {
    let Some(repo_root) = resolve_repo_root(working_dir) else {
        bail!("当前目录不是 Git 仓库，无法恢复快照。");
    };
    let snapshots = list_snapshots(&repo_root)?;
    let target = select_snapshot(&snapshots, selector)?.clone();

    let backup = match capture_snapshot(&repo_root, "回退前自动备份") {
        Ok(CaptureOutcome::Created(snap)) => Some(snap),
        Ok(CaptureOutcome::Unchanged(_)) | Ok(CaptureOutcome::NotAGitRepo) => None,
        Err(_) => None,
    };

    let current_out = run_git(
        &repo_root,
        &["ls-files", "--cached", "--others", "--exclude-standard", "-z"],
    )?;
    if !current_out.status.success() {
        bail!("无法枚举当前工作区文件。");
    }
    let current_files = split_nul_paths(&current_out.stdout);

    let target_out = run_git(
        &repo_root,
        &["ls-tree", "-r", "--name-only", "-z", &target.tree_sha],
    )?;
    if !target_out.status.success() {
        bail!("无法读取目标快照文件清单。");
    }
    let target_files: HashSet<String> = split_nul_paths(&target_out.stdout).into_iter().collect();

    let mut removed_files = 0usize;
    for rel in current_files {
        if !target_files.contains(&rel) {
            let full = repo_root.join(&rel);
            if full.is_file() || full.is_symlink() {
                if std::fs::remove_file(&full).is_ok() {
                    removed_files += 1;
                }
            }
        }
    }

    run_git_checked(&repo_root, &["checkout", &target.tree_sha, "--", "."])?;
    let _ = run_git(&repo_root, &["reset", "--mixed", "HEAD"]);

    Ok(RestoreReport {
        restored: target,
        backup,
        removed_files,
    })
}

/// Short human-readable relative age label.
pub fn format_relative_age(created_at_unix: i64) -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(created_at_unix);
    let delta = now.saturating_sub(created_at_unix).max(0);
    if delta < 60 {
        format!("{delta}s 前")
    } else if delta < 3600 {
        format!("{}m 前", delta / 60)
    } else if delta < 86400 {
        format!("{}h 前", delta / 3600)
    } else {
        format!("{}d 前", delta / 86400)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn init_repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("temp dir");
        let run = |args: &[&str]| {
            let out = git_cmd(dir.path()).args(args).output().expect("git");
            assert!(
                out.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
        };
        run(&["init"]);
        run(&["config", "user.name", "Test"]);
        run(&["config", "user.email", "test@example.com"]);
        run(&["config", "core.autocrlf", "false"]);
        std::fs::write(dir.path().join(".gitignore"), "ignored.log\n").unwrap();
        std::fs::write(dir.path().join("tracked.txt"), "v1\n").unwrap();
        std::fs::write(dir.path().join("keep.txt"), "keep\n").unwrap();
        std::fs::write(dir.path().join("ignored.log"), "secret-cache\n").unwrap();
        run(&["add", ".gitignore", "tracked.txt", "keep.txt"]);
        run(&["commit", "-m", "init"]);
        dir
    }

    #[test]
    fn capture_restore_preserves_ignored_files_and_real_index() {
        let repo = init_repo();
        let index_before = std::fs::read(repo.path().join(".git/index")).unwrap();
        let head_before = run_git_checked(repo.path(), &["rev-parse", "HEAD"]).unwrap();

        let CaptureOutcome::Created(snap1) = capture_snapshot(repo.path(), "初始状态").unwrap()
        else {
            panic!("expected Created");
        };
        // Capturing must never touch HEAD or the user's real .git/index.
        assert_eq!(
            std::fs::read(repo.path().join(".git/index")).unwrap(),
            index_before
        );
        assert_eq!(
            run_git_checked(repo.path(), &["rev-parse", "HEAD"]).unwrap(),
            head_before
        );
        // Deduplicates unchanged working tree.
        assert!(matches!(
            capture_snapshot(repo.path(), "重复").unwrap(),
            CaptureOutcome::Unchanged(_)
        ));

        // Simulate a messy AI edit: modify tracked, delete tracked, add untracked.
        std::fs::write(repo.path().join("tracked.txt"), "broken\n").unwrap();
        std::fs::remove_file(repo.path().join("keep.txt")).unwrap();
        std::fs::write(repo.path().join("new_junk.rs"), "junk").unwrap();
        std::fs::write(repo.path().join("ignored.log"), "updated-cache\n").unwrap();

        let report = restore_snapshot(repo.path(), &snap1.id).unwrap();
        assert_eq!(report.restored.id, snap1.id);
        assert!(report.backup.is_some());
        assert_eq!(report.removed_files, 1);
        assert_eq!(
            std::fs::read_to_string(repo.path().join("tracked.txt")).unwrap(),
            "v1\n"
        );
        assert_eq!(
            std::fs::read_to_string(repo.path().join("keep.txt")).unwrap(),
            "keep\n"
        );
        assert!(!repo.path().join("new_junk.rs").exists());
        // Ignored file must never be reverted or removed.
        assert_eq!(
            std::fs::read_to_string(repo.path().join("ignored.log")).unwrap(),
            "updated-cache\n"
        );
        // HEAD never moves.
        assert_eq!(
            run_git_checked(repo.path(), &["rev-parse", "HEAD"]).unwrap(),
            head_before
        );

        // Undo the rollback itself using the automatic pre-rollback backup!
        let backup = report.backup.unwrap();
        let undo = restore_snapshot(repo.path(), &backup.id).unwrap();
        assert_eq!(undo.restored.id, backup.id);
        assert_eq!(
            std::fs::read_to_string(repo.path().join("tracked.txt")).unwrap(),
            "broken\n"
        );
        assert!(repo.path().join("new_junk.rs").exists());
        assert!(!repo.path().join("keep.txt").exists());
    }

    #[test]
    fn non_git_dir_returns_not_a_git_repo_and_prunes_beyond_limit() {
        let plain = tempfile::tempdir().unwrap();
        assert_eq!(
            capture_snapshot(plain.path(), "nope").unwrap(),
            CaptureOutcome::NotAGitRepo
        );

        let repo = init_repo();
        for i in 0..(MAX_SNAPSHOTS + 4) {
            std::fs::write(repo.path().join("tracked.txt"), format!("iter-{i}\n")).unwrap();
            let _ = capture_snapshot(repo.path(), &format!("step {i}")).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        let all = list_snapshots(repo.path()).unwrap();
        assert!(all.len() <= MAX_SNAPSHOTS, "got {} snapshots", all.len());
    }
}
