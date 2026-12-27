//! Chromium appends its singleton socket name to the *spelling* of TMPDIR.
//! Give only a managed child a shorter name for the very same directory.
use rustix::fs::{fstat, openat, statat, symlinkat, unlinkat, AtFlags, Mode, OFlags, CWD};
use std::fs::{self, File};
use std::io;
use std::os::fd::AsFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::os::unix::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Command;

pub struct Alias {
    root: PathBuf,
    dir: File,
    link: Option<File>,
}

fn fits(temp: &Path) -> bool {
    // This is Chromium's suffix. Other distributions can use other prefixes.
    SocketAddr::from_pathname(temp.join("org.chromium.Chromium.XXXXXX/SingletonSocket")).is_ok()
}

/// Keep the returned guard alive until the browser exits.
pub fn configure(command: &mut Command) -> Result<Option<Alias>, String> {
    let temp = std::env::temp_dir();
    if fits(&temp) {
        return Ok(None);
    }
    let alias = Alias::create(Path::new("/tmp"), &temp).map_err(|e| {
        format!("cannot shorten the browser's temporary socket path ({e}). Set TMPDIR to a short writable private directory before launching.")
    })?;
    command.env("TMPDIR", alias.root.join("t"));
    Ok(Some(alias))
}

impl Alias {
    fn create(parent: &Path, temp: &Path) -> io::Result<Self> {
        let target = temp.canonicalize()?;
        if !target.is_dir() {
            return Err(io::Error::other("TMPDIR is not a directory"));
        }
        let meta = fs::symlink_metadata(parent)?;
        let uid = rustix::process::geteuid().as_raw();
        if !meta.is_dir()
            || (meta.uid() != 0 && meta.uid() != uid)
            || (meta.mode() & 0o022 != 0 && meta.mode() & 0o1000 == 0)
        {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let root = parent.join(format!("aad-{}", uuid::Uuid::new_v4().simple()));
        fs::DirBuilder::new().mode(0o700).create(&root)?;
        let flags = OFlags::PATH | OFlags::CLOEXEC | OFlags::NOFOLLOW;
        let dir =
            openat(CWD, &root, flags | OFlags::DIRECTORY, Mode::empty()).inspect_err(|_| {
                let _ = fs::remove_dir(&root);
            })?;
        let mut alias = Self {
            root,
            dir: dir.into(),
            link: None,
        };
        let meta = alias.dir.metadata()?;
        if meta.uid() != uid || meta.mode() & 0o777 != 0o700 {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        symlinkat(&target, &alias.dir, "t")?;
        let link = openat(&alias.dir, "t", flags, Mode::empty()).inspect_err(|_| {
            let _ = unlinkat(&alias.dir, "t", AtFlags::empty());
        })?;
        alias.link = Some(link.into());
        Ok(alias)
    }
}

impl Drop for Alias {
    fn drop(&mut self) {
        // Never follow a replacement directory or recursively remove anything.
        if let Some(link) = &self.link {
            remove_owned(&self.dir, Path::new("t"), link, AtFlags::empty());
        }
        remove_owned(CWD, &self.root, &self.dir, AtFlags::REMOVEDIR);
    }
}

fn remove_owned(parent: impl AsFd, name: &Path, handle: &File, flags: AtFlags) {
    if let (Ok(owned), Ok(found)) = (
        fstat(handle),
        statat(&parent, name, AtFlags::SYMLINK_NOFOLLOW),
    ) {
        if owned.st_dev == found.st_dev && owned.st_ino == found.st_ino {
            let _ = unlinkat(parent, name, flags);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn socket_budget_counts_bytes() {
        let temp = Path::new("/").join("界".repeat(20));
        assert!(fits(&temp));
        assert!(!fits(&temp.join("x")));
    }

    #[test]
    fn concurrent_aliases_preserve_the_target_and_replaced_entries() {
        let parent = std::env::temp_dir().join(format!("aad-test-{}", uuid::Uuid::new_v4()));
        fs::DirBuilder::new().mode(0o700).create(&parent).unwrap();
        let target = parent.join("private temp");
        fs::create_dir(&target).unwrap();
        let first = Alias::create(&parent, &target).unwrap();
        let second = Alias::create(&parent, &target).unwrap();
        let root = first.root.clone();
        assert_ne!(root, second.root);
        assert_eq!(root.metadata().unwrap().mode() & 0o777, 0o700);
        fs::write(root.join("t/keep"), "original").unwrap();
        drop(first);
        assert!(!root.exists());
        let link = second.root.join("t");
        assert_eq!(fs::read_to_string(link.join("keep")).unwrap(), "original");
        fs::remove_file(&link).unwrap();
        symlink(&target, &link).unwrap();
        drop(second);
        assert!(link.is_symlink());

        let third = Alias::create(&parent, &target).unwrap();
        let moved = parent.join("moved");
        fs::rename(&third.root, &moved).unwrap();
        symlink(&target, &third.root).unwrap();
        fs::write(target.join("t"), "unrelated").unwrap();
        drop(third);
        assert!(!moved.join("t").is_symlink());
        assert_eq!(fs::read_to_string(target.join("t")).unwrap(), "unrelated");
        assert_eq!(fs::read_to_string(target.join("keep")).unwrap(), "original");
        fs::remove_dir_all(parent).unwrap();
    }
}
