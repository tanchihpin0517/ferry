//! The Destination's decider: all it keeps of what it applies, changed only
//! by the events it is told, one at a time, by one thread. What it decides
//! is said as commands, which the makers, the deleting lane, the writing,
//! the finisher and the connection carry out. It does no I/O, and waits on
//! nothing, so that what it does is tested on events made up.
//!
//! It applies what the comparison found, as it comes. The files that need
//! content are asked for at once, where their directory is there to write
//! them in, and they are written there without a name, or nothing in it is
//! deleted meanwhile; what a directory has extra is deleted before anything
//! in it is made, or given its name, and then its entries are made to
//! match. It alone follows each directory's progress, from announced to done, after which it is finished, once every
//! directory under it is, as the other stages tell it what became of each
//! file and directory; and it alone says what an error an executor met
//! means: that an entry failed, or that the transfer stops. It also follows
//! each file whose content comes, from its bytes, record by record, to its
//! name: it hands the writers each file, or segment of a large one, a
//! file's segments one after another, checks a large file's hash once its
//! segments are written, and hands the files written to the renamers in
//! batches. It is done once every file is settled, and the last directory
//! finished.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::io;
use std::os::fd::OwnedFd;
use std::sync::Arc;

use anyhow::{Context, Result, anyhow, bail};

use crate::block::{self, Shared};
use crate::compare::{Extras, Verdict, Verdicts};
use crate::errors::{self, Means, Met};
use crate::manifest::{self, Entry, FileId, Kind, parent_and_name};
use crate::protocol::{Answer, Needs};
use crate::report::{Count, Listed, Shown, ShownPath, Transfer};

use super::MissingParent;
use super::apply::Warned;
use super::receive::{Announced, Compared, Replaced, Replacing};
use super::rename::{RENAMING, Renamed};
use super::write::{Batched, Job, Partial, Ready, Target};

/// A directory announced, by its parent's entries or as the root, and not
/// finished yet. Its attributes and mtime are set last, once nothing more is
/// made in it, nor under it: when its entries have all come, or it is not
/// listed, and every file in it is written, and every directory in it done.
/// That is as soon as it can be: its mtime changes only with what is made or
/// removed in it, and it can be one that cannot be gone into after.
///
/// One announced is kept only once entered, as its first part comes, or it
/// is not listed, or while its parent's part makes it: until then, it is
/// one its parent waits for, no more, so that a directory of however many
/// takes no more.
#[derive(Default)]
struct Open {
    /// Its entry, once entered.
    entry: Option<Entry>,
    /// It, or something in it, changed: done, it is finished, not just let go.
    finish: bool,
    /// Its entries have all come, and are taken, or it is not listed: the
    /// manifest has nothing more of it.
    ended: bool,
    /// The files in it needed and not settled yet.
    files: usize,
    /// The directories in it not done yet.
    children: usize,
    /// Its parts being made by the makers, or waiting for it to be made.
    jobs: usize,
}

/// How deep a path is: the root is 0.
pub(super) fn depth(path: &[u8]) -> usize {
    if path.is_empty() {
        0
    } else {
        1 + path.iter().filter(|&&byte| byte == b'/').count()
    }
}

/// What the decider keeps of the directories: those not done, the files
/// they wait for, and those done and not finished yet. A directory done is
/// handed to the finishers, and a file needed has its target handed to the
/// writing, by the commands each method adds.
#[derive(Default)]
struct Directories {
    /// The directories entered, or being made, and not done yet, by path;
    /// the root's is empty. See [`Open`].
    open: HashMap<Vec<u8>, Open>,
    /// The directories not entered yet that could not be made: not to be
    /// finished.
    unmade: HashSet<Vec<u8>>,
    /// Files whose content is coming, by ID: the directory each is in, for
    /// it to wait for them, or `None` for the root itself.
    needed: HashMap<FileId, Option<Arc<[u8]>>>,
    /// For each directory, how many under it, done to be finished, are not
    /// finished yet.
    unfinished: HashMap<Vec<u8>, usize>,
    /// The directories done, waiting for those under them to be finished.
    waiting: HashMap<Vec<u8>, Entry>,
    /// How many directories the finishers have.
    finishing: usize,
}

impl Directories {
    /// A directory announced by its parent's entry: its parent waits for it.
    fn announce(&mut self, path: &[u8]) {
        if let Some((parent, _)) = parent_and_name(path)
            && let Some(parent) = self.open.get_mut(parent)
        {
            parent.children += 1;
        }
    }

    /// The directory at `path` is entered, as `entry`: the root, or one
    /// whose first part came, or that is not listed, before anything of
    /// its own. One `changed` by the part that announced it is to be
    /// finished, if it was made, which one being made says once it is.
    fn enter(&mut self, path: Vec<u8>, entry: Entry, changed: bool) {
        let unmade = self.unmade.remove(&path);
        let open = self.open.entry(path).or_default();
        if open.jobs == 0 {
            open.finish = changed && !unmade;
        }
        open.entry = Some(entry);
    }

    /// A part of the directory at `path` is given to the makers, or a part
    /// of its parent's is to make it.
    fn job_started(&mut self, path: &[u8]) {
        self.open.entry(path.to_vec()).or_default().jobs += 1;
    }

    /// A part of the directory at `path` is made, or the part that is to
    /// make it: it may be done; not entered, it is let go of, until it is.
    fn job_done(&mut self, path: &[u8], commands: &mut Vec<Command>) {
        if let Some(open) = self.open.get_mut(path) {
            open.jobs = open.jobs.saturating_sub(1);
            if open.entry.is_none() && open.jobs == 0 {
                self.open.remove(path);
                return;
            }
        }
        self.done_if_so(path.to_vec(), commands);
    }

    /// The part of its parent's that was to make the directory at `path`
    /// is made, and `made_it`, or not: entered, it is to be finished if it
    /// was made; not, one not made is not, once it is.
    fn made(&mut self, path: &[u8], made_it: bool) {
        match self.open.get_mut(path) {
            Some(open) if open.entry.is_some() => open.finish |= made_it,
            _ if !made_it => {
                self.unmade.insert(path.to_vec());
            }
            _ => {}
        }
    }

    /// The directory at `path` is to be finished, once done.
    fn mark_to_finish(&mut self, path: &[u8]) {
        if let Some(open) = self.open.get_mut(path) {
            open.finish = true;
        }
    }

    /// A file in `directory` is needed.
    fn file_needed(&mut self, directory: &[u8]) {
        if let Some(open) = self.open.get_mut(directory) {
            open.files += 1;
        }
    }

    /// A file in `directory` is settled: written, or failed.
    fn file_settled(&mut self, directory: &[u8], commands: &mut Vec<Command>) {
        if let Some(open) = self.open.get_mut(directory) {
            open.files = open.files.saturating_sub(1);
        }
        self.done_if_so(directory.to_vec(), commands);
    }

    /// The manifest has nothing more of the directory at `path`: its
    /// entries are taken, or it is not listed.
    fn end(&mut self, path: &[u8], commands: &mut Vec<Command>) {
        if let Some(open) = self.open.get_mut(path) {
            open.ended = true;
        }
        self.done_if_so(path.to_vec(), commands);
    }

    /// If the directory at `path` is done, lets it go, to be finished if it
    /// is to be, and so on up, as each one's last undone directory is.
    fn done_if_so(&mut self, mut path: Vec<u8>, commands: &mut Vec<Command>) {
        loop {
            let done = self.open.get(&path).is_some_and(|open| {
                open.ended && open.files == 0 && open.children == 0 && open.jobs == 0
            });
            if !done {
                return;
            }
            let open = self.open.remove(&path).expect("there");
            if open.finish {
                let entry = open.entry.expect("entered, as it ended");
                self.finish(path.clone(), entry, commands);
            }
            let Some((parent, _)) = parent_and_name(&path) else {
                return;
            };
            let parent = parent.to_vec();
            if let Some(open) = self.open.get_mut(&parent) {
                open.children = open.children.saturating_sub(1);
            }
            path = parent;
        }
    }

    /// A file is needed, to go to `target`: its directory waits for it.
    fn need(&mut self, target: &Target) {
        let directory = (!target.is_root).then(|| Arc::clone(&target.directory));
        if let Some(directory) = &directory {
            self.file_needed(directory);
        }
        self.needed.insert(target.entry.id, directory);
    }

    /// A needed file is settled, written or failed, or the Source said it
    /// could not open it: its directory has one fewer to wait for. One not
    /// waited for, or said again, is nothing.
    fn settle(&mut self, id: FileId, commands: &mut Vec<Command>) {
        if let Some(Some(directory)) = self.needed.remove(&id) {
            self.file_settled(&directory, commands);
        }
    }

    /// Whether a file is needed, and not settled yet.
    fn is_needed(&self, id: FileId) -> bool {
        self.needed.contains_key(&id)
    }

    /// Finishes what is still open once everything is written, deepest
    /// first, should anything be: every directory is finished as it is
    /// done, but one with a file that never came would otherwise never be.
    fn finish_the_rest(&mut self, commands: &mut Vec<Command>) {
        let mut left: Vec<(Vec<u8>, Entry)> = self
            .open
            .drain()
            .filter_map(|(path, open)| Some((path, open.entry.filter(|_| open.finish)?)))
            .collect();
        left.sort_by_key(|(path, _)| std::cmp::Reverse(depth(path)));
        for (path, entry) in left {
            self.finish(path, entry, commands);
        }
        self.unstick(commands);
    }

    /// A directory done is finished, by up to [`super::finish::FINISHERS`]
    /// at once, each a directory, but only once every directory under it
    /// that is to be finished is, as one that cannot be gone into after is
    /// finished last. They come done deepest first, so all under one come
    /// before it.
    fn finish(&mut self, path: Vec<u8>, entry: Entry, commands: &mut Vec<Command>) {
        if let Some((parent, _)) = parent_and_name(&path) {
            *self.unfinished.entry(parent.to_vec()).or_default() += 1;
        }
        if self.unfinished.contains_key(&path) {
            self.waiting.insert(path, entry);
        } else {
            self.finishing += 1;
            commands.push(Command::Finish(path, entry));
        }
    }

    /// A directory is finished, or could not be: the one it is in is
    /// finished, if it waited for no other.
    fn finished(&mut self, path: &[u8], commands: &mut Vec<Command>) {
        self.finishing -= 1;
        if let Some((parent, _)) = parent_and_name(path) {
            let left = self.unfinished.get_mut(parent).map(|left| {
                *left -= 1;
                *left
            });
            if left == Some(0) {
                self.unfinished.remove(parent);
                if let Some(entry) = self.waiting.remove(parent) {
                    self.finishing += 1;
                    commands.push(Command::Finish(parent.to_vec(), entry));
                }
            }
        }
        self.unstick(commands);
    }

    /// A directory still waiting once none is being finished waits for one
    /// that never came, as none should: it is finished all the same, the
    /// deepest first.
    fn unstick(&mut self, commands: &mut Vec<Command>) {
        if self.finishing > 0 {
            return;
        }
        let Some(path) = self.waiting.keys().max_by_key(|path| depth(path)).cloned() else {
            return;
        };
        let entry = self.waiting.remove(&path).expect("there");
        self.unfinished.remove(&path);
        self.finishing += 1;
        commands.push(Command::Finish(path, entry));
    }

    /// Whether every directory done is finished.
    fn all_finished(&self) -> bool {
        self.finishing == 0 && self.waiting.is_empty()
    }
}

/// The hash of a file the Source sent in segments, merged from theirs once
/// all are read, for the Destination to check its own against before it
/// gives the file its name; see [`crate::block`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct FileHash {
    pub(super) file: FileId,
    pub(super) hash: [u8; 32],
}

/// What the decider is told.
pub(super) enum Event {
    /// The manifest's root, checked and compared, and, in a run, made to
    /// match, but for a file's content, by its executor, which could not set
    /// what is in `warned`: taken before any part, as it came before them.
    Root {
        entry: Entry,
        verdict: Verdict,
        warned: Warned,
        /// In a dry run, of a file: why a run would fail it, its verdict then
        /// that of one that could not be compared.
        occupied: Option<String>,
    },
    /// A batch of the manifest, compared, in the manifest's order.
    Compared(Compared),
    /// The directory at this path is not listed, in the manifest's order:
    /// nothing more of it comes. What was announced of it, but of the root.
    Unlistable {
        path: Vec<u8>,
        announced: Option<Box<Announced>>,
    },
    /// Every part is compared, and the manifest has ended.
    Ended,
    /// What became of a part a maker made match.
    Made(Made),
    /// What became of a directory's extras on the deleting lane.
    Deleted(Deleted),
    /// A directory finished, as `entry` says, or what kept it from being,
    /// and what could not be set.
    Finished {
        path: Vec<u8>,
        entry: Entry,
        result: Result<()>,
        warned: Warned,
    },
    /// A needed file the Source said it could not open: it never comes.
    Unread(FileId),
    /// What a record of the data holds of a file, checked by the
    /// checkers: in the order the Source wrote them.
    Parts(Vec<block::Part>),
    /// The hash of a file sent in segments, merged from theirs: told as the
    /// data's reader reads it, after the file's last segment, maybe before
    /// some of its segments are checked.
    Hash(FileHash),
    /// The data ended, after this many records of files' bytes: once all
    /// are taken, the files have ended. Told as the data's reader finds the
    /// end, maybe before the last records are checked.
    DataEnd(u64),
    /// The checked records ended before all that came were taken.
    DataCut,
    /// A file a writer wrote whole, or gave its attributes, without its
    /// name, to be given it with its batch; or why it could not; and what
    /// could not be set.
    Written {
        id: FileId,
        shown: ShownPath,
        size: u64,
        written: Result<Ready>,
        warned: Warned,
    },
    /// A file a writer made for its segments, or why it could not.
    FileMade { id: FileId, made: Result<Partial> },
    /// A segment a writer wrote, or why it could not.
    SegmentWritten { id: FileId, written: Result<()> },
    /// What became of each file of a batch the renamers had.
    Renamed(Renamed),
    /// The batch filling has waited long enough, since [`Command::Wake`].
    Due,
}

/// What the decider has decided.
pub(super) enum Command {
    /// Hand the makers a part, by its job.
    Make(u64, Arc<Part>),
    /// Hand the deleting lane a directory's extras.
    Delete(Extra),
    /// Hand the finishers a directory done, and all under it finished, to
    /// set its attributes and mtime.
    Finish(Vec<u8>, Entry),
    /// Hand the writers a job.
    Write(Job),
    /// Hand the renamers a batch of files written.
    Rename(Vec<Batched>),
    /// Tell the decider, [`super::write::BATCH_WAIT`] from now, that the
    /// batch filling has waited long enough: [`Event::Due`]. A later one
    /// takes the place of one not told yet.
    Wake,
    /// Tell the Source what is needed, or how far this side has compared.
    Needs(Needs),
    /// Count, for the report.
    Count(Count, u64),
    /// Report what a dry run lists, in the manifest's order.
    Listed(Vec<Listed>),
    /// Report the extras a dry run of `sync` lists of the directory at
    /// `path`, read back a chunk at a time, after the warnings of those
    /// kept, as what the Source could not read under another name.
    ListExtras {
        path: Vec<u8>,
        extras: Extras,
        kept: Vec<Vec<u8>>,
    },
    /// Report what a dry run of `sync` lists of a part, where a directory is
    /// in the way of any of its entries: in order, each one listed, after so
    /// many of `deleted`, the next ones, by their paths from the directory at
    /// `path`, read back a chunk at a time.
    ListReplaced {
        path: Vec<u8>,
        deleted: Extras,
        listed: Vec<(usize, Option<Listed>)>,
    },
    /// Report a line for standard error.
    Say(String),
    /// An entry failed: count it, report why, if `said`, and tell the
    /// Source.
    Fail {
        said: Option<String>,
        result: Answer,
    },
    /// Warn, at the end, of what an executor could not set: carried out
    /// even once the transfer has stopped.
    Warn(Warned),
    /// Stop the transfer, for this reason: the decider says nothing more.
    Stop(anyhow::Error),
}

/// A compared part to make match, but for its files' content: its
/// directories, symlinks and special files made, and its attributes set.
/// The decider gives it to the makers, and asks for its files once it is
/// made.
pub(super) struct Part {
    pub(super) path: Vec<u8>,
    pub(super) directory: Option<Arc<OwnedFd>>,
    pub(super) entries: Vec<Entry>,
    pub(super) verdicts: Vec<Verdict>,
    pub(super) present: Vec<bool>,
}

/// What a directory has extra, for `sync`, to delete on the deleting lane:
/// the directory as the comparison listed it, and the names in it the
/// Source could not read, whose aliases are kept.
pub(super) struct Extra {
    pub(super) path: Vec<u8>,
    pub(super) directory: Arc<OwnedFd>,
    pub(super) extras: Extras,
    pub(super) unreadable: Vec<Vec<u8>>,
}

/// What became of a directory's extras on the deleting lane: whether any
/// was deleted, those that could not be, each with why, and those kept as
/// aliases of what the Source could not read.
pub(super) struct Deleted {
    pub(super) path: Vec<u8>,
    pub(super) deleted: bool,
    pub(super) failures: Vec<((Vec<u8>, bool), io::Error)>,
    pub(super) kept: Vec<Vec<u8>>,
}

/// What became of a part a maker made match, for the decider to say what
/// it means: a maker only reports.
pub(super) struct Made {
    pub(super) job: u64,
    /// Its directory could not be opened, so nothing in it was made.
    pub(super) unopened: Option<io::Error>,
    /// Each error met, in the order of the entries.
    pub(super) errors: Vec<Unmade>,
    /// What could not be set.
    pub(super) warned: Warned,
}

/// An entry a maker could not make match, and why.
pub(super) struct Unmade {
    pub(super) id: FileId,
    pub(super) path: Vec<u8>,
    pub(super) directory: bool,
    pub(super) error: anyhow::Error,
}

/// What the makers and the deleting lane have, as the decider follows it:
/// the parts given to the makers, and those waiting for their directory to
/// be made, or its extras deleted; and the directories whose extras the
/// lane has.
#[derive(Default)]
struct Makers {
    next: u64,
    /// Every part given out, or waiting, by job.
    parts: HashMap<u64, Arc<Part>>,
    /// How many entries those parts have.
    entries: usize,
    /// The directories a part given out, or waiting, is to make.
    making: HashSet<Vec<u8>>,
    /// The directories whose extras the lane is deleting: nothing is made
    /// in one before they are deleted.
    deleting: HashSet<Vec<u8>>,
    /// The parts waiting for their directory to be made, or its extras
    /// deleted, by its path.
    parked: HashMap<Vec<u8>, Vec<u64>>,
    /// The parts, by job, whose files are asked for.
    asked: HashSet<u64>,
}

impl Makers {
    /// Nothing is being made, nor deleted, nor waits to be.
    fn idle(&self) -> bool {
        self.parts.is_empty() && self.deleting.is_empty()
    }

    /// Gives out the parts that waited for the directory at `path`, once it
    /// is made and its extras deleted.
    fn release(&mut self, path: &[u8], commands: &mut Vec<Command>) {
        if self.making.contains(path) || self.deleting.contains(path) {
            return;
        }
        for job in self.parked.remove(path).unwrap_or_default() {
            commands.push(Command::Make(job, Arc::clone(&self.parts[&job])));
        }
    }
}

/// A file the Source sends in segments, as they come.
struct Segmented {
    target: Target,
    shown: ShownPath,
    /// Its size as the Source found it when it opened it, as each of its
    /// segments says.
    size: u64,
    /// The file, once made; let go of once it is finished, or failed.
    made: Option<Arc<Partial>>,
    /// Its segments come and not with a writer yet, and where they go, in
    /// the order they came: those before it was made, and those after,
    /// while another of its segments is with a writer.
    waiting: VecDeque<(u64, Shared)>,
    /// Each segment's chaining value, by its place, as it came.
    values: BTreeMap<u64, [u8; 32]>,
    /// How many segments are written.
    written: u64,
    /// The hash the Source merged from its segments', once it comes.
    hash: Option<[u8; 32]>,
    /// How many of its jobs the writers have, or are to have.
    jobs: usize,
    /// It failed: its segments still to come are dropped.
    failed: bool,
    /// Why, until it is told.
    why: Option<anyhow::Error>,
    /// Its failure is said; one finished is let go of instead.
    settled: bool,
}

impl Segmented {
    fn segments(&self) -> u64 {
        block::segments(self.size)
    }
}

/// A needed file none of whose bytes have come: where it goes, and the
/// hash of a file in segments, should that come before any of them. The
/// hash goes with it wherever it goes: to its segments, or, should it come
/// whole, never come, or not open, away with it.
struct Needed {
    target: Target,
    hash: Option<[u8; 32]>,
}

/// What [`Decider::arriving`] gives of a file that came: its target, how
/// it is shown, and the hash of its segments, should that have come before
/// them.
type Arriving = (Target, ShownPath, Option<[u8; 32]>);

/// What came of a file not asked for yet, as from a Source that sends
/// ahead, as a test's may.
enum Early {
    Part(block::Part),
    Hash([u8; 32]),
}

/// The IDs whose bytes came, or never will, a bit each: few bytes for
/// millions of files.
/// Only an ID that had a target is inserted, so a Source gone wrong cannot
/// make it grow beyond the manifest.
#[derive(Default)]
struct Arrived {
    bits: Vec<u64>,
}

impl Arrived {
    fn contains(&self, id: FileId) -> bool {
        usize::try_from(id / 64)
            .ok()
            .and_then(|word| self.bits.get(word))
            .is_some_and(|bits| bits & (1 << (id % 64)) != 0)
    }

    fn insert(&mut self, id: FileId) {
        let word = usize::try_from(id / 64).expect("an ID that had a target");
        if self.bits.len() <= word {
            self.bits.resize(word + 1, 0);
        }
        self.bits[word] |= 1 << (id % 64);
    }
}

/// What the decider keeps of the files whose content comes: those needed,
/// until their bytes come; those coming in segments; the jobs for the
/// writers; and the files written, until they take their names.
struct Files {
    /// The needed files none of whose bytes have come, by ID.
    targets: HashMap<FileId, Needed>,
    /// What came of a file not asked for yet, and all that came after it,
    /// in the order it came: taken once that file is asked for, and refused
    /// once the needs end, as from a Source that sends ahead, as a test's
    /// may.
    early: VecDeque<(FileId, Early)>,
    /// The IDs whose bytes came, or that the Source said it could not open:
    /// a whole file a second time, a file in segments after it was whole, or
    /// any of one not opened, is the Source's bug, told at once.
    arrived: Arrived,
    /// The files coming in segments, and those failed, whose segments still
    /// to come are dropped; one written is let go of.
    segmented: HashMap<FileId, Segmented>,
    /// The jobs decided and not handed to the writers yet, in order.
    queued: VecDeque<Job>,
    /// How many jobs the writers have, and may have at once: each busy,
    /// and one more each, ready for when it is done.
    writing: usize,
    most: usize,
    /// The batch filling, and how many files a batch holds.
    batch: Vec<Batched>,
    batch_size: usize,
    /// How many files the renamers have, and the batches waiting for room
    /// with them: no job more goes to the writers while one waits, as each
    /// file written holds what it is open in.
    renaming: usize,
    held: VecDeque<Vec<Batched>>,
    /// The files written that wait for their part to be made, by its job,
    /// to be given their names: nothing is named in a directory before its
    /// extras are deleted, and its other entries made. The part of each
    /// file asked for, until it is made.
    gated: HashMap<u64, Vec<Batched>>,
    gate: HashMap<FileId, u64>,
    /// How many files are written and wait so, and may: each holds what it
    /// is open in, as one in a batch does.
    waiting: usize,
    waiting_most: usize,
    /// The files handed to a writer and not settled yet, by when they
    /// started, for the dashboard.
    transferring: Vec<Transfer>,
    /// How many records of files' bytes the Source sent, once the data's
    /// end says.
    records: Option<u64>,
    /// How many came, checked, and were taken.
    taken: u64,
    /// They ended before all the Source sent came.
    cut: bool,
}

impl Files {
    fn new(batch_size: usize, writers: usize, waiting_most: usize) -> Self {
        Self {
            targets: HashMap::new(),
            early: VecDeque::new(),
            arrived: Arrived::default(),
            segmented: HashMap::new(),
            queued: VecDeque::new(),
            writing: 0,
            most: 2 * writers,
            batch: Vec::with_capacity(batch_size),
            batch_size,
            renaming: 0,
            held: VecDeque::new(),
            gated: HashMap::new(),
            gate: HashMap::new(),
            waiting: 0,
            waiting_most,
            transferring: Vec::new(),
            records: None,
            taken: 0,
            cut: false,
        }
    }

    /// How many files the renamers may have, as another batch is handed
    /// over: so that at most [`RENAMING`] batches are.
    fn room(&self) -> usize {
        (RENAMING - 1) * self.batch_size
    }

    /// The file with `id` is settled, written or failed: not shown as
    /// being transferred any more.
    fn transferred(&mut self, id: FileId) {
        self.transferring.retain(|file| file.id != id);
    }
}

/// How many files asked for, none of whose bytes have come, nor been said
/// not to, the decider holds before it takes another part: as many as the
/// Source's scan lets wait to be sent.
pub(super) const ASKED_AT_ONCE: usize = 100_000;

/// How many entries the parts given out, or waiting, have, before the
/// decider takes another part.
pub(super) const ENTRIES_AT_ONCE: usize = 100_000;

/// The Destination's decider; see the module. In a run, it gives each part
/// to the makers and goes on; a part waits for its directory to be made,
/// and its extras deleted, and its files are asked for once it is made. In
/// a dry run, it lists what a run would do instead.
pub(super) struct Decider {
    /// What is compared is made to match: not a dry run, which lists it.
    run: bool,
    directories: Directories,
    makers: Makers,
    /// The entries compared, and those of them needed asked for, from the
    /// first to the last, the Source is still to be told of: once the event
    /// is taken, those next to each other at once.
    compared: Option<(FileId, FileId)>,
    /// Every part is compared, and the manifest has ended.
    ended: bool,
    /// The comparisons ended, and the needs end once every part is made.
    needs_end: bool,
    /// The needs have ended: every file needed is asked for.
    needs_ended: bool,
    /// Files may still come, or be settled: in a run, until the Source has
    /// sent all the files' bytes, and every file of them is settled.
    stream: bool,
    files: Files,
    /// The root, as its path is given, to name it when it is a file.
    root_shown: ShownPath,
    /// How the other paths are shown.
    shown: Shown,
}

impl Decider {
    /// A decider for a run, or a dry run; in a run, for `writers` writers,
    /// handing the renamers `batch_size` files at a time, with at most
    /// `waiting` written waiting for their directory's gate, of the root
    /// shown as `root_shown`, the other paths as `shown`.
    pub(super) fn new(
        run: bool,
        batch_size: usize,
        writers: usize,
        waiting: usize,
        root_shown: ShownPath,
        shown: Shown,
    ) -> Self {
        Self {
            run,
            directories: Directories::default(),
            makers: Makers::default(),
            compared: None,
            ended: false,
            needs_end: false,
            needs_ended: false,
            stream: run,
            files: Files::new(batch_size, writers, waiting),
            root_shown,
            shown,
        }
    }

    /// Whether it takes another compared part: not while [`ASKED_AT_ONCE`]
    /// files asked for have not come, nor while the parts given out, or
    /// waiting, have [`ENTRIES_AT_ONCE`] entries. Meanwhile what it holds
    /// goes down, as files come, and parts are made; the parts not taken
    /// wait, the comparison with them, and the manifest's window holds the
    /// Source's scan back, so that what a directory needs is held for a
    /// part at a time, however large it is.
    pub(super) fn takes_parts(&self) -> bool {
        self.files.targets.len() < ASKED_AT_ONCE && self.makers.entries < ENTRIES_AT_ONCE
    }

    /// How many jobs the writers have, for the dashboard.
    pub(super) fn writing(&self) -> usize {
        self.files.writing
    }

    /// The files being received and written, for the dashboard.
    pub(super) fn transferring(&self) -> Vec<Transfer> {
        self.files
            .transferring
            .iter()
            .map(|file| Transfer {
                id: file.id,
                path: file.path.clone(),
                size: file.size,
                done: file.done.min(file.size),
            })
            .collect()
    }

    /// Where the data ended, should it end before the Source said it did.
    pub(super) fn ended_early(&self) -> anyhow::Error {
        let unfinished = self
            .files
            .segmented
            .values()
            .find(|file| !file.settled && file.values.len() as u64 != file.segments());
        match unfinished {
            Some(file) => anyhow!("the data ended in the middle of {}", file.shown.printable()),
            None => anyhow!("the data ended before its end"),
        }
    }

    /// Whether there is nothing more to decide: every part is compared, and,
    /// in a run, every file settled and every directory finished. Then,
    /// nothing is held of any file or directory any more, which tests check:
    /// a table something stays in for good, as a large file once stayed in
    /// `segmented` (c9677cf), shows.
    pub(super) fn is_finished(&self) -> bool {
        let finished = self.ended && !self.stream && self.directories.all_finished();
        debug_assert!(
            !finished || self.held().is_empty(),
            "held once finished: {:?}",
            self.held()
        );
        finished
    }

    /// What is still held of files and directories, by the table it is in,
    /// and how many: none, once finished.
    fn held(&self) -> Vec<(&'static str, usize)> {
        let (files, directories, makers) = (&self.files, &self.directories, &self.makers);
        [
            ("files.targets", files.targets.len()),
            ("files.early", files.early.len()),
            ("files.segmented", files.segmented.len()),
            ("files.queued", files.queued.len()),
            ("files.writing", files.writing),
            ("files.batch", files.batch.len()),
            ("files.renaming", files.renaming),
            ("files.held", files.held.len()),
            ("files.gated", files.gated.len()),
            ("files.gate", files.gate.len()),
            ("files.waiting", files.waiting),
            ("files.transferring", files.transferring.len()),
            ("directories.open", directories.open.len()),
            ("directories.needed", directories.needed.len()),
            ("directories.unfinished", directories.unfinished.len()),
            ("directories.waiting", directories.waiting.len()),
            ("directories.finishing", directories.finishing),
            ("makers.parts", makers.parts.len()),
            ("makers.making", makers.making.len()),
            ("makers.deleting", makers.deleting.len()),
            ("makers.parked", makers.parked.len()),
            ("makers.asked", makers.asked.len()),
        ]
        .into_iter()
        .filter(|(_, count)| *count > 0)
        .collect()
    }

    /// Takes an event, and says what to do about it: last, should the
    /// transfer stop, why.
    pub(super) fn on(&mut self, event: Event) -> Vec<Command> {
        let mut commands = Vec::new();
        if let Err(error) = self.take(event, &mut commands) {
            commands.push(Command::Stop(error));
        }
        commands
    }

    fn take(&mut self, event: Event, commands: &mut Vec<Command>) -> Result<()> {
        match event {
            Event::Root {
                entry,
                verdict,
                warned,
                occupied,
            } => self.root(&entry, verdict, warned, occupied, commands)?,
            Event::Compared(done) => self.compared(done, commands)?,
            Event::Unlistable { path, announced } => {
                if self.run {
                    if let Some(announced) = announced {
                        let Announced { entry, changed } = *announced;
                        self.directories.enter(path.clone(), entry, changed);
                    }
                    self.directories.end(&path, commands);
                }
            }
            Event::Ended => self.ended(commands)?,
            Event::Made(made) => {
                self.made(made, commands)?;
                self.made_or_deleted(commands)?;
            }
            Event::Deleted(deleted) => {
                self.deleted(deleted, commands)?;
                self.made_or_deleted(commands)?;
            }
            Event::Finished {
                path,
                entry,
                result,
                warned,
            } => self.finished(&path, &entry, result, warned, commands)?,
            Event::Unread(id) => self.unread(id, commands),
            // What comes after what waits to be asked for waits too, so that
            // what came is taken in the order it came.
            Event::Parts(parts) => {
                self.files.taken += 1;
                for part in parts {
                    if self.files.early.is_empty() {
                        self.part(part, commands)?;
                    } else {
                        self.early(part.file, Early::Part(part))?;
                    }
                }
            }
            Event::Hash(hash) => {
                if self.files.early.is_empty() {
                    self.hash(hash, commands)?;
                } else {
                    self.early(hash.file, Early::Hash(hash.hash))?;
                }
            }
            Event::DataEnd(records) => self.files.records = Some(records),
            // Only short of what the Source said it sent, or before it said.
            Event::DataCut => self.files.cut = self.files.records != Some(self.files.taken),
            Event::Written {
                id,
                shown,
                size,
                written,
                warned,
            } => self.written(id, shown, size, written, warned, commands)?,
            Event::FileMade { id, made } => self.file_made(id, made, commands)?,
            Event::SegmentWritten { id, written } => {
                self.segment_written(id, written, commands)?;
            }
            Event::Renamed(renamed) => self.renamed(renamed, commands)?,
            Event::Due => self.hand_batch(commands),
        }
        if self.run {
            // Cut short, the data is said to have ended where it did, once
            // what came is taken.
            if self.files.cut && self.files.early.is_empty() {
                return Err(self.ended_early());
            }
            self.pump(commands);
            self.written_all(commands)?;
        }
        self.tell_compared(commands);
        Ok(())
    }

    /// The entries of a part, from the first to the last, are compared, and
    /// those of them needed asked for: the Source may let go of them, told
    /// once the event is taken, with those next to them.
    fn compared_range(&mut self, range: Option<(FileId, FileId)>, commands: &mut Vec<Command>) {
        let Some((first, last)) = range else {
            return;
        };
        match &mut self.compared {
            Some((_, end)) if end.checked_add(1) == Some(first) => *end = last,
            _ => {
                self.tell_compared(commands);
                self.compared = Some((first, last));
            }
        }
    }

    /// Tells the Source what entries are compared, as [`Self::compared_range`]
    /// keeps them.
    fn tell_compared(&mut self, commands: &mut Vec<Command>) {
        if let Some((first, last)) = self.compared.take() {
            commands.push(Command::Needs(Needs::Compared { first, last }));
        }
    }

    /// Takes the manifest's root, which comes before anything in it,
    /// compared, and in a run made, by its executor: follows it, if a
    /// directory, has its content sent, if a file that needs it, or lists
    /// it, in a dry run.
    fn root(
        &mut self,
        entry: &Entry,
        verdict: Verdict,
        warned: Warned,
        occupied: Option<String>,
        commands: &mut Vec<Command>,
    ) -> Result<()> {
        if !warned.is_empty() {
            commands.push(Command::Warn(warned));
        }
        if let Some(message) = occupied {
            fail_file(entry.id, &self.root_shown, message, commands);
        }
        if self.run {
            if entry.kind == Kind::Directory {
                self.directories
                    .enter(Vec::new(), entry.clone(), verdict != Verdict::Same);
            } else if verdict == Verdict::Content && entry.kind == Kind::File {
                let target = Target {
                    directory: Arc::from(&b""[..]),
                    entry: entry.clone(),
                    is_root: true,
                    // Its verdict does not say whether it is missing.
                    exists: true,
                };
                self.need(target, commands)?;
            }
        } else if verdict.is_listed() {
            let root = self.shown.path(b"", entry.kind == Kind::Directory);
            commands.push(Command::Listed(vec![Listed::to_copy(root.into_bytes())]));
        }
        count(Count::Entries, 1, commands);
        if verdict == Verdict::Content && entry.kind == Kind::File {
            count(Count::Needed, 1, commands);
            count(Count::ToSend, entry.size, commands);
        }
        let (files, attributes) = split(std::slice::from_ref(entry), &[verdict]);
        send_needs(files, attributes, commands);
        self.compared_range(Some((entry.id, entry.id)), commands);
        Ok(())
    }

    /// Takes a part as it is compared, at once. A directory whose extras
    /// `sync` deletes has its parts held until its last, by the comparison,
    /// as rsync's do, and given in order then, its extras with its first:
    /// they are dealt with before anything of its parts, so that nothing made
    /// for it is ever taken for extra, as it would be on a filesystem that
    /// takes two names for one, such as one that ignores case.
    fn compared(&mut self, mut done: Compared, commands: &mut Vec<Command>) -> Result<()> {
        // Gone into, the Destination would write into the Source as it is read,
        // and `sync` delete from it.
        if done.refused {
            bail!(
                "the Source's root is inside the Destination, at {}",
                self.shown.path(&done.path, true).printable()
            );
        }
        let last = done.last;
        let path = done.path.clone();
        let unnamed = done.unnamed;
        // Entered, before anything of its own.
        if let Some(announced) = done.announced.take()
            && self.run
        {
            let Announced { entry, changed } = *announced;
            self.directories.enter(path.clone(), entry, changed);
        }
        if let Some(extras) = done.extras.take() {
            let directory = done.directory.clone();
            let unreadable = std::mem::take(&mut done.unreadable);
            let kept = std::mem::take(&mut done.kept);
            let undeleted = std::mem::take(&mut done.undeleted);
            tell_deleted(&self.shown, &path, undeleted, commands)?;
            self.extras(path.clone(), directory, extras, unreadable, kept, commands)?;
        }
        if self.run && done.let_in {
            self.directories.mark_to_finish(&path);
        }
        if self.run {
            self.take_part(done, unnamed, commands)?;
        } else {
            let range = range(&done.entries);
            list(done, &self.shown, commands)?;
            self.compared_range(range, commands);
        }
        // Its own are announced: it may be done once they are.
        if last && self.run {
            self.directories.end(&path, commands);
        }
        Ok(())
    }

    /// Deals with what the directory at `path` has that the Source does
    /// not, before anything of its parts: lists it, in a dry run, which
    /// found what a run would keep, or gives it to the deleting lane, which
    /// its parts then wait for. The Source is not told: however many there
    /// are, nothing about them goes in a message. Extras that could not be
    /// kept on disk stop the transfer.
    fn extras(
        &mut self,
        path: Vec<u8>,
        directory: Option<Arc<OwnedFd>>,
        extras: io::Result<Extras>,
        unreadable: Vec<Vec<u8>>,
        kept: Vec<Vec<u8>>,
        commands: &mut Vec<Command>,
    ) -> Result<()> {
        let extras = match extras {
            Ok(extras) => extras,
            Err(error) if crate::sorted::is_temp_failure(&error) => {
                return Err(anyhow::Error::from(error).context(format!(
                    "compare {}",
                    self.shown.path(&path, true).printable()
                )));
            }
            Err(error) => {
                let message = format!("cannot list what it holds: {error}");
                let said = format!(
                    "cannot delete in {}: {message}",
                    self.shown.path(&path, true).printable()
                );
                commands.push(Command::Fail {
                    said: Some(said),
                    result: Answer::NotDeleted { path, message },
                });
                return Ok(());
            }
        };
        // Extras come only from a listing, so only from a directory held.
        let Some(directory) = directory else {
            return Ok(());
        };
        if !self.run {
            if !extras.is_empty() || !kept.is_empty() {
                commands.push(Command::ListExtras { path, extras, kept });
            }
            return Ok(());
        }
        if extras.is_empty() {
            return Ok(());
        }
        self.makers.deleting.insert(path.clone());
        self.directories.job_started(&path);
        commands.push(Command::Delete(Extra {
            path,
            directory,
            extras,
            unreadable,
        }));
        Ok(())
    }

    /// Takes a compared part, in a run: announces its directories, tells what
    /// could not be compared, asks for its files, unless its directory is
    /// still to be made, or its extras are deleted while files are written
    /// there under a temporary name, as they are unless `unnamed`, and gives
    /// the rest to the makers, unless its directory is still to be made, or
    /// its extras deleted, when it waits for that.
    fn take_part(
        &mut self,
        done: Compared,
        unnamed: bool,
        commands: &mut Vec<Command>,
    ) -> Result<()> {
        let Compared {
            path,
            entries,
            directory,
            verdicts,
            present,
            ..
        } = done;
        let Verdicts {
            verdicts,
            failures: uncompared,
            unopened,
        } = verdicts;
        for entry in &entries {
            if entry.kind == Kind::Directory {
                self.directories
                    .announce(&manifest::join(&path, &entry.name));
            }
        }
        tell_uncompared(
            &self.shown,
            &path,
            &entries,
            uncompared,
            unopened.as_deref(),
            commands,
        );
        if verdicts.iter().all(|&verdict| verdict == Verdict::Same) {
            self.compared_range(range(&entries), commands);
            return Ok(());
        }
        // The directories it makes, or changes: none is done before it is made,
        // as only then is it known whether each is to be finished; and the parts
        // of one it makes wait for it.
        for (entry, &verdict) in entries.iter().zip(&verdicts) {
            if entry.kind == Kind::Directory && verdict != Verdict::Same {
                let child = manifest::join(&path, &entry.name);
                self.directories.job_started(&child);
                if verdict == Verdict::Content {
                    self.makers.making.insert(child);
                }
            }
        }
        let job = self.makers.next;
        self.makers.next += 1;
        self.directories.job_started(&path);
        let making = self.makers.making.contains(&path);
        let deleting = self.makers.deleting.contains(&path);
        let waits = making || deleting;
        let part = Arc::new(Part {
            path,
            directory,
            entries,
            verdicts,
            present,
        });
        self.makers.entries += part.entries.len();
        self.makers.parts.insert(job, Arc::clone(&part));
        // Its files may come at once, written without their names, while
        // its extras are deleted, if any are: its directory is there, as the
        // comparison found it. Where they would be written under temporary
        // names, as on NFS, they are asked for once its part is made, after
        // the extras: names made and deleted in one directory only take
        // turns at its lock, and a sync deleting 20,000 files in one on NFS,
        // and copying 20,000 into it, took 19.3 s so, and 17.0 s after. One
        // still to be made is asked for once it is; one not found, but not
        // to be made either, as when its entry could not be compared, once
        // its part is made, if it can be opened then.
        if !making && part.directory.is_some() && (unnamed || !deleting) {
            self.ask_part(job, &part, commands)?;
        }
        if waits {
            self.makers
                .parked
                .entry(part.path.clone())
                .or_default()
                .push(job);
        } else {
            commands.push(Command::Make(job, part));
        }
        Ok(())
    }

    /// Asks for the files of a part, once, whose directory is there to
    /// write them in: each is given its name once the part is made.
    fn ask_part(&mut self, job: u64, part: &Part, commands: &mut Vec<Command>) -> Result<()> {
        if !self.makers.asked.insert(job) {
            return Ok(());
        }
        let Part {
            path,
            entries,
            verdicts,
            present,
            ..
        } = part;
        // The directory's path, as its files' targets share it.
        let mut shared: Option<Arc<[u8]>> = None;
        for ((entry, &verdict), &exists) in entries.iter().zip(verdicts).zip(present) {
            if verdict == Verdict::Content && entry.kind == Kind::File {
                let directory = shared.get_or_insert_with(|| Arc::from(path.as_slice()));
                let target = Target {
                    directory: Arc::clone(directory),
                    entry: entry.clone(),
                    is_root: false,
                    exists,
                };
                self.files.gate.insert(entry.id, job);
                self.need(target, commands)?;
            }
        }
        ask_for(entries, verdicts, &HashSet::new(), commands);
        self.compared_range(range(entries), commands);
        Ok(())
    }

    /// Takes a part a maker made: tells what could not be made, marks what is
    /// to be finished, gives its files written their names, asks for those
    /// not asked for yet, and gives out the parts that waited for the
    /// directories it made, or failed to, asking for the files of those it
    /// made.
    fn made(&mut self, made: Made, commands: &mut Vec<Command>) -> Result<()> {
        let part = self
            .makers
            .parts
            .remove(&made.job)
            .expect("a part given out");
        self.makers.entries -= part.entries.len();
        let Part {
            path,
            entries,
            verdicts,
            present,
            ..
        } = &*part;
        // What could not be set is said even if the transfer stops.
        let failures = what_failed(&self.shown, &made, entries, verdicts);
        let Made {
            unopened, warned, ..
        } = made;
        if !warned.is_empty() {
            commands.push(Command::Warn(warned));
        }
        let mut failures = failures?;
        let asked = self.makers.asked.remove(&made.job);
        if asked {
            // Asked for already, its files fail, if they do, as they are
            // written, as where its directory could not be opened.
            failures.retain(|(id, _)| !self.files.gate.contains_key(id));
        }
        tell_failed(&self.shown, path, entries, &failures, true, commands);
        let failed: HashSet<FileId> = failures.iter().map(|(id, _)| *id).collect();
        // Creating or replacing anything in a directory changes its mtime.
        if unopened.is_none() && verdicts.contains(&Verdict::Content) {
            self.directories.mark_to_finish(path);
        }
        for (entry, &verdict) in entries.iter().zip(verdicts) {
            if entry.kind == Kind::Directory && verdict != Verdict::Same {
                let made_it = unopened.is_none() && !failed.contains(&entry.id);
                self.directories
                    .made(&manifest::join(path, &entry.name), made_it);
            }
        }
        if asked {
            // Made, its files written take their names.
            for entry in entries {
                self.files.gate.remove(&entry.id);
            }
            for batched in self.files.gated.remove(&made.job).unwrap_or_default() {
                self.files.waiting -= 1;
                self.batch(batched, commands);
            }
        } else {
            // Its directory was not made: asked for only now, its files have
            // nowhere to go if it could not be opened.
            let mut shared: Option<Arc<[u8]>> = None;
            for ((entry, &verdict), &exists) in entries.iter().zip(verdicts).zip(present) {
                if verdict == Verdict::Content
                    && entry.kind == Kind::File
                    && !failed.contains(&entry.id)
                {
                    let directory = shared.get_or_insert_with(|| Arc::from(path.as_slice()));
                    let target = Target {
                        directory: Arc::clone(directory),
                        entry: entry.clone(),
                        is_root: false,
                        exists,
                    };
                    self.need(target, commands)?;
                }
            }
            ask_for(entries, verdicts, &failed, commands);
            self.compared_range(range(entries), commands);
        }
        for (entry, &verdict) in entries.iter().zip(verdicts) {
            if entry.kind == Kind::Directory && verdict != Verdict::Same {
                let child = manifest::join(path, &entry.name);
                if verdict == Verdict::Content {
                    self.directory_made(&child, !failed.contains(&entry.id), commands)?;
                }
                self.directories.job_done(&child, commands);
            }
        }
        self.directories.job_done(path, commands);
        Ok(())
    }

    /// The directory at `path` is made, or `made_it` not: the files of its
    /// parts are asked for, if it is, as it is there to write them in, and
    /// its parts go to the makers, but those that wait for its extras.
    fn directory_made(
        &mut self,
        path: &[u8],
        made_it: bool,
        commands: &mut Vec<Command>,
    ) -> Result<()> {
        self.makers.making.remove(path);
        if made_it {
            let jobs = self.makers.parked.get(path).cloned().unwrap_or_default();
            for job in jobs {
                let part = Arc::clone(&self.makers.parts[&job]);
                self.ask_part(job, &part, commands)?;
            }
        }
        self.makers.release(path, commands);
        Ok(())
    }

    /// Takes a directory's extras, deleted on the lane: tells what became of
    /// them, marks the directory to be finished if any went, and gives out its
    /// parts, which waited.
    fn deleted(&mut self, deleted: Deleted, commands: &mut Vec<Command>) -> Result<()> {
        let Deleted {
            path,
            deleted,
            failures,
            kept,
        } = deleted;
        commands.extend(
            said_kept(&self.shown, &path, &kept)
                .into_iter()
                .map(Command::Say),
        );
        tell_deleted(&self.shown, &path, failures, commands)?;
        if deleted {
            // Deleting changes the directory's mtime, which is set again.
            self.directories.mark_to_finish(&path);
        }
        self.makers.deleting.remove(&path);
        self.makers.release(&path, commands);
        self.directories.job_done(&path, commands);
        Ok(())
    }

    /// Takes a directory a finisher finished, or could not: one that could
    /// not be fails alone, said as its entry, and the rest are finished all
    /// the same, but where the drive is full or read-only, the transfer
    /// stops.
    fn finished(
        &mut self,
        path: &[u8],
        entry: &Entry,
        result: Result<()>,
        warned: Warned,
        commands: &mut Vec<Command>,
    ) -> Result<()> {
        if !warned.is_empty() {
            commands.push(Command::Warn(warned));
        }
        if let Err(error) = result {
            let shown = self.shown.path(path, true);
            if errors::means(&error, Met::Elsewhere).stops() {
                return Err(error.context(format!("finish {}", shown.printable())));
            }
            let message = format!("could not be finished: {error:#}");
            fail_file(entry.id, &shown, message, commands);
        }
        self.directories.finished(path, commands);
        Ok(())
    }

    /// A maker or the lane is done: the needs end, if the comparisons have,
    /// once nothing more is being made.
    fn made_or_deleted(&mut self, commands: &mut Vec<Command>) -> Result<()> {
        if self.needs_end && self.makers.idle() {
            self.needs_end = false;
            self.end_needs(commands)?;
        }
        Ok(())
    }

    /// Every comparison came out, and the manifest has ended: the needs end,
    /// once every part is made.
    fn ended(&mut self, commands: &mut Vec<Command>) -> Result<()> {
        self.ended = true;
        if !self.run || self.makers.idle() {
            self.end_needs(commands)?;
        } else {
            self.needs_end = true;
        }
        Ok(())
    }

    /// Every file is asked for, and the Source is told the needs end: what
    /// came of a file never asked for is the Source's bug.
    fn end_needs(&mut self, commands: &mut Vec<Command>) -> Result<()> {
        self.needs_ended = true;
        if let Some((id, early)) = self.files.early.front() {
            return Err(unneeded(*id, early));
        }
        self.tell_compared(commands);
        commands.push(Command::Needs(Needs::End));
        Ok(())
    }

    /// The Source sent all the files' bytes, and every file is settled: a
    /// needed file that neither came nor was said not to open never came,
    /// which fails it, not the transfer; and what is still open is finished.
    fn stream_ended(&mut self, never: Vec<(FileId, ShownPath)>, commands: &mut Vec<Command>) {
        for (id, shown) in never {
            if self.directories.is_needed(id) {
                fail_file(id, &shown, "the Source never sent it".to_owned(), commands);
                self.directories.settle(id, commands);
            }
        }
        self.directories.finish_the_rest(commands);
        // A file in segments that failed was kept, its failure said, only so
        // that its segments still to come are dropped: none comes now.
        self.files.segmented.retain(|_, file| !file.settled);
        self.stream = false;
    }

    /// A file is needed, to go to `target`: its directory waits for it, and
    /// what came of it before it was asked for, as from a Source that sends
    /// ahead, is taken now, with what came after it. It is asked for after
    /// this, so its bytes can come only after.
    fn need(&mut self, target: Target, commands: &mut Vec<Command>) -> Result<()> {
        let id = target.entry.id;
        self.directories.need(&target);
        let needed = Needed { target, hash: None };
        self.files.targets.insert(id, needed);
        self.take_early(commands)
    }

    /// Keeps what came of the file `id`, as it is not asked for yet, or
    /// came after what waits: taken once it can be, and refused once the
    /// needs have ended.
    fn early(&mut self, id: FileId, early: Early) -> Result<()> {
        if self.needs_ended {
            return Err(unneeded(id, &early));
        }
        self.files.early.push_back((id, early));
        Ok(())
    }

    /// Takes what waited, in the order it came, up to the first of a file
    /// still not asked for.
    fn take_early(&mut self, commands: &mut Vec<Command>) -> Result<()> {
        while let Some(&(id, _)) = self.files.early.front() {
            let files = &self.files;
            let known = files.targets.contains_key(&id)
                || files.segmented.contains_key(&id)
                || files.arrived.contains(id);
            if !known {
                break;
            }
            let (_, early) = self.files.early.pop_front().expect("there");
            match early {
                Early::Part(part) => self.part(part, commands)?,
                Early::Hash(hash) => self.hash(FileHash { file: id, hash }, commands)?,
            }
        }
        Ok(())
    }

    /// The target of the file `part` is of, which the Source sends for
    /// the first time, at the mtime it found it at, how it is shown, and the
    /// hash of its segments, should that have come before them; refused if
    /// it has come already, or comes whole after that hash, as that hash
    /// after it whole is. None if it is not asked for yet.
    fn arriving(&mut self, part: &block::Part) -> Result<Option<Arriving>> {
        let id = part.file;
        if self.files.arrived.contains(id) {
            bail!("the Source sent ID {id} twice");
        }
        let Some(Needed { target, hash }) = self.files.targets.remove(&id) else {
            return Ok(None);
        };
        if hash.is_some() && !part.is_segment() {
            bail!("the Source sent ID {id} whole after the hash of its segments");
        }
        self.files.arrived.insert(id);
        let mut entry = target.entry.clone();
        entry.mtime = part.mtime;
        let target = Target { entry, ..target };
        let shown = self.shown_of(&target);
        Ok(Some((target, shown, hash)))
    }

    /// The Source could not open a needed file, or it had vanished: none of
    /// its bytes come, so it is let go of, as one whose bytes came is, and is
    /// no longer one of the files asked for that [`ASKED_AT_ONCE`] bounds;
    /// and its directory has one fewer to wait for. One not waited for, or
    /// some of whose bytes came, is nothing.
    fn unread(&mut self, id: FileId, commands: &mut Vec<Command>) {
        if self.files.targets.remove(&id).is_some() {
            self.files.arrived.insert(id);
            self.directories.settle(id, commands);
        }
    }

    /// How the needed file going to `target` is shown: the root, a file, by
    /// its path here, not as `.`.
    fn shown_of(&self, target: &Target) -> ShownPath {
        if target.is_root {
            self.root_shown.clone()
        } else {
            self.shown.path(
                &manifest::join(&target.directory, &target.entry.name),
                false,
            )
        }
    }

    /// Takes what a record holds of a file: all of it, or a segment.
    fn part(&mut self, part: block::Part, commands: &mut Vec<Command>) -> Result<()> {
        if part.is_segment() {
            self.segment(part, commands)
        } else {
            self.whole(part, commands)
        }
    }

    /// Takes a whole file: hands it to a writer, or, if it is not as the
    /// Source read it, fails it.
    fn whole(&mut self, part: block::Part, commands: &mut Vec<Command>) -> Result<()> {
        let id = part.file;
        let Some((target, shown, _)) = self.arriving(&part)? else {
            return self.early(id, Early::Part(part));
        };
        count(Count::Arrived, 1, commands);
        match part.bytes {
            Err(why) => self.failed(id, &shown, anyhow::Error::msg(why), commands),
            Ok(bytes) => {
                count(Count::Received, bytes.len() as u64, commands);
                self.hand(Job::Whole {
                    id,
                    target,
                    shown,
                    bytes,
                });
                Ok(())
            }
        }
    }

    /// Takes a segment: the first of its file's has the file made, and each
    /// is written once it is, one after another, in the order they came.
    fn segment(&mut self, part: block::Part, commands: &mut Vec<Command>) -> Result<()> {
        let id = part.file;
        let first = !self.files.segmented.contains_key(&id);
        if first {
            let Some((target, shown, hash)) = self.arriving(&part)? else {
                return self.early(id, Early::Part(part));
            };
            self.files.transferring.push(Transfer {
                id,
                path: shown.printable(),
                size: part.size,
                done: 0,
            });
            self.files.segmented.insert(
                id,
                Segmented {
                    target,
                    shown,
                    size: part.size,
                    made: None,
                    waiting: VecDeque::new(),
                    values: BTreeMap::new(),
                    written: 0,
                    hash,
                    jobs: 0,
                    failed: false,
                    why: None,
                    settled: false,
                },
            );
        }
        let file = self.files.segmented.get_mut(&id).expect("just made");
        // Those of a file that failed still come, and are dropped.
        if file.failed {
            return Ok(());
        }
        if file.settled || file.values.len() as u64 == file.segments() {
            bail!("the Source sent a segment of ID {id} twice");
        }
        if part.size != file.size {
            bail!("the Source sent segments of ID {id} of different sizes");
        }
        let bytes = match part.bytes {
            Ok(bytes) => bytes,
            Err(why) => return self.fail_segmented(id, anyhow::Error::msg(why), commands),
        };
        let index = part.offset / block::SEGMENT;
        let value = part.chaining_value.expect("a segment checked has one");
        if file.values.insert(index, value).is_some() {
            bail!("the Source sent a segment of ID {id} twice");
        }
        let len = bytes.len() as u64;
        count(Count::Received, len, commands);
        if file.values.len() as u64 == file.segments() {
            count(Count::Arrived, 1, commands);
        }
        let job = match file.made.clone() {
            // Made once its first segment comes as the Source read it.
            None => {
                file.waiting.push_back((part.offset, bytes));
                first.then(|| {
                    file.jobs += 1;
                    Job::Make {
                        id,
                        target: file.target.clone(),
                    }
                })
            }
            // One writer at a time writes a file's segments, in the order
            // they came: the others wait their turn.
            Some(_) if file.jobs > 0 => {
                file.waiting.push_back((part.offset, bytes));
                None
            }
            Some(partial) => {
                file.jobs += 1;
                Some(Job::Segment {
                    id,
                    partial,
                    offset: part.offset,
                    bytes,
                })
            }
        };
        if let Some(transferring) = self
            .files
            .transferring
            .iter_mut()
            .find(|file| file.id == id)
        {
            transferring.done += len;
        }
        if let Some(job) = job {
            self.hand(job);
        }
        Ok(())
    }

    /// Hands the writers the next segment of a file in segments, of those
    /// come, once none of its jobs is with them.
    fn next_segment(&mut self, id: FileId) {
        let file = self
            .files
            .segmented
            .get_mut(&id)
            .expect("a file in segments");
        if file.jobs > 0 || file.failed {
            return;
        }
        let Some(partial) = file.made.clone() else {
            return;
        };
        let Some((offset, bytes)) = file.waiting.pop_front() else {
            return;
        };
        file.jobs += 1;
        self.hand(Job::Segment {
            id,
            partial,
            offset,
            bytes,
        });
    }

    /// Takes the hash of a file in segments, which may come before any of
    /// them.
    fn hash(
        &mut self,
        FileHash { file: id, hash }: FileHash,
        commands: &mut Vec<Command>,
    ) -> Result<()> {
        if let Some(file) = self.files.segmented.get_mut(&id) {
            if file.failed {
                return Ok(());
            }
            if file.settled || file.hash.replace(hash).is_some() {
                bail!("the Source sent the hash of ID {id} twice");
            }
            return self.check_whole(id, commands);
        }
        if self.files.arrived.contains(id) {
            bail!("the Source sent the hash of unneeded ID {id}");
        }
        let Some(needed) = self.files.targets.get_mut(&id) else {
            return self.early(id, Early::Hash(hash));
        };
        if needed.hash.replace(hash).is_some() {
            bail!("the Source sent the hash of ID {id} twice");
        }
        Ok(())
    }

    /// Once every segment of a file is written, and its hash has come, has
    /// it given its attributes, if the hash merged from the segments' is the
    /// Source's.
    fn check_whole(&mut self, id: FileId, commands: &mut Vec<Command>) -> Result<()> {
        let file = self
            .files
            .segmented
            .get_mut(&id)
            .expect("a file in segments");
        let whole = !file.failed
            && file.made.is_some()
            && file.written == file.segments()
            && file.hash.is_some();
        if !whole {
            return Ok(());
        }
        let values: Vec<[u8; 32]> = file.values.values().copied().collect();
        if Some(block::root(&values, file.size)) != file.hash {
            return self.fail_segmented(
                id,
                anyhow!("the content's hash does not match the Source's"),
                commands,
            );
        }
        let partial = Arc::try_unwrap(file.made.take().expect("made"))
            .ok()
            .expect("no writer holds a file whose segments are all written");
        let job = Job::Finish {
            id,
            partial,
            target: file.target.clone(),
            shown: file.shown.clone(),
            size: file.size,
        };
        self.hand(job);
        Ok(())
    }

    /// A file in segments failed: its segments still to come are dropped,
    /// and, once none of its jobs is with the writers, it is let go of and
    /// said.
    fn fail_segmented(
        &mut self,
        id: FileId,
        error: anyhow::Error,
        commands: &mut Vec<Command>,
    ) -> Result<()> {
        let file = self
            .files
            .segmented
            .get_mut(&id)
            .expect("a file in segments");
        if !file.failed {
            file.failed = true;
            file.why = Some(error);
            file.waiting.clear();
        }
        self.settle_failed(id, commands)
    }

    /// Says a file in segments failed, once none of its jobs is with the
    /// writers, and has them let go of it.
    fn settle_failed(&mut self, id: FileId, commands: &mut Vec<Command>) -> Result<()> {
        let file = self
            .files
            .segmented
            .get_mut(&id)
            .expect("a file in segments");
        if file.jobs > 0 || file.settled {
            return Ok(());
        }
        file.settled = true;
        if let Some(partial) = file.made.take() {
            let partial = Arc::try_unwrap(partial).ok().expect("no writer holds it");
            commands.push(Command::Write(Job::Discard(partial)));
        }
        file.values.clear();
        let error = file.why.take().expect("failed");
        let shown = file.shown.clone();
        self.files.transferred(id);
        self.failed(id, &shown, error, commands)
    }

    /// Takes a file a writer wrote, or failed to: one written goes to be
    /// given its name with its batch.
    fn written(
        &mut self,
        id: FileId,
        shown: ShownPath,
        size: u64,
        written: Result<Ready>,
        warned: Warned,
        commands: &mut Vec<Command>,
    ) -> Result<()> {
        self.files.writing -= 1;
        // What a writer could not set is warned of here.
        if !warned.is_empty() {
            commands.push(Command::Warn(warned));
        }
        self.files.transferred(id);
        // A file in segments is done with once written, or failed writing:
        // all of it came, and a segment or hash of it sent again is still
        // refused, its ID having arrived.
        self.files.segmented.remove(&id);
        match written {
            Ok(ready) => {
                let batched = Batched {
                    id,
                    shown,
                    size,
                    ready,
                };
                match self.files.gate.get(&id) {
                    // Its part is not made yet.
                    Some(job) => {
                        self.files.gated.entry(*job).or_default().push(batched);
                        self.files.waiting += 1;
                    }
                    None => self.batch(batched, commands),
                }
                Ok(())
            }
            Err(error) => self.failed(id, &shown, error, commands),
        }
    }

    /// Takes a file a writer made for its segments, or failed to.
    fn file_made(
        &mut self,
        id: FileId,
        made: Result<Partial>,
        commands: &mut Vec<Command>,
    ) -> Result<()> {
        self.files.writing -= 1;
        let file = self
            .files
            .segmented
            .get_mut(&id)
            .expect("made for a file in segments");
        file.jobs -= 1;
        let partial = match made {
            Ok(partial) => partial,
            Err(error) => return self.fail_segmented(id, error, commands),
        };
        // Its failure is said once nothing of it is with the writers.
        if file.failed {
            commands.push(Command::Write(Job::Discard(partial)));
            return self.settle_failed(id, commands);
        }
        file.made = Some(Arc::new(partial));
        self.next_segment(id);
        self.check_whole(id, commands)
    }

    /// Takes a segment a writer wrote, or failed to.
    fn segment_written(
        &mut self,
        id: FileId,
        written: Result<()>,
        commands: &mut Vec<Command>,
    ) -> Result<()> {
        self.files.writing -= 1;
        let file = self
            .files
            .segmented
            .get_mut(&id)
            .expect("written for a file in segments");
        file.jobs -= 1;
        if let Err(error) = written {
            return self.fail_segmented(id, error, commands);
        }
        if file.failed {
            return self.settle_failed(id, commands);
        }
        file.written += 1;
        self.next_segment(id);
        self.check_whole(id, commands)
    }

    /// A file written joins the batch filling, which goes to the renamers
    /// once full, or a while after its first file came.
    fn batch(&mut self, batched: Batched, commands: &mut Vec<Command>) {
        if self.files.batch.is_empty() {
            commands.push(Command::Wake);
        }
        self.files.batch.push(batched);
        if self.files.batch.len() >= self.files.batch_size {
            self.hand_batch(commands);
        }
    }

    /// Hands the batch filling to the renamers, full or not, once they have
    /// room for it.
    fn hand_batch(&mut self, commands: &mut Vec<Command>) {
        let batch = std::mem::take(&mut self.files.batch);
        if !batch.is_empty() {
            self.files.held.push_back(batch);
        }
        self.rename_held(commands);
    }

    /// Hands the renamers the batches waiting, as they have room.
    fn rename_held(&mut self, commands: &mut Vec<Command>) {
        while self.files.renaming <= self.files.room()
            && let Some(batch) = self.files.held.pop_front()
        {
            self.files.renaming += batch.len();
            commands.push(Command::Rename(batch));
        }
    }

    /// Takes what became of each file of a batch the renamers had.
    fn renamed(&mut self, renamed: Renamed, commands: &mut Vec<Command>) -> Result<()> {
        self.files.renaming -= renamed.len();
        for (done, result) in renamed {
            match result {
                Ok(()) => {
                    self.directories.settle(done.id, commands);
                    count(Count::Files, 1, commands);
                    count(Count::Bytes, done.size, commands);
                }
                Err(error) => self.failed(done.id, &done.shown, error, commands)?,
            }
        }
        self.rename_held(commands);
        Ok(())
    }

    /// A job for the writers, handed to them once they have room for it.
    fn hand(&mut self, job: Job) {
        self.files.queued.push_back(job);
    }

    /// Hands the writers the jobs waiting, as many as they have room for,
    /// but none while a batch waits for room with the renamers, nor while
    /// as many files written as may wait for their parts to be made.
    fn pump(&mut self, commands: &mut Vec<Command>) {
        while self.files.writing < self.files.most
            && self.files.held.is_empty()
            && self.files.waiting < self.files.waiting_most
        {
            let Some(job) = self.files.queued.pop_front() else {
                break;
            };
            if let Job::Whole {
                id, shown, bytes, ..
            } = &job
            {
                let size = bytes.len() as u64;
                self.files.transferring.push(Transfer {
                    id: *id,
                    path: shown.printable(),
                    size,
                    done: size,
                });
            }
            self.files.writing += 1;
            commands.push(Command::Write(job));
        }
    }

    /// A needed file not written, or not given its name, as `shown`, and
    /// why: it fails alone, or stops the transfer, as [`why_failed`] says;
    /// either way, its directory has one fewer to wait for.
    fn failed(
        &mut self,
        id: FileId,
        shown: &ShownPath,
        error: anyhow::Error,
        commands: &mut Vec<Command>,
    ) -> Result<()> {
        self.directories.settle(id, commands);
        let why = why_failed(shown, error)?;
        fail_file(id, shown, why, commands);
        Ok(())
    }

    /// Once the Source sent all the files' bytes, the needs have ended, and
    /// the writers have done all: those in segments that did not come whole
    /// fail, and the last batch goes to be renamed; once it is, the stream
    /// has ended, the needed files that never came known.
    fn written_all(&mut self, commands: &mut Vec<Command>) -> Result<()> {
        let files = &self.files;
        if !self.stream
            || files.records != Some(files.taken)
            || !self.needs_ended
            || files.writing > 0
            || !files.queued.is_empty()
        {
            return Ok(());
        }
        let unfinished: Vec<FileId> = files
            .segmented
            .iter()
            .filter(|(_, file)| !file.settled)
            .map(|(&id, _)| id)
            .collect();
        for id in unfinished {
            self.fail_segmented(id, anyhow!("the Source never sent all of it"), commands)?;
        }
        self.hand_batch(commands);
        if self.files.renaming > 0 || !self.files.held.is_empty() {
            return Ok(());
        }
        let never: Vec<(FileId, Needed)> = self.files.targets.drain().collect();
        let mut never: Vec<(FileId, ShownPath)> = never
            .into_iter()
            .map(|(id, needed)| (id, self.shown_of(&needed.target)))
            .collect();
        never.sort();
        self.stream_ended(never, commands);
        Ok(())
    }
}

/// Why what came of a file never asked for is refused.
fn unneeded(id: FileId, early: &Early) -> anyhow::Error {
    match early {
        Early::Part(_) => anyhow!("the Source sent unneeded ID {id}"),
        Early::Hash(_) => anyhow!("the Source sent the hash of unneeded ID {id}"),
    }
}

/// Counts `amount` more of `count`, for the report, if any.
fn count(count: Count, amount: u64, commands: &mut Vec<Command>) {
    if amount > 0 {
        commands.push(Command::Count(count, amount));
    }
}

/// Lists what a compared part would change, in a dry run, tells what could
/// not be compared, or would fail, and asks for what it needs; its
/// directory's extras are dealt with apart, by [`Decider::extras`].
fn list(done: Compared, shown: &Shown, commands: &mut Vec<Command>) -> Result<()> {
    let Compared {
        path,
        entries,
        verdicts,
        replaced,
        ..
    } = done;
    let Verdicts {
        verdicts,
        failures: uncompared,
        unopened,
    } = verdicts;
    let replaced = replaced
        .transpose()
        .with_context(|| format!("compare {}", shown.path(&path, true).printable()))?;
    let (replacing, deleted) = match replaced {
        Some(Replaced { entries, deleted }) => (entries, Some(deleted)),
        None => (Vec::new(), None),
    };
    let mut listed = Vec::new();
    let mut replacing = replacing.into_iter().peekable();
    for (entry, verdict) in entries.iter().zip(&verdicts) {
        let child = || manifest::join(&path, &entry.name);
        // In `sync`, a directory something else replaces is deleted, with
        // all it holds, or what of it does not stay: said so, as a run would
        // do.
        let mut before = 0;
        if let Some(Replacing {
            deleted, protected, ..
        }) = replacing.next_if(|replaced| replaced.id == entry.id)
        {
            if protected {
                bail!(will_not_delete(
                    shown,
                    &child(),
                    &io::Error::other(crate::fsys::Protected).into()
                ));
            }
            before = deleted;
        }
        let itself = verdict.is_listed().then(|| {
            Listed::to_copy(
                shown
                    .path(&child(), entry.kind == Kind::Directory)
                    .into_bytes(),
            )
        });
        if before > 0 || itself.is_some() {
            listed.push((before, itself));
        }
    }
    let failed = tell_uncompared(
        shown,
        &path,
        &entries,
        uncompared,
        unopened.as_deref(),
        commands,
    );
    match deleted {
        Some(deleted) => commands.push(Command::ListReplaced {
            path,
            deleted,
            listed,
        }),
        None if listed.is_empty() => {}
        None => commands.push(Command::Listed(
            listed
                .into_iter()
                .filter_map(|(_, itself)| itself)
                .collect(),
        )),
    }
    ask_for(&entries, &verdicts, &failed, commands);
    Ok(())
}

/// A file failed, as `shown`: counted, reported, and the Source told.
fn fail_file(id: FileId, shown: &ShownPath, message: String, commands: &mut Vec<Command>) {
    let said = format!("cannot copy {}: {message}", shown.printable());
    commands.push(Command::Fail {
        said: Some(said),
        result: Answer::Failed { id, message },
    });
}

/// Tells what of a part could not be compared, each failing alone, and
/// left as it is; a directory that could not be opened is told once.
/// Returns their IDs.
fn tell_uncompared(
    shown: &Shown,
    path: &[u8],
    entries: &[Entry],
    uncompared: Vec<(FileId, String)>,
    unopened: Option<&str>,
    commands: &mut Vec<Command>,
) -> HashSet<FileId> {
    if let Some(error) = unopened {
        commands.push(Command::Say(format!(
            "cannot compare in {}: {error}",
            shown.path(path, true).printable()
        )));
    }
    tell_failed(
        shown,
        path,
        entries,
        &uncompared,
        unopened.is_none(),
        commands,
    );
    uncompared.into_iter().map(|(id, _)| id).collect()
}

/// Counts and tells each entry of a part that failed, and why, telling the
/// Source too; each is said only with `say`.
fn tell_failed(
    shown: &Shown,
    path: &[u8],
    entries: &[Entry],
    failures: &[(FileId, String)],
    say: bool,
    commands: &mut Vec<Command>,
) {
    for (id, message) in failures {
        let said = by_id(entries, *id).filter(|_| say).map(|entry| {
            let child = manifest::join(path, &entry.name);
            format!(
                "cannot copy {}: {message}",
                shown
                    .path(&child, entry.kind == Kind::Directory)
                    .printable()
            )
        });
        commands.push(Command::Fail {
            said,
            result: Answer::Failed {
                id: *id,
                message: message.clone(),
            },
        });
    }
}

/// Warns of each extra kept as what the Source could not read, under
/// another name.
pub(super) fn said_kept(shown: &Shown, path: &[u8], kept: &[Vec<u8>]) -> Vec<String> {
    kept.iter()
        .map(|name| {
            format!(
                "warning: not deleting {}: it is what the source could not read, under \
                 another name",
                shown.path(&manifest::join(path, name), false).printable()
            )
        })
        .collect()
}

/// Tells what became of the extras of the directory at `directory` that
/// could not be deleted, each with why: one on another filesystem is warned
/// of, one that cannot be deleted fails alone, but one to protect, or a
/// drive full or read-only, stops the transfer. One with no name is all of
/// them.
pub(super) fn tell_deleted(
    shown: &Shown,
    directory: &[u8],
    failures: Vec<((Vec<u8>, bool), io::Error)>,
    commands: &mut Vec<Command>,
) -> Result<()> {
    for ((name, is_directory), error) in failures {
        let (path, what) = match name.is_empty() {
            true => (directory.to_vec(), "delete in"),
            false => (manifest::join(directory, &name), "delete"),
        };
        let named = || shown.path(&path, is_directory).printable();
        match errors::io_means(&error, Met::Deleting) {
            // What else it held is deleted; it stays, as rsync's `-x` keeps
            // it, or as rsync keeps what it excludes, which is no failure.
            Means::Kept => commands.push(Command::Say(format!(
                "warning: not deleting {}: {error}",
                named()
            ))),
            Means::Protected => bail!("will not delete {}: {error}", named()),
            // Nothing more could be deleted.
            Means::Stops => bail!("cannot {what} {}: {error}", named()),
            _ => {
                let said = format!("cannot {what} {}: {error}", named());
                commands.push(Command::Fail {
                    said: Some(said),
                    result: Answer::NotDeleted {
                        path,
                        message: error.to_string(),
                    },
                });
            }
        }
    }
    Ok(())
}

/// Asks the Source for what a part needs, but what failed: it has nowhere
/// to go.
fn ask_for(
    entries: &[Entry],
    verdicts: &[Verdict],
    failed: &HashSet<FileId>,
    commands: &mut Vec<Command>,
) {
    let (files, attributes) = split(entries, verdicts);
    let files: Vec<FileId> = files
        .into_iter()
        .filter(|id| !failed.contains(id))
        .collect();
    let attributes: Vec<FileId> = attributes
        .into_iter()
        .filter(|id| !failed.contains(id))
        .collect();
    let sizes: HashMap<FileId, u64> = entries
        .iter()
        .filter(|entry| entry.kind == Kind::File)
        .map(|entry| (entry.id, entry.size))
        .collect();
    let needed: Vec<u64> = files
        .iter()
        .filter_map(|id| sizes.get(id).copied())
        .collect();
    count(Count::Needed, needed.len() as u64, commands);
    count(Count::ToSend, needed.iter().sum(), commands);
    send_needs(files, attributes, commands);
}

fn send_needs(files: Vec<FileId>, attributes: Vec<FileId>, commands: &mut Vec<Command>) {
    if !files.is_empty() {
        commands.push(Command::Needs(Needs::Files(files)));
    }
    if !attributes.is_empty() {
        commands.push(Command::Needs(Needs::Attributes(attributes)));
    }
}

/// The IDs of the first and the last of `entries`, a part's, which follow
/// one another; none of none.
fn range(entries: &[Entry]) -> Option<(FileId, FileId)> {
    Some((entries.first()?.id, entries.last()?.id))
}

/// The entry of a part with `id`, found at once: the manifest is checked to
/// number a part's entries in turn.
fn by_id(entries: &[Entry], id: FileId) -> Option<&Entry> {
    let first = entries.first()?.id;
    let entry = entries.get(usize::try_from(id.checked_sub(first)?).ok()?)?;
    (entry.id == id).then_some(entry)
}

/// The IDs needing content, and those needing only attributes.
fn split(entries: &[Entry], verdicts: &[Verdict]) -> (Vec<FileId>, Vec<FileId>) {
    let mut files = Vec::new();
    let mut attributes = Vec::new();
    for (entry, verdict) in entries.iter().zip(verdicts) {
        match verdict {
            Verdict::Content => files.push(entry.id),
            Verdict::Attributes => attributes.push(entry.id),
            Verdict::Times | Verdict::Same => {}
        }
    }
    (files, attributes)
}

/// What became of a part means, as the decider alone says: a deletion
/// refused because what was to go was to be protected, or a drive full or
/// read-only, stops the transfer; any other error fails its entry alone,
/// and a directory that could not be opened fails all it was to change.
/// Returns the entries failed, and why.
fn what_failed(
    shown: &Shown,
    made: &Made,
    entries: &[Entry],
    verdicts: &[Verdict],
) -> Result<Vec<(FileId, String)>> {
    if let Some(error) = &made.unopened {
        return Ok(entries
            .iter()
            .zip(verdicts)
            .filter(|(_, verdict)| **verdict != Verdict::Same)
            .map(|(entry, _)| (entry.id, format!("cannot open its directory: {error}")))
            .collect());
    }
    let mut failures = Vec::new();
    for unmade in &made.errors {
        let Unmade {
            id,
            path,
            directory,
            error,
        } = unmade;
        let means = errors::means(error, Met::Elsewhere);
        if !directory && means == Means::Protected {
            bail!(will_not_delete(shown, path, error));
        }
        if means == Means::Stops {
            bail!(cannot_copy(shown, path, *directory, error));
        }
        failures.push((*id, format!("{error:#}")));
    }
    Ok(failures)
}

/// Why a file failed, as said of it, unless the error stops the transfer,
/// which it returns: the root, which is this file, has nowhere to go; what
/// was in the way, to be deleted, was to be protected; or every file after
/// it would fail the same way.
fn why_failed(shown: &ShownPath, error: anyhow::Error) -> Result<String> {
    if error.is::<MissingParent>() {
        return Err(error);
    }
    let shown = shown.printable();
    match errors::means(&error, Met::Elsewhere) {
        Means::Protected => Err(error.context(format!("will not delete {shown}/ to make {shown}"))),
        Means::Stops => Err(error.context(format!("write {shown}"))),
        _ => Ok(format!("{error:#}")),
    }
}

/// Why the transfer stops, as the directory in the way of what belongs at
/// `path` is to be protected.
fn will_not_delete(shown: &Shown, path: &[u8], error: &anyhow::Error) -> String {
    format!(
        "will not delete {} to make {}: {error:#}",
        shown.path(path, true).printable(),
        shown.path(path, false).printable(),
    )
}

/// Why the transfer stops, as `path` could not be copied.
fn cannot_copy(shown: &Shown, path: &[u8], is_directory: bool, error: &anyhow::Error) -> String {
    format!(
        "cannot copy {}: {error:#}",
        shown.path(path, is_directory).printable()
    )
}

#[cfg(test)]
mod tests {
    use std::fs::File;

    use rustix::io::Errno;

    use super::*;
    use crate::destination::rename::Named;
    use crate::destination::tests::entry;
    use crate::destination::write::Unplaced;
    use crate::fsys;
    use crate::manifest::Timestamp;

    /// The root, as its path is given.
    const ROOT: &[u8] = b"/dst/root";

    /// A decider for a run, of 16 writers, renaming two files at a time,
    /// with up to 1,000 written waiting for their parts to be made.
    fn run_decider() -> Decider {
        Decider::new(
            true,
            2,
            16,
            1_000,
            ShownPath::new(ROOT.to_vec()),
            Shown::default(),
        )
    }

    /// A decider for a dry run.
    fn dry_decider() -> Decider {
        Decider::new(
            false,
            2,
            16,
            1_000,
            ShownPath::new(ROOT.to_vec()),
            Shown::default(),
        )
    }

    fn directory(id: FileId, name: &[u8]) -> Entry {
        entry(id, name, Kind::Directory, 0)
    }

    /// A part as compared: its entries' verdicts, in its directory, which
    /// the comparison found, and listed none of them in.
    fn compared(path: &[u8], entries: Vec<Entry>, verdicts: Vec<Verdict>, last: bool) -> Compared {
        Compared {
            path: path.to_vec(),
            present: vec![false; entries.len()],
            entries,
            last,
            announced: None,
            directory: held(),
            verdicts: Verdicts {
                verdicts,
                failures: Vec::new(),
                unopened: None,
            },
            extras: None,
            unreadable: Vec::new(),
            kept: Vec::new(),
            undeleted: Vec::new(),
            replaced: None,
            unnamed: false,
            let_in: false,
            refused: false,
        }
    }

    /// A directory's first part, with what was announced of it: its entry,
    /// and whether the part that announced it changes it.
    fn entered(mut part: Compared, entry: Entry, changed: bool) -> Compared {
        part.announced = Some(Box::new(Announced { entry, changed }));
        part
    }

    /// A directory held, as the comparison holds one it listed: any will
    /// do, as the decider only hands it on.
    fn held() -> Option<Arc<OwnedFd>> {
        Some(Arc::new(OwnedFd::from(std::fs::File::open("/").unwrap())))
    }

    /// A part of a directory whose parts the comparison does not hold, as
    /// in a copy, is taken at once: its files are asked for as it comes,
    /// not once the directory's last part has.
    #[test]
    fn a_part_is_taken_as_it_comes() {
        let mut decider = run_decider();
        let first = compared(
            b"",
            vec![entry(1, b"a", Kind::File, 3), entry(2, b"b", Kind::File, 4)],
            vec![Verdict::Content, Verdict::Content],
            false,
        );
        let said = on(&mut decider, Event::Compared(first));
        assert!(said.iter().any(|said| said == "Files([1, 2])"), "{said:?}");
        let last = compared(
            b"",
            vec![entry(3, b"c", Kind::File, 5)],
            vec![Verdict::Content],
            true,
        );
        let said = on(&mut decider, Event::Compared(last));
        assert!(said.iter().any(|said| said == "Files([3])"), "{said:?}");
    }

    /// Once the parts given out have as many entries as it may hold, the
    /// decider takes no more, until they are made.
    #[test]
    fn no_part_is_taken_while_those_given_out_hold_enough() {
        let mut decider = run_decider();
        assert!(decider.takes_parts());
        let entries: Vec<Entry> = (1..=ENTRIES_AT_ONCE as FileId)
            .map(|id| directory(id, format!("d{id:06}").as_bytes()))
            .collect();
        let verdicts = vec![Verdict::Content; entries.len()];
        let said = on(
            &mut decider,
            Event::Compared(compared(b"", entries, verdicts, true)),
        );
        assert!(
            said.iter().any(|said| said == "make 0 "),
            "{:?}",
            &said[..3]
        );
        assert!(!decider.takes_parts());
        on(&mut decider, made(0));
        assert!(decider.takes_parts());
    }

    /// Files the Source could not open are no longer among those asked for
    /// that have not come, which hold the next part back: once they all are
    /// said so, it is taken, however many there are. Their directory is
    /// finished without them, and nothing is held of them at the end.
    #[test]
    fn files_the_source_could_not_open_do_not_hold_the_next_part_back() {
        let mut decider = run_decider();
        decider.on(Event::Root {
            entry: directory(0, b""),
            verdict: Verdict::Content,
            warned: Vec::new(),
            occupied: None,
        });
        let many = ASKED_AT_ONCE as FileId;
        let entries: Vec<Entry> = (1..=many)
            .map(|id| entry(id, format!("f{id:06}").as_bytes(), Kind::File, 1))
            .collect();
        let verdicts = vec![Verdict::Content; entries.len()];
        decider.on(Event::Compared(compared(b"", entries, verdicts, false)));
        decider.on(made(0));
        assert!(!decider.takes_parts());
        for id in 1..=many {
            assert!(on(&mut decider, Event::Unread(id)).is_empty());
        }
        assert!(decider.takes_parts(), "{:?}", decider.held());
        let last = compared(
            b"",
            vec![entry(many + 1, b"z", Kind::File, 1)],
            vec![Verdict::Content],
            true,
        );
        decider.on(Event::Compared(last));
        decider.on(made(1));
        decider.on(Event::Ended);
        assert_eq!(
            on(&mut decider, Event::Unread(many + 1)),
            ["finish "],
            "its directory waits for no other"
        );
        // None is failed again, as never sent.
        assert!(on(&mut decider, Event::DataEnd(0)).is_empty());
        decider.on(finished(b"", 0));
        assert!(decider.is_finished());
        assert!(decider.held().is_empty());
    }

    /// Bytes, or the hash, of a file the Source said it could not open are
    /// refused at once, as what comes twice is, before the needs end too:
    /// not kept as of a file still to be asked for, for what comes after to
    /// wait behind.
    #[test]
    fn what_comes_of_a_file_said_not_opened_is_refused() {
        let hash = || {
            Event::Hash(FileHash {
                file: 1,
                hash: [0; 32],
            })
        };
        for (event, why) in [
            (
                Event::Parts(vec![whole(1, 3)]),
                "stop: the Source sent ID 1 twice",
            ),
            (
                Event::Parts(vec![segment(1, 0, block::SEGMENT + 1, 1)]),
                "stop: the Source sent ID 1 twice",
            ),
            (hash(), "stop: the Source sent the hash of unneeded ID 1"),
        ] {
            let mut decider = run_decider();
            let part = compared(
                b"",
                vec![entry(1, b"f", Kind::File, 3)],
                vec![Verdict::Content],
                false,
            );
            decider.on(Event::Compared(part));
            decider.on(Event::Unread(1));
            assert_eq!(on(&mut decider, event), [why]);
        }
    }

    /// A directory finished, as the finishers say.
    fn finished(path: &[u8], id: FileId) -> Event {
        Event::Finished {
            path: path.to_vec(),
            entry: directory(id, b"x"),
            result: Ok(()),
            warned: Vec::new(),
        }
    }

    /// A part made, with nothing met.
    fn made(job: u64) -> Event {
        Event::Made(Made {
            job,
            unopened: None,
            errors: Vec::new(),
            warned: Vec::new(),
        })
    }

    /// The mtime a test's entries have.
    fn mtime() -> Timestamp {
        entry(0, b"x", Kind::File, 0).mtime
    }

    /// What a record holds of a whole file of `size` bytes, as the Source
    /// read it.
    fn whole(id: FileId, size: usize) -> block::Part {
        block::Part {
            file: id,
            offset: 0,
            size: size as u64,
            mtime: mtime(),
            bytes: Ok(Shared::of(vec![7; size])),
            chaining_value: None,
        }
    }

    /// The segment at `offset` of a file of `size` bytes, its bytes and its
    /// chaining value all `value`.
    fn segment(id: FileId, offset: u64, size: u64, value: u8) -> block::Part {
        let len = block::SEGMENT.min(size - offset) as usize;
        block::Part {
            file: id,
            offset,
            size,
            mtime: mtime(),
            bytes: Ok(Shared::of(vec![value; len])),
            chaining_value: Some([value; 32]),
        }
    }

    /// A file written, `shown`, of `size` bytes, ready to be given its name,
    /// as a writer says.
    fn written(id: FileId, shown: &[u8], size: u64) -> Event {
        let ready = Ready {
            directory: held().unwrap(),
            at: Arc::from(&b""[..]),
            name: Vec::new(),
            unplaced: Unplaced::Unnamed(File::open("/dev/null").unwrap()),
            exists: false,
        };
        Event::Written {
            id,
            shown: ShownPath::new(shown.to_vec()),
            size,
            written: Ok(ready),
            warned: Vec::new(),
        }
    }

    /// A file a writer could not write, `shown`, and why.
    fn not_written(id: FileId, shown: &[u8], error: anyhow::Error) -> Event {
        Event::Written {
            id,
            shown: ShownPath::new(shown.to_vec()),
            size: 0,
            written: Err(error),
            warned: Vec::new(),
        }
    }

    /// Every file of the batches handed to the renamers, renamed, as they
    /// say.
    fn renamed(commands: Vec<Command>) -> Event {
        Event::Renamed(
            commands
                .into_iter()
                .filter_map(|command| match command {
                    Command::Rename(batch) => Some(batch),
                    _ => None,
                })
                .flatten()
                .map(|done| (named(done), Ok(())))
                .collect(),
        )
    }

    /// What the renamers say of a file of a batch they had.
    fn named(done: Batched) -> Named {
        Named {
            id: done.id,
            shown: done.shown,
            size: done.size,
        }
    }

    /// A run of the root and one part of files in it, of `sizes`, named
    /// `f1`, `f2` and so on, all needed, the comparisons over: what is left
    /// is to write them.
    fn files_needed(decider: &mut Decider, sizes: &[u64]) {
        let root = Event::Root {
            entry: directory(0, b""),
            verdict: Verdict::Content,
            warned: Vec::new(),
            occupied: None,
        };
        decider.on(root);
        let entries = sizes
            .iter()
            .zip(1..)
            .map(|(&size, id)| entry(id, format!("f{id}").as_bytes(), Kind::File, size))
            .collect();
        let part = compared(b"", entries, vec![Verdict::Content; sizes.len()], true);
        decider.on(Event::Compared(part));
        decider.on(made(0));
        let ended = said(&decider.on(Event::Ended));
        assert_eq!(ended, ["End"]);
    }

    /// What each command says, short, to be compared.
    fn said(commands: &[Command]) -> Vec<String> {
        let shown = |path: &[u8]| String::from_utf8_lossy(path).into_owned();
        commands
            .iter()
            .map(|command| match command {
                Command::Make(job, part) => format!("make {job} {}", shown(&part.path)),
                Command::Delete(extra) => format!("delete in {}", shown(&extra.path)),
                Command::ListExtras { path, extras, kept } => format!(
                    "list {} extras of {:?}, keeping {:?}",
                    extras.len(),
                    shown(path),
                    kept.iter().map(|name| shown(name)).collect::<Vec<_>>()
                ),
                Command::Finish(path, _) => format!("finish {}", shown(path)),
                Command::Write(job) => match job {
                    Job::Whole {
                        id, shown: name, ..
                    } => format!("write {id} {}", shown(name.as_bytes())),
                    Job::Make { id, .. } => format!("make file {id}"),
                    Job::Segment { id, offset, .. } => format!("write {id} at {offset}"),
                    Job::Finish { id, .. } => format!("finish file {id}"),
                    Job::Discard(_) => "discard".to_owned(),
                },
                Command::Rename(batch) => {
                    let ids: Vec<String> = batch.iter().map(|done| done.id.to_string()).collect();
                    format!("rename {}", ids.join(" "))
                }
                Command::Wake => "wake".to_owned(),
                Command::Needs(needs) => format!("{needs:?}"),
                Command::Count(count, amount) => format!("count {count:?} {amount}"),
                Command::Listed(listed) => {
                    let listed: Vec<String> = listed
                        .iter()
                        .map(|listed| {
                            let sign = if listed.deleting { "-" } else { "+" };
                            format!("{sign}{}", shown(&listed.path))
                        })
                        .collect();
                    format!("listed {}", listed.join(" "))
                }
                Command::ListReplaced {
                    path,
                    deleted,
                    listed,
                } => {
                    let of = listed.iter().map(|(before, _)| before).sum::<usize>();
                    assert_eq!(of, deleted.len(), "each is of an entry");
                    let listed = listed.iter().map(|(before, entry)| {
                        let entry = entry
                            .as_ref()
                            .map(|entry| format!(" +{}", shown(&entry.path)));
                        let before = (*before > 0).then(|| format!(" -{before}"));
                        before.unwrap_or_default() + &entry.unwrap_or_default()
                    });
                    format!("listed of {:?}{}", shown(path), listed.collect::<String>())
                }
                Command::Say(line) => format!("say {line}"),
                Command::Fail { said, result } => match said {
                    Some(said) => format!("fail {result:?}, said {said}"),
                    None => format!("fail {result:?}"),
                },
                Command::Warn(warned) => format!("warn {}", warned.len()),
                Command::Stop(error) => format!("stop: {error:#}"),
            })
            .collect()
    }

    /// The decider takes `event`, and says what each command it gives says.
    fn on(decider: &mut Decider, event: Event) -> Vec<String> {
        said(&decider.on(event))
    }

    /// A run, from the root to the end: each part is made as it comes, but
    /// one whose directory another is making, which waits for it; the files
    /// of each are asked for as it comes, or, where its directory is still
    /// to be made, once it is; the Source is told how far it may let go, but
    /// never past a part not asked for; the needs end once nothing more is
    /// made; the files go to the writers as they come, and to the renamers in
    /// batches, as they are written; directories are finished as they are
    /// done, each once those under it are; and the decider is done once the
    /// data has ended, every file is renamed, and the last directory is
    /// finished.
    #[test]
    fn a_run_goes_from_the_root_to_the_end() {
        let mut decider = run_decider();
        let root = Event::Root {
            entry: directory(0, b""),
            verdict: Verdict::Content,
            warned: Vec::new(),
            occupied: None,
        };
        assert_eq!(
            on(&mut decider, root),
            [
                "count Entries 1",
                "Files([0])",
                "Compared { first: 0, last: 0 }"
            ]
        );
        let part = compared(
            b"",
            vec![directory(1, b"a"), entry(2, b"f", Kind::File, 5)],
            vec![Verdict::Content, Verdict::Content],
            true,
        );
        assert_eq!(
            on(&mut decider, Event::Compared(part)),
            [
                "count Needed 1",
                "count ToSend 5",
                "Files([1, 2])",
                "make 0 ",
                "Compared { first: 1, last: 2 }",
            ]
        );
        let part = entered(
            compared(
                b"a",
                vec![entry(3, b"g", Kind::File, 7)],
                vec![Verdict::Content],
                true,
            ),
            directory(1, b"a"),
            true,
        );
        // `a` is still being made.
        assert!(on(&mut decider, Event::Compared(part)).is_empty());
        assert_eq!(
            on(&mut decider, made(0)),
            [
                "count Needed 1",
                "count ToSend 7",
                "Files([3])",
                "make 1 a",
                "Compared { first: 3, last: 3 }",
            ]
        );
        // The part of `a` is still being made.
        assert!(on(&mut decider, Event::Ended).is_empty());
        assert_eq!(on(&mut decider, made(1)), ["End"]);
        assert_eq!(
            on(&mut decider, Event::Parts(vec![whole(2, 5), whole(3, 7)])),
            [
                "count Arrived 1",
                "count Received 5",
                "count Arrived 1",
                "count Received 7",
                "write 2 f",
                "write 3 a/g",
            ]
        );
        assert_eq!(on(&mut decider, written(2, b"f", 5)), ["wake"]);
        let commands = decider.on(written(3, b"a/g", 7));
        assert_eq!(said(&commands), ["rename 2 3"]);
        // The root is done too, but waits for `a` to be finished.
        assert_eq!(
            on(&mut decider, renamed(commands)),
            [
                "count Files 1",
                "count Bytes 5",
                "finish a",
                "count Files 1",
                "count Bytes 7",
            ]
        );
        assert!(on(&mut decider, Event::DataEnd(1)).is_empty());
        assert!(!decider.is_finished());
        assert_eq!(on(&mut decider, finished(b"a", 1)), ["finish "]);
        assert!(!decider.is_finished());
        assert!(on(&mut decider, finished(b"", 0)).is_empty());
        assert!(decider.is_finished());
    }

    /// A directory's extras go to the lane before anything is made in it:
    /// its parts wait for them, but the parts of another directory do not;
    /// and the files of both are asked for at once.
    #[test]
    fn a_directorys_parts_wait_for_its_extras_to_be_deleted() {
        let mut decider = run_decider();
        let root = Event::Root {
            entry: directory(0, b""),
            verdict: Verdict::Same,
            warned: Vec::new(),
            occupied: None,
        };
        assert_eq!(
            on(&mut decider, root),
            ["count Entries 1", "Compared { first: 0, last: 0 }"]
        );
        let mut part = compared(
            b"",
            vec![directory(1, b"b"), entry(2, b"n", Kind::File, 3)],
            vec![Verdict::Same, Verdict::Content],
            true,
        );
        part.directory = held();
        part.extras = Some(Ok(Extras::of(vec![(b"old".to_vec(), false)])));
        part.unnamed = true;
        assert_eq!(
            on(&mut decider, Event::Compared(part)),
            [
                "delete in ",
                "count Needed 1",
                "count ToSend 3",
                "Files([2])",
                "Compared { first: 1, last: 2 }"
            ]
        );
        let part = entered(
            compared(
                b"b",
                vec![entry(3, b"m", Kind::File, 3)],
                vec![Verdict::Content],
                true,
            ),
            directory(1, b"b"),
            false,
        );
        assert_eq!(
            on(&mut decider, Event::Compared(part)),
            [
                "count Needed 1",
                "count ToSend 3",
                "Files([3])",
                "make 1 b",
                "Compared { first: 3, last: 3 }"
            ]
        );
        assert_eq!(on(&mut decider, old_deleted()), ["make 0 "]);
    }

    /// What the lane met is for the decider to say: an extra on another
    /// filesystem is warned of, one that could not be deleted fails alone,
    /// and one to protect, or a full drive, stops the transfer.
    #[test]
    fn what_the_lane_met_is_said_by_the_decider() {
        let elsewhere = io::Error::other(fsys::Elsewhere { path: Vec::new() });
        let failures = vec![
            ((b"mount".to_vec(), true), elsewhere),
            ((b"locked".to_vec(), false), io::Error::from(Errno::ACCESS)),
        ];
        let mut commands = Vec::new();
        tell_deleted(&Shown::default(), b"d", failures, &mut commands).unwrap();
        assert_eq!(
            said(&commands),
            [
                "say warning: not deleting d/mount/: it is on another filesystem",
                "fail NotDeleted { path: [100, 47, 108, 111, 99, 107, 101, 100], message: \
                 \"Permission denied (os error 13)\" }, said cannot delete d/locked: \
                 Permission denied (os error 13)",
            ]
        );
        let gone = (b"gone".to_vec(), false);
        let protected = vec![(gone.clone(), io::Error::other(fsys::Protected))];
        let error = tell_deleted(&Shown::default(), b"d", protected, &mut Vec::new()).unwrap_err();
        assert!(
            error.to_string().starts_with("will not delete d/gone: "),
            "{error:#}"
        );
        let full = vec![(gone, io::Error::from(Errno::NOSPC))];
        let error = tell_deleted(&Shown::default(), b"d", full, &mut Vec::new()).unwrap_err();
        assert!(
            error.to_string().starts_with("cannot delete d/gone: "),
            "{error:#}"
        );
    }

    /// A dry run lists, in the manifest's order, a directory's extras before
    /// its entries, but those a run would keep, which it warns of; an entry
    /// that would replace a directory, after saying the directory would go;
    /// and nothing that would stay the same. Its needs end with the
    /// comparisons, and so does it.
    #[test]
    fn a_dry_run_lists_in_the_manifests_order() {
        let mut decider = dry_decider();
        let root = Event::Root {
            entry: directory(0, b""),
            verdict: Verdict::Content,
            warned: Vec::new(),
            occupied: None,
        };
        assert_eq!(
            on(&mut decider, root),
            [
                "listed +.",
                "count Entries 1",
                "Files([0])",
                "Compared { first: 0, last: 0 }"
            ]
        );
        let mut part = compared(
            b"",
            vec![
                entry(1, b"f", Kind::File, 4),
                directory(2, b"d"),
                entry(3, b"s", Kind::File, 4),
            ],
            vec![Verdict::Content, Verdict::Content, Verdict::Same],
            true,
        );
        part.directory = held();
        part.extras = Some(Ok(Extras::of(vec![
            (b"x".to_vec(), false),
            (b"y".to_vec(), true),
        ])));
        part.kept = vec![b"K".to_vec()];
        part.replaced = Some(Ok(Replaced {
            entries: vec![Replacing {
                id: 1,
                deleted: 1,
                protected: false,
            }],
            deleted: Extras::of(vec![(b"f".to_vec(), true)]),
        }));
        assert_eq!(
            on(&mut decider, Event::Compared(part)),
            [
                "list 2 extras of \"\", keeping [\"K\"]",
                "listed of \"\" -1 +f +d/",
                "count Needed 1",
                "count ToSend 4",
                "Files([1, 2])",
                "Compared { first: 1, last: 3 }"
            ]
        );
        assert!(!decider.is_finished());
        assert_eq!(on(&mut decider, Event::Ended), ["End"]);
        assert!(decider.is_finished());
    }

    /// A root that is a file, with content to send, is asked for, and
    /// written, named by its path; nothing is to be finished.
    #[test]
    fn a_root_that_is_a_file_is_written_at_its_path() {
        let mut decider = run_decider();
        let root = Event::Root {
            entry: entry(0, b"", Kind::File, 9),
            verdict: Verdict::Content,
            warned: Vec::new(),
            occupied: None,
        };
        assert_eq!(
            on(&mut decider, root),
            [
                "count Entries 1",
                "count Needed 1",
                "count ToSend 9",
                "Files([0])",
                "Compared { first: 0, last: 0 }"
            ]
        );
        assert_eq!(on(&mut decider, Event::Ended), ["End"]);
        assert_eq!(
            on(&mut decider, Event::Parts(vec![whole(0, 9)])),
            ["count Arrived 1", "count Received 9", "write 0 /dst/root"]
        );
        assert_eq!(on(&mut decider, written(0, ROOT, 9)), ["wake"]);
        let commands = decider.on(Event::Due);
        assert_eq!(said(&commands), ["rename 0"]);
        assert_eq!(
            on(&mut decider, renamed(commands)),
            ["count Files 1", "count Bytes 9"]
        );
        assert!(!decider.is_finished());
        assert!(on(&mut decider, Event::DataEnd(1)).is_empty());
        assert!(decider.is_finished());
    }

    /// The Source's root, found inside the Destination, stops the transfer
    /// before anything of it is applied.
    #[test]
    fn the_sources_root_inside_the_destination_stops_the_transfer() {
        let mut decider = run_decider();
        let mut part = compared(
            b"sub",
            vec![entry(5, b"f", Kind::File, 1)],
            vec![Verdict::Content],
            true,
        );
        part.refused = true;
        assert_eq!(
            on(&mut decider, Event::Compared(part)),
            ["stop: the Source's root is inside the Destination, at sub/"]
        );
    }

    /// A file a writer could not write settles its directory, and fails
    /// alone, as one that never came does, once the data has ended and
    /// the rest are renamed; but a full drive stops the transfer.
    #[test]
    fn a_file_that_fails_settles_its_directory() {
        let mut decider = run_decider();
        files_needed(&mut decider, &[1, 1, 1]);
        decider.on(Event::Parts(vec![whole(1, 1), whole(3, 1)]));
        assert_eq!(
            on(&mut decider, not_written(1, b"f1", anyhow::anyhow!("odd"))),
            ["fail Failed { id: 1, message: \"odd\" }, said cannot copy f1: odd"]
        );
        assert_eq!(on(&mut decider, written(3, b"f3", 1)), ["wake"]);
        let commands = decider.on(Event::Due);
        assert_eq!(said(&commands), ["rename 3"]);
        assert_eq!(
            on(&mut decider, renamed(commands)),
            ["count Files 1", "count Bytes 1"]
        );
        assert_eq!(
            on(&mut decider, Event::DataEnd(1)),
            [
                "fail Failed { id: 2, message: \"the Source never sent it\" }, said cannot \
                 copy f2: the Source never sent it",
                "finish ",
            ]
        );

        let mut decider = run_decider();
        files_needed(&mut decider, &[1]);
        decider.on(Event::Parts(vec![whole(1, 1)]));
        let full = not_written(1, b"f1", io::Error::from(Errno::NOSPC).into());
        let said = on(&mut decider, full);
        assert!(
            matches!(&said[..], [finish, stop] if finish == "finish "
                && stop.starts_with("stop: write f1: ")),
            "{said:?}"
        );
    }

    /// The size of a file sent in two segments.
    const LARGE: u64 = block::SEGMENT + (1 << 20);

    /// A run whose root is a file of `size` bytes, needed, the comparisons
    /// over.
    fn root_file(size: u64) -> Decider {
        let mut decider = run_decider();
        let root = Event::Root {
            entry: entry(0, b"", Kind::File, size),
            verdict: Verdict::Content,
            warned: Vec::new(),
            occupied: None,
        };
        decider.on(root);
        assert_eq!(on(&mut decider, Event::Ended), ["End"]);
        decider
    }

    /// The hash the Source sends of a file in segments whose chaining
    /// values are `values`, each all the one byte.
    fn hash_of(id: FileId, values: &[u8], size: u64) -> Event {
        let values: Vec<[u8; 32]> = values.iter().map(|&value| [value; 32]).collect();
        Event::Hash(FileHash {
            file: id,
            hash: block::root(&values, size),
        })
    }

    /// A file made for its segments, as a writer says.
    fn file_made(id: FileId) -> Event {
        Event::FileMade {
            id,
            made: Ok(Partial::opened(File::open("/dev/null").unwrap())),
        }
    }

    /// A segment written, as a writer says.
    fn segment_written(id: FileId) -> Event {
        Event::SegmentWritten {
            id,
            written: Ok(()),
        }
    }

    /// A large file is made once its first segment comes; its segments are
    /// written one after another, in the order they came, each once the one
    /// before is; and once all are, and the hash merged from theirs is the
    /// Source's, it is given its attributes, then its name. Its bytes come
    /// so far are shown.
    #[test]
    fn a_large_file_is_written_a_segment_at_a_time_in_order() {
        let mut decider = root_file(LARGE);
        let segments = vec![
            segment(0, 0, LARGE, 1),
            segment(0, block::SEGMENT, LARGE, 2),
        ];
        assert_eq!(
            on(&mut decider, Event::Parts(segments)),
            [
                "count Received 2097152",
                "count Received 1048576",
                "count Arrived 1",
                "make file 0",
            ]
        );
        let shown: Vec<(FileId, String, u64, u64)> = decider
            .transferring()
            .into_iter()
            .map(|file| (file.id, file.path, file.size, file.done))
            .collect();
        assert_eq!(shown, [(0, "/dst/root".to_owned(), LARGE, LARGE)]);
        assert_eq!(on(&mut decider, file_made(0)), ["write 0 at 0"]);
        assert_eq!(on(&mut decider, segment_written(0)), ["write 0 at 2097152"]);
        // Its hash has not come.
        assert!(on(&mut decider, segment_written(0)).is_empty());
        assert_eq!(
            on(&mut decider, hash_of(0, &[1, 2], LARGE)),
            ["finish file 0"]
        );
        assert_eq!(on(&mut decider, written(0, ROOT, LARGE)), ["wake"]);
        let commands = decider.on(Event::Due);
        assert_eq!(said(&commands), ["rename 0"]);
        assert_eq!(
            on(&mut decider, renamed(commands)),
            ["count Files 1", "count Bytes 3145728"]
        );
        assert!(decider.transferring().is_empty());
        assert!(on(&mut decider, Event::DataEnd(1)).is_empty());
        assert!(decider.is_finished());
    }

    /// A large file written is let go of: nothing is kept of it, however
    /// many a run has, but that its ID came, so that a segment of it sent
    /// again is still refused.
    #[test]
    fn a_large_file_written_is_let_go_of() {
        let mut decider = root_file(LARGE);
        decider.on(Event::Parts(vec![
            segment(0, 0, LARGE, 1),
            segment(0, block::SEGMENT, LARGE, 2),
        ]));
        decider.on(file_made(0));
        decider.on(segment_written(0));
        decider.on(segment_written(0));
        decider.on(hash_of(0, &[1, 2], LARGE));
        decider.on(written(0, ROOT, LARGE));
        assert!(decider.files.segmented.is_empty());
        assert_eq!(
            on(&mut decider, Event::Parts(vec![segment(0, 0, LARGE, 1)])),
            ["stop: the Source sent ID 0 twice"]
        );
    }

    /// A large file whose hash, merged from its segments', is not the
    /// Source's is let go of, and fails alone.
    #[test]
    fn a_large_file_not_as_read_is_let_go_of_and_fails() {
        let mut decider = root_file(LARGE);
        let segments = vec![
            segment(0, 0, LARGE, 1),
            segment(0, block::SEGMENT, LARGE, 2),
        ];
        decider.on(Event::Parts(segments));
        decider.on(file_made(0));
        decider.on(segment_written(0));
        decider.on(segment_written(0));
        assert_eq!(
            on(&mut decider, hash_of(0, &[1, 3], LARGE)),
            [
                "discard",
                "fail Failed { id: 0, message: \"the content's hash does not match the \
                 Source's\" }, said cannot copy /dst/root: the content's hash does not \
                 match the Source's",
            ]
        );
        assert!(on(&mut decider, Event::DataEnd(1)).is_empty());
        assert!(decider.is_finished());
    }

    /// What the Source sends wrong stops the transfer: a file twice, one
    /// never asked for, once the needs end, segments of one file of
    /// different sizes, a hash twice, and a file whole after the hash of
    /// its segments, as that hash after it whole.
    #[test]
    fn what_the_source_sends_wrong_stops_the_transfer() {
        let mut decider = root_file(9);
        assert_eq!(
            on(&mut decider, Event::Parts(vec![whole(0, 9), whole(0, 9)])),
            [
                "count Arrived 1",
                "count Received 9",
                "stop: the Source sent ID 0 twice",
            ]
        );

        let mut decider = run_decider();
        let root = Event::Root {
            entry: directory(0, b""),
            verdict: Verdict::Content,
            warned: Vec::new(),
            occupied: None,
        };
        decider.on(root);
        assert!(on(&mut decider, Event::Parts(vec![whole(5, 1)])).is_empty());
        let said = on(&mut decider, Event::Ended);
        assert_eq!(
            said.last().map(String::as_str),
            Some("stop: the Source sent unneeded ID 5")
        );

        let mut decider = root_file(LARGE);
        let segments = vec![
            segment(0, 0, LARGE, 1),
            segment(0, block::SEGMENT, LARGE + 1, 2),
        ];
        let said = on(&mut decider, Event::Parts(segments));
        assert_eq!(
            said.last().map(String::as_str),
            Some("stop: the Source sent segments of ID 0 of different sizes")
        );

        let mut decider = root_file(LARGE);
        decider.on(hash_of(0, &[1, 2], LARGE));
        let said = on(&mut decider, hash_of(0, &[1, 2], LARGE));
        assert_eq!(said, ["stop: the Source sent the hash of ID 0 twice"]);

        let hash = || {
            Event::Hash(FileHash {
                file: 0,
                hash: [1; 32],
            })
        };
        let mut decider = root_file(9);
        decider.on(hash());
        assert_eq!(
            on(&mut decider, Event::Parts(vec![whole(0, 9)])),
            ["stop: the Source sent ID 0 whole after the hash of its segments"]
        );
        let mut decider = root_file(9);
        decider.on(Event::Parts(vec![whole(0, 9)]));
        assert_eq!(
            on(&mut decider, hash()).last().map(String::as_str),
            Some("stop: the Source sent the hash of unneeded ID 0")
        );
    }

    /// A root that is a file, which the Source never sent, fails named by
    /// its path, as when it comes, not as `.`.
    #[test]
    fn a_root_file_never_sent_is_named_by_its_path() {
        let mut decider = root_file(9);
        assert_eq!(
            on(&mut decider, Event::DataEnd(0)),
            [
                "fail Failed { id: 0, message: \"the Source never sent it\" }, said cannot \
              copy /dst/root: the Source never sent it"
            ]
        );
        assert!(decider.is_finished());
    }

    /// The hash of a file in segments that came before any of them goes
    /// with the file: of one whose bytes never come, or that the Source
    /// could not open, nothing is held once the data has ended, as the
    /// fuzzer found it was.
    #[test]
    fn a_hash_before_its_segments_goes_with_its_file() {
        let mut decider = root_file(LARGE);
        decider.on(hash_of(0, &[1, 2], LARGE));
        let said = on(&mut decider, Event::DataEnd(0));
        assert!(
            matches!(&said[..], [fail] if fail.starts_with(
                "fail Failed { id: 0, message: \"the Source never sent it\" }"
            )),
            "{said:?}"
        );
        assert!(decider.is_finished());

        let mut decider = root_file(LARGE);
        decider.on(hash_of(0, &[1, 2], LARGE));
        decider.on(Event::Unread(0));
        assert!(on(&mut decider, Event::DataEnd(0)).is_empty());
        assert!(decider.is_finished());
    }

    /// What comes of a file before it is asked for, as from a Source that
    /// sends ahead, waits for it to be, and what comes after waits with it:
    /// so what came is taken in the order it came, and of a file never asked
    /// for, the first wrong thing is said.
    #[test]
    fn what_comes_before_its_file_is_asked_for_waits_in_order() {
        let started = || {
            let mut decider = run_decider();
            let root = Event::Root {
                entry: directory(0, b""),
                verdict: Verdict::Content,
                warned: Vec::new(),
                occupied: None,
            };
            decider.on(root);
            decider
        };
        let part = || {
            let entries = vec![entry(1, b"f", Kind::File, 3)];
            Event::Compared(compared(b"", entries, vec![Verdict::Content], true))
        };
        let mut decider = started();
        assert!(on(&mut decider, Event::Parts(vec![whole(1, 3)])).is_empty());
        assert_eq!(
            on(&mut decider, part()),
            [
                "count Arrived 1",
                "count Received 3",
                "count Needed 1",
                "count ToSend 3",
                "Files([1])",
                "make 0 ",
                "write 1 f",
                "Compared { first: 1, last: 1 }"
            ]
        );

        let mut decider = started();
        for part in [whole(99, 1), whole(1, 3), whole(1, 3)] {
            assert!(on(&mut decider, Event::Parts(vec![part])).is_empty());
        }
        let asked = on(&mut decider, part());
        assert!(
            !asked.iter().any(|said| said.starts_with("write")),
            "{asked:?}"
        );
        decider.on(made(0));
        let said = on(&mut decider, Event::Ended);
        assert_eq!(
            said.last().map(String::as_str),
            Some("stop: the Source sent unneeded ID 99")
        );
    }

    /// The writers have at most two jobs each: one each, and one more,
    /// ready; another goes as each is done.
    #[test]
    fn the_writers_have_at_most_two_jobs_each() {
        let mut decider = Decider::new(
            true,
            256,
            2,
            1_000,
            ShownPath::new(ROOT.to_vec()),
            Shown::default(),
        );
        files_needed(&mut decider, &[1; 6]);
        let wholes = (1..=6).map(|id| whole(id, 1)).collect();
        let writes = |said: Vec<String>| -> Vec<String> {
            said.into_iter()
                .filter(|said| said.starts_with("write"))
                .collect()
        };
        assert_eq!(
            writes(on(&mut decider, Event::Parts(wholes))),
            ["write 1 f1", "write 2 f2", "write 3 f3", "write 4 f4"]
        );
        assert_eq!(decider.writing(), 4);
        assert_eq!(
            on(&mut decider, written(1, b"f1", 1)),
            ["wake", "write 5 f5"]
        );
        assert_eq!(on(&mut decider, written(2, b"f2", 1)), ["write 6 f6"]);
        assert!(on(&mut decider, written(3, b"f3", 1)).is_empty());
        assert_eq!(decider.writing(), 3);
    }

    /// Batches go to the renamers as they fill, but no more than they have
    /// room for: one waits for room, and no job more goes to the writers
    /// meanwhile, as each file written holds what it is open in.
    #[test]
    fn a_batch_waits_for_room_with_the_renamers_and_the_writers_with_it() {
        // A file to a batch, and one writer.
        let mut decider = Decider::new(
            true,
            1,
            1,
            1_000,
            ShownPath::new(ROOT.to_vec()),
            Shown::default(),
        );
        files_needed(&mut decider, &[1; 5]);
        let wholes = (1..=5).map(|id| whole(id, 1)).collect();
        decider.on(Event::Parts(wholes));
        let first = decider.on(written(1, b"f1", 1));
        assert_eq!(said(&first), ["wake", "rename 1", "write 3 f3"]);
        assert_eq!(
            on(&mut decider, written(2, b"f2", 1)),
            ["wake", "rename 2", "write 4 f4"]
        );
        // No room for its batch, nor a job more.
        assert_eq!(on(&mut decider, written(3, b"f3", 1)), ["wake"]);
        assert_eq!(
            on(&mut decider, renamed(first)),
            ["count Files 1", "count Bytes 1", "rename 3", "write 5 f5"]
        );
    }

    /// The stream ends, and the needed files that never came are known, only
    /// once the data has ended and every file is renamed.
    #[test]
    fn the_stream_ends_once_every_file_is_renamed() {
        let mut decider = run_decider();
        files_needed(&mut decider, &[1]);
        decider.on(Event::Parts(vec![whole(1, 1)]));
        assert_eq!(on(&mut decider, written(1, b"f1", 1)), ["wake"]);
        let commands = decider.on(Event::DataEnd(1));
        assert_eq!(said(&commands), ["rename 1"]);
        assert!(!decider.is_finished());
        assert_eq!(
            on(&mut decider, renamed(commands)),
            ["finish ", "count Files 1", "count Bytes 1"]
        );
        assert!(on(&mut decider, finished(b"", 0)).is_empty());
        assert!(decider.is_finished());
    }

    /// The Source's word that its data ended may come before the last of
    /// its records: it has ended only once as many as it said have come; and
    /// none more coming then is no cut.
    #[test]
    fn the_data_ends_once_as_many_records_as_the_source_said_have_come() {
        let mut decider = run_decider();
        files_needed(&mut decider, &[1, 2]);
        decider.on(Event::Parts(vec![whole(1, 1)]));
        assert_eq!(on(&mut decider, written(1, b"f1", 1)), ["wake"]);
        assert!(on(&mut decider, Event::DataEnd(2)).is_empty());
        decider.on(Event::Parts(vec![whole(2, 1)]));
        let commands = decider.on(written(2, b"f2", 1));
        assert_eq!(said(&commands), ["rename 1 2"]);
        assert!(on(&mut decider, Event::DataCut).is_empty());
        assert_eq!(
            on(&mut decider, renamed(commands)),
            [
                "count Files 1",
                "count Bytes 1",
                "finish ",
                "count Files 1",
                "count Bytes 1"
            ]
        );
    }

    /// Data cut short is said to end where it did: in the middle of a file,
    /// or not, once what came is taken.
    #[test]
    fn data_cut_short_is_said_to_end_where_it_did() {
        let mut decider = root_file(LARGE);
        decider.on(Event::Parts(vec![segment(0, 0, LARGE, 1)]));
        assert_eq!(
            on(&mut decider, Event::DataCut),
            ["stop: the data ended in the middle of /dst/root"]
        );

        let mut decider = run_decider();
        let root = Event::Root {
            entry: directory(0, b""),
            verdict: Verdict::Content,
            warned: Vec::new(),
            occupied: None,
        };
        decider.on(root);
        // Before its part is compared.
        decider.on(Event::Parts(vec![whole(1, 3)]));
        assert!(on(&mut decider, Event::DataCut).is_empty());
        let part = compared(
            b"",
            vec![entry(1, b"f", Kind::File, 3)],
            vec![Verdict::Content],
            true,
        );
        let said = on(&mut decider, Event::Compared(part));
        assert_eq!(
            said.last().map(String::as_str),
            Some("stop: the data ended before its end")
        );
    }

    /// A root that is there, with an extra, and files in it of `sizes`,
    /// named `f1`, `f2` and so on, written there without a name, compared:
    /// their part waits for the extra to be deleted, and they are asked for.
    fn files_beside_an_extra(decider: &mut Decider, sizes: &[u64]) {
        let root = Event::Root {
            entry: directory(0, b""),
            verdict: Verdict::Same,
            warned: Vec::new(),
            occupied: None,
        };
        decider.on(root);
        let entries = sizes
            .iter()
            .zip(1..)
            .map(|(&size, id)| entry(id, format!("f{id}").as_bytes(), Kind::File, size))
            .collect();
        let mut part = compared(b"", entries, vec![Verdict::Content; sizes.len()], true);
        part.directory = held();
        part.extras = Some(Ok(Extras::of(vec![(b"old".to_vec(), false)])));
        part.unnamed = true;
        let said = on(decider, Event::Compared(part));
        assert_eq!(said.first().map(String::as_str), Some("delete in "));
        assert!(
            said.iter().any(|said| said.starts_with("Files")),
            "{said:?}"
        );
    }

    /// The deletion of the root's extra done, as the lane says.
    fn old_deleted() -> Event {
        Event::Deleted(Deleted {
            path: Vec::new(),
            deleted: true,
            failures: Vec::new(),
            kept: Vec::new(),
        })
    }

    /// Files are asked for, and written, while their directory's extras are
    /// deleted, but take their names only once their part is made, after.
    #[test]
    fn files_written_take_their_names_once_their_part_is_made() {
        let mut decider = run_decider();
        files_beside_an_extra(&mut decider, &[3]);
        assert_eq!(
            on(&mut decider, Event::Parts(vec![whole(1, 3)])),
            ["count Arrived 1", "count Received 3", "write 1 f1"]
        );
        // Its part waits for the extra to be deleted.
        assert!(on(&mut decider, written(1, b"f1", 3)).is_empty());
        assert_eq!(on(&mut decider, old_deleted()), ["make 0 "]);
        assert_eq!(on(&mut decider, made(0)), ["wake"]);
        assert_eq!(said(&decider.on(Event::Due)), ["rename 1"]);
    }

    /// Where files would be written under a temporary name, as on NFS, those
    /// of a directory whose extras are deleted are asked for once its part
    /// is made, after the extras, not beside them, at its lock.
    #[test]
    fn files_named_as_they_are_written_are_asked_for_after_the_extras() {
        let mut decider = run_decider();
        let root = Event::Root {
            entry: directory(0, b""),
            verdict: Verdict::Same,
            warned: Vec::new(),
            occupied: None,
        };
        decider.on(root);
        let mut part = compared(
            b"",
            vec![entry(1, b"f", Kind::File, 3)],
            vec![Verdict::Content],
            true,
        );
        part.extras = Some(Ok(Extras::of(vec![(b"old".to_vec(), false)])));
        assert_eq!(on(&mut decider, Event::Compared(part)), ["delete in "]);
        assert_eq!(on(&mut decider, old_deleted()), ["make 0 "]);
        assert_eq!(
            on(&mut decider, made(0)),
            [
                "count Needed 1",
                "count ToSend 3",
                "Files([1])",
                "Compared { first: 1, last: 1 }"
            ]
        );
    }

    /// No job more goes to the writers while as many files written as may
    /// wait for their parts to be made do; once the parts are, they take
    /// their names, and the writers go on.
    #[test]
    fn the_writers_wait_while_as_many_files_as_may_wait_for_their_parts() {
        // One writer, two files to a batch, one written to wait.
        let mut decider = Decider::new(
            true,
            2,
            1,
            1,
            ShownPath::new(ROOT.to_vec()),
            Shown::default(),
        );
        files_beside_an_extra(&mut decider, &[1; 4]);
        let wholes = (1..=4).map(|id| whole(id, 1)).collect();
        let writes = |said: Vec<String>| -> Vec<String> {
            said.into_iter()
                .filter(|said| said.starts_with("write"))
                .collect()
        };
        assert_eq!(
            writes(on(&mut decider, Event::Parts(wholes))),
            ["write 1 f1", "write 2 f2"]
        );
        assert!(on(&mut decider, written(1, b"f1", 1)).is_empty());
        assert!(on(&mut decider, written(2, b"f2", 1)).is_empty());
        assert_eq!(on(&mut decider, old_deleted()), ["make 0 "]);
        assert_eq!(
            on(&mut decider, made(0)),
            ["wake", "rename 1 2", "write 3 f3", "write 4 f4"]
        );
    }

    /// The files of a part whose directory the comparison did not find, and
    /// that is not to be made either, as where its entry could not be
    /// compared, are asked for only once the part is made, if its directory
    /// could be opened then.
    #[test]
    fn files_of_a_directory_not_found_are_asked_for_once_their_part_is_made() {
        let mut decider = run_decider();
        let root = Event::Root {
            entry: directory(0, b""),
            verdict: Verdict::Same,
            warned: Vec::new(),
            occupied: None,
        };
        decider.on(root);
        let mut part = compared(
            b"",
            vec![entry(1, b"f", Kind::File, 3)],
            vec![Verdict::Content],
            true,
        );
        part.directory = None;
        assert_eq!(on(&mut decider, Event::Compared(part)), ["make 0 "]);
        assert_eq!(
            on(&mut decider, made(0)),
            [
                "count Needed 1",
                "count ToSend 3",
                "Files([1])",
                "Compared { first: 1, last: 1 }"
            ]
        );
    }

    /// A part whose directory could not be made has its files failed with
    /// it, never asked for; a part whose directory could not be opened, its
    /// files asked for already, has them fail as they are written, not
    /// twice.
    #[test]
    fn files_are_failed_once_where_their_directory_is_not_there() {
        let unopened = |job| {
            Event::Made(Made {
                job,
                unopened: Some(io::Error::from(Errno::ACCESS)),
                errors: Vec::new(),
                warned: Vec::new(),
            })
        };
        let mut decider = run_decider();
        let root = Event::Root {
            entry: directory(0, b""),
            verdict: Verdict::Content,
            warned: Vec::new(),
            occupied: None,
        };
        decider.on(root);
        let part = compared(b"", vec![directory(1, b"d")], vec![Verdict::Content], true);
        decider.on(Event::Compared(part));
        let part = entered(
            compared(
                b"d",
                vec![entry(2, b"g", Kind::File, 1)],
                vec![Verdict::Content],
                true,
            ),
            directory(1, b"d"),
            true,
        );
        assert!(on(&mut decider, Event::Compared(part)).is_empty());
        let unmade = Event::Made(Made {
            job: 0,
            unopened: None,
            errors: vec![Unmade {
                id: 1,
                path: b"d".to_vec(),
                directory: true,
                error: io::Error::from(Errno::ACCESS).into(),
            }],
            warned: Vec::new(),
        });
        let said = on(&mut decider, unmade);
        assert!(
            !said.iter().any(|said| said.starts_with("Files([2")),
            "{said:?}"
        );
        assert_eq!(said.last().map(String::as_str), Some("make 1 d"));
        let said = on(&mut decider, unopened(1));
        let failed: Vec<&String> = said
            .iter()
            .filter(|said| said.starts_with("fail"))
            .collect();
        assert!(
            matches!(&failed[..], [fail] if fail.starts_with("fail Failed { id: 2,")),
            "{said:?}"
        );

        let mut decider = run_decider();
        files_beside_an_extra(&mut decider, &[1]);
        decider.on(old_deleted());
        let said = on(&mut decider, unopened(0));
        assert!(
            !said.iter().any(|said| said.starts_with("fail")),
            "{said:?}"
        );
    }

    /// How many small files a second the decider takes, alone, on events
    /// made up: a tree of 2,000 directories of 100 files of 4 KiB, each
    /// part compared and made, its files in one event, each written, and
    /// renamed in batches, and each directory finished. Only the decider's
    /// time is counted. A measurement, not a check: `cargo test --release
    /// --lib decider_rate -- --ignored --nocapture`.
    #[test]
    #[ignore = "a measurement"]
    fn decider_rate() {
        use std::time::{Duration, Instant};
        const DIRECTORIES: u64 = 2_000;
        let mut decider = Decider::new(
            true,
            256,
            16,
            65_536,
            ShownPath::new(ROOT.to_vec()),
            Shown::default(),
        );
        let mut took = Duration::ZERO;
        fn timed(decider: &mut Decider, took: &mut Duration, event: Event) -> Vec<Command> {
            let started = Instant::now();
            let commands = decider.on(event);
            *took += started.elapsed();
            commands
        }
        // What the executors would say of what they were handed: made,
        // written, renamed, finished.
        fn answer(decider: &mut Decider, took: &mut Duration, commands: Vec<Command>) {
            let mut pending = commands;
            while !pending.is_empty() {
                let mut next = Vec::new();
                for command in pending {
                    let event = match command {
                        Command::Write(Job::Whole {
                            id, shown, bytes, ..
                        }) => {
                            let ready = Ready {
                                directory: held().unwrap(),
                                at: Arc::from(&b""[..]),
                                name: Vec::new(),
                                unplaced: Unplaced::Unnamed(File::open("/dev/null").unwrap()),
                                exists: false,
                            };
                            Event::Written {
                                id,
                                shown,
                                size: bytes.len() as u64,
                                written: Ok(ready),
                                warned: Vec::new(),
                            }
                        }
                        Command::Rename(batch) => Event::Renamed(
                            batch
                                .into_iter()
                                .map(|done| (named(done), Ok(())))
                                .collect(),
                        ),
                        Command::Finish(path, entry) => Event::Finished {
                            path,
                            entry,
                            result: Ok(()),
                            warned: Vec::new(),
                        },
                        Command::Make(job, _) => made(job),
                        _ => continue,
                    };
                    next.extend(timed(decider, took, event));
                }
                pending = next;
            }
        }
        let root = Event::Root {
            entry: directory(0, b""),
            verdict: Verdict::Content,
            warned: Vec::new(),
            occupied: None,
        };
        let commands = timed(&mut decider, &mut took, root);
        answer(&mut decider, &mut took, commands);
        let directories: Vec<Entry> = (0..DIRECTORIES)
            .map(|index| directory(1 + index, format!("d{index:04}").as_bytes()))
            .collect();
        let part = compared(
            b"",
            directories,
            vec![Verdict::Content; DIRECTORIES as usize],
            true,
        );
        let commands = timed(&mut decider, &mut took, Event::Compared(part));
        answer(&mut decider, &mut took, commands);
        let mut next = 1 + DIRECTORIES;
        for index in 0..DIRECTORIES {
            let entries: Vec<Entry> = (0..100)
                .map(|file| {
                    entry(
                        next + file,
                        format!("f{file:03}").as_bytes(),
                        Kind::File,
                        4096,
                    )
                })
                .collect();
            let path = format!("d{index:04}").into_bytes();
            let part = entered(
                compared(&path, entries, vec![Verdict::Content; 100], true),
                directory(1 + index, &path),
                true,
            );
            let commands = timed(&mut decider, &mut took, Event::Compared(part));
            answer(&mut decider, &mut took, commands);
            let block = (next..next + 100).map(|id| whole(id, 4096)).collect();
            let commands = timed(&mut decider, &mut took, Event::Parts(block));
            answer(&mut decider, &mut took, commands);
            next += 100;
        }
        let commands = timed(&mut decider, &mut took, Event::Ended);
        answer(&mut decider, &mut took, commands);
        let commands = timed(&mut decider, &mut took, Event::DataEnd(DIRECTORIES));
        answer(&mut decider, &mut took, commands);
        let commands = timed(&mut decider, &mut took, Event::Due);
        answer(&mut decider, &mut took, commands);
        assert!(decider.is_finished());
        let files = DIRECTORIES * 100;
        println!(
            "{files} files in {took:.2?} of the decider's time: {:.0} files a second",
            files as f64 / took.as_secs_f64()
        );
    }

    /// A decider with the root to finish, and `d` in it, done, handed to the
    /// finishers.
    fn finishing_d() -> Decider {
        let mut decider = run_decider();
        let root = Event::Root {
            entry: directory(0, b""),
            verdict: Verdict::Content,
            warned: Vec::new(),
            occupied: None,
        };
        decider.on(root);
        let part = compared(b"", vec![directory(1, b"d")], vec![Verdict::Content], true);
        decider.on(Event::Compared(part));
        decider.on(Event::Compared(entered(
            compared(b"d", Vec::new(), Vec::new(), true),
            directory(1, b"d"),
            true,
        )));
        // Its entries all came: done once it is made.
        assert_eq!(on(&mut decider, made(0)), ["finish d"]);
        assert_eq!(on(&mut decider, Event::Ended), ["End"]);
        assert!(on(&mut decider, Event::DataEnd(0)).is_empty());
        decider
    }

    /// A directory that could not be finished fails alone, said as its
    /// entry, and the one it is in is finished all the same; but a full
    /// drive stops the transfer. The decider is done only once the last
    /// directory is finished.
    #[test]
    fn a_directory_that_cannot_be_finished_fails_alone() {
        let mut decider = finishing_d();
        let failed = Event::Finished {
            path: b"d".to_vec(),
            entry: directory(1, b"d"),
            result: Err(io::Error::from(Errno::ACCESS).into()),
            warned: vec![(
                super::super::warnings::Warning::Mode,
                ShownPath::new(b"d/".to_vec()),
            )],
        };
        assert_eq!(
            on(&mut decider, failed),
            [
                "warn 1",
                "fail Failed { id: 1, message: \"could not be finished: Permission denied (os \
                 error 13)\" }, said cannot copy d/: could not be finished: Permission denied \
                 (os error 13)",
                "finish ",
            ]
        );
        assert!(!decider.is_finished());
        assert!(on(&mut decider, finished(b"", 0)).is_empty());
        assert!(decider.is_finished());

        let mut decider = finishing_d();
        let full = Event::Finished {
            path: b"d".to_vec(),
            entry: directory(1, b"d"),
            result: Err(io::Error::from(Errno::NOSPC).into()),
            warned: Vec::new(),
        };
        let said = on(&mut decider, full);
        assert!(
            matches!(&said[..], [stop] if stop.starts_with("stop: finish d/: ")),
            "{said:?}"
        );
    }

    /// What a maker could not set is warned of even when what it met stops
    /// the transfer, and before.
    #[test]
    fn what_could_not_be_set_is_warned_of_even_when_the_transfer_stops() {
        let mut decider = run_decider();
        let part = compared(
            b"",
            vec![entry(1, b"l", Kind::Fifo, 0)],
            vec![Verdict::Content],
            true,
        );
        assert_eq!(
            on(&mut decider, Event::Compared(part)),
            ["Files([1])", "make 0 ", "Compared { first: 1, last: 1 }"]
        );
        let made = Event::Made(Made {
            job: 0,
            unopened: None,
            errors: vec![Unmade {
                id: 1,
                path: b"l".to_vec(),
                directory: false,
                error: io::Error::from(Errno::ROFS).into(),
            }],
            warned: vec![(
                super::super::warnings::Warning::Owner,
                ShownPath::new(b"l".to_vec()),
            )],
        });
        let said = on(&mut decider, made);
        assert!(
            matches!(&said[..], [warn, stop] if warn == "warn 1" && stop.starts_with("stop: cannot copy l: ")),
            "{said:?}"
        );
    }

    /// The directories handed to the finishers, in order, of the commands
    /// given, which are let go of.
    fn to_finish(commands: &mut Vec<Command>) -> Vec<Vec<u8>> {
        commands
            .drain(..)
            .filter_map(|command| match command {
                Command::Finish(path, _) => Some(path),
                _ => None,
            })
            .collect()
    }

    /// A file needed in `directory`, of ID `id`.
    fn file(id: FileId, directory: &[u8]) -> Target {
        Target {
            directory: Arc::from(directory),
            entry: entry(id, b"f", Kind::File, 1),
            is_root: false,
            exists: false,
        }
    }

    /// Directories are done once the manifest has nothing more of them, and
    /// all their files are settled, deepest first; one never listed, once
    /// it says so; one to be let go, without being finished. Each is
    /// finished once those under it are. Nothing stays open.
    #[test]
    fn directories_are_finished_as_they_are_done_deepest_first() {
        let mut directories = Directories::default();
        let mut commands = Vec::new();
        let shown = |paths: Vec<Vec<u8>>| -> Vec<String> {
            paths
                .into_iter()
                .map(|path| String::from_utf8(path).unwrap())
                .collect()
        };
        // The root, with a/ and b/ in it, changed; a/ with a file and c/;
        // b/ never listed.
        directories.enter(Vec::new(), directory(0, b""), true);
        directories.announce(b"a");
        directories.announce(b"b");
        directories.end(b"", &mut commands);
        directories.enter(b"a".to_vec(), directory(1, b"a"), true);
        directories.need(&file(9, b"a"));
        directories.announce(b"a/c");
        directories.end(b"a", &mut commands);
        // Ended, nothing under it, nothing to finish: let go.
        directories.enter(b"a/c".to_vec(), directory(3, b"c"), false);
        directories.end(b"a/c", &mut commands);
        // One not announced is nothing.
        directories.end(b"a/d-not-announced", &mut commands);
        assert_eq!(shown(to_finish(&mut commands)), Vec::<String>::new());
        assert!(!directories.open.contains_key(b"a/c".as_slice()));
        // b/ is not listed; a/ waits for its file.
        directories.enter(b"b".to_vec(), directory(2, b"b"), true);
        directories.end(b"b", &mut commands);
        assert_eq!(shown(to_finish(&mut commands)), ["b"]);
        assert!(directories.open.contains_key(b"a".as_slice()));
        assert!(directories.open.contains_key(b"".as_slice()));
        directories.settle(9, &mut commands);
        // The root is done too, but waits for a/ and b/ to be finished.
        assert_eq!(shown(to_finish(&mut commands)), ["a"]);
        directories.finished(b"b", &mut commands);
        assert_eq!(shown(to_finish(&mut commands)), Vec::<String>::new());
        directories.finished(b"a", &mut commands);
        assert_eq!(shown(to_finish(&mut commands)), [""]);
        directories.finished(b"", &mut commands);
        assert!(
            directories.open.is_empty() && directories.all_finished(),
            "{:?}",
            directories.open.keys().collect::<Vec<_>>()
        );
    }

    /// A directory whose needed file the Source could not open is finished
    /// once it says so, not at the end; an ID it does not wait for, or
    /// said again, is nothing.
    #[test]
    fn a_directory_is_finished_once_its_file_the_source_could_not_open_is_settled() {
        let mut directories = Directories::default();
        let mut commands = Vec::new();
        directories.enter(Vec::new(), directory(0, b""), false);
        directories.announce(b"a");
        directories.announce(b"b");
        directories.end(b"", &mut commands);
        directories.enter(b"a".to_vec(), directory(1, b"a"), false);
        directories.mark_to_finish(b"a");
        directories.need(&file(3, b"a"));
        // The manifest has nothing more of a/, which waits for its file.
        directories.end(b"a", &mut commands);
        directories.enter(b"b".to_vec(), directory(2, b"b"), false);
        directories.end(b"b", &mut commands);
        directories.settle(99, &mut commands);
        assert!(to_finish(&mut commands).is_empty());
        directories.settle(3, &mut commands);
        assert_eq!(to_finish(&mut commands), [b"a".to_vec()]);
        directories.settle(3, &mut commands);
        assert!(to_finish(&mut commands).is_empty());
    }

    /// A directory announced is kept only once entered, or while the part
    /// of its parent's that makes it is with the makers: the root waits for
    /// a thousand, keeping none. Changed by that part, it is finished once
    /// done, if it was made, whether entered before it was or after; not
    /// made, or not changed, it is not.
    #[test]
    fn a_directory_announced_is_kept_once_entered_or_while_made() {
        for (entered_first, made_it) in [(false, true), (false, false), (true, true), (true, false)]
        {
            let mut directories = Directories::default();
            let mut commands = Vec::new();
            directories.enter(Vec::new(), directory(0, b""), false);
            let name = |id: FileId| format!("d{id:04}").into_bytes();
            for id in 1..=1_000 {
                directories.announce(&name(id));
            }
            directories.end(b"", &mut commands);
            assert_eq!(directories.open.len(), 1);
            let case = format!("entered first {entered_first}, made {made_it}");
            // The root's part, which is to make d0001.
            directories.job_started(b"");
            directories.job_started(b"d0001");
            if entered_first {
                directories.enter(name(1), directory(1, b"d0001"), true);
            }
            directories.made(b"d0001", made_it);
            directories.job_done(b"d0001", &mut commands);
            directories.job_done(b"", &mut commands);
            let kept = directories.open.contains_key(b"d0001".as_slice());
            assert_eq!(kept, entered_first, "{case}");
            if !entered_first {
                directories.enter(name(1), directory(1, b"d0001"), true);
            }
            directories.end(b"d0001", &mut commands);
            let finished = if made_it { vec![name(1)] } else { Vec::new() };
            assert_eq!(to_finish(&mut commands), finished, "{case}");
            assert!(directories.unmade.is_empty(), "{case}");
            // The rest, not changed, are not finished, nor the root.
            for id in 2..=1_000 {
                directories.enter(name(id), directory(id, &name(id)), false);
                directories.end(&name(id), &mut commands);
            }
            assert!(to_finish(&mut commands).is_empty(), "{case}");
            if made_it {
                directories.finished(b"d0001", &mut commands);
            }
            assert!(directories.open.is_empty(), "{case}");
            assert!(directories.all_finished(), "{case}");
        }
    }

    /// A part's entry is found by its ID at once, however large the part:
    /// one where every entry failed is reported in time.
    #[test]
    fn an_entry_is_found_by_its_id_at_once() {
        let entries: Vec<Entry> = (0..10_000)
            .map(|index| entry(5 + index, b"f", Kind::File, 0))
            .collect();
        assert_eq!(by_id(&entries, 5).map(|entry| entry.id), Some(5));
        assert_eq!(by_id(&entries, 10_004).map(|entry| entry.id), Some(10_004));
        assert!(by_id(&entries, 4).is_none());
        assert!(by_id(&entries, 10_005).is_none());
        assert!(by_id(&[], 5).is_none());
    }

    /// Every order of `count` things, as their indices.
    fn orders(count: usize) -> Vec<Vec<usize>> {
        if count == 0 {
            return vec![Vec::new()];
        }
        let mut all = Vec::new();
        for order in orders(count - 1) {
            for at in 0..=order.len() {
                let mut order = order.clone();
                order.insert(at, count - 1);
                all.push(order);
            }
        }
        all
    }

    /// A directory is done once its parts are made, its files settled, the
    /// manifest has nothing more of it, and every directory in it is done,
    /// in whatever order those come: one in it, never listed, once its own
    /// part is made and the manifest says so, and before it; each is
    /// finished once those under it are; the root last.
    #[test]
    fn a_directory_is_finished_once_all_in_it_is_done_in_any_order() {
        for order in orders(5) {
            let mut directories = Directories::default();
            let mut commands = Vec::new();
            directories.enter(Vec::new(), directory(0, b""), true);
            directories.announce(b"a");
            directories.end(b"", &mut commands);
            directories.enter(b"a".to_vec(), directory(1, b"a"), true);
            // A part of `a` given to the makers, which needs a file in `a`;
            // and `a/b`, changed, whose own part is given to them too.
            directories.job_started(b"a");
            directories.announce(b"a/b");
            directories.enter(b"a/b".to_vec(), directory(2, b"b"), true);
            directories.job_started(b"a/b");
            directories.need(&file(3, b"a"));
            commands.clear();
            let mut happened = [false; 5];
            for &event in &order {
                match event {
                    0 => directories.job_done(b"a", &mut commands),
                    1 => directories.settle(3, &mut commands),
                    2 => directories.job_done(b"a/b", &mut commands),
                    3 => directories.end(b"a/b", &mut commands),
                    _ => directories.end(b"a", &mut commands),
                }
                happened[event] = true;
                let mut expected = Vec::new();
                if (event == 2 || event == 3) && happened[2] && happened[3] {
                    expected.push(b"a/b".to_vec());
                }
                assert_eq!(to_finish(&mut commands), expected, "{order:?}, at {event}");
            }
            // Done, `a` waits for `a/b` to be finished.
            directories.finished(b"a/b", &mut commands);
            assert_eq!(to_finish(&mut commands), [b"a".to_vec()], "{order:?}");
            directories.finished(b"a", &mut commands);
            assert_eq!(to_finish(&mut commands), [b"".to_vec()], "{order:?}");
        }
    }

    /// What is still open once everything is written, as a directory whose
    /// file never came, is finished all the same, deepest first, each once
    /// those under it are.
    #[test]
    fn what_is_still_open_at_the_end_is_finished_deepest_first() {
        let mut directories = Directories::default();
        let mut commands = Vec::new();
        directories.enter(Vec::new(), directory(0, b""), true);
        for (path, id) in [(&b"a"[..], 1), (b"a/b", 2), (b"a/b/c", 3)] {
            directories.announce(path);
            directories.enter(path.to_vec(), directory(id, b"x"), true);
        }
        directories.need(&file(10, b"a/b/c"));
        directories.need(&file(11, b"a"));
        for path in [&b""[..], b"a", b"a/b", b"a/b/c"] {
            directories.end(path, &mut commands);
        }
        directories.settle(10, &mut commands);
        // `a/b` is done too, but waits for `a/b/c` to be finished.
        assert_eq!(to_finish(&mut commands), [b"a/b/c".to_vec()]);
        assert!(directories.is_needed(11));
        directories.finish_the_rest(&mut commands);
        assert!(to_finish(&mut commands).is_empty());
        assert!(directories.open.is_empty());
        for (finished, next) in [(&b"a/b/c"[..], &b"a/b"[..]), (b"a/b", b"a"), (b"a", b"")] {
            directories.finished(finished, &mut commands);
            assert_eq!(to_finish(&mut commands), [next.to_vec()]);
        }
        assert!(!directories.all_finished());
        directories.finished(b"", &mut commands);
        assert!(directories.all_finished());
    }

    /// A part waits for its directory to be made, and its extras deleted,
    /// and goes to the makers once both are, and only once.
    #[test]
    fn a_part_waits_for_its_directory_made_and_its_extras_deleted() {
        let part = Part {
            path: b"d/e".to_vec(),
            directory: None,
            entries: Vec::new(),
            verdicts: Vec::new(),
            present: Vec::new(),
        };
        let mut makers = Makers {
            next: 2,
            parts: HashMap::from([(1, Arc::new(part))]),
            entries: 0,
            making: HashSet::from([b"d".to_vec()]),
            deleting: HashSet::from([b"d".to_vec()]),
            parked: HashMap::from([(b"d".to_vec(), vec![1])]),
            asked: HashSet::new(),
        };
        let mut commands = Vec::new();
        makers.making.remove(&b"d"[..]);
        makers.release(b"d", &mut commands);
        assert!(commands.is_empty(), "given out before its extras went");
        makers.deleting.remove(&b"d"[..]);
        makers.release(b"d", &mut commands);
        assert_eq!(said(&commands), ["make 1 d/e"]);
        commands.clear();
        makers.release(b"d", &mut commands);
        assert!(commands.is_empty(), "given out twice");
    }

    /// What a maker met is for the decider to say: a deletion refused, to
    /// protect the Source's root, stops the transfer, but in making a
    /// directory fails it alone; a full drive stops it, said as the first
    /// that stops it; anything else fails its entry alone; and a directory
    /// that could not be opened fails all it was to change.
    #[test]
    fn what_a_maker_met_is_said_by_the_decider() {
        let entries = [
            entry(1, b"d", Kind::Directory, 0),
            entry(2, b"l", Kind::Fifo, 0),
            entry(3, b"same", Kind::Fifo, 0),
        ];
        let verdicts = [Verdict::Content, Verdict::Content, Verdict::Same];
        let protected = || anyhow::Error::from(io::Error::other(fsys::Protected));
        let made = |errors| Made {
            job: 0,
            unopened: None,
            errors,
            warned: Vec::new(),
        };
        let unmade = |id, path: &[u8], directory, error| Unmade {
            id,
            path: path.to_vec(),
            directory,
            error,
        };
        let ids =
            |failed: &[(FileId, String)]| failed.iter().map(|(id, _)| *id).collect::<Vec<_>>();

        let failed = what_failed(
            &Shown::default(),
            &made(vec![unmade(1, b"d", true, protected())]),
            &entries,
            &verdicts,
        )
        .unwrap();
        assert_eq!(ids(&failed), [1]);

        let error = what_failed(
            &Shown::default(),
            &made(vec![unmade(2, b"l", false, protected())]),
            &entries,
            &verdicts,
        )
        .unwrap_err();
        assert!(
            error
                .to_string()
                .starts_with("will not delete l/ to make l: "),
            "{error:#}"
        );

        let full = anyhow::Error::from(io::Error::from(Errno::NOSPC));
        let error = what_failed(
            &Shown::default(),
            &made(vec![
                unmade(1, b"d", true, anyhow::anyhow!("odd")),
                unmade(2, b"l", false, full),
            ]),
            &entries,
            &verdicts,
        )
        .unwrap_err();
        assert!(
            error.to_string().starts_with("cannot copy l: "),
            "{error:#}"
        );

        let failed = what_failed(
            &Shown::default(),
            &made(vec![unmade(2, b"l", false, anyhow::anyhow!("odd"))]),
            &entries,
            &verdicts,
        )
        .unwrap();
        assert_eq!(failed, [(2, "odd".to_string())]);

        let unopened = Made {
            job: 0,
            unopened: Some(io::Error::from(Errno::ACCESS)),
            errors: Vec::new(),
            warned: Vec::new(),
        };
        let failed = what_failed(&Shown::default(), &unopened, &entries, &verdicts).unwrap();
        assert_eq!(ids(&failed), [1, 2]);
        assert!(
            failed[0].1.starts_with("cannot open its directory: "),
            "{failed:?}"
        );
    }

    /// What a writer met is for the decider to say too: the root with
    /// nowhere to go, something to be protected in the way, and a full drive
    /// stop the transfer; anything else fails the file alone.
    #[test]
    fn what_a_writer_met_is_said_by_the_decider() {
        let missing = MissingParent("the directory d does not exist".to_owned());
        let error = why_failed(&ShownPath::new(b"d/f".to_vec()), missing.into()).unwrap_err();
        assert_eq!(error.to_string(), "the directory d does not exist");
        let protected = anyhow::Error::from(io::Error::other(fsys::Protected));
        let error = why_failed(&ShownPath::new(b"f".to_vec()), protected).unwrap_err();
        assert_eq!(error.to_string(), "will not delete f/ to make f");
        let full = anyhow::Error::from(io::Error::from(Errno::NOSPC));
        let error = why_failed(&ShownPath::new(b"f".to_vec()), full).unwrap_err();
        assert_eq!(error.to_string(), "write f");
        assert_eq!(
            why_failed(&ShownPath::new(b"f".to_vec()), anyhow::anyhow!("odd")).unwrap(),
            "odd"
        );
    }
}
