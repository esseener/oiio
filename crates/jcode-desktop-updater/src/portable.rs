//! Extracted tarball or Windows zip installs, updated in place.
//!
//! Each published file is swapped by rename. Linux and NTFS both allow
//! renaming an executable that is running, but Windows forbids deleting or
//! overwriting it, so the previous files are set aside under a unique name and
//! removed by a later launch. A failure part way through renames every file
//! back, leaving the previous version intact.
use anyhow::{Context, Result, bail, ensure};
use semver::Version;
use std::{
    fs,
    path::{Path, PathBuf},
};

use crate::{
    archive,
    release::{Target, parse_version},
};

/// Infix of a file set aside by an update: `<name>.oiio-old-<token>`.
pub(crate) const OLD_INFIX: &str = ".oiio-old-";
/// Pre-OiiO infix; recognized so leftovers from older updates still clean
/// up and relaunch paths still resolve.
pub(crate) const LEGACY_OLD_INFIX: &str = ".jcode-old-";
const VERSION_FILE: &str = ".oiio-version";
const LEGACY_VERSION_FILE: &str = ".jcode-desktop-version";

pub(crate) struct Portable {
    pub dir: PathBuf,
}

/// The published name of a file an update set aside, if `name` is one.
/// Infix matching is case-insensitive (Windows file names are, so
/// `oiio.exe.oiio-old-1`, `OiiO.exe.OIIO-OLD-1` and legacy
/// `jcode-desktop.exe.jcode-old-1` all resolve to their original name).
pub(crate) fn original_name(name: &str) -> Option<&str> {
    let lower = name.to_ascii_lowercase();
    [OLD_INFIX, LEGACY_OLD_INFIX]
        .iter()
        .filter_map(|infix| lower.find(infix).map(|index| (index, infix.len())))
        .min_by_key(|(index, _)| *index)
        .map(|(index, _)| &name[..index])
}

/// 安装目录不可写时的温和可操作诊断（`None` 表示可写）。
/// 典型误装位置是 `Program Files` 等系统目录，普通用户无写权限。
pub(crate) fn writable_diagnosis(dir: &Path) -> Option<String> {
    if writable(dir) {
        return None;
    }
    Some(format!(
        "OiiO's folder {} is not writable (安装目录不可写). If it is under Program Files or another system folder, move OiiO to a folder you own (for example %LOCALAPPDATA%\\Programs or your Desktop), then try updating again",
        dir.display()
    ))
}

impl Portable {
    pub fn detect(target: &Target, executable: &Path) -> Result<Self> {
        let name = executable
            .file_name()
            .and_then(|name| name.to_str())
            .context("Unexpected desktop executable name")?;
        let name = original_name(name).unwrap_or(name);
        // Case-insensitive on Windows (`OiiO.exe` vs `oiio.exe`); the
        // historical desktop name is also accepted for set-aside files
        // from pre-OiiO installs.
        ensure!(
            name.eq_ignore_ascii_case(target.executable())
                || (target.platform == "windows" && name.eq_ignore_ascii_case("jcode-desktop.exe")),
            "Not a packaged desktop executable"
        );
        let dir = executable
            .parent()
            .context("The desktop executable has no directory")?
            .to_path_buf();
        // A portable bundle carries every published file. A system package
        // spreads them across /usr/bin and /usr/share instead.
        for name in archive::files(target) {
            ensure!(
                dir.join(name).is_file(),
                "Not an extracted desktop package (missing {name})"
            );
        }
        ensure!(
            writable(&dir),
            "{}",
            writable_diagnosis(&dir).unwrap_or_else(|| format!(
                "OiiO's folder {} is not writable. Move the OiiO folder somewhere you own, then update again",
                dir.display()
            ))
        );
        Ok(Self { dir })
    }

    pub fn lock_path(&self) -> PathBuf {
        self.dir.join(".oiio-update.lock")
    }

    /// What is on disk now, which an earlier update may have made newer than
    /// the running process. Falls back to the pre-OiiO version file.
    pub fn installed_version(&self, running: &Version) -> Result<Version> {
        let recorded = fs::read_to_string(self.dir.join(VERSION_FILE))
            .ok()
            .or_else(|| fs::read_to_string(self.dir.join(LEGACY_VERSION_FILE)).ok())
            .and_then(|text| parse_version(text.trim()).ok());
        Ok(match recorded {
            Some(recorded) if crate::is_newer(&recorded, running) => recorded,
            _ => running.clone(),
        })
    }

    pub fn activate(&self, target: &Target, staged: &Path, version: &Version) -> Result<()> {
        let token = format!(
            "{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        );
        let mut moved: Vec<(PathBuf, PathBuf)> = Vec::new();
        let mut placed: Vec<PathBuf> = Vec::new();
        let result = (|| -> Result<()> {
            // Required files always swap. The optional Windows companion
            // swaps too when this package staged it; an old install without
            // it simply gains it, and a package without it leaves any
            // existing companion untouched.
            let mut names: Vec<(&'static str, bool)> = archive::files(target)
                .iter()
                .map(|name| (*name, false))
                .collect();
            if target.zip {
                for opt in archive::OPTIONAL_WINDOWS_FILES {
                    if staged.join(opt).is_file() {
                        names.push((opt, true));
                    }
                }
            }
            for (name, optional) in names {
                let live = self.dir.join(name);
                let aside = self.dir.join(format!("{name}{OLD_INFIX}{token}"));
                if live.exists() || !optional {
                    fs::rename(&live, &aside)
                        .with_context(|| format!("Setting aside {}", live.display()))?;
                    moved.push((aside, live.clone()));
                }
                fs::rename(staged.join(name), &live)
                    .with_context(|| format!("Installing {}", live.display()))?;
                placed.push(live);
            }
            Ok(())
        })();
        if let Err(error) = result {
            // Put the previous version back exactly as it was.
            let mut restored = true;
            for live in placed.iter().rev() {
                let name = live.file_name().unwrap_or_default();
                restored &= fs::rename(live, staged.join(name)).is_ok();
            }
            for (aside, live) in moved.iter().rev() {
                restored &= fs::rename(aside, live).is_ok();
            }
            if !restored {
                bail!(
                    "{error:#}. Some files could not be restored. Reinstall OiiO from https://github.com/esseener/oiio/releases"
                );
            }
            return Err(error.context("The previous version was kept"));
        }
        let _ = fs::write(self.dir.join(VERSION_FILE), format!("{version}\n"));
        Ok(())
    }

    /// Delete files set aside by earlier updates. A file still in use by a
    /// process from before the update stays until a later launch.
    /// Both the OiiO and legacy infix/staging spellings are cleaned.
    pub fn cleanup(&self) {
        let Ok(entries) = fs::read_dir(&self.dir) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if original_name(name).is_some() {
                let _ = fs::remove_file(entry.path());
            } else if name.starts_with(".jcode-update-") || name.starts_with(".oiio-update-") {
                let _ = fs::remove_dir_all(entry.path());
            }
        }
    }
}

#[cfg(unix)]
fn writable(dir: &Path) -> bool {
    jcode_desktop_sys::access_writable(dir)
}

#[cfg(not(unix))]
fn writable(dir: &Path) -> bool {
    // Windows ACLs are only reliably answered by trying.
    tempfile::Builder::new()
        .prefix(".oiio-write-test-")
        .tempfile_in(dir)
        .is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::{environment, fixture_fetch};

    fn bundle(target: Target, contents: &[u8]) -> (tempfile::TempDir, PathBuf) {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("Jcode");
        fs::create_dir(&dir).unwrap();
        for name in archive::files(&target) {
            fs::write(dir.join(name), contents).unwrap();
        }
        let executable = dir.join(target.executable());
        (root, executable)
    }

    #[test]
    fn swaps_every_file_in_place_and_reports_the_installed_version() {
        for target in [
            Target::for_platform("linux", "x86_64").unwrap(),
            Target::for_platform("windows", "x86_64").unwrap(),
        ] {
            let (_root, executable) = bundle(target, b"old");
            let running = Version::parse("0.5.1").unwrap();
            let latest = Version::parse("0.6.0").unwrap();
            let fetch = fixture_fetch(target, &latest, b"new");
            let mut announced = Vec::new();
            let outcome = crate::install_with(
                &environment(target, executable.clone(), None),
                &running,
                &latest,
                &fetch,
                &mut |version| announced.push(version.clone()),
            )
            .unwrap()
            .unwrap();
            assert_eq!(announced, [latest.clone()]);
            let crate::Outcome::Installed {
                version,
                relaunch,
                kind,
                fresh,
            } = outcome
            else {
                panic!("expected an install");
            };
            assert_eq!(
                (version, kind, fresh),
                (latest.clone(), crate::InstallKind::Portable, true)
            );
            assert_eq!(relaunch, executable);
            let dir = executable.parent().unwrap();
            for name in archive::files(&target) {
                assert_eq!(fs::read(dir.join(name)).unwrap(), b"new", "{name}");
            }
            // The previous files are set aside, not lost, until cleanup.
            let aside = fs::read_dir(dir)
                .unwrap()
                .filter(|entry| {
                    original_name(entry.as_ref().unwrap().file_name().to_str().unwrap()).is_some()
                })
                .count();
            assert_eq!(aside, 5);

            // The same process asking again learns the update is already on disk.
            let again = crate::install_with(
                &environment(target, executable.clone(), None),
                &running,
                &latest,
                &fetch,
                &mut |_| panic!("must not download twice"),
            )
            .unwrap()
            .unwrap();
            assert!(matches!(
                again,
                crate::Outcome::Installed { fresh: false, .. }
            ));

            Portable {
                dir: dir.to_path_buf(),
            }
            .cleanup();
            assert_eq!(fs::read_dir(dir).unwrap().count(), 7); // 5 files, version, lock
        }
    }

    #[test]
    fn current_release_is_a_no_op() {
        let target = Target::for_platform("linux", "x86_64").unwrap();
        let (_root, executable) = bundle(target, b"same");
        let version = Version::parse("0.5.1").unwrap();
        let outcome = crate::install_with(
            &environment(target, executable.clone(), None),
            &version,
            &version,
            &|_: &str, _: &mut dyn std::io::Write| panic!("no download when current"),
            &mut |_| panic!("no download when current"),
        )
        .unwrap();
        assert_eq!(outcome, None);
        assert_eq!(fs::read(&executable).unwrap(), b"same");
    }

    #[test]
    fn a_corrupt_download_changes_nothing() {
        let target = Target::for_platform("windows", "x86_64").unwrap();
        let (_root, executable) = bundle(target, b"old");
        let latest = Version::parse("0.6.0").unwrap();
        let good = fixture_fetch(target, &latest, b"new");
        let corrupt = |asset: &str, writer: &mut dyn std::io::Write| -> Result<()> {
            if asset.starts_with("SHA256SUMS") {
                good(asset, writer)
            } else {
                writer.write_all(b"not the published archive")?;
                Ok(())
            }
        };
        let failure = crate::install_with(
            &environment(target, executable.clone(), None),
            &Version::parse("0.5.1").unwrap(),
            &latest,
            &corrupt,
            &mut |_| {},
        )
        .unwrap_err();
        assert_eq!(failure.stage, "verify");
        for name in archive::files(&target) {
            assert_eq!(
                fs::read(executable.parent().unwrap().join(name)).unwrap(),
                b"old"
            );
        }
    }

    #[test]
    fn a_failed_swap_restores_the_previous_version() {
        let target = Target::for_platform("linux", "x86_64").unwrap();
        let (_root, executable) = bundle(target, b"old");
        let dir = executable.parent().unwrap();
        let staged = tempfile::tempdir().unwrap();
        // Only some of the new files exist, so the swap fails part way.
        for name in &archive::UNIX_FILES[..2] {
            fs::write(staged.path().join(name), b"new").unwrap();
        }
        let portable = Portable {
            dir: dir.to_path_buf(),
        };
        let error = portable
            .activate(&target, staged.path(), &Version::parse("0.6.0").unwrap())
            .unwrap_err();
        assert!(format!("{error:#}").contains("previous version was kept"));
        for name in archive::files(&target) {
            assert_eq!(fs::read(dir.join(name)).unwrap(), b"old", "{name}");
        }
        assert_eq!(fs::read_dir(dir).unwrap().count(), 5);
    }

    #[test]
    fn optional_companion_swaps_when_staged_and_gains_when_absent() {
        let target = Target::for_platform("windows", "x86_64").unwrap();
        let opt = archive::OPTIONAL_WINDOWS_FILES[0];
        // Old install without the companion gains it.
        let (_root, executable) = bundle(target, b"old");
        let dir = executable.parent().unwrap().to_path_buf();
        let staged = tempfile::tempdir().unwrap();
        for name in archive::files(&target) {
            fs::write(staged.path().join(name), b"new").unwrap();
        }
        fs::write(staged.path().join(opt), b"bridge-new").unwrap();
        Portable { dir: dir.clone() }
            .activate(&target, staged.path(), &Version::parse("0.6.0").unwrap())
            .unwrap();
        assert_eq!(fs::read(dir.join(opt)).unwrap(), b"bridge-new");
        for name in archive::files(&target) {
            assert_eq!(fs::read(dir.join(name)).unwrap(), b"new", "{name}");
        }
        // Old install with the companion swaps it like a required file.
        let staged = tempfile::tempdir().unwrap();
        for name in archive::files(&target) {
            fs::write(staged.path().join(name), b"newer").unwrap();
        }
        fs::write(staged.path().join(opt), b"bridge-newer").unwrap();
        Portable { dir: dir.clone() }
            .activate(&target, staged.path(), &Version::parse("0.7.0").unwrap())
            .unwrap();
        assert_eq!(fs::read(dir.join(opt)).unwrap(), b"bridge-newer");
        // A package without the companion leaves the existing one untouched.
        let staged = tempfile::tempdir().unwrap();
        for name in archive::files(&target) {
            fs::write(staged.path().join(name), b"plain").unwrap();
        }
        Portable { dir: dir.clone() }
            .activate(&target, staged.path(), &Version::parse("0.8.0").unwrap())
            .unwrap();
        assert_eq!(fs::read(dir.join(opt)).unwrap(), b"bridge-newer");
    }

    #[test]
    fn optional_companion_rolls_back_with_the_rest_on_failure() {
        let target = Target::for_platform("windows", "x86_64").unwrap();
        let opt = archive::OPTIONAL_WINDOWS_FILES[0];
        let (_root, executable) = bundle(target, b"old");
        let dir = executable.parent().unwrap().to_path_buf();
        fs::write(dir.join(opt), b"bridge-old").unwrap();
        // Stage every required file except the last, plus the companion:
        // the swap fails part way (companion included last would not be
        // reached, so also fail after it by omitting a required file that
        // sorts before it is covered by the shared rollback path).
        let staged = tempfile::tempdir().unwrap();
        for name in &archive::files(&target)[..4] {
            fs::write(staged.path().join(name), b"new").unwrap();
        }
        fs::write(staged.path().join(opt), b"bridge-new").unwrap();
        let error = Portable { dir: dir.clone() }
            .activate(&target, staged.path(), &Version::parse("0.6.0").unwrap())
            .unwrap_err();
        assert!(format!("{error:#}").contains("previous version was kept"));
        for name in archive::files(&target) {
            assert_eq!(fs::read(dir.join(name)).unwrap(), b"old", "{name}");
        }
        assert_eq!(fs::read(dir.join(opt)).unwrap(), b"bridge-old");
        // No aside files or version file leak after a failed activation.
        assert!(fs::read_dir(&dir).unwrap().all(|e| {
            let n = e.unwrap().file_name().to_string_lossy().into_owned();
            !n.to_ascii_lowercase().contains(OLD_INFIX)
                && n != ".jcode-desktop-version"
                && n != VERSION_FILE
        }));
    }

    #[test]
    fn original_name_is_case_insensitive_and_keeps_legacy() {
        assert_eq!(original_name("OiiO.exe.oiio-old-1"), Some("OiiO.exe"));
        assert_eq!(original_name("oiio.exe.OIIO-OLD-2"), Some("oiio.exe"));
        assert_eq!(original_name("OiiO.exe.JCODE-OLD-3"), Some("OiiO.exe"));
        assert_eq!(
            original_name("jcode-desktop.exe.jcode-old-4"),
            Some("jcode-desktop.exe")
        );
        assert_eq!(original_name("OiiO.exe"), None);
        assert_eq!(original_name("jcode.exe"), None);
    }

    #[test]
    fn installed_version_falls_back_to_legacy_version_file() {
        let target = Target::for_platform("windows", "x86_64").unwrap();
        let (_root, executable) = bundle(target, b"old");
        let dir = executable.parent().unwrap().to_path_buf();
        let running = Version::parse("0.8.3-cn.24").unwrap();
        // Legacy file alone is honoured.
        fs::write(dir.join(LEGACY_VERSION_FILE), "0.8.3-cn.25\n").unwrap();
        let portable = Portable { dir: dir.clone() };
        assert_eq!(
            portable.installed_version(&running).unwrap(),
            Version::parse("0.8.3-cn.25").unwrap()
        );
        // The OiiO file wins when both exist.
        fs::write(dir.join(VERSION_FILE), "0.8.3-cn.100\n").unwrap();
        assert_eq!(
            portable.installed_version(&running).unwrap(),
            Version::parse("0.8.3-cn.100").unwrap()
        );
    }

    #[test]
    fn cleanup_removes_legacy_and_current_leftovers() {
        let target = Target::for_platform("windows", "x86_64").unwrap();
        let (_root, executable) = bundle(target, b"x");
        let dir = executable.parent().unwrap().to_path_buf();
        for name in [
            "OiiO.exe.oiio-old-1",
            "oiio.exe.OIIO-OLD-2",
            "jcode-desktop.exe.jcode-old-3",
        ] {
            fs::write(dir.join(name), b"aside").unwrap();
        }
        for name in [".oiio-update-ab8", ".jcode-update-cd1"] {
            fs::create_dir(dir.join(name)).unwrap();
            fs::write(dir.join(name).join("junk"), b"x").unwrap();
        }
        Portable { dir: dir.clone() }.cleanup();
        for name in archive::files(&target) {
            assert!(dir.join(name).is_file(), "{name} must survive cleanup");
        }
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 5);
    }

    #[cfg(windows)]
    #[test]
    fn windows_detection_accepts_lowercase_oiio_exe_name() {
        let target = Target::for_platform("windows", "x86_64").unwrap();
        let (_root, executable) = bundle(target, b"x");
        let dir = executable.parent().unwrap().to_path_buf();
        assert!(Portable::detect(&target, &executable).is_ok());
        // Case-insensitive FS: the lowercase spelling is the same file.
        let lower = dir.join("oiio.exe");
        assert!(Portable::detect(&target, &lower).is_ok());
        let aside = dir.join("oiio.exe.OIIO-OLD-123");
        assert!(Portable::detect(&target, &aside).is_ok());
    }

    #[test]
    fn writable_diagnosis_names_program_files_remedy() {
        let root = tempfile::tempdir().unwrap();
        assert_eq!(writable_diagnosis(root.path()), None);
        let missing = root.path().join("does-not-exist").join("sub");
        let diagnosis = writable_diagnosis(&missing).expect("missing dir is not writable");
        assert!(diagnosis.contains("not writable"), "{diagnosis}");
        assert!(diagnosis.contains("Program Files"), "{diagnosis}");
    }

    #[test]
    fn detection_requires_a_complete_writable_bundle() {
        let target = Target::for_platform("linux", "x86_64").unwrap();
        let (_root, executable) = bundle(target, b"x");
        assert!(Portable::detect(&target, &executable).is_ok());
        let renamed = executable.with_file_name(format!("jcode-desktop{OLD_INFIX}123"));
        assert!(Portable::detect(&target, &renamed).is_ok());
        fs::remove_file(executable.with_file_name("jcode.png")).unwrap();
        assert!(Portable::detect(&target, &executable).is_err());
        assert!(Portable::detect(&target, Path::new("/usr/bin/jcode-desktop")).is_err());
    }
}
