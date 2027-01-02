//! What NFS knows a file by, whichever host asks: how two roots on hosts
//! that share a NAS are told for one, or one inside the other.
//!
//! A device and an inode mean something to one kernel alone. An NFS server
//! gives each file a handle, which its clients have, the same on each that
//! reaches the file through the same export: another file never has it, nor
//! one made again under the same name. The kernel gives it to anyone, by
//! `name_to_handle_at`, on Linux alone; every other filesystem's handle,
//! such as tmpfs's, is its own kernel's, and is not asked for.

use std::ffi::OsStr;
use std::io;
use std::os::fd::AsFd;
use std::path::Path;

use crate::fsys::Meta;
use crate::protocol::{Identity, NfsKey};

pub use system::{chain, key, key_at, key_of, refresh};

/// Whether what `found` is the status of is one of `identities`, which the
/// two roots, or the directories that hold them, were found to be. `key`
/// gives what NFS knows it by: a few calls, and so asked only where its
/// inode is one of theirs. Fails where that cannot be told: it may be one.
pub fn is_any(
    identities: &[Identity],
    found: &Meta,
    key: impl FnOnce() -> io::Result<Option<NfsKey>>,
) -> io::Result<bool> {
    let mut alike = false;
    for identity in identities {
        match identity {
            Identity::Kernel(key) if *key == found.key() => return Ok(true),
            Identity::Nfs(key) if key.ino == found.ino => alike = true,
            _ => {}
        }
    }
    if !alike {
        return Ok(false);
    }
    Ok(key()?.is_some_and(|key| identities.contains(&Identity::Nfs(key))))
}

/// What NFS knows each of `existing`, a canonical path, and the directories
/// above it by, nearest first, `None` for one that is not on NFS; and
/// whether that could not be told of one of them, `existing` being on NFS.
fn told(
    existing: &Path,
    mut key: impl FnMut(&Path) -> io::Result<Option<NfsKey>>,
) -> (Vec<Option<NfsKey>>, bool) {
    let found: Vec<_> = existing.ancestors().map(&mut key).collect();
    let untold = !matches!(found.first(), Some(Ok(None))) && found.iter().any(Result::is_err);
    let keys = found.into_iter().map(|key| key.ok().flatten()).collect();
    (keys, untold)
}

#[cfg(target_os = "linux")]
mod system {
    use super::*;

    use std::os::fd::{AsRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;

    use rustix::fs::{AtFlags, Mode, OFlags, StatxFlags};

    use crate::fsys;

    /// What tells whether a file is on NFS: its filesystem's type, asked for
    /// once for each filesystem in a row, as that is a round trip on NFS.
    #[derive(Default)]
    struct Types {
        last: Option<(u64, bool)>,
    }

    impl Types {
        fn on_nfs(&mut self, file: impl AsFd, dev: u64) -> io::Result<bool> {
            if let Some(on_nfs) = crate::inject::on_nfs(&file) {
                return Ok(on_nfs);
            }
            if let Some((of, on_nfs)) = self.last
                && of == dev
            {
                return Ok(on_nfs);
            }
            let on_nfs = rustix::fs::fstatfs(file)?.f_type == rustix::fs::NFS_SUPER_MAGIC;
            self.last = Some((dev, on_nfs));
            Ok(on_nfs)
        }
    }

    /// Opens the file at `path`, from `parent`, for its identity alone: a
    /// directory so that what an automounter, or NFS itself, mounts there is
    /// mounted, and anything else as it is, a symlink too, with `nofollow`.
    /// It needs no permission on the file itself.
    fn open(parent: impl AsFd, path: &Path, nofollow: OFlags) -> io::Result<OwnedFd> {
        let flags = OFlags::PATH | OFlags::CLOEXEC | nofollow;
        let opened = rustix::fs::openat(&parent, path, flags | OFlags::DIRECTORY, Mode::empty());
        Ok(match opened {
            Err(rustix::io::Errno::NOTDIR | rustix::io::Errno::LOOP) => {
                rustix::fs::openat(&parent, path, flags, Mode::empty())?
            }
            opened => opened?,
        })
    }

    /// What NFS knows what `file` has open by; `None` if it is not on NFS.
    pub fn key(file: impl AsFd) -> io::Result<Option<NfsKey>> {
        known(file, &mut Types::default())
    }

    /// As [`key`], for what is at `path`, a symlink there followed, or, with
    /// `itself`, not.
    pub fn key_of(path: &OsStr, itself: bool) -> io::Result<Option<NfsKey>> {
        let nofollow = match itself {
            true => OFlags::NOFOLLOW,
            false => OFlags::empty(),
        };
        key(open(rustix::fs::CWD, Path::new(path), nofollow)?)
    }

    /// As [`key`], for `name` in `parent`, a symlink itself.
    pub fn key_at(parent: impl AsFd, name: &[u8]) -> io::Result<Option<NfsKey>> {
        fsys::one_name(name)?;
        let name = Path::new(OsStr::from_bytes(name));
        key(open(parent, name, OFlags::NOFOLLOW)?)
    }

    fn known(file: impl AsFd, types: &mut Types) -> io::Result<Option<NfsKey>> {
        let found = fsys::fstat(&file)?;
        if !types.on_nfs(&file, found.dev)? {
            return Ok(None);
        }
        let (kind, handle) = handle(&file, &found).map_err(|error| {
            io::Error::other(format!(
                "its NFS file handle, which tells whether it is the other side's root, \
                 or holds it, cannot be had: {error}"
            ))
        })?;
        Ok(Some(NfsKey {
            ino: found.ino,
            kind,
            handle,
        }))
    }

    /// The handle of what `file` has open, on NFS: its type and its bytes.
    fn handle(file: impl AsFd, found: &Meta) -> io::Result<(i32, Vec<u8>)> {
        /// A `file_handle`, with the room for the longest.
        #[repr(C)]
        struct Handle {
            bytes: libc::c_uint,
            kind: libc::c_int,
            handle: [u8; libc::MAX_HANDLE_SZ as usize],
        }
        if crate::inject::failing("handle") {
            return Err(rustix::io::Errno::OPNOTSUPP.into());
        }
        let mut given = Handle {
            bytes: libc::MAX_HANDLE_SZ as libc::c_uint,
            kind: 0,
            handle: [0; libc::MAX_HANDLE_SZ as usize],
        };
        let mut mount = 0;
        // SAFETY: the name is a C string, empty, for what `file` has open,
        // and `given` is laid out as a `file_handle` that says how many
        // bytes it has room for after its header, which it has.
        let failed = unsafe {
            libc::name_to_handle_at(
                file.as_fd().as_raw_fd(),
                c"".as_ptr(),
                (&raw mut given).cast(),
                &mut mount,
                libc::AT_EMPTY_PATH,
            )
        } != 0;
        if failed {
            let error = io::Error::last_os_error();
            // Taken for on NFS by a test, where there are no handles, as on
            // overlayfs.
            return match crate::inject::on_nfs(&file) {
                Some(true) => Ok((0, [found.dev, found.ino].map(u64::to_le_bytes).concat())),
                _ => Err(error),
            };
        }
        let bytes = (given.bytes as usize).min(given.handle.len());
        Ok((given.kind, given.handle[..bytes].to_vec()))
    }

    /// As [`told`] says, of `existing`.
    pub fn chain(existing: &Path) -> (Vec<Option<NfsKey>>, bool) {
        let mut types = Types::default();
        told(existing, |path| {
            known(open(rustix::fs::CWD, path, OFlags::NOFOLLOW)?, &mut types)
        })
    }

    /// Has the kernel find `root`, and each directory above it, on NFS
    /// anew: it keeps what a name was for up to a minute, by default, while
    /// another host may have put another directory there since. Asked what a
    /// directory is now, it looks its names up again, so each is, from the
    /// top, before the next is looked up in it. `root` is followed as it is
    /// written, and by its canonical path, which may turn out to be another
    /// then.
    pub fn refresh(root: &Path) {
        /// The most times a root's canonical path is found again.
        const MOST: usize = 4;
        let mut types = Types::default();
        ask(root, &mut types);
        let mut found = fsys::nearest(root);
        for _ in 0..MOST {
            let Some((existing, _)) = &found else { return };
            ask(existing, &mut types);
            let again = fsys::nearest(root);
            if again == found {
                return;
            }
            found = again;
        }
    }

    /// Asks the NFS server what each directory of `path` is, from the top;
    /// nothing of one on another filesystem.
    fn ask(path: &Path, types: &mut Types) {
        let mut levels: Vec<&Path> = path
            .ancestors()
            .filter(|level| !level.as_os_str().is_empty())
            .collect();
        levels.reverse();
        for level in levels {
            let Ok(directory) = open(rustix::fs::CWD, level, OFlags::empty()) else {
                return;
            };
            if let Ok(found) = fsys::fstat(&directory)
                && let Ok(true) = types.on_nfs(&directory, found.dev)
            {
                let _ = rustix::fs::statx(
                    &directory,
                    "",
                    AtFlags::EMPTY_PATH | AtFlags::STATX_FORCE_SYNC,
                    StatxFlags::BASIC_STATS,
                );
            }
        }
    }
}

/// Elsewhere, no file is known so.
#[cfg(not(target_os = "linux"))]
mod system {
    use super::*;

    pub fn key(_: impl AsFd) -> io::Result<Option<NfsKey>> {
        Ok(None)
    }

    pub fn key_of(_: &OsStr, _: bool) -> io::Result<Option<NfsKey>> {
        Ok(None)
    }

    pub fn key_at(_: impl AsFd, _: &[u8]) -> io::Result<Option<NfsKey>> {
        Ok(None)
    }

    pub fn chain(existing: &Path) -> (Vec<Option<NfsKey>>, bool) {
        told(existing, |_| Ok(None))
    }

    pub fn refresh(_: &Path) {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::FileKey;

    fn known(ino: u64, handle: u8) -> NfsKey {
        NfsKey {
            ino,
            kind: 16,
            handle: vec![handle],
        }
    }

    /// The handle tells, asked for only of what has the inode of one of them;
    /// where it cannot be had then, that fails, as it may be one of them.
    #[test]
    fn a_handle_is_asked_for_only_of_an_inode_looked_for() {
        let temp = tempfile::tempdir().unwrap();
        let found = crate::fsys::stat_root(temp.path().as_os_str()).unwrap();
        let ino = found.ino;
        let identities = [
            Identity::NotThere,
            Identity::Nfs(known(ino, 1)),
            Identity::Nfs(known(ino + 1, 2)),
        ];
        let is = |key: io::Result<Option<NfsKey>>| is_any(&identities, &found, || key);
        assert!(is(Ok(Some(known(ino, 1)))).unwrap());
        // Another export's, or one made since with the same inode.
        assert!(!is(Ok(Some(known(ino, 2)))).unwrap());
        // On a filesystem here.
        assert!(!is(Ok(None)).unwrap());
        assert!(is(Err(io::Error::other("no handle"))).is_err());

        let asked = || panic!("asked for the handle");
        assert!(!is_any(&identities[2..], &found, asked).unwrap());
        assert!(!is_any(&[Identity::NotThere], &found, asked).unwrap());
        // On one kernel, its device and inode tell, and nothing is asked.
        assert!(is_any(&[found.key().into()], &found, asked).unwrap());
        let other = FileKey {
            dev: found.dev + 1,
            ino,
        };
        assert!(!is_any(&[other.into()], &found, asked).unwrap());
    }

    /// Each level is told of in its place, and one that could not be only
    /// where the root is on NFS.
    #[test]
    fn a_level_that_cannot_be_told_is_said_to_be() {
        let of = |levels: [&str; 3]| {
            let mut levels = levels.into_iter();
            told(Path::new("/a/b"), |_| match levels.next().unwrap() {
                "nfs" => Ok(Some(known(1, 1))),
                "here" => Ok(None),
                _ => Err(io::Error::other("no handle")),
            })
        };
        let nfs = Some(known(1, 1));
        assert_eq!(
            of(["nfs", "nfs", "here"]),
            (vec![nfs.clone(), nfs.clone(), None], false)
        );
        assert_eq!(of(["nfs", "fails", "here"]), (vec![nfs, None, None], true));
        assert_eq!(
            of(["fails", "fails", "here"]),
            (vec![None, None, None], true)
        );
        assert_eq!(
            of(["here", "fails", "here"]),
            (vec![None, None, None], false)
        );
    }

    /// tmpfs, ext4 and others have handles too, which are their kernel's own.
    #[test]
    fn what_is_not_on_nfs_has_no_key() {
        let Ok(found) = key_of(OsStr::new("/dev"), false) else {
            return;
        };
        assert_eq!(found, None);
        assert_eq!(chain(Path::new("/")), (vec![None], false));
    }
}
