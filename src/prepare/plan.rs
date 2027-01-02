//! What the client checks of the two roots before anything changes: that
//! neither holds the other, and that `sync` is not about to empty a
//! directory it is easy to name by mistake.
//!
//! Each server says what its root is, as its kernel knows it; see
//! [`RootIdentity`]. Two roots are compared by device and inode, never by
//! the text of their paths, when both servers run on the same kernel, where
//! those mean the same thing; and by what NFS knows them by when they do
//! not, as on two hosts that share a NAS; see [`crate::nfs`].

use anyhow::{Result, bail};

use super::ask::confirm_with;
use crate::protocol::{Guard, Identity, RootIdentity};
use crate::remote::Location;
use crate::transport::scope::Scope;

/// Both servers have said what their roots are, and neither has changed
/// anything: one root holding the other is refused, and a Destination
/// `sync` would empty by mistake asked about, before either goes on.
/// Returns what keeps each side off the other's root.
pub fn agree(
    source: (&RootIdentity, &Named),
    destination: (&RootIdentity, &Named),
    delete: bool,
    dry_run: bool,
    allow_dangerous_destination: bool,
    stopping: &Scope,
) -> Result<(Guard, Guard)> {
    match check(source.0, destination.0, delete, source.1, destination.1) {
        Verdict::Ok => {}
        Verdict::Refuse(reason) => bail!(reason),
        Verdict::Ask(what) if dry_run => {
            crate::status::say(format_args!("warning: {what} A real run would ask first."));
        }
        Verdict::Ask(_) if allow_dangerous_destination => {}
        Verdict::Ask(what) => confirm_with(
            &format!("{what} Sync into it anyway?"),
            "not synced",
            "pass --allow-dangerous-destination to sync into it",
            stopping,
        )?,
    }
    Ok(guards(source.0, destination.0))
}

/// What the client makes of the two roots.
#[derive(Debug, PartialEq, Eq)]
pub enum Verdict {
    /// Nothing to say.
    Ok,
    /// Refused: one root holds the other. It says why.
    Refuse(String),
    /// `sync` would empty a directory easily named by mistake: asked about,
    /// or refused without a terminal. It says what the directory is.
    Ask(String),
}

/// How a root is named in a message: as the user wrote it, and where.
pub struct Named<'a> {
    pub shown: &'a str,
    pub location: &'a Location,
}

/// Checks the Source's root and the Destination's against each other. With
/// `delete`, as `sync`, also whether the Destination is `/`, a home
/// directory, or a directory that holds one.
pub fn check(
    source: &RootIdentity,
    destination: &RootIdentity,
    delete: bool,
    from: &Named,
    to: &Named,
) -> Verdict {
    let (doing, copy_or_sync) = if delete {
        ("syncing", "sync")
    } else {
        ("copying", "copy")
    };
    // Nothing could keep either off the other's root.
    if same_kernel(source, destination) {
        for (root, named) in [(source, from), (destination, to)] {
            if root.exists && root.chain.is_empty() {
                return Verdict::Refuse(format!(
                    "cannot tell what {} is, to see that neither root holds the other.",
                    named.shown
                ));
            }
        }
    }
    if let Some(overlap) = overlap(source, destination) {
        let (from, to) = (from.shown, to.shown);
        return Verdict::Refuse(match overlap {
            Overlap::Same => format!(
                "{to} is {from}, the Source: there is nothing to {copy_or_sync}. Choose a DESTINATION apart from it."
            ),
            Overlap::DestinationInside => format!(
                "{to} is inside {from}, the Source: {doing} would {}. Choose a DESTINATION outside it.",
                if delete {
                    "delete what the Source has there"
                } else {
                    "copy the Source into itself"
                }
            ),
            Overlap::SourceInside => format!(
                "{from}, the Source, is inside {to}: {doing} would {}. Choose a DESTINATION that does not hold it.",
                if delete {
                    "delete the Source"
                } else {
                    "write into the Source as it is read"
                }
            ),
        });
    }
    if !delete {
        return Verdict::Ok;
    }
    match dangerous(destination, to) {
        Some(what) => Verdict::Ask(format!(
            "{}{what}; sync would delete everything in it that {} does not have.",
            to.shown, from.shown
        )),
        None => Verdict::Ok,
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Overlap {
    Same,
    DestinationInside,
    SourceInside,
}

/// How the roots overlap, if they do, as their chains say.
fn overlap(source: &RootIdentity, destination: &RootIdentity) -> Option<Overlap> {
    let (source_chain, destination_chain) = chains(source, destination);
    let holds =
        |chain: &[Identity], root: &Identity| *root != Identity::NotThere && chain.contains(root);
    let source_root = source_chain.first()?;
    if destination.exists {
        let destination_root = destination_chain.first()?;
        if holds(&destination_chain[..1], source_root) {
            return Some(Overlap::Same);
        }
        if holds(&destination_chain[1..], source_root) {
            return Some(Overlap::DestinationInside);
        }
        if holds(&source_chain[1..], destination_root) {
            return Some(Overlap::SourceInside);
        }
        None
    } else {
        // Not there yet: it is to be made inside its nearest ancestor that
        // is, the first of its chain.
        holds(&destination_chain, source_root).then_some(Overlap::DestinationInside)
    }
}

/// Each root and the directories above it, as the other side can tell them,
/// the Source's first.
fn chains(source: &RootIdentity, destination: &RootIdentity) -> (Vec<Identity>, Vec<Identity>) {
    let same_kernel = same_kernel(source, destination);
    let chain = |root: &RootIdentity| match same_kernel {
        true => root.chain.iter().copied().map(Identity::Kernel).collect(),
        false => root
            .nfs
            .iter()
            .cloned()
            .map(|key| key.map_or(Identity::NotThere, Identity::Nfs))
            .collect(),
    };
    (chain(source), chain(destination))
}

/// Whether the two roots, on different kernels, are both on NFS, and could
/// not be compared there.
pub fn untold(source: &RootIdentity, destination: &RootIdentity) -> bool {
    let on_nfs = |root: &RootIdentity| root.untold || matches!(root.nfs.first(), Some(Some(_)));
    !same_kernel(source, destination)
        && on_nfs(source)
        && on_nfs(destination)
        && (source.untold || destination.untold)
}

/// Whether two roots are on the same running kernel, where their devices and
/// inodes can be compared.
fn same_kernel(source: &RootIdentity, destination: &RootIdentity) -> bool {
    !source.kernel.is_empty() && source.kernel == destination.kernel
}

/// What makes a Destination one `sync` should ask about, said after its
/// name: `/`, a home directory, or a directory that holds one.
fn dangerous(destination: &RootIdentity, to: &Named) -> Option<String> {
    if !destination.exists {
        return None;
    }
    let location = to.location;
    let place = match location {
        Location::Local(_) => "this machine".to_owned(),
        Location::Remote { host, .. } => host.clone(),
    };
    let canonical = destination.canonical.as_slice();
    if canonical == b"/" {
        return Some(format!(" is / on {place}"));
    }
    for home in &destination.homes {
        if canonical == home.as_slice() {
            // `host:` alone is the home directory: said so, as it is easy to
            // write without meaning to.
            // Named as it is, the home directory needs no naming again; `host:`
            // alone is said to be one, as it is easy to write without meaning
            // to.
            let named = match location {
                // `host:`, or its path, as `host:~` is once probed.
                Location::Remote { path, .. } => path.is_empty() || path == home,
                Location::Local(_) => to.shown.as_bytes() == home.as_slice(),
            };
            return Some(if named {
                format!(" is the home directory on {place}")
            } else {
                format!(
                    " is the home directory {} on {place}",
                    String::from_utf8_lossy(home)
                )
            });
        }
        if home.starts_with(canonical) && home.get(canonical.len()) == Some(&b'/') {
            return Some(format!(
                " holds the home directory {} on {place}",
                String::from_utf8_lossy(home)
            ));
        }
    }
    None
}

/// What each peer is kept from during the transfer, behind the check before
/// it: the Source's scan from the Destination's root, or the directory it is
/// to be made in, and the Destination from the Source's root and each
/// directory above it. Returns the Source's guard, then the Destination's.
/// Roots on different kernels, and not on NFS, guard nothing.
pub fn guards(source: &RootIdentity, destination: &RootIdentity) -> (Guard, Guard) {
    let (mut protect, mut avoid) = chains(source, destination);
    avoid.truncate(1);
    for chain in [&mut protect, &mut avoid] {
        if chain.iter().all(|held| *held == Identity::NotThere) {
            chain.clear();
        }
    }
    (
        Guard {
            avoid,
            protect: Vec::new(),
        },
        Guard {
            avoid: Vec::new(),
            protect,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{FileKey, NfsKey};

    fn key(ino: u64) -> FileKey {
        FileKey { dev: 1, ino }
    }

    /// A root at `/` + `names`, its chain made of inodes 1 for `/`, then
    /// `inodes` downwards.
    fn root(path: &str, inodes: &[u64], exists: bool) -> RootIdentity {
        let mut chain: Vec<FileKey> = inodes.iter().rev().map(|&ino| key(ino)).collect();
        chain.push(key(1));
        RootIdentity {
            kernel: "boot".to_owned(),
            canonical: path.as_bytes().to_vec(),
            exists,
            chain,
            homes: vec![b"/home/me".to_vec()],
            ..RootIdentity::default()
        }
    }

    fn local(path: &str) -> Location {
        Location::Local(path.into())
    }

    fn verdict(
        source: &RootIdentity,
        destination: &RootIdentity,
        delete: bool,
        to: &Location,
    ) -> Verdict {
        let from = local("src");
        check(
            source,
            destination,
            delete,
            &Named {
                shown: "src",
                location: &from,
            },
            &Named {
                shown: "dst",
                location: to,
            },
        )
    }

    fn refused(verdict: Verdict, says: &str) {
        match verdict {
            Verdict::Refuse(reason) => assert!(reason.contains(says), "{reason}"),
            other => panic!("expected a refusal saying {says:?}, got {other:?}"),
        }
    }

    fn asked(verdict: Verdict, says: &str) {
        match verdict {
            Verdict::Ask(question) => assert!(question.contains(says), "{question}"),
            other => panic!("expected a question saying {says:?}, got {other:?}"),
        }
    }

    #[test]
    fn overlapping_roots_are_refused_for_copy_and_sync() {
        let a = root("/a", &[10], true);
        let a_sub = root("/a/sub", &[10, 11], true);
        let a_new = root("/a/new", &[10], false);
        let to = local("dst");
        for delete in [false, true] {
            refused(verdict(&a, &a, delete, &to), "is src, the Source");
            refused(verdict(&a, &a_sub, delete, &to), "is inside src");
            refused(verdict(&a_sub, &a, delete, &to), "is inside dst");
            refused(verdict(&a, &a_new, delete, &to), "is inside src");
        }
    }

    #[test]
    fn roots_apart_are_not_refused() {
        let a = root("/a", &[10], true);
        let b = root("/b", &[20], true);
        let b_new = root("/b/new", &[20], false);
        let to = local("dst");
        assert_eq!(verdict(&a, &b, true, &to), Verdict::Ok);
        assert_eq!(verdict(&a, &b_new, true, &to), Verdict::Ok);
        // A Destination missing beside the Source is not inside it.
        let a_sibling = root("/a2", &[], false);
        assert_eq!(verdict(&a, &a_sibling, true, &to), Verdict::Ok);
    }

    /// A root that is there, and that looking at failed for, could not be
    /// kept from the other: refused, on the same kernel.
    #[test]
    fn a_root_that_cannot_be_told_is_refused() {
        let a = root("/a", &[10], true);
        let unknown = RootIdentity {
            chain: Vec::new(),
            ..root("/b", &[], true)
        };
        let to = local("dst");
        for delete in [false, true] {
            refused(
                verdict(&a, &unknown, delete, &to),
                "cannot tell what dst is",
            );
            refused(
                verdict(&unknown, &a, delete, &to),
                "cannot tell what src is",
            );
        }
        let elsewhere = RootIdentity {
            kernel: "another".to_owned(),
            ..unknown
        };
        assert_eq!(verdict(&elsewhere, &a, true, &to), Verdict::Ok);
    }

    #[test]
    fn roots_on_different_kernels_are_never_compared() {
        let a = root("/a", &[10], true);
        let mut elsewhere = root("/a", &[10], true);
        elsewhere.kernel = "another".to_owned();
        assert_eq!(verdict(&a, &elsewhere, true, &local("dst")), Verdict::Ok);
        let mut unknown = a.clone();
        unknown.kernel = String::new();
        assert_eq!(
            verdict(&unknown, &unknown, true, &local("dst")),
            Verdict::Ok
        );
    }

    /// What NFS knows a directory by, in the export `of`.
    fn known(ino: u64, of: u8) -> NfsKey {
        NfsKey {
            ino,
            kind: 16,
            handle: vec![of, ino as u8],
        }
    }

    /// A root on `kernel`, whose chain is `nfs`, the nearest first: each an
    /// inode and its export, or not on NFS. No device and inode of it says
    /// anything there.
    fn on_nfs(kernel: &str, nfs: &[Option<(u64, u8)>], exists: bool) -> RootIdentity {
        RootIdentity {
            kernel: kernel.to_owned(),
            nfs: nfs
                .iter()
                .map(|level| level.map(|(ino, of)| known(ino, of)))
                .collect(),
            ..root("/a", &[10], exists)
        }
    }

    /// Two hosts mount one export, at a path of their own, one of them a
    /// directory in it: what overlaps is refused as on one kernel.
    #[test]
    fn roots_that_overlap_on_nfs_are_refused_on_different_kernels() {
        let export = Some((256, 1));
        let (a, sub) = (Some((10, 1)), Some((11, 1)));
        let source = |nfs: &[_]| on_nfs("one", nfs, true);
        let there = |nfs: &[_]| on_nfs("two", nfs, true);
        let missing = |nfs: &[_]| on_nfs("two", nfs, false);
        let to = local("dst");
        for delete in [false, true] {
            for (from, into, says) in [
                (
                    source(&[a, export, None]),
                    there(&[a, None, None]),
                    "is src, the Source",
                ),
                (
                    source(&[export, None]),
                    there(&[export, None, None]),
                    "is src, the Source",
                ),
                (
                    source(&[a, export, None]),
                    there(&[sub, a, export, None]),
                    "is inside src",
                ),
                (
                    source(&[a, None]),
                    missing(&[a, export, None]),
                    "is inside src",
                ),
                (
                    source(&[a, None]),
                    missing(&[sub, a, None]),
                    "is inside src",
                ),
                (
                    source(&[sub, a, export, None]),
                    there(&[a, None]),
                    "src, the Source, is inside dst",
                ),
                (
                    source(&[a, export, None]),
                    there(&[export, None]),
                    "src, the Source, is inside dst",
                ),
                // The Source on a disk of its own, mounted in the NAS.
                (
                    source(&[None, a, export, None]),
                    there(&[a, None]),
                    "src, the Source, is inside dst",
                ),
            ] {
                refused(verdict(&from, &into, delete, &to), says);
            }
        }
    }

    /// The same inode of another export, whose root has the same on every
    /// one, or made again in the same export, is another directory; and what
    /// is not on NFS on either side is never taken for the same.
    #[test]
    fn roots_on_different_kernels_apart_on_nfs_are_not_refused() {
        let source = on_nfs("one", &[Some((256, 1)), None], true);
        for (nfs, exists) in [
            (&[Some((256, 2)), None][..], true),
            (&[Some((10, 2)), Some((256, 2)), None], true),
            (&[Some((10, 2)), Some((256, 2)), None], false),
            (&[None, None], true),
            (&[None, None], false),
            (&[], true),
        ] {
            let destination = on_nfs("two", nfs, exists);
            assert_eq!(
                verdict(&source, &destination, true, &local("dst")),
                Verdict::Ok
            );
            assert_eq!(
                verdict(&destination, &source, true, &local("dst")),
                Verdict::Ok
            );
            assert!(!untold(&source, &destination));
        }
        let neither = on_nfs("one", &[None, None], true);
        let nor = on_nfs("two", &[None, None], true);
        assert_eq!(verdict(&neither, &nor, true, &local("dst")), Verdict::Ok);
        assert_eq!(guards(&neither, &nor), (Guard::default(), Guard::default()));
        // On one kernel, what NFS says is not asked.
        let same = on_nfs("one", &[Some((256, 1))], true);
        let beside = RootIdentity {
            chain: vec![key(99)],
            ..same.clone()
        };
        assert_eq!(verdict(&same, &beside, true, &local("dst")), Verdict::Ok);
    }

    /// Both roots are on NFS, on two kernels, and what it knows one by could
    /// not be had: said so; with one not on NFS, or on one kernel, there is
    /// nothing to say.
    #[test]
    fn roots_on_nfs_that_cannot_be_compared_are_said_to_be() {
        let told = |kernel| on_nfs(kernel, &[Some((10, 1)), None], true);
        let not = |kernel| RootIdentity {
            untold: true,
            ..on_nfs(kernel, &[None, None], true)
        };
        assert!(untold(&told("one"), &not("two")));
        assert!(untold(&not("one"), &told("two")));
        assert!(untold(&not("one"), &not("two")));
        assert!(!untold(&told("one"), &told("two")));
        assert!(!untold(&not("one"), &not("one")));
        let elsewhere = on_nfs("two", &[None, None], true);
        assert!(!untold(&not("one"), &elsewhere));
        assert!(!untold(&elsewhere, &not("one")));
        // Neither can be refused.
        assert_eq!(
            verdict(&not("one"), &not("two"), true, &local("dst")),
            Verdict::Ok
        );
    }

    #[test]
    fn sync_asks_before_emptying_root_or_a_home() {
        let a = root("/a", &[10], true);
        let to = local("dst");
        // On the same kernel, `/` holds the Source, and is refused as that;
        // a Source elsewhere is asked about.
        let slash = root("/", &[], true);
        refused(verdict(&a, &slash, true, &to), "is inside dst");
        let mut elsewhere = a.clone();
        elsewhere.kernel = "another".to_owned();
        asked(
            verdict(&elsewhere, &slash, true, &to),
            "is / on this machine",
        );
        let home = root("/home/me", &[30, 31], true);
        asked(
            verdict(&a, &home, true, &to),
            "is the home directory /home/me on",
        );
        let homes = root("/home", &[30], true);
        asked(
            verdict(&a, &homes, true, &to),
            "holds the home directory /home/me",
        );
        let remote_home = Location::Remote {
            host: "web1".to_owned(),
            path: Vec::new(),
        };
        asked(
            verdict(&a, &home, true, &remote_home),
            "is the home directory on web1",
        );
        // `web1:~`, once probed, names it by its path.
        let by_path = Location::Remote {
            host: "web1".to_owned(),
            path: b"/home/me".to_vec(),
        };
        asked(
            verdict(&a, &home, true, &by_path),
            "is the home directory on web1",
        );
    }

    #[test]
    fn copy_never_asks() {
        let a = root("/a", &[10], true);
        let home = root("/home/me", &[30, 31], true);
        assert_eq!(verdict(&a, &home, false, &local("dst")), Verdict::Ok);
    }

    #[test]
    fn a_directory_beside_a_home_is_not_one() {
        let a = root("/a", &[10], true);
        let beside = root("/home/meme", &[30, 32], true);
        assert_eq!(verdict(&a, &beside, true, &local("dst")), Verdict::Ok);
    }

    #[test]
    fn guards_keep_each_peer_from_the_other_root() {
        let a = root("/a", &[10], true);
        let b = root("/b", &[20], true);
        let (source, destination) = guards(&a, &b);
        assert_eq!(source.avoid, vec![key(20).into()]);
        assert_eq!(destination.protect, vec![key(10).into(), key(1).into()]);
        let mut elsewhere = b.clone();
        elsewhere.kernel = "another".to_owned();
        assert_eq!(guards(&a, &elsewhere), (Guard::default(), Guard::default()));
        // One to be made is kept from by the directory it is made in.
        let (source, _) = guards(&a, &root("/b/new", &[20], false));
        assert_eq!(source.avoid, vec![key(20).into()]);
    }

    /// On different kernels, each is kept from the other by what NFS knows
    /// it by; the Source's root stays the first of what is protected, where
    /// it is not on NFS itself.
    #[test]
    fn guards_keep_each_peer_from_the_other_root_on_nfs() {
        let nfs = |ino| Identity::Nfs(known(ino, 1));
        let a = on_nfs("one", &[None, Some((10, 1)), None], true);
        let b = on_nfs("two", &[Some((20, 1)), Some((256, 1)), None], true);
        let (source, destination) = guards(&a, &b);
        assert_eq!(source.avoid, vec![nfs(20)]);
        assert_eq!(
            destination.protect,
            vec![Identity::NotThere, nfs(10), Identity::NotThere]
        );
        let (source, destination) = guards(&b, &a);
        assert!(source.avoid.is_empty());
        assert_eq!(
            destination.protect,
            vec![nfs(20), nfs(256), Identity::NotThere]
        );
    }
}
