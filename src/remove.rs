//! Deleting trees, for `sync` and for what is in the way of something else.
//!
//! Every directory is emptied by whichever deleter is free, so a deletion
//! spreads over directories. That is the only way it goes faster: within one
//! directory the kernel takes its lock for each name, and on a filesystem over
//! the network each name is a round trip, some 0.65 ms on WekaFS, so one
//! thread deletes a million files in about 11 minutes. Sixteen, each in a
//! directory of its own, were 14 to 16 times as fast there, and 3 to 10 times
//! on NFS.
//!
//! What a directory holds is known from its listing: what is no directory is
//! unlinked at once, and only a directory is opened, so that a file costs one
//! round trip, not two. A directory is listed a read at a time, each read's
//! names deleted before the next, so that what a directory holds, however
//! many, is never held whole.
//!
//! What cannot be deleted stays, with each directory that holds it, as what
//! is kept does, and the rest is deleted all the same, as rsync's is; but
//! nothing more is once the transfer is to stop.
//!
//! What may be to be kept is never deleted for want of knowing: where a name
//! cannot be looked at, to tell whether the rules, `-x`, or the Source's root
//! keep it, it stays, as what cannot be deleted does, and is said so.

use std::collections::{HashMap, HashSet};
use std::io;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::Scope;

use rustix::fs::FileType;

use crate::errors::{self, Met};
use crate::fsys::{self, Elsewhere, Excluded, Keep, Listed, Meta, Protected};
use crate::interrupt::{self, LetIn, Reached};
use crate::nfs;
use crate::profile::{self, State};
use crate::protocol::{FileKey, NfsKey};
use crate::sorted::{self, Sorted, Spill};

/// How many threads delete at once, the calling one included: as many as
/// gained, each in a directory of its own, on the filesystems measured.
pub const DELETERS: usize = 16;

/// Deletes each of `names` from `directory`, with everything under it, as
/// [`fsys::remove_tree`] says, with up to `deleters` threads, the calling one
/// included. With each name, whether it may be a directory: one that is not
/// is unlinked at once, and gone into only if it is one after all. Returns
/// what became of each name, in their order: of one that stays, as
/// something under it could not be deleted, an [`Undeleted`]. Once an error
/// that stops the transfer is met, or `stopped` says so, nothing more is
/// deleted, and what was not is an error. `removed` is told of each
/// entry deleted, as it is, and which of the names given it is, if it is
/// one, so that the deletions are counted, and said, as they go. `directory`
/// is at `at`, from the server's root, for `keep`'s filter.
pub fn trees(
    directory: BorrowedFd,
    at: &[u8],
    names: &[(Vec<u8>, bool)],
    keep: &Keep,
    deleters: usize,
    stopped: &(dyn Fn() -> bool + Sync),
    removed: &(dyn Fn(Option<usize>) + Sync),
) -> Vec<io::Result<()>> {
    trees_with(
        directory,
        at,
        names,
        keep,
        deleters,
        stopped,
        fsys::LIST_BYTES,
        &|_| {},
        removed,
    )
    .0
}

/// As [`trees`], each read of a directory asking for `room` bytes of names,
/// and `pass_ended` called on each directory as a pass over it ends; with
/// the most names that waited at once to be gone into.
#[allow(clippy::too_many_arguments)]
fn trees_with(
    directory: BorrowedFd,
    at: &[u8],
    names: &[(Vec<u8>, bool)],
    keep: &Keep,
    deleters: usize,
    stopped: &(dyn Fn() -> bool + Sync),
    room: usize,
    pass_ended: &(dyn Fn(BorrowedFd) + Sync),
    removed: &(dyn Fn(Option<usize>) + Sync),
) -> (Vec<io::Result<()>>, usize) {
    let work = Work {
        top: directory,
        given: match keep.filter.is_empty() {
            true => Vec::new(),
            false => names
                .iter()
                .map(|(name, _)| crate::manifest::join(at, name))
                .collect(),
        },
        keep,
        deepest: crate::inject::remove_depth().unwrap_or(fsys::REMOVE_DEPTH),
        deleters: deleters.max(1),
        stopped,
        room,
        pass_ended,
        removed,
        removals: names.iter().map(|_| Removal::default()).collect(),
        queue: Mutex::new(Queue {
            tasks: Vec::new(),
            unfinished: 0,
            idle: 0,
            helpers: 0,
            most: 0,
        }),
        changed: Condvar::new(),
    };
    std::thread::scope(|scope| {
        // The first name is taken first.
        for (removal, (name, directory)) in names.iter().enumerate().rev() {
            work.push(
                scope,
                Task::Name(Name {
                    parent: None,
                    name: name.clone(),
                    directory: *directory,
                    removal,
                    depth: 0,
                    path: Vec::new(),
                }),
            );
        }
        work.deleter(scope, State::ToDelete);
    });
    let most = work.queue.into_inner().expect("not poisoned").most;
    let results = work
        .removals
        .into_iter()
        .map(|removal| {
            removal
                .result
                .into_inner()
                .expect("not poisoned")
                .expect("every name settled")
        })
        .collect();
    (results, most)
}

/// What a deleter does.
enum Task {
    Name(Name),
    /// Reads on in a directory being emptied, and deletes what the read
    /// brings.
    More(Arc<Node>),
}

/// A name to go into: one of the names given, or one in a directory being
/// emptied.
struct Name {
    /// The directory it is in; none for one of the names given, which is in
    /// the caller's.
    parent: Option<Arc<Node>>,
    name: Vec<u8>,
    /// Whether it may be a directory, as the listing says.
    directory: bool,
    /// Which of the names given it is under.
    removal: usize,
    /// How deep its directory is: 0 for the caller's.
    depth: usize,
    /// Where it is under the name given it is under, for an [`Elsewhere`].
    path: Vec<u8>,
}

/// A directory being emptied.
struct Node {
    name: Vec<u8>,
    path: Vec<u8>,
    directory: Arc<OwnedFd>,
    /// If it was let into: given back its permissions if it stays.
    let_in: Mutex<Option<LetIn>>,
    /// The directory it is in, taken when it is done with, so that no chain
    /// of them is dropped by recursion; none for one of the names given.
    parent: Mutex<Option<Arc<Node>>>,
    removal: usize,
    depth: usize,
    /// Its subdirectories not done with yet, and one more while its names
    /// are read and deleted.
    pending: AtomicUsize,
    /// It holds what stays, a directory on another filesystem, what the
    /// rules leave out, or what could not be deleted, and so stays.
    pinned: AtomicBool,
    /// Where its names are read, a read at a time; held while a read's names
    /// are deleted, so that one deleter at a time deletes in it.
    listing: Mutex<fsys::Batches>,
    /// The pass over it read some names: should it then not be empty, it is
    /// read again from its start.
    read: AtomicBool,
}

/// Why one of the names given was not deleted: something under it could not
/// be, `path`, the least by bytes, for `error`, and so many `more`. All
/// else under it is deleted, but what the rules or another filesystem keep.
#[derive(Debug)]
struct Undeleted {
    path: Vec<u8>,
    error: io::Error,
    more: u64,
}

impl std::fmt::Display for Undeleted {
    fn fmt(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
        if !self.path.is_empty() {
            let path = crate::printable::path(&self.path);
            write!(formatter, "{path} in it could not be deleted: ")?;
        }
        write!(formatter, "{}", self.error)?;
        match self.more {
            0 => Ok(()),
            more => write!(formatter, "; nor could {more} more in it be"),
        }
    }
}

impl std::error::Error for Undeleted {}

/// What becomes of one of the names given.
#[derive(Default)]
struct Removal {
    /// The first error under it that stops the transfer, or that it
    /// stopped: nothing more under it is deleted.
    halt: Mutex<Option<io::Error>>,
    halted: AtomicBool,
    /// What under it could not be deleted, the least by path, and how many
    /// more; the name itself is under it by no path.
    undeleted: Mutex<Option<Undeleted>>,
    /// The first directory under it, by path, on another filesystem.
    elsewhere: Mutex<Option<Vec<u8>>>,
    /// The first entry under it, by path, that the rules leave out.
    excluded: Mutex<Option<Vec<u8>>>,
    result: Mutex<Option<io::Result<()>>>,
}

impl Removal {
    /// What is at `path` under it could not be deleted: it stays, and the
    /// rest is deleted all the same, unless the error stops the transfer.
    fn fail(&self, path: &[u8], error: io::Error) {
        if errors::io_means(&error, Met::Deleting).stops() {
            return self.halt(error);
        }
        let mut undeleted = self.undeleted.lock().expect("not poisoned");
        let more = undeleted.as_ref().map_or(0, |kept| kept.more + 1);
        match &mut *undeleted {
            Some(kept) if kept.path.as_slice() <= path => kept.more = more,
            other => {
                *other = Some(Undeleted {
                    path: path.to_vec(),
                    error,
                    more,
                });
            }
        }
    }

    /// Nothing more under it is deleted, for `error`.
    fn halt(&self, error: io::Error) {
        self.halt.lock().expect("not poisoned").get_or_insert(error);
        self.halted.store(true, Ordering::Release);
    }

    fn halted(&self) -> bool {
        self.halted.load(Ordering::Acquire)
    }

    /// Keeps the least path by bytes, whatever the order the paths are met
    /// in.
    fn elsewhere(&self, path: Vec<u8>) {
        least(&self.elsewhere, path);
    }

    /// As [`Self::elsewhere`], for what the rules leave out.
    fn excluded(&self, path: Vec<u8>) {
        least(&self.excluded, path);
    }

    fn settle(&self, result: io::Result<()>) {
        *self.result.lock().expect("not poisoned") = Some(result);
    }

    /// The result of a name whose removal is over: what halted it, or what
    /// could not be deleted, or, if something under it stays on another
    /// filesystem, that, or, if something under it is left out by the
    /// rules, that.
    fn outcome(&self, pinned: bool) -> io::Result<()> {
        if let Some(error) = self.halt.lock().expect("not poisoned").take() {
            return Err(error);
        }
        if let Some(undeleted) = self.undeleted.lock().expect("not poisoned").take() {
            // The name itself, alone, as it is.
            return Err(match undeleted.path.is_empty() && undeleted.more == 0 {
                true => undeleted.error,
                false => io::Error::new(undeleted.error.kind(), undeleted),
            });
        }
        if pinned {
            let elsewhere = self.elsewhere.lock().expect("not poisoned").take();
            let excluded = self.excluded.lock().expect("not poisoned").take();
            return Err(match (elsewhere, excluded) {
                (None, Some(path)) => io::Error::other(Excluded { path }),
                (path, _) => io::Error::other(Elsewhere {
                    path: path.unwrap_or_default(),
                }),
            });
        }
        Ok(())
    }
}

/// Keeps in `first` the least path by bytes, whatever the order the paths
/// are met in.
fn least(first: &Mutex<Option<Vec<u8>>>, path: Vec<u8>) {
    let mut first = first.lock().expect("not poisoned");
    if first.as_ref().is_none_or(|kept| path < *kept) {
        *first = Some(path);
    }
}

/// Tasks to take, last in first out, so that each deleter goes down a tree
/// as far as it can, and holds few directories open.
struct Queue {
    tasks: Vec<Task>,
    /// Tasks queued or being done.
    unfinished: usize,
    /// Deleters waiting for a task.
    idle: usize,
    /// Threads started besides the calling one.
    helpers: usize,
    /// The most tasks queued at once.
    most: usize,
}

struct Work<'a> {
    top: BorrowedFd<'a>,
    /// Each name given, by its path from the server's root, where `keep` has
    /// rules to match what is under it by.
    given: Vec<Vec<u8>>,
    keep: &'a Keep,
    deepest: usize,
    deleters: usize,
    stopped: &'a (dyn Fn() -> bool + Sync),
    /// How many bytes of names a read of a directory asks for.
    room: usize,
    pass_ended: &'a (dyn Fn(BorrowedFd) + Sync),
    /// Told of each entry deleted, and which of the names given it is, if
    /// it is one.
    removed: &'a (dyn Fn(Option<usize>) + Sync),
    removals: Vec<Removal>,
    queue: Mutex<Queue>,
    changed: Condvar,
}

/// What became of a name gone into.
enum Entered {
    Removed,
    Opened {
        directory: Arc<OwnedFd>,
        let_in: Option<LetIn>,
    },
    Elsewhere,
    LeftOut,
}

impl<'a> Work<'a> {
    /// Whether what is at `under`, under the name given `removal`, is left
    /// out by the rules, and so kept.
    fn left_out(&self, removal: usize, under: &[u8], is_directory: bool) -> bool {
        !self.keep.filter.is_empty()
            && left_out(self.keep, &self.given[removal], under, is_directory)
    }

    /// Queues `task`, and starts another deleter for it if none is free and
    /// there may be more.
    fn push<'scope>(&'scope self, scope: &'scope Scope<'scope, '_>, task: Task) {
        let start = {
            let mut queue = self.queue.lock().expect("not poisoned");
            queue.tasks.push(task);
            queue.most = queue.most.max(queue.tasks.len());
            queue.unfinished += 1;
            let start = queue.idle == 0 && queue.helpers + 1 < self.deleters;
            if start {
                queue.helpers += 1;
            }
            start
        };
        if start {
            crate::threads::spawn_scoped(scope, "delete", move || {
                let _thread = profile::thread("delete");
                self.deleter(scope, State::Work);
            });
        } else {
            self.changed.notify_one();
        }
    }

    /// Takes tasks and does them, waiting in `idle` for one, until there are
    /// none left anywhere.
    fn deleter<'scope>(&'scope self, scope: &'scope Scope<'scope, '_>, idle: State) {
        loop {
            let task = {
                let mut queue = self.queue.lock().expect("not poisoned");
                loop {
                    if let Some(task) = queue.tasks.pop() {
                        break Some(task);
                    }
                    if queue.unfinished == 0 {
                        break None;
                    }
                    queue.idle += 1;
                    queue = profile::wait(idle, || self.changed.wait(queue)).expect("not poisoned");
                    queue.idle -= 1;
                }
            };
            let Some(task) = task else {
                self.changed.notify_all();
                return;
            };
            profile::wait(State::Delete, || match task {
                Task::Name(name) => self.go_into(scope, name),
                Task::More(node) => self.more(scope, node),
            });
            let mut queue = self.queue.lock().expect("not poisoned");
            queue.unfinished -= 1;
            if queue.unfinished == 0 {
                self.changed.notify_all();
            }
        }
    }

    /// Deletes `task`'s name, if it is no directory, or empties it, queueing
    /// its subdirectories.
    fn go_into<'scope>(&'scope self, scope: &'scope Scope<'scope, '_>, task: Name) {
        let removal = &self.removals[task.removal];
        if (self.stopped)() {
            removal.halt(io::Error::other("the transfer stopped"));
        }
        if removal.halted() {
            return self.done_with(scope, task, Ok(None));
        }
        let parent = task
            .parent
            .as_ref()
            .map_or(self.top, |parent| parent.directory.as_fd());
        // What the rules leave out under a name given stays, and so does all
        // that holds it.
        let mut looked = None;
        if task.parent.is_some() && !self.keep.filter.is_empty() {
            let found = fsys::stat(parent, &task.name);
            let left_out = match &found {
                Ok(found) => {
                    self.left_out(task.removal, &task.path, found.kind == FileType::Directory)
                }
                Err(error) => is_gone(error) && self.left_out(task.removal, &task.path, false),
            };
            if left_out {
                removal.excluded(task.path.clone());
                return self.done_with(scope, task, Ok(Some(())));
            }
            match found {
                Ok(found) => looked = Some(found),
                Err(error) => return self.done_with(scope, task, Err(error)),
            }
        }
        if !task.directory {
            match fsys::remove(parent, &task.name, false) {
                Ok(()) => {
                    (self.removed)(task.parent.is_none().then_some(task.removal));
                    return self.done_with(scope, task, Ok(None));
                }
                // Made a directory since it was listed.
                Err(error) if is_a_directory(&error) => {}
                Err(error) => return self.done_with(scope, task, Err(error)),
            }
        }
        // One of the names given was matched by its caller, as what it was
        // listed as; it may be something else since.
        let left_out = |is_directory: bool| {
            (task.parent.is_some() || is_directory != task.directory)
                && self.left_out(task.removal, &task.path, is_directory)
        };
        let entered = enter(parent, &task.name, looked, self.keep, &left_out);
        if matches!(entered, Ok(Entered::Opened { .. })) && task.depth >= self.deepest {
            // Given back its permissions, if it was let into.
            drop(entered);
            // Said of the name given, rather than by a path as long.
            removal.fail(b"", too_deep(self.deepest));
            return self.done_with(scope, task, Ok(Some(())));
        }
        match entered {
            Ok(Entered::Removed) => {
                (self.removed)(task.parent.is_none().then_some(task.removal));
                self.done_with(scope, task, Ok(None))
            }
            Ok(Entered::Elsewhere) => {
                removal.elsewhere(task.path.clone());
                self.done_with(scope, task, Ok(Some(())))
            }
            Ok(Entered::LeftOut) => {
                removal.excluded(task.path.clone());
                self.done_with(scope, task, Ok(Some(())))
            }
            Ok(Entered::Opened { directory, let_in }) => {
                let node = Arc::new(Node {
                    name: task.name,
                    path: task.path,
                    directory,
                    let_in: Mutex::new(let_in),
                    parent: Mutex::new(task.parent),
                    removal: task.removal,
                    depth: task.depth + 1,
                    pending: AtomicUsize::new(1),
                    pinned: AtomicBool::new(false),
                    listing: Mutex::new(fsys::Batches::new(self.room)),
                    read: AtomicBool::new(false),
                });
                self.more(scope, node);
            }
            Err(error) => self.done_with(scope, task, Err(error)),
        }
    }

    /// Reads on in `node`, and deletes what the reads bring, one name at a
    /// time, as the directory's lock allows no more. A read that brings
    /// directories queues them, and beneath them the next read, which waits
    /// for the rest of this one to be deleted: so one deleter at a time
    /// deletes in it, and what waits to be gone into is never more than a
    /// read's worth for each directory being emptied. One that brings none
    /// is read on from at once. Past its end, it is done with, once all it
    /// held is.
    fn more<'scope>(&'scope self, scope: &'scope Scope<'scope, '_>, node: Arc<Node>) {
        let removal = &self.removals[node.removal];
        let mut listing = node.listing.lock().expect("not poisoned");
        let (mut buffer, mut listed) = (Vec::new(), Vec::new());
        loop {
            if (self.stopped)() {
                removal.halt(io::Error::other("the transfer stopped"));
            }
            let more = !removal.halted()
                && listing
                    .next(node.directory.as_fd(), &mut buffer, &mut listed)
                    .unwrap_or_else(|error| {
                        removal.fail(&node.path, error);
                        node.pinned.store(true, Ordering::Release);
                        false
                    });
            if !more {
                (self.pass_ended)(node.directory.as_fd());
                drop(listing);
                return self.release(scope, node);
            }
            if !listed.is_empty() {
                node.read.store(true, Ordering::Release);
            }
            let (directories, others): (Vec<Listed>, Vec<Listed>) =
                listed.drain(..).partition(Listed::may_be_directory);
            let queue = |name: Vec<u8>| {
                node.pending.fetch_add(1, Ordering::AcqRel);
                let path = crate::manifest::join(&node.path, &name);
                self.push(
                    scope,
                    Task::Name(Name {
                        parent: Some(Arc::clone(&node)),
                        name,
                        directory: true,
                        removal: node.removal,
                        depth: node.depth,
                        path,
                    }),
                );
            };
            let beneath = !directories.is_empty();
            if beneath {
                self.push(scope, Task::More(Arc::clone(&node)));
                for entry in directories.into_iter().rev() {
                    queue(entry.name);
                }
            }
            for entry in others {
                if removal.halted() || (self.stopped)() {
                    break;
                }
                let under = || crate::manifest::join(&node.path, &entry.name);
                if !self.keep.filter.is_empty() && self.left_out(node.removal, &under(), false) {
                    removal.excluded(under());
                    node.pinned.store(true, Ordering::Release);
                    continue;
                }
                match fsys::remove(&node.directory, &entry.name, false) {
                    Ok(()) => (self.removed)(None),
                    Err(error) if is_a_directory(&error) => queue(entry.name),
                    Err(error) => {
                        removal.fail(&under(), error);
                        node.pinned.store(true, Ordering::Release);
                    }
                }
            }
            if beneath {
                return;
            }
        }
    }

    /// One less for `node` to wait for: it is finished once none is left.
    fn release<'scope>(&'scope self, scope: &'scope Scope<'scope, '_>, node: Arc<Node>) {
        if node.pending.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.finish(scope, node);
        }
    }

    /// Settles `task`, whose name was deleted, `Ok(None)`, kept, as said
    /// already, `Ok(Some(()))`, or could not be deleted, `Err`: for one of the
    /// names given, that is its result; under a directory, it is one less to
    /// wait for there, and one not deleted keeps it.
    fn done_with<'scope>(
        &'scope self,
        scope: &'scope Scope<'scope, '_>,
        task: Name,
        result: io::Result<Option<()>>,
    ) {
        let removal = &self.removals[task.removal];
        let stays = !matches!(result, Ok(None));
        if let Err(error) = result {
            removal.fail(&task.path, error);
        }
        match task.parent {
            None => removal.settle(removal.outcome(stays)),
            Some(parent) => {
                if stays {
                    parent.pinned.store(true, Ordering::Release);
                }
                self.release(scope, parent);
            }
        }
    }

    /// Removes `node`, emptied, from its directory, unless it stays: when its
    /// removal is halted, or it holds what stays. Then its directory
    /// has one less to wait for, and so on up, a level at a time. One found
    /// not empty, as a filesystem may skip names while others are deleted,
    /// or with a name made since, is read again from its start, as long as
    /// the pass before read some names.
    fn finish<'scope>(&'scope self, scope: &'scope Scope<'scope, '_>, mut node: Arc<Node>) {
        loop {
            let removal = &self.removals[node.removal];
            let mut stays = node.pinned.load(Ordering::Acquire) || removal.halted();
            if !stays {
                let parent = node.parent.lock().expect("not poisoned");
                let directory = parent
                    .as_ref()
                    .map_or(self.top, |parent| parent.directory.as_fd());
                let given = parent.is_none().then_some(node.removal);
                let removed = fsys::remove(directory, &node.name, true);
                drop(parent);
                if removed.is_ok() {
                    (self.removed)(given);
                }
                if let Err(error) = removed {
                    if is_not_empty(&error) && node.read.swap(false, Ordering::AcqRel) {
                        let rewound = node
                            .listing
                            .lock()
                            .expect("not poisoned")
                            .rewind(node.directory.as_fd());
                        match rewound {
                            Ok(()) => {
                                node.pending.fetch_add(1, Ordering::AcqRel);
                                self.push(scope, Task::More(node));
                                return;
                            }
                            Err(error) => removal.fail(&node.path, error),
                        }
                    } else {
                        removal.fail(&node.path, error);
                    }
                    stays = true;
                }
            }
            if let Some(let_in) = node.let_in.lock().expect("not poisoned").take()
                && !stays
            {
                let_in.disarm();
            }
            let parent = node.parent.lock().expect("not poisoned").take();
            // Dropped before its directory, which nothing else then drops.
            drop(node);
            match parent {
                None => {
                    removal.settle(removal.outcome(stays));
                    return;
                }
                Some(parent) => {
                    if stays {
                        parent.pinned.store(true, Ordering::Release);
                    }
                    if parent.pending.fetch_sub(1, Ordering::AcqRel) != 1 {
                        return;
                    }
                    node = parent;
                }
            }
        }
    }
}

/// Why a tree deeper than `deepest` is not deleted.
fn too_deep(deepest: usize) -> io::Error {
    io::Error::other(format!("it is more than {deepest} directories deep"))
}

/// `name` in `parent` removed, if it is no directory, or opened to be
/// emptied and listed, unless it is to be kept: as `keep` says of it,
/// `looked`, if it was looked at already, and `left_out`, of a directory or
/// not. What it is as opened decides, as it may have come there since it was
/// looked at, or have been mounted as it was opened.
fn enter(
    parent: BorrowedFd,
    name: &[u8],
    looked: Option<Meta>,
    keep: &Keep,
    left_out: &dyn Fn(bool) -> bool,
) -> io::Result<Entered> {
    fsys::one_name(name)?;
    let guards = guards(keep);
    // Before it is opened, so that one kept is not let into either.
    if guards {
        let found = match looked {
            Some(found) => found,
            None => fsys::stat(parent, name)?,
        };
        match kept(&found, keep, || nfs::key_at(parent, name))? {
            Some(Kept::Protected) => return Err(io::Error::other(Protected)),
            Some(Kept::Elsewhere) => return Ok(Entered::Elsewhere),
            None => {}
        }
    }
    let (directory, let_in) = match interrupt::let_in(
        || fsys::open_directory_to_work_in(parent, name),
        |opened| Reached::Open(Arc::clone(opened)),
    ) {
        Ok(opened) => opened,
        Err(error) if is_no_directory(&error) && left_out(false) => {
            return Ok(Entered::LeftOut);
        }
        // Not a directory, or a symlink to one: removed as it is.
        Err(error) if is_no_directory(&error) => {
            return fsys::remove(parent, name, false).map(|()| Entered::Removed);
        }
        Err(error) => return Err(error),
    };
    if guards {
        match kept(&fsys::fstat(&directory)?, keep, || nfs::key(&directory))? {
            Some(Kept::Protected) => return Err(io::Error::other(Protected)),
            Some(Kept::Elsewhere) => return Ok(Entered::Elsewhere),
            None => {}
        }
    }
    if left_out(true) {
        return Ok(Entered::LeftOut);
    }
    Ok(Entered::Opened { directory, let_in })
}

/// Why a directory is not deleted, nor gone into.
enum Kept {
    /// `keep` protects it.
    Protected,
    /// It is on another filesystem than the one `keep` stays on.
    Elsewhere,
}

/// Whether `keep` keeps any directory for what it is, whatever its name.
fn guards(keep: &Keep) -> bool {
    !keep.protect.is_empty() || keep.device.get().is_some()
}

/// Whether what `found` is the status of is a directory `keep` keeps for
/// what it is, and why; `known` gives what NFS knows it by. Fails where that
/// cannot be told.
fn kept(
    found: &Meta,
    keep: &Keep,
    known: impl FnOnce() -> io::Result<Option<NfsKey>>,
) -> io::Result<Option<Kept>> {
    Ok(if found.kind != FileType::Directory {
        None
    } else if nfs::is_any(&keep.protect, found, known)? {
        Some(Kept::Protected)
    } else if keep.is_elsewhere(found) {
        Some(Kept::Elsewhere)
    } else {
        None
    })
}

/// Whether looking at a name failed as there is none such.
pub(crate) fn is_gone(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::NotFound
}

/// Whether opening a name as a directory failed as it is none, or a
/// symlink.
fn is_no_directory(error: &io::Error) -> bool {
    matches!(
        rustix::io::Errno::from_io_error(error),
        Some(rustix::io::Errno::NOTDIR | rustix::io::Errno::LOOP)
    )
}

/// What deleting a name would come to, as [`count`] finds it.
#[derive(Debug)]
pub struct Counted {
    /// The entries under it that would be deleted.
    pub under: u64,
    /// What [`trees`] would return of it: why it would stay, if it would.
    pub result: io::Result<()>,
}

/// What deleting `name` in `parent` with all under it, as [`trees`] does,
/// would come to, without deleting or changing anything, for a dry run. As
/// [`trees`], it goes into no directory `keep` keeps, which stays, with each
/// that holds it, and keeps what its filter leaves out, `parent` being at
/// `at` from the server's root; and goes down a level at a time, not by
/// recursion, none deeper than it would. A directory it may not read counts
/// as itself alone, as only deleting would let its owner in. Once `stopped`
/// says so, it counts no more.
///
/// Where the name would stay, `lost` is then told of what under it would
/// not, by its path under the name, and whether it is a directory, which is
/// told of alone, not what it holds: in the order of the names, a
/// directory's before those after it. Fails only as `lost` does, or as a
/// large directory's names cannot be sorted on disk.
pub fn count(
    parent: BorrowedFd,
    at: &[u8],
    name: &[u8],
    keep: &Keep,
    stopped: &dyn Fn() -> bool,
    lost: &mut dyn FnMut(&[u8], bool) -> io::Result<()>,
) -> io::Result<Counted> {
    /// A directory being counted.
    struct Level {
        directory: OwnedFd,
        /// Its path under the name given.
        path: Vec<u8>,
        listing: fsys::Batches,
        /// The names of the last read that may be directories, still to
        /// go into.
        waiting: Vec<Vec<u8>>,
        under: u64,
        stays: bool,
    }
    /// What a name that may be a directory is.
    enum Found {
        /// To be gone into.
        Directory(OwnedFd),
        /// Deleted as one entry.
        One,
        Stays,
    }
    let given = crate::manifest::join(at, name);
    let removal = Removal::default();
    let mut staying = Staying::default();
    let deepest = crate::inject::remove_depth().unwrap_or(fsys::REMOVE_DEPTH);
    let guards = guards(keep);
    let mut open = |parent: BorrowedFd, name: &[u8], path: &[u8], depth: usize| {
        // The name given is the caller's to match.
        let matched = !path.is_empty() && !keep.filter.is_empty();
        let left_out = |is_directory| matched && left_out(keep, &given, path, is_directory);
        let mut looked = None;
        if matched || guards {
            looked = match fsys::stat(parent, name) {
                Ok(found) => Some(found),
                Err(error) => {
                    match is_gone(&error) && left_out(false) {
                        true => removal.excluded(path.to_vec()),
                        false => removal.fail(path, error),
                    }
                    staying.unseen.insert(path.to_vec());
                    return Found::Stays;
                }
            };
        }
        let mut stays = |found: Option<Meta>| {
            match found.or_else(|| fsys::stat(parent, name).ok()) {
                Some(found) => drop(staying.entered.insert(found.key(), false)),
                None => drop(staying.unseen.insert(path.to_vec())),
            }
            Found::Stays
        };
        // Whether it is kept for what it is, and, if so, why, told.
        let is_kept = |kept: io::Result<Option<Kept>>| {
            match kept {
                Ok(None) => return false,
                Ok(Some(Kept::Protected)) => removal.fail(path, io::Error::other(Protected)),
                Ok(Some(Kept::Elsewhere)) => removal.elsewhere(path.to_vec()),
                Err(error) => removal.fail(path, error),
            }
            true
        };
        if let Some(found) = looked {
            if left_out(found.kind == FileType::Directory) {
                removal.excluded(path.to_vec());
                return stays(looked);
            }
            if is_kept(kept(&found, keep, || nfs::key_at(parent, name))) {
                return stays(looked);
            }
        }
        match fsys::open_directory(parent, name) {
            // As opened too, as a run looks at it: it may have been mounted
            // as it was opened.
            Ok(directory)
                if guards
                    && is_kept(
                        fsys::fstat(&directory)
                            .and_then(|found| kept(&found, keep, || nfs::key(&directory))),
                    ) =>
            {
                stays(looked)
            }
            Ok(_) if depth >= deepest => {
                removal.fail(b"", too_deep(deepest));
                stays(looked)
            }
            Ok(directory) => Found::Directory(directory),
            Err(error) if is_no_directory(&error) || fsys::is_denied(&error) => Found::One,
            Err(error) => {
                removal.fail(path, error);
                stays(looked)
            }
        }
    };
    let level = |directory, path| Level {
        directory,
        path,
        listing: fsys::Batches::new(fsys::LIST_BYTES),
        waiting: Vec::new(),
        under: 0,
        stays: false,
    };
    let top = match open(parent, name, b"", 0) {
        Found::Directory(directory) => level(directory, Vec::new()),
        Found::One => {
            return Ok(Counted {
                under: 0,
                result: Ok(()),
            });
        }
        Found::Stays => {
            return Ok(Counted {
                under: 0,
                result: removal.outcome(true),
            });
        }
    };
    let mut levels = vec![top];
    let mut passed = Vec::new();
    let (mut buffer, mut listed) = (Vec::new(), Vec::new());
    let (under, stays) = loop {
        let depth = levels.len();
        let current = levels.last_mut().expect("a level while counting");
        if let Some(name) = current.waiting.pop() {
            let path = crate::manifest::join(&current.path, &name);
            match open(current.directory.as_fd(), &name, &path, depth) {
                Found::Directory(directory) => levels.push(level(directory, path)),
                Found::One => current.under += 1,
                Found::Stays => current.stays = true,
            }
            continue;
        }
        let more = !stopped()
            && current
                .listing
                .next(current.directory.as_fd(), &mut buffer, &mut listed)
                .unwrap_or_else(|error| {
                    removal.fail(&current.path, error);
                    current.stays = true;
                    false
                });
        if more {
            for entry in listed.drain(..) {
                if entry.may_be_directory() {
                    current.waiting.push(entry.name);
                    continue;
                }
                let path = crate::manifest::join(&current.path, &entry.name);
                if left_out(keep, &given, &path, false) {
                    removal.excluded(path);
                    current.stays = true;
                } else {
                    current.under += 1;
                }
            }
            continue;
        }
        let done = levels.pop().expect("a level while counting");
        if done.stays {
            passed.extend(fsys::fstat(&done.directory).map(|stat| stat.key()));
        }
        let Some(holding) = levels.last_mut() else {
            break (done.under, done.stays);
        };
        holding.under += done.under + u64::from(!done.stays);
        holding.stays |= done.stays;
    };
    let result = removal.outcome(stays);
    // One that stops the transfer has nothing listed of it.
    if stays && !removal.halted() {
        staying
            .entered
            .extend(passed.into_iter().map(|key| (key, true)));
        lost_under(parent, &given, name, keep, &staying, stopped, lost)?;
    }
    Ok(Counted { under, result })
}

/// What [`count`] found would stay.
#[derive(Default)]
struct Staying {
    /// The directories, and whether each was gone into.
    entered: HashMap<FileKey, bool>,
    /// What could not be looked at, by its path under the name given.
    unseen: HashSet<Vec<u8>>,
}

/// Tells `lost` of what [`count`] found would be deleted under `name`, which
/// would stay, as would what is in `staying`.
fn lost_under(
    parent: BorrowedFd,
    given: &[u8],
    name: &[u8],
    keep: &Keep,
    staying: &Staying,
    stopped: &dyn Fn() -> bool,
    lost: &mut dyn FnMut(&[u8], bool) -> io::Result<()>,
) -> io::Result<()> {
    let Spill { limits, temp } = Spill::default();
    // One that cannot be read, now, tells of nothing, as it counted.
    let list = |parent: BorrowedFd, name: &[u8]| -> io::Result<Option<(OwnedFd, Sorted)>> {
        let Ok(directory) = fsys::open_directory(parent, name) else {
            return Ok(None);
        };
        match sorted::list(&directory, limits, &temp) {
            Ok(names) => Ok(Some((directory, names))),
            Err(error) if sorted::is_temp_failure(&error) => Err(error),
            Err(_) => Ok(None),
        }
    };
    let mut levels: Vec<(OwnedFd, Sorted, Vec<u8>)> = list(parent, name)?
        .map(|(directory, names)| (directory, names, Vec::new()))
        .into_iter()
        .collect();
    while let Some((directory, names, under)) = levels.last_mut() {
        let Some(entry) = names.next().filter(|_| !stopped()) else {
            levels.pop();
            continue;
        };
        let entry = entry?;
        let path = crate::manifest::join(under, &entry.name);
        if staying.unseen.contains(&path) {
            continue;
        }
        let stat = match entry.may_be_directory() {
            true => match fsys::stat(&*directory, &entry.name) {
                Ok(stat) => Some(stat).filter(|stat| stat.kind == FileType::Directory),
                // Not known to go: not told of.
                Err(_) => continue,
            },
            false => None,
        };
        if left_out(keep, given, &path, stat.is_some()) {
            continue;
        }
        let stays = stat
            .as_ref()
            .and_then(|stat| staying.entered.get(&stat.key()));
        match stays {
            None => lost(&path, stat.is_some())?,
            Some(false) => {}
            Some(true) => {
                let inner = list(directory.as_fd(), &entry.name)?;
                levels.extend(inner.map(|(directory, names)| (directory, names, path)));
            }
        }
    }
    Ok(())
}

/// Whether what is at `under`, under the name given, which is at `given`
/// from the server's root, or that itself, by no path, is left out by the
/// rules, and so kept.
fn left_out(keep: &Keep, given: &[u8], under: &[u8], is_directory: bool) -> bool {
    if keep.filter.is_empty() {
        return false;
    }
    match under.is_empty() {
        true => keep.filter.excludes(given, is_directory),
        false => keep
            .filter
            .excludes(&crate::manifest::join(given, under), is_directory),
    }
}

/// Whether removing a directory failed as it is not empty: `ENOTEMPTY`, or
/// `EEXIST`, which POSIX allows.
fn is_not_empty(error: &io::Error) -> bool {
    matches!(
        rustix::io::Errno::from_io_error(error),
        Some(rustix::io::Errno::NOTEMPTY | rustix::io::Errno::EXIST)
    )
}

/// Whether unlinking a name failed as it is a directory: `EISDIR` on Linux,
/// `EPERM` on macOS, which may also mean what it says, and then is said again
/// when the name is gone into.
fn is_a_directory(error: &io::Error) -> bool {
    matches!(
        rustix::io::Errno::from_io_error(error),
        Some(rustix::io::Errno::ISDIR | rustix::io::Errno::PERM)
    )
}

#[cfg(test)]
#[allow(
    clippy::disallowed_methods,
    reason = "a test starts threads as it likes"
)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    /// `directories` directories under `top`, each `depth` levels deep, with
    /// `files` files at every level.
    fn tree(top: &Path, directories: usize, depth: usize, files: usize) {
        for directory in 0..directories {
            let mut level = top.join(format!("d{directory:02}"));
            for _ in 0..depth {
                std::fs::create_dir_all(&level).unwrap();
                for file in 0..files {
                    std::fs::write(level.join(format!("f{file}")), "x").unwrap();
                }
                level.push("deeper");
            }
        }
    }

    fn opened(path: &Path) -> OwnedFd {
        fsys::open_root(path.as_os_str()).unwrap()
    }

    /// Room for a read of a few dozen names.
    const SMALL: usize = 1024;

    /// A directory of 300 files and 300 directories with a file each, read a
    /// few dozen names at a time, is deleted whole, by one deleter or many,
    /// with never more than a few reads' worth waiting to be gone into.
    #[test]
    fn a_large_directory_is_read_and_deleted_a_read_at_a_time() {
        for deleters in [1, DELETERS] {
            let temp = tempfile::tempdir().unwrap();
            let extra = temp.path().join("extra");
            std::fs::create_dir(&extra).unwrap();
            for index in 0..300 {
                std::fs::write(extra.join(format!("file-{index:03}")), "x").unwrap();
                let directory = extra.join(format!("dir-{index:03}"));
                std::fs::create_dir(&directory).unwrap();
                std::fs::write(directory.join("in"), "x").unwrap();
            }
            let root = opened(temp.path());
            let (results, most) = trees_with(
                root.as_fd(),
                b"",
                &[(b"extra".to_vec(), true)],
                &Keep::default(),
                deleters,
                &|| false,
                SMALL,
                &|_| {},
                &|_| {},
            );
            assert!(results.iter().all(Result::is_ok), "{results:?}");
            assert!(!extra.exists());
            assert!(most < 100, "{most} waited, with {deleters} deleters");
        }
    }

    /// A directory found not empty once its names are deleted, as one made
    /// since, is read again from its start, as long as the pass before read
    /// some; an empty one whose pass read none is not, and fails so.
    #[test]
    fn a_directory_found_not_empty_is_read_again_while_a_pass_reads_some() {
        let temp = tempfile::tempdir().unwrap();
        tree(&temp.path().join("extra"), 4, 2, 3);
        let made = AtomicUsize::new(0);
        let make = |directory: BorrowedFd| {
            let index = made.fetch_add(1, Ordering::AcqRel);
            if index < 5 {
                let name = format!("late-{index}");
                let flags = rustix::fs::OFlags::CREATE | rustix::fs::OFlags::WRONLY;
                rustix::fs::openat(directory, name.as_str(), flags, 0o644.into()).unwrap();
            }
        };
        let root = opened(temp.path());
        for deleters in [1, DELETERS] {
            tree(&temp.path().join("extra"), 4, 2, 3);
            made.store(0, Ordering::Release);
            let (results, _) = trees_with(
                root.as_fd(),
                b"",
                &[(b"extra".to_vec(), true)],
                &Keep::default(),
                deleters,
                &|| false,
                SMALL,
                &make,
                &|_| {},
            );
            assert!(results.iter().all(Result::is_ok), "{results:?}");
            assert!(made.load(Ordering::Acquire) > 5);
            assert!(!temp.path().join("extra").exists());
        }
        std::fs::create_dir(temp.path().join("empty")).unwrap();
        made.store(0, Ordering::Release);
        let (results, _) = trees_with(
            root.as_fd(),
            b"",
            &[(b"empty".to_vec(), true)],
            &Keep::default(),
            1,
            &|| false,
            SMALL,
            &make,
            &|_| {},
        );
        let error = results[0].as_ref().unwrap_err();
        assert!(is_not_empty(error), "{error}");
        assert!(temp.path().join("empty/late-0").exists());
        assert_eq!(made.load(Ordering::Acquire), 1);
    }

    /// What the rules leave out under a name given is kept, a file or a
    /// directory with all it holds, and so is each directory that holds
    /// it; the rest is deleted, and the removal says what was kept, by its
    /// path under the name given. What a dry run counts is what deleting
    /// then deletes, and that the name stays. The rules match from the
    /// server's root, where the directory given is.
    #[test]
    fn what_the_rules_leave_out_is_kept_with_what_holds_it() {
        for deleters in [1, DELETERS] {
            let temp = tempfile::tempdir().unwrap();
            let extra = temp.path().join("at/extra");
            for directory in ["keep/inside", "a/b", "c"] {
                std::fs::create_dir_all(extra.join(directory)).unwrap();
            }
            for file in ["keep/inside/f", "a/b/x.o", "a/b/y", "c/z", "top.o", "top"] {
                std::fs::write(extra.join(file), "x").unwrap();
            }
            let rules = [
                crate::filter::Rule::given(b"*.o", false).unwrap(),
                crate::filter::Rule::given(b"/at/extra/keep/", false).unwrap(),
            ];
            let keep = Keep {
                filter: crate::filter::Filter::new(&rules),
                ..Keep::default()
            };
            let at = opened(&temp.path().join("at"));
            let mut lost = Vec::new();
            let counted = count(
                at.as_fd(),
                b"at",
                b"extra",
                &keep,
                &|| false,
                &mut |path, is_directory| {
                    lost.push((String::from_utf8(path.to_vec()).unwrap(), is_directory));
                    Ok(())
                },
            )
            .unwrap();
            assert_eq!(counted.under, 4, "with {deleters} deleters");
            // What goes of what stays, a directory alone; and why it stays,
            // as the deletion says.
            let lost: Vec<_> = lost.iter().map(|(path, is)| (path.as_str(), *is)).collect();
            assert_eq!(lost, [("a/b/y", false), ("c", true), ("top", false)]);
            let why = counted.result.unwrap_err().to_string();
            let results = trees(
                at.as_fd(),
                b"at",
                &[(b"extra".to_vec(), true)],
                &keep,
                deleters,
                &|| false,
                &|_| {},
            );
            let error = results[0].as_ref().unwrap_err();
            assert!(fsys::is_excluded(error), "{error}");
            assert_eq!(error.to_string(), why);
            let mut left = Vec::new();
            let mut waiting = vec![extra.clone()];
            while let Some(directory) = waiting.pop() {
                for entry in std::fs::read_dir(&directory).unwrap() {
                    let path = entry.unwrap().path();
                    if path.is_dir() {
                        waiting.push(path.clone());
                    }
                    left.push(path.strip_prefix(&extra).unwrap().display().to_string());
                }
            }
            left.sort();
            assert_eq!(
                left,
                [
                    "a",
                    "a/b",
                    "a/b/x.o",
                    "keep",
                    "keep/inside",
                    "keep/inside/f",
                    "top.o"
                ],
                "with {deleters} deleters"
            );
        }
    }

    /// What the rules leave out and something else keeps too, as `-x` does a
    /// mount point, stays for the rules, as counting it says.
    #[test]
    fn what_is_kept_twice_over_is_said_to_be_for_the_same_reason() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(temp.path().join("extra/kept")).unwrap();
        let at = opened(temp.path());
        let key = fsys::fstat(opened(&temp.path().join("extra/kept")))
            .unwrap()
            .key();
        let keep = Keep {
            filter: crate::filter::Filter::new(&[
                crate::filter::Rule::given(b"kept/", false).unwrap()
            ]),
            ..Keep::protecting(vec![key.into()])
        };
        let counted = count(at.as_fd(), b"", b"extra", &keep, &|| false, &mut |_, _| {
            Ok(())
        });
        let names = [(b"extra".to_vec(), true)];
        let results = trees(at.as_fd(), b"", &names, &keep, 1, &|| false, &|_| {});
        for error in [
            counted.unwrap().result.unwrap_err(),
            results.into_iter().next().unwrap().unwrap_err(),
        ] {
            assert!(fsys::is_excluded(&error), "{error}");
        }
    }

    /// One of the names given, matched by the rules as what it was listed
    /// as, is matched again as what it is found to be: one the rules leave
    /// out as such is kept, whole, and said so.
    #[test]
    fn a_name_given_is_kept_as_what_it_has_become() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(temp.path().join("directory/inside")).unwrap();
        std::fs::write(temp.path().join("file"), "x").unwrap();
        let rules = [
            crate::filter::Rule::given(b"directory/", false).unwrap(),
            crate::filter::Rule::given(b"file/", true).unwrap(),
            crate::filter::Rule::given(b"file", false).unwrap(),
        ];
        let keep = Keep {
            filter: crate::filter::Filter::new(&rules),
            ..Keep::default()
        };
        // Each listed as what it no longer is.
        let names = [(b"directory".to_vec(), false), (b"file".to_vec(), true)];
        let results = trees(
            opened(temp.path()).as_fd(),
            b"",
            &names,
            &keep,
            1,
            &|| false,
            &|_| {},
        );
        for result in results {
            let error = result.unwrap_err();
            assert!(fsys::is_excluded(&error), "{error}");
            assert_eq!(error.to_string(), "it is left out by the rules, and kept");
        }
        assert!(temp.path().join("directory/inside").exists());
        assert!(temp.path().join("file").exists());
    }

    /// Each entry deleted is told of once, those given as which they are,
    /// however many deleters share the work.
    #[test]
    fn each_entry_deleted_is_told_of_once() {
        for deleters in [1, DELETERS] {
            let temp = tempfile::tempdir().unwrap();
            // Ten chains of three directories, each with two files: 90.
            tree(&temp.path().join("extra"), 10, 3, 2);
            std::fs::write(temp.path().join("loose"), "x").unwrap();
            let root = opened(temp.path());
            let (given, under) = (Mutex::new(Vec::new()), AtomicUsize::new(0));
            let names = [(b"extra".to_vec(), true), (b"loose".to_vec(), false)];
            let results = trees(
                root.as_fd(),
                b"",
                &names,
                &Keep::default(),
                deleters,
                &|| false,
                &|is_given| match is_given {
                    Some(index) => given.lock().unwrap().push(index),
                    None => {
                        under.fetch_add(1, Ordering::Relaxed);
                    }
                },
            );
            assert!(results.iter().all(Result::is_ok), "{results:?}");
            let mut given = given.into_inner().unwrap();
            given.sort_unstable();
            assert_eq!(given, [0, 1], "with {deleters} deleters");
            assert_eq!(under.into_inner(), 90, "with {deleters} deleters");
        }
    }

    /// What a dry run counts is what deleting then deletes, a symlink to a
    /// directory one, not what it points to; and nothing is changed.
    #[test]
    fn counting_comes_to_what_deleting_deletes() {
        let temp = tempfile::tempdir().unwrap();
        let extra = temp.path().join("extra");
        tree(&extra, 6, 4, 3);
        std::os::unix::fs::symlink(temp.path().join("elsewhere"), extra.join("link")).unwrap();
        std::fs::create_dir(temp.path().join("elsewhere")).unwrap();
        std::fs::write(temp.path().join("elsewhere/kept"), "k").unwrap();
        std::fs::create_dir(extra.join("empty")).unwrap();
        let root = opened(temp.path());
        let counted = count(
            root.as_fd(),
            b"",
            b"extra",
            &Keep::default(),
            &|| false,
            &mut |_, _| Ok(()),
        )
        .unwrap();
        // Six chains of four directories, each with three files; the link;
        // the empty directory.
        assert!(counted.result.is_ok(), "{counted:?}");
        assert_eq!(counted.under, 6 * 4 * 4 + 2);
        assert!(extra.join("d00/f0").exists());
        let removed = AtomicUsize::new(0);
        let results = trees(
            root.as_fd(),
            b"",
            &[(b"extra".to_vec(), true)],
            &Keep::default(),
            DELETERS,
            &|| false,
            &|_| {
                removed.fetch_add(1, Ordering::Relaxed);
            },
        );
        assert!(results.iter().all(Result::is_ok), "{results:?}");
        assert_eq!(removed.into_inner() as u64, counted.under + 1);
        assert!(temp.path().join("elsewhere/kept").exists());
        // What is no directory has nothing under it.
        std::fs::write(temp.path().join("loose"), "x").unwrap();
        let loose = count(
            root.as_fd(),
            b"",
            b"loose",
            &Keep::default(),
            &|| false,
            &mut |_, _| Ok(()),
        )
        .unwrap();
        assert!(loose.under == 0 && loose.result.is_ok(), "{loose:?}");
    }

    /// With `-x`, what is on another filesystem is not gone into, and stays,
    /// as each directory that holds it does.
    #[test]
    fn counting_stops_at_another_filesystem() {
        let temp = tempfile::tempdir().unwrap();
        tree(&temp.path().join("extra"), 2, 2, 1);
        let root = opened(temp.path());
        let device = crate::fsys::fstat(&root).unwrap().dev;
        let elsewhere = Keep::default();
        elsewhere.device.set(device + 1).unwrap();
        let counted = count(
            root.as_fd(),
            b"",
            b"extra",
            &elsewhere,
            &|| false,
            &mut |_, _| Ok(()),
        )
        .unwrap();
        assert_eq!(counted.under, 0);
        assert!(fsys::is_elsewhere(&counted.result.unwrap_err()));
    }

    #[test]
    fn a_wide_tree_is_deleted_over_threads() {
        let temp = tempfile::tempdir().unwrap();
        tree(&temp.path().join("extra"), 40, 4, 3);
        std::fs::write(temp.path().join("loose"), "x").unwrap();
        let root = opened(temp.path());
        let names = [(b"extra".to_vec(), true), (b"loose".to_vec(), false)];
        let results = trees(
            root.as_fd(),
            b"",
            &names,
            &Keep::default(),
            DELETERS,
            &|| false,
            &|_| {},
        );
        assert!(results.iter().all(Result::is_ok), "{results:?}");
        assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 0);
    }

    /// Each name has its own result, in order: one gone already fails, the
    /// rest are deleted; one listed as no directory that is one is gone into.
    #[test]
    fn each_name_is_deleted_or_failed_on_its_own() {
        let temp = tempfile::tempdir().unwrap();
        tree(&temp.path().join("dir"), 3, 2, 2);
        tree(&temp.path().join("made-a-directory"), 2, 2, 1);
        std::fs::write(temp.path().join("file"), "x").unwrap();
        let root = opened(temp.path());
        let names = [
            (b"already-gone".to_vec(), false),
            (b"dir".to_vec(), true),
            (b"made-a-directory".to_vec(), false),
            (b"file".to_vec(), false),
        ];
        let results = trees(
            root.as_fd(),
            b"",
            &names,
            &Keep::default(),
            DELETERS,
            &|| false,
            &|_| {},
        );
        let error = results[0].as_ref().unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound, "{error}");
        assert!(results[1..].iter().all(Result::is_ok), "{results:?}");
        assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 0);
    }

    /// What cannot be deleted under a name stays, with what holds it alone,
    /// and the rest is deleted. Here a file is taken away as the first beside
    /// it is deleted, so that its own unlink finds nothing, which is an
    /// error; by one deleter, as others would race it.
    #[test]
    fn what_cannot_be_deleted_stays_and_the_rest_is_deleted() {
        let temp = tempfile::tempdir().unwrap();
        let extra = temp.path().join("extra");
        tree(&extra, 20, 3, 2);
        let wide = extra.join("wide");
        std::fs::create_dir(&wide).unwrap();
        for index in 0..50 {
            std::fs::write(wide.join(format!("f{index}")), "x").unwrap();
        }
        let taken = std::sync::Once::new();
        let take = |_: Option<usize>| {
            if std::fs::read_dir(&wide).is_ok_and(|left| left.count() == 49) {
                taken.call_once(|| {
                    let victim = std::fs::read_dir(&wide).unwrap().next().unwrap();
                    std::fs::remove_file(victim.unwrap().path()).unwrap();
                });
            }
        };
        let root = opened(temp.path());
        let results = trees(
            root.as_fd(),
            b"",
            &[(b"extra".to_vec(), true)],
            &Keep::default(),
            1,
            &|| false,
            &take,
        );
        let error = results[0].as_ref().unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound, "{error}");
        let said = error.to_string();
        assert!(said.starts_with("wide/f"), "{said}");
        assert!(said.contains(" in it could not be deleted: "), "{said}");
        let left: Vec<_> = std::fs::read_dir(&extra)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(left, ["wide"]);
        assert_eq!(std::fs::read_dir(&wide).unwrap().count(), 0);
    }

    /// Of all that could not be deleted under a name, the least path is
    /// said, whatever the order they are met in, and how many more; what
    /// stops the transfer comes before them.
    #[test]
    fn what_could_not_be_deleted_is_said_once() {
        let removal = Removal::default();
        for path in ["m/b", "m/a", "z"] {
            removal.fail(path.as_bytes(), io::ErrorKind::PermissionDenied.into());
        }
        assert!(!removal.halted());
        let error = removal.outcome(true).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(
            error.to_string(),
            "m/a in it could not be deleted: permission denied; nor could 2 more in it be"
        );

        removal.fail(b"a", io::ErrorKind::PermissionDenied.into());
        removal.fail(b"b", io::Error::other(Protected));
        assert!(removal.halted());
        assert!(fsys::is_protected(&removal.outcome(true).unwrap_err()));
    }

    /// However many threads delete, a protected directory stops its removal
    /// and is neither deleted nor let into; what holds it stays.
    #[test]
    fn a_protected_directory_stays_whatever_the_threads() {
        let temp = tempfile::tempdir().unwrap();
        let extra = temp.path().join("extra");
        tree(&extra, 20, 3, 2);
        let kept = extra.join("d07/deeper/kept");
        std::fs::create_dir_all(kept.join("inner")).unwrap();
        std::fs::set_permissions(&kept, std::fs::Permissions::from_mode(0o500)).unwrap();
        let protect = vec![fsys::stat_root(kept.as_os_str()).unwrap().key().into()];
        let root = opened(temp.path());
        let results = trees(
            root.as_fd(),
            b"",
            &[(b"extra".to_vec(), true)],
            &Keep::protecting(protect),
            DELETERS,
            &|| false,
            &|_| {},
        );
        let error = results[0].as_ref().unwrap_err();
        assert!(fsys::is_protected(error), "{error}");
        assert!(kept.join("inner").is_dir());
        assert_eq!(
            std::fs::metadata(&kept).unwrap().permissions().mode() & 0o777,
            0o500
        );
        std::fs::set_permissions(&kept, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// With `-x`, a name on another filesystem is not gone into, over threads
    /// as on one. A test can make no other filesystem without root, so here
    /// the one to stay on is another.
    #[test]
    fn a_directory_on_another_filesystem_stays_whatever_the_threads() {
        let temp = tempfile::tempdir().unwrap();
        tree(&temp.path().join("extra"), 4, 2, 1);
        let root = opened(temp.path());
        let device = crate::fsys::fstat(&root).unwrap().dev;
        let elsewhere = Keep::default();
        elsewhere.device.set(device + 1).unwrap();
        let results = trees(
            root.as_fd(),
            b"",
            &[(b"extra".to_vec(), true)],
            &elsewhere,
            DELETERS,
            &|| false,
            &|_| {},
        );
        let error = results[0].as_ref().unwrap_err();
        assert!(fsys::is_elsewhere(error), "{error}");
        assert_eq!(error.to_string(), "it is on another filesystem");
        assert!(temp.path().join("extra/d00/f0").exists());
    }

    #[test]
    fn nothing_is_deleted_once_stopped() {
        let temp = tempfile::tempdir().unwrap();
        tree(&temp.path().join("extra"), 4, 2, 1);
        let root = opened(temp.path());
        let results = trees(
            root.as_fd(),
            b"",
            &[(b"extra".to_vec(), true)],
            &Keep::default(),
            DELETERS,
            &|| true,
            &|_| {},
        );
        assert!(results[0].is_err());
        assert!(temp.path().join("extra/d00/f0").exists());
    }

    /// A chain of directories is deleted a level at a time, and done with a
    /// level at a time too, on a thread of 64 KiB, however many may help.
    #[test]
    fn a_deep_chain_is_deleted_without_running_out_of_stack() {
        const DEPTH: usize = 300;
        let temp = tempfile::tempdir().unwrap();
        let mut level = temp.path().join("deep");
        for _ in 0..DEPTH {
            level.push("d");
        }
        std::fs::create_dir_all(&level).unwrap();
        std::fs::write(level.join("file"), "f").unwrap();
        let root = opened(temp.path());
        std::thread::Builder::new()
            .stack_size(64 * 1024)
            .spawn(move || {
                trees(
                    root.as_fd(),
                    b"",
                    &[(b"deep".to_vec(), true)],
                    &Keep::default(),
                    DELETERS,
                    &|| false,
                    &|_| {},
                )
                .pop()
                .unwrap()
            })
            .unwrap()
            .join()
            .unwrap()
            .unwrap();
        assert!(!temp.path().join("deep").exists());
    }
}
