// SPDX-License-Identifier: Apache-2.0

//! Private persistent Chromium profiles and their process-wide leases.

use std::fs::{self, DirBuilder, File, Metadata, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};

use anyhow::{bail, ensure, Context, Result};

const MAX_NAME_LEN: usize = 64;
const LOCK_FILE: &str = ".waymux.lock";

/// An exclusive lease on a named profile. Closing the descriptor releases it.
#[derive(Debug)]
pub(super) struct Profile {
    path: PathBuf,
    _lock: File,
}

impl Profile {
    pub(super) fn acquire(name: &str) -> Result<Self> {
        Self::acquire_in(&state_home()?, name)
    }

    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    fn acquire_in(state_home: &Path, name: &str) -> Result<Self> {
        ensure!(
            (1..=MAX_NAME_LEN).contains(&name.len())
                && name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-')),
            "invalid browser profile name: use 1–{MAX_NAME_LEN} ASCII letters, digits, hyphens or underscores"
        );
        // SAFETY: geteuid has no inputs or memory preconditions.
        let uid = unsafe { libc::geteuid() };
        let mut path = secure_state_home(state_home, uid)?;
        for segment in ["waymux", "browser-profiles", name] {
            path.push(segment);
            let metadata = directory_metadata(&path)?;
            ensure!(
                metadata.uid() == uid && metadata.mode() & 0o777 == 0o700,
                "browser profile directory {} must be owned by the daemon user with mode 0700",
                path.display()
            );
        }

        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path.join(LOCK_FILE))
            .with_context(|| format!("open lock for browser profile {name:?}"))?;
        let metadata = lock
            .metadata()
            .with_context(|| format!("inspect lock for browser profile {name:?}"))?;
        ensure!(
            metadata.is_file()
                && metadata.uid() == uid
                && metadata.mode() & 0o777 == 0o600
                && metadata.nlink() == 1,
            "invalid lock for browser profile {name:?}: expected an owner-only regular file with one link"
        );

        // SAFETY: lock owns an open descriptor across the call. The standard library
        // opens it close-on-exec, so Chromium cannot keep the lease after we drop it.
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::WouldBlock {
                bail!("browser profile {name:?} is in use");
            }
            return Err(error).with_context(|| format!("lock browser profile {name:?}"));
        }

        Ok(Self { path, _lock: lock })
    }
}

fn state_home() -> Result<PathBuf> {
    // XDG defines empty and relative values as unset.
    if let Some(path) = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
    {
        return Ok(path);
    }
    Ok(std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .context("an absolute XDG_STATE_HOME or HOME is required for named browser profiles")?
        .join(".local/state"))
}

fn secure_state_home(state_home: &Path, uid: libc::uid_t) -> Result<PathBuf> {
    ensure!(
        state_home.is_absolute()
            && !state_home
                .components()
                .any(|component| component == Component::ParentDir),
        "browser profile state directory must be an absolute path without '..'"
    );

    // Chromium gets a pathname, not a directory descriptor. Walk it from the root
    // before creating each child so other users cannot redirect it afterwards. A
    // sticky directory such as /tmp is safe because the next child is also owned
    // by either root or the daemon user.
    let mut path = PathBuf::new();
    for component in state_home.components() {
        path.push(component.as_os_str());
        let metadata = directory_metadata(&path)?;
        let mode = metadata.mode();
        ensure!(
            (metadata.uid() == 0 || metadata.uid() == uid)
                && (mode & 0o022 == 0 || mode & 0o1000 != 0),
            "browser profile state directory {} is not safe from modification by other users",
            path.display()
        );
    }
    Ok(path)
}

fn directory_metadata(path: &Path) -> Result<Metadata> {
    let metadata = match fs::symlink_metadata(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            match DirBuilder::new().mode(0o700).create(path) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => {
                    return Err(error).with_context(|| {
                        format!("create browser profile directory {}", path.display())
                    });
                }
            }
            fs::symlink_metadata(path)
        }
        result => result,
    }
    .with_context(|| format!("inspect browser profile directory {}", path.display()))?;
    ensure!(
        metadata.is_dir(),
        "browser profile directory {} must be a directory, not a symlink or other file",
        path.display()
    );
    Ok(metadata)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};

    #[test]
    fn profile_locks_exclude_only_the_same_profile_and_preserve_data() {
        let temp = tempfile::tempdir().unwrap();
        let state_home = temp.path().join("state");
        let first = Profile::acquire_in(&state_home, "work-01").unwrap();
        fs::write(first.path().join("marker"), b"kept").unwrap();

        assert_eq!(
            Profile::acquire_in(&state_home, "work-01")
                .expect_err("the first lease still holds the profile")
                .to_string(),
            "browser profile \"work-01\" is in use"
        );
        let _other = Profile::acquire_in(&state_home, "other").unwrap();
        drop(first);

        let reopened = Profile::acquire_in(&state_home, "work-01").unwrap();
        assert_eq!(fs::read(reopened.path().join("marker")).unwrap(), b"kept");
    }

    #[test]
    fn invalid_profile_names_do_not_create_state() {
        let temp = tempfile::tempdir().unwrap();
        let state_home = temp.path().join("state");
        let too_long = "x".repeat(MAX_NAME_LEN + 1);
        for name in [
            "", ".", "..", "../other", "a/b", "a\\b", "a\0b", "é", &too_long,
        ] {
            let error = Profile::acquire_in(&state_home, name).expect_err("invalid profile name");
            assert!(error.to_string().contains("invalid browser profile name"));
        }
        assert!(!state_home.exists());
    }

    #[test]
    fn state_home_and_profile_directory_symlinks_are_rejected() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("target");
        fs::create_dir(&target).unwrap();
        let state_link = temp.path().join("link");
        symlink(&target, &state_link).unwrap();
        let error = Profile::acquire_in(&state_link, "work").expect_err("symlink as state home");
        assert!(error.to_string().contains("not a symlink"));

        let first = Profile::acquire_in(temp.path(), "work").unwrap();
        let profiles = first.path().parent().unwrap();
        symlink(&target, profiles.join("alias")).unwrap();
        let error = Profile::acquire_in(temp.path(), "alias").expect_err("symlink as profile");
        assert!(error.to_string().contains("not a symlink"));
        assert_eq!(fs::read_dir(target).unwrap().count(), 0);
    }

    #[test]
    fn refuses_shared_directories_and_symlinked_locks() {
        let temp = tempfile::tempdir().unwrap();
        let profile = Profile::acquire_in(temp.path(), "work").unwrap();
        let path = profile.path().to_owned();
        drop(profile);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        let error = Profile::acquire_in(temp.path(), "work").expect_err("shared profile directory");
        assert!(error.to_string().contains("mode 0700"));
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();

        let lock = path.join(LOCK_FILE);
        fs::rename(&lock, path.join("real-lock")).unwrap();
        symlink("real-lock", lock).unwrap();
        let error = Profile::acquire_in(temp.path(), "work").expect_err("symlinked lock");
        assert!(error.to_string().contains("lock for browser profile"));
    }
}
