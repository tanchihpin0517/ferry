//! Two hosts that share a NAS, whose roots may be one directory, or one
//! inside the other: on one machine, by the faults a debug build takes, which
//! have one server say it is on another kernel, and a directory be taken for
//! on NFS. Where the tests' temporary directory is on NFS, what NFS itself
//! knows each directory by is used.
#![cfg(target_os = "linux")]
#![allow(
    clippy::disallowed_methods,
    reason = "a test starts threads as it likes"
)]
#![allow(
    clippy::disallowed_macros,
    reason = "tests write to standard error as they like"
)]

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{MetadataExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// Everything under `root`: each path, its inode, and its content or what it
/// links to.
fn all(root: &Path) -> BTreeMap<PathBuf, (u64, Vec<u8>)> {
    let mut found = BTreeMap::new();
    let mut waiting = vec![root.to_owned()];
    while let Some(path) = waiting.pop() {
        let stat = fs::symlink_metadata(&path).unwrap();
        let content = if stat.is_dir() {
            waiting.extend(
                fs::read_dir(&path)
                    .unwrap()
                    .map(|name| name.unwrap().path()),
            );
            Vec::new()
        } else if stat.is_symlink() {
            fs::read_link(&path)
                .unwrap()
                .into_os_string()
                .into_encoded_bytes()
        } else {
            fs::read(&path).unwrap()
        };
        found.insert(path, (stat.ino(), content));
    }
    found
}

fn write(path: &Path, content: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}

/// A temporary directory, and its canonical path.
fn temporary() -> (tempfile::TempDir, PathBuf) {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().canonicalize().unwrap();
    (temp, path)
}

/// The sides of a transfer, each on a kernel of its own, and what is taken
/// for on NFS.
struct Apart<'a> {
    nfs: &'a Path,
    /// The side that says it is on another kernel.
    other: &'a str,
}

impl Apart<'_> {
    fn ferry(&self, args: &[&str], source: &Path, destination: &Path) -> Output {
        self.command(args, source, destination).output().unwrap()
    }

    fn command(&self, args: &[&str], source: &Path, destination: &Path) -> Command {
        let mut command = ferry(args, source, destination);
        command
            .env("FERRY_TEST_KERNEL", self.other)
            .env("FERRY_TEST_NFS", self.nfs);
        command
    }
}

/// `ferry` with `args`, from what is in `source`.
fn ferry(args: &[&str], source: &Path, destination: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_ferry"));
    command.args(args).arg(source).arg(destination);
    command
}

fn said(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

const COMMANDS: [&[&str]; 4] = [&["sync"], &["copy"], &["sync", "-n"], &["copy", "-n"]];

/// Each overlap is refused before anything changes, whichever side is on the
/// other kernel, in the very words of one machine.
#[test]
fn roots_that_overlap_on_a_shared_nas_are_refused_as_on_one_machine() {
    let (_temp, root) = temporary();
    let project = root.join("project");
    write(&project.join("file"), "data");
    write(&project.join("sub/deeper/other"), "more");
    write(&root.join("beside"), "beside");
    symlink(&project, root.join("link")).unwrap();
    let contents = |path: &Path| path.join("");
    let before = all(&root);
    for (source, destination, says) in [
        (contents(&project), project.clone(), "is the Source"),
        (
            contents(&project),
            root.join("link"),
            ", the Source: there is nothing",
        ),
        (contents(&project), project.join("sub"), "is inside"),
        (contents(&project), project.join("new/deeper"), "is inside"),
        (
            contents(&project.join("sub/deeper")),
            root.clone(),
            "the Source, is inside",
        ),
        (
            contents(&project.join("sub")),
            project.clone(),
            "the Source, is inside",
        ),
    ] {
        for args in COMMANDS {
            let here = ferry(args, &source, &destination).output().unwrap();
            for other in ["source", "destination"] {
                let output = Apart { nfs: &root, other }.ferry(args, &source, &destination);
                let what = format!("{args:?} {source:?} {destination:?}, {other}");
                assert_eq!(output.status.code(), Some(1), "{what}: {}", said(&output));
                assert_eq!(said(&output), said(&here), "{what}");
                assert_eq!(all(&root), before, "{what}");
            }
            if says != "is the Source" {
                assert!(said(&here).contains(says), "{}", said(&here));
            }
        }
    }
    // A file, and a symlink, as entries: each would be copied onto itself.
    for entry in ["project/file", "link"] {
        let output = Apart {
            nfs: &root,
            other: "source",
        }
        .ferry(
            &["copy"],
            &root.join(entry),
            &root.join(entry).parent().unwrap().join(""),
        );
        assert!(
            said(&output).contains("there is nothing to copy"),
            "{}",
            said(&output)
        );
        assert_eq!(all(&root), before);
    }
}

/// Two directories of one NAS, neither in the other, are synced, and
/// nothing is said of it; so are two on no NAS, whose kernels cannot be
/// compared.
#[test]
fn roots_apart_on_a_shared_nas_are_synced() {
    let (_temp, root) = temporary();
    let (source, destination) = (root.join("source"), root.join("destination"));
    write(&source.join("dir/file"), "data");
    let nowhere = root.join("nowhere");
    for nfs in [&root, &source, &destination, &nowhere] {
        write(&destination.join("extra/file"), "extra");
        let output = Apart {
            nfs,
            other: "source",
        }
        .ferry(&["sync"], &source.join(""), &destination);
        assert!(output.status.success(), "{}", said(&output));
        assert!(!said(&output).contains("warning"), "{}", said(&output));
        assert!(!destination.join("extra").exists());
        assert_eq!(fs::read(destination.join("dir/file")).unwrap(), b"data");
        fs::remove_dir_all(&destination).unwrap();
    }
}

/// The NAS is mounted somewhere in the Source, and the Destination is there:
/// neither root's directories above it say so, and the scan stops where it
/// reaches it, or the directory it is to be made in.
#[test]
fn a_destination_on_a_nas_mounted_in_the_source_is_never_gone_into() {
    for there in [true, false] {
        for args in COMMANDS {
            let (_temp, root) = temporary();
            let source = root.join("source");
            let nas = source.join("mnt/nas");
            write(&source.join("a/file"), "data");
            write(&nas.join("theirs/file"), "theirs");
            write(&source.join("z/file"), "data");
            let destination = nas.join("backup");
            if there {
                fs::create_dir(&destination).unwrap();
            }
            let before = all(&source);
            let apart = Apart {
                nfs: &nas,
                other: "destination",
            };
            let output = apart.ferry(args, &source.join(""), &destination);
            let what = format!("{args:?}, there: {there}: {}", said(&output));
            assert!(!output.status.success(), "{what}");
            assert!(
                said(&output).contains("inside the Source, at mnt/nas"),
                "{what}"
            );
            // All there was is as it was; what was written went no further
            // than what the Source has outside.
            let mut after = all(&source);
            for (path, was) in &before {
                let is = after.remove(path);
                assert_eq!(is.as_ref(), Some(was), "{path:?}, {what}");
            }
            for path in after.keys() {
                assert!(path.starts_with(&destination), "{path:?}, {what}");
                assert!(
                    !path.starts_with(destination.join("mnt/nas/backup/mnt")),
                    "{path:?}"
                );
            }
        }
    }
}

/// The NAS is mounted somewhere in the Destination, and the Source is there:
/// `sync` deletes neither the Source, nor what holds it, whether as what the
/// Source does not have, as in the way of a file of its, or as a directory
/// both have; and a dry run fails too.
#[test]
fn a_source_on_a_nas_mounted_in_the_destination_is_never_deleted() {
    // Where the Source is in the Destination, where the NAS is mounted
    // there, and what the Source has.
    for (at, nas, has) in [
        // What the Source does not have: the mount point, a directory that
        // holds it, and the Source itself a mount point.
        ("nas/project", "nas", "file"),
        ("extra/mnt/nas/a/project", "extra/mnt/nas", "file"),
        ("extra/project", "extra/project", "file"),
        // A file of the Source's goes where what holds it is.
        ("x/project", "x", "x"),
        // A directory of the Source's goes where the Source is.
        ("x", "x", "x/file"),
    ] {
        for args in [&["sync"][..], &["sync", "-n"], &["sync", "--listers", "4"]] {
            for other in ["source", "destination"] {
                let (_temp, root) = temporary();
                let source = root.join(at);
                write(&source.join(has), "precious");
                write(&source.join("more/of/it"), "precious");
                let before = all(&source);
                let nas = root.join(nas);
                let output = Apart { nfs: &nas, other }.ferry(args, &source.join(""), &root);
                let what = format!("{args:?} {at} {has}, {other}: {}", said(&output));
                assert!(!output.status.success(), "{what}");
                assert!(said(&output).contains("the Source's root"), "{what}");
                assert_eq!(all(&source), before, "{what}");
            }
        }
    }
}

/// The handles cannot be had, as from an old kernel: `sync` warns, once, and
/// goes on, where both roots are on NFS; `copy`, which deletes nothing, says
/// nothing, nor does `sync` where one root is not.
#[test]
fn sync_warns_where_what_nfs_knows_the_roots_by_cannot_be_had() {
    let (_temp, root) = temporary();
    let (source, destination) = (root.join("source"), root.join("destination"));
    write(&source.join("file"), "data");
    let warning = "whether one holds the other cannot be told here";
    for (args, nfs, warns) in [
        (&["sync"][..], &root, 1),
        (&["sync", "-n"], &root, 1),
        (&["copy"], &root, 0),
        (&["sync"], &source, 0),
        (&["sync"], &destination, 0),
    ] {
        let output = Apart {
            nfs,
            other: "source",
        }
        .command(args, &source.join(""), &destination)
        .env("FERRY_TEST_FAIL", "handle")
        .output()
        .unwrap();
        let what = format!("{args:?}, {nfs:?}: {}", said(&output));
        assert!(output.status.success(), "{what}");
        assert_eq!(said(&output).matches(warning).count(), warns, "{what}");
    }
    assert_eq!(fs::read(destination.join("file")).unwrap(), b"data");
}

/// Where the temporary directory is on NFS, as `scripts/filesystem-test.sh
/// nfs` has it, each overlap is refused with nothing taken for on NFS for the
/// test; `FERRY_TEST_NAS=required` fails it where it is not.
#[test]
fn roots_that_overlap_on_nfs_itself_are_refused() {
    let (_temp, root) = temporary();
    if rustix::fs::statfs(&root).unwrap().f_type != rustix::fs::NFS_SUPER_MAGIC {
        assert!(
            std::env::var_os("FERRY_TEST_NAS").is_none_or(|nas| nas != "required"),
            "{root:?} is not on NFS"
        );
        eprintln!("skipped: {root:?} is not on NFS");
        return;
    }
    let project = root.join("project");
    write(&project.join("sub/file"), "data");
    let before = all(&root);
    for (source, destination) in [
        (&project, &project),
        (&project, &project.join("sub")),
        (&project, &project.join("new")),
        (&project.join("sub"), &root),
    ] {
        for args in COMMANDS {
            let output = ferry(args, &source.join(""), destination)
                .env("FERRY_TEST_KERNEL", "source")
                .output()
                .unwrap();
            let what = format!("{args:?}: {}", said(&output));
            assert_eq!(output.status.code(), Some(1), "{what}");
            assert!(said(&output).contains("the Source"), "{what}");
            assert_eq!(all(&root), before, "{what}");
        }
    }
    let output = ferry(&["sync"], &project.join(""), &root.join("beside"))
        .env("FERRY_TEST_KERNEL", "source")
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", said(&output));
    assert!(!said(&output).contains("warning"), "{}", said(&output));
}
