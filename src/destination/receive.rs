//! Reading what the Source sends, each pipe by a thread of its own: on the
//! manifest's, each record is checked as it arrives, the root applied, and
//! each directory's entries compared in batches by a compare thread and a
//! pool of stat workers, for the decider to apply in the manifest's order,
//! each directory's batches in one once its last has; on the data's, the
//! records of files' bytes go to the checkers, which hand them on in the
//! order they came, and the hashes of files sent in segments, what the
//! Source could not open, and the data's end, go to the decider; on
//! control, the Source's failure stops the Destination.

use std::collections::{HashMap, HashSet};
use std::io::{self, Read};
use std::ops::Range;
use std::os::fd::{AsFd, OwnedFd};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use anyhow::{Context, Result, anyhow, bail, ensure};
use crossbeam_channel::{Receiver, Sender};

use crate::block::{self, Data};
use crate::compare::{Extras, Handed, Prepared, Tree, Verdict, Verdicts};
use crate::fsys;
use crate::manifest::{self, Entry, FileId, Kind, Manifest, Place};
use crate::owners::Ownership;
use crate::pool::{self, Profiled};
use crate::profile;
use crate::protocol::{self, Control, Identity};
use crate::remove;
use crate::report::{Count, Shown};
use crate::scan;
use crate::sorted::{self, Keyed, Spill};
use crate::stage::{self, Stages};
use crate::stop::{Stop, Stopped};

use super::Held;
use super::apply::{self, Applying, Outlets, apply, as_deleted};
use super::decider::{Event, FileHash};
use crate::manifest::parent_and_name;

/// What the data's reader hands the checkers: a record of a file's bytes,
/// in the buffer it was read into, and what is held of it until its bytes
/// are let go of.
pub(super) struct Incoming {
    pub(super) buffer: Vec<u8>,
    pub(super) record: Data<Range<usize>>,
    pub(super) held: Held,
}

/// Reads the data's pipe until its end: each record of a file's bytes to
/// the checkers, in order, once the Destination holds it, as [`Holding`]
/// bounds; the hashes of files sent in segments, and what the Source could
/// not open, to the decider; and, at the data's end, how many records of
/// files' bytes there were. A stage that holds the records, which end once
/// its failure is kept, as [`receive`]'s parts do.
///
/// [`Holding`]: super::Holding
pub(super) fn receive_data(
    reader: &mut impl crate::mux::In,
    applying: &Applying,
    events: &Sender<Event>,
    holding: &Arc<super::Holding>,
    records: &mut pool::Submitter<Incoming>,
    control_end: &Receiver<()>,
) -> Result<()> {
    let Applying {
        state,
        options,
        reporter,
        stop,
        ..
    } = *applying;
    let mut reader = io::BufReader::with_capacity(64 << 10, reader);
    // What the data took on the wire, as told so far.
    let mut wired = 0;
    // Records of files' bytes, handed on.
    let mut handed = 0;
    // The data's end came: all the Source sent.
    let mut ended = false;
    // The decider is told; once it is gone, it said why.
    let tell = |event: Event| events.send(event).map_err(|_| Stopped);
    loop {
        let read = profile::wait(profile::State::ReadConnection, || block::read(&mut reader));
        // What the data took on the wire, compressed or not, as it is read.
        let wire = reader.get_ref().wire();
        reporter.add(Count::Wire, wire - wired);
        wired = wire;
        let (buffer, record) = match read {
            Ok(Some(_)) if ended => bail!("the data went on after its end"),
            Ok(Some(read)) => read,
            // The pipe's end, after the data's; or, in a dry run, with none
            // on it, which the decider is told at once, as the data's end.
            Ok(None) if ended => return Ok(()),
            Ok(None) if options.dry_run => return Ok(tell(Event::DataEnd(handed))?),
            // Not a record: this side's to say, at once.
            Err(error) if !protocol::is_cut(&error) => return Err(error),
            // Ended before the data did, as the pipes of a Source that
            // failed end, or cut short: the records end once its failure, if
            // it said one, is known; ended without the data's end, the
            // decider says the data ended early.
            early => {
                after_control(control_end);
                early?;
                return Ok(());
            }
        };
        match record {
            Data::File { ref bytes, .. } | Data::Segment { ref bytes, .. } => {
                let held = holding.take(block::cost(bytes.len()), stop)?;
                records.submit(Incoming {
                    buffer,
                    record,
                    held,
                })?;
                handed += 1;
            }
            Data::Hash { file, hash } => tell(Event::Hash(FileHash { file, hash }))?,
            // A needed file the Source could not open never comes: it is
            // settled, so its directory is finished without it.
            Data::Unopened { file, path: _ } => {
                state.source_problems.fetch_add(1, Ordering::Relaxed);
                tell(Event::Unread(file))?;
            }
            // Every record came, which the decider is told at once: the
            // Source ends its control only after the Destination is done.
            Data::End => {
                ended = true;
                tell(Event::DataEnd(handed))?;
            }
        }
    }
}

/// Waits for the Source's control pipe to end, before what finds another of
/// its pipes ended, or cut short, says so: the Source's failure, if it said
/// one, is the cause, which it said on control before its pipes ended, and
/// control ends with them, its end going first.
pub(super) fn after_control(control_end: &Receiver<()>) {
    let _ = profile::wait(profile::State::ReadConnection, || control_end.recv());
}

/// Reads the Source's control pipe, which has nothing on it but its end, or
/// the Source's failure: that is the cause, and stops the Destination.
pub(super) fn receive_control(reader: &mut impl Read, stop: &Stop) -> Result<()> {
    let Some(packet) = profile::wait(profile::State::ReadConnection, || protocol::receive(reader))?
    else {
        return Ok(());
    };
    match packet.decode::<Control>()? {
        // The Source's failure is the cause, and it knows of it.
        Control::Error { message } => {
            stop.peer_failed(anyhow!("the Source failed: {message}"));
            Err(Stopped.into())
        }
        other => bail!("unexpected {other:?} from the Source"),
    }
}

/// Reads the manifest's records, and hands them on, to the comparison and
/// the decider. What the decider says goes to the stages in `outlets`.
pub(super) fn read_manifest(
    reader: &mut (impl Read + Send),
    applying: &Applying,
    outlets: Outlets,
    events: Sender<Event>,
    told: Receiver<Event>,
    control_end: &Receiver<()>,
) -> Result<()> {
    let Applying {
        comparer,
        state,
        options,
        reporter,
        stop,
        ..
    } = *applying;
    // The Destination's own tree is scanned as the manifest comes, by a
    // thread of its own, one directory at a time; a pool stats the entries
    // of each batch, and the decider applies the results, in the manifest's
    // order, as they come: this thread only reads records, and hands on,
    // but for the root, which it applies before any batch comes.
    // `ended` is set as the manifest ends, before the batches do: the
    // comparisons end either way, the needs only then.
    let ended = &AtomicBool::new(false);
    std::thread::scope(|scope| -> Result<()> {
        let stages = Stages::new(scope, stop);
        let (comparisons, compared) = pool::ordered(
            &stages,
            scan::STATS,
            64,
            Profiled {
                role: "stat",
                work: profile::State::Compare,
                full: profile::State::ToStat,
            },
            |comparison: Comparison| {
                let (path, entries, last, ownership, let_in, prepared) = match comparison {
                    Comparison::Unlistable(path) => {
                        return Event::Unlistable {
                            path,
                            announced: None,
                        };
                    }
                    Comparison::Batch {
                        path,
                        entries,
                        last,
                        ownership,
                        let_in,
                        prepared,
                    } => (path, entries, last, ownership, let_in, prepared),
                };
                let directory = prepared.directory.as_ref().ok().cloned().flatten();
                let refused = prepared.refused;
                let unreadable = prepared.unreadable;
                let mut verdicts =
                    comparer.part(prepared.directory, &entries, &prepared.present, &ownership);
                let mut extras = prepared.extras;
                let (mut kept, mut undeleted) = (Vec::new(), Vec::new());
                let mut replaced = None;
                // Whether files are written in it without a name, as they may
                // be while its extras are deleted: tried once, for one with
                // extras, as a file is made, and let go of at once.
                let unnamed = !options.dry_run
                    && matches!(&extras, Some(Ok(listed)) if !listed.is_empty())
                    && directory.as_ref().is_some_and(|directory| {
                        matches!(fsys::create_unnamed(&**directory), Ok(Some(_)))
                    });
                // What a run finds as it goes, a dry run finds here.
                if options.dry_run
                    && let Some(directory) = &directory
                {
                    let stopped = || stop.is_stopped();
                    let in_the_way = in_the_way(
                        directory,
                        &path,
                        &entries,
                        &prepared.present,
                        &mut verdicts,
                        options.delete.then_some(&state.keep),
                        &stopped,
                    );
                    replaced = in_the_way
                        .map(|(found, under)| {
                            reporter.add(Count::Deleted, under);
                            found
                        })
                        .transpose();
                    if let Some(Ok(listed)) = extras {
                        // One that cannot be read back is the decider's to
                        // stop the transfer for.
                        extras = Some(
                            match as_deleted(
                                directory,
                                &path,
                                listed,
                                &unreadable,
                                &state.keep,
                                reporter,
                                &stopped,
                            ) {
                                Ok(found) => {
                                    (kept, undeleted) = (found.kept, found.failures);
                                    Ok(found.listed)
                                }
                                Err(error) => Err(error),
                            },
                        );
                    }
                }
                Event::Compared(Compared {
                    path,
                    entries,
                    last,
                    announced: None,
                    directory,
                    verdicts,
                    present: prepared.present,
                    extras,
                    unreadable,
                    kept,
                    undeleted,
                    replaced,
                    unnamed,
                    let_in,
                    refused,
                })
            },
        );
        let (parts_in, parts_out) = crossbeam_channel::bounded::<Part>(PARTS);
        // What the Source does not have is found before anything here
        // changes: each directory is listed before its batches are applied.
        let mut tree = Tree::new(
            options.root.clone(),
            options.delete,
            !options.dry_run,
            options
                .protect
                .first()
                .filter(|root| **root != Identity::NotThere)
                .cloned(),
        )
        .placed(options.placed);
        // More than one directory compared at once, each on a lane of its
        // own, a directory's batches on one, in order: the compare thread
        // hands them out, and takes their places among the comparisons, in
        // the manifest's order, which they come out in.
        let listers = options.listers.max(1);
        let busy: Arc<Vec<AtomicUsize>> =
            Arc::new((0..listers).map(|_| AtomicUsize::new(0)).collect());
        let mut lanes = Vec::new();
        for lane in (0..listers).filter(|_| listers > 1) {
            let (jobs_in, jobs) = crossbeam_channel::unbounded::<Job>();
            lanes.push(jobs_in);
            let comparing = tree.comparing();
            let busy = Arc::clone(&busy);
            stages.spawn("compare", comparisons.clone(), move |stop, comparisons| {
                stage::each(
                    stop,
                    || jobs.recv().ok(),
                    |job| {
                        if !job.handed.wait(&|| stop.is_stopped()) {
                            return Err(Stopped.into());
                        }
                        let prepared = comparing
                            .batch(&job.handed, &job.place, &job.entries, job.last)
                            .with_context(|| {
                                comparing_said(&applying.state.shown, &job.place.path)
                            })?;
                        busy[lane].fetch_sub(1, Ordering::AcqRel);
                        let comparison = for_the_stats(
                            job.place.path,
                            job.entries,
                            job.last,
                            job.ownership,
                            prepared,
                            applying,
                        )?;
                        comparisons.submit_reserved(job.sequence, comparison)?;
                        Ok(true)
                    },
                )
            });
        }
        stages.spawn("compare", (comparisons, lanes), move |stop, held| {
            let (comparisons, lanes) = held;
            // The lane each directory's batches go to, until its last.
            let mut routes: HashMap<FileId, usize> = HashMap::new();
            let mut sequence = 0;
            // Going into a directory may change its permissions: not once
            // the Destination stopped.
            stage::each(
                stop,
                || parts_out.recv().ok(),
                |part| {
                    match part {
                        Part::Batch {
                            dir,
                            place,
                            entries,
                            last,
                            ownership,
                        } if lanes.is_empty() => {
                            let prepared =
                                tree.batch(dir, &place, &entries, last).with_context(|| {
                                    comparing_said(&applying.state.shown, &place.path)
                                })?;
                            let comparison = for_the_stats(
                                place.path, entries, last, ownership, prepared, applying,
                            )?;
                            comparisons.submit(comparison)?;
                        }
                        Part::Batch {
                            dir,
                            place,
                            entries,
                            last,
                            ownership,
                        } => {
                            let lane = routes.remove(&dir).unwrap_or_else(|| {
                                (0..lanes.len())
                                    .min_by_key(|&lane| busy[lane].load(Ordering::Acquire))
                                    .expect("lanes")
                            });
                            if !last {
                                routes.insert(dir, lane);
                            }
                            comparisons.reserve()?;
                            let handed = tree.hand_out(dir, &place);
                            busy[lane].fetch_add(1, Ordering::AcqRel);
                            let job = Job {
                                sequence,
                                handed,
                                place,
                                entries,
                                last,
                                ownership,
                            };
                            lanes[lane].send(job).map_err(|_| Stopped)?;
                            sequence += 1;
                        }
                        Part::Unlistable(path) if lanes.is_empty() => {
                            comparisons.submit(Comparison::Unlistable(path))?;
                        }
                        Part::Unlistable(path) => {
                            comparisons.reserve()?;
                            comparisons.submit_reserved(sequence, Comparison::Unlistable(path))?;
                            sequence += 1;
                        }
                        Part::Gone(gone) => tree.gone(&gone),
                    }
                    Ok(true)
                },
            )
        });
        // The comparisons, put back in order, for the decider to wait on
        // with what it is told, each directory's first with what was
        // announced of it; those of a directory whose extras `sync` deletes
        // held until its last, past the bound on disk.
        let (in_order, applied) = crossbeam_channel::bounded::<Event>(PARTS);
        let delete = options.delete;
        stages.spawn("compared", in_order, move |_, in_order| {
            let mut announcements = Announcements::new(Spill::default());
            let mut holding = Holding::new(delete, Spill::default(), &applying.state.shown);
            for mut done in compared {
                announcements.take(&mut done)?;
                if !holding.take(done, |done| in_order.send(done).is_ok())? {
                    return Ok(());
                }
            }
            Ok(())
        });
        stages.spawn("apply", (), move |_, ()| {
            apply(applied, told, ended, applying, outlets)
        });
        receive(reader, applying, &events, parts_in, ended, control_end)
    })
}

/// The loop of [`read_manifest`]: reads each record of the manifest, checks
/// it, and hands it on, until its pipe ends. A stage on the scope's own
/// thread, holding the parts: its failure, or its panic, is kept as the
/// cause before the comparisons end with them, so that the decider, finding
/// them ended short, finds the Destination stopped.
fn receive(
    reader: &mut impl Read,
    applying: &Applying,
    events: &Sender<Event>,
    parts_in: crossbeam_channel::Sender<Part>,
    ended: &AtomicBool,
    control_end: &Receiver<()>,
) -> Result<()> {
    stage::run("receive", applying.stop, Some(parts_in), |parts_in| {
        receive_records(reader, applying, events, parts_in, ended, control_end)
    })
}

/// What [`receive`] does, until it is done or fails.
fn receive_records(
    reader: &mut impl Read,
    applying: &Applying,
    events: &Sender<Event>,
    parts_in: &mut Option<crossbeam_channel::Sender<Part>>,
    ended: &AtomicBool,
    control_end: &Receiver<()>,
) -> Result<()> {
    let Applying {
        state,
        options,
        reporter,
        stop,
        ..
    } = *applying;
    let mut records = io::BufReader::with_capacity(64 << 10, reader);
    // Nothing of the manifest is acted on before it is checked.
    let mut check = manifest::Check::default();
    let most = if options.batch_entries == 0 {
        scan::BATCH
    } else {
        options.batch_entries
    };
    // The directory the last `In` named, while it has not ended, and its
    // entries not handed on yet.
    let mut current: Option<(FileId, Place)> = None;
    let mut entries = Vec::new();
    // The decider is told; once it is gone, it said why.
    let tell = |event: Event| events.send(event).map_err(|_| Stopped);
    let hand = |parts_in: &Option<crossbeam_channel::Sender<Part>>, part: Part| {
        let sent = profile::wait(profile::State::ToCompare, || {
            parts_in
                .as_ref()
                .map(|parts_in| parts_in.send(part).is_ok())
        });
        match sent {
            None => bail!("the manifest went on after its end"),
            // The compare thread failed, and said why.
            Some(false) => Err(Stopped.into()),
            Some(true) => Ok(()),
        }
    };
    // Hands on the entries of the directory `dir` at `place` as a batch,
    // its last if `last`.
    let batch = |parts_in: &Option<crossbeam_channel::Sender<Part>>,
                 (dir, place): (FileId, Place),
                 entries: Vec<Entry>,
                 last: bool| {
        reporter.add(Count::Entries, entries.len() as u64);
        let ownership = Arc::clone(&state.ownership);
        hand(
            parts_in,
            Part::Batch {
                dir,
                place,
                entries,
                last,
                ownership,
            },
        )
    };
    loop {
        // Nothing more of the manifest is acted on once the Destination
        // has stopped.
        stop.check()?;
        let record = match profile::wait(profile::State::ReadConnection, || {
            protocol::read_record::<Manifest>(&mut records)
        }) {
            Ok(Some(record)) => record,
            // Not a record: this side's to say, at once.
            Err(error) if !protocol::is_cut(&error) => return Err(error),
            ended => {
                after_control(control_end);
                let Some(record) = ended? else {
                    // The end of the pipe is the end only once the manifest
                    // has ended: a dry run's listing cut short is no
                    // listing.
                    ensure!(
                        check.is_ended(),
                        "the connection closed before the manifest ended"
                    );
                    return Ok(());
                };
                record
            }
        };
        match record {
            Manifest::User { id, name } => {
                if !options.numeric_ids {
                    // Looked up and added in place, without the state.
                    state.ownership.learn(&[(id, name)], &[]);
                }
            }
            Manifest::Group { id, name } => {
                if !options.numeric_ids {
                    state.ownership.learn(&[], &[(id, name)]);
                }
            }
            Manifest::Problem { path: _ } => {
                // The Source reports it; here it is only counted. What it
                // could not read is in the manifest, as unreadable, so it is
                // never taken for extra.
                state.source_problems.fetch_add(1, Ordering::Relaxed);
            }
            Manifest::End => {
                check.end().map_err(refused)?;
                // The decider ends the needs, once it has applied every
                // batch.
                ended.store(true, Ordering::SeqCst);
                drop(parts_in.take());
            }
            Manifest::Root(entry) => {
                check.root(&entry).map_err(refused)?;
                // Applied before any batch comes, so before any is compared.
                let (verdict, warned, occupied) = apply::root(&entry, applying)?;
                tell(Event::Root {
                    entry,
                    verdict,
                    warned,
                    occupied,
                })?;
            }
            Manifest::In { dir } => {
                let place = check.enter(dir).map_err(refused)?;
                if current.as_ref().is_some_and(|(open, _)| *open != dir) {
                    let open = current.take().expect("there");
                    if !entries.is_empty() {
                        batch(parts_in, open, std::mem::take(&mut entries), false)?;
                    }
                }
                current = Some((dir, place));
            }
            Manifest::Entry(entry) => {
                check.entry(&entry).map_err(refused)?;
                entries.push(entry);
                if entries.len() >= most {
                    let open = current.clone().expect("an In before any entry");
                    batch(parts_in, open, std::mem::take(&mut entries), false)?;
                }
            }
            Manifest::Listed { dir } => {
                let ending = check.listed(dir).map_err(refused)?;
                let theirs = match current.take() {
                    Some(open) if open.0 == dir => std::mem::take(&mut entries),
                    other => {
                        current = other;
                        Vec::new()
                    }
                };
                batch(parts_in, (dir, ending.place), theirs, true)?;
                if !ending.gone.is_empty() {
                    hand(parts_in, Part::Gone(ending.gone))?;
                }
            }
            Manifest::Unlistable { dir } => {
                let ending = check.unlistable(dir).map_err(refused)?;
                hand(parts_in, Part::Unlistable(ending.place.path))?;
                hand(parts_in, Part::Gone(ending.gone))?;
            }
        }
    }
}

/// A record the check of the manifest refuses, the Source's doing; but
/// what the check keeps not going to disk is this side's.
fn refused(error: anyhow::Error) -> anyhow::Error {
    let not_kept = error.chain().any(|cause| {
        cause
            .downcast_ref::<io::Error>()
            .is_some_and(sorted::is_temp_failure)
    });
    if not_kept {
        error
    } else {
        error.context("the Source sent an invalid manifest")
    }
}

/// What comparing the directory at `path` failed at, said so.
fn comparing_said(shown: &Shown, path: &[u8]) -> String {
    format!("compare {}", shown.path(path, true).printable())
}

/// A batch of the directory at `path` prepared, for the stat threads: the
/// root, once opened, held, and permissions changed to work in a directory
/// kept as they are changed, to be given back should the transfer fail
/// before it is finished, applied or not.
fn for_the_stats(
    path: Vec<u8>,
    entries: Vec<Entry>,
    last: bool,
    ownership: Arc<Ownership>,
    mut prepared: Prepared,
    applying: &Applying,
) -> Result<Comparison> {
    if path.is_empty()
        && let Ok(Some(directory)) = &prepared.directory
    {
        hold_root(directory, applying)?;
    }
    let let_in = prepared.let_in.is_some();
    if let Some(let_in) = prepared.let_in.take() {
        applying
            .state
            .let_in
            .lock()
            .expect("not poisoned")
            .insert(path.clone(), let_in);
    }
    Ok(Comparison::Batch {
        path,
        entries,
        last,
        ownership,
        let_in,
        prepared,
    })
}

/// A batch handed to a lane: its place among the comparisons, and what to
/// compare.
struct Job {
    sequence: u64,
    handed: Handed,
    place: Place,
    entries: Vec<Entry>,
    last: bool,
    ownership: Arc<Ownership>,
}

/// How many parts may wait for the compare thread: a few, since the stat
/// pool's queue holds the rest.
const PARTS: usize = 4;

/// What the compare thread is handed, in the manifest's order.
enum Part {
    /// The next entries of the directory `dir`, at `place`: its last, once
    /// it is listed.
    Batch {
        dir: FileId,
        place: Place,
        entries: Vec<Entry>,
        last: bool,
        ownership: Arc<Ownership>,
    },
    /// The directory at this path is not listed: what is in it stays as it
    /// is.
    Unlistable(Vec<u8>),
    /// These directories have gone: nothing more of them, nor under them,
    /// comes.
    Gone(Vec<FileId>),
}

/// What the compare thread hands a stat thread: a batch, as it prepared it,
/// to compare; or a directory not listed, which goes on to the decider in
/// its place.
enum Comparison {
    Batch {
        path: Vec<u8>,
        entries: Vec<Entry>,
        /// The directory's last batch.
        last: bool,
        ownership: Arc<Ownership>,
        /// Its permissions were changed to work in it, with this batch.
        let_in: bool,
        prepared: Prepared,
    },
    Unlistable(Vec<u8>),
}

/// Holds the root as the comparison opened it, for what is under it to be
/// reached from it; and, with `-x`, takes its filesystem for the one
/// nothing is deleted off. The root's first part is compared before any
/// other, so before anything is deleted; should its filesystem not be told,
/// the transfer stops.
fn hold_root(directory: &Arc<OwnedFd>, applying: &Applying) -> Result<()> {
    applying.dirs.hold_root(Arc::clone(directory));
    if applying.state.one_file_system {
        let stat = crate::fsys::fstat(&**directory)
            .with_context(|| format!("find what filesystem {} is on", applying.root.display()))?;
        let _ = applying.state.keep.device.set(stat.dev);
    }
    Ok(())
}

/// An entry a directory is in the way of, in a dry run of `sync`.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub(super) struct Replacing {
    pub(super) id: FileId,
    /// How many of [`Replaced::deleted`], the next ones, are its.
    pub(super) deleted: usize,
    /// It is to be protected, or holds what is: a run stops.
    pub(super) protected: bool,
}

/// The entries of a part a directory is in the way of, in a dry run of
/// `sync`.
#[derive(Debug)]
pub(super) struct Replaced {
    /// Each entry, in order.
    pub(super) entries: Vec<Replacing>,
    /// What a run would delete for them, in that order, by its path from the
    /// directory they are in: the one in the way, with all it holds; or,
    /// where it would stay, what under it would not.
    pub(super) deleted: Extras,
}

/// What a dry run finds of the directories in the way of a part's entries,
/// those of another kind to be made where `directory`, at `path` from the
/// root, has a directory by their name. A run of `sync` deletes each, with
/// all it holds but what `keep` keeps; without `keep`, for `copy`, a run
/// replaces an empty one alone. An entry whose way would not be clear fails,
/// as a run would fail it: its verdict is then that of one that could not be
/// compared. Returns the directories, if any, and how many entries under
/// them a run would delete. Fails only where what it finds cannot go to disk.
fn in_the_way(
    directory: &OwnedFd,
    path: &[u8],
    entries: &[Entry],
    present: &[bool],
    verdicts: &mut Verdicts,
    keep: Option<&fsys::Keep>,
    stopped: &dyn Fn() -> bool,
) -> io::Result<(Option<Replaced>, u64)> {
    let (mut replaced, mut under) = (None, 0);
    for ((entry, verdict), _) in entries
        .iter()
        .zip(&mut verdicts.verdicts)
        .zip(present)
        .filter(|(_, present)| **present)
    {
        if *verdict != Verdict::Content || entry.kind == Kind::Directory {
            continue;
        }
        let mut fail = |message: String| {
            verdicts.failures.push((entry.id, message));
            *verdict = Verdict::Same;
        };
        match apply::in_the_way(directory, &entry.name) {
            Ok(Some(stat)) if stat.kind == rustix::fs::FileType::Directory => {}
            Ok(_) => continue,
            Err(error) => {
                fail(format!("{error:#}"));
                continue;
            }
        }
        let Some(keep) = keep else {
            if apply::holds_something(directory, &entry.name) {
                fail(format!("{:#}", apply::not_empty()));
            }
            continue;
        };
        let Replaced { entries, deleted } = replaced.get_or_insert_with(|| Replaced {
            entries: Vec::new(),
            deleted: Extras::new(&Spill::default()),
        });
        let before = deleted.len();
        let counted = remove::count(
            directory.as_fd(),
            path,
            &entry.name,
            keep,
            stopped,
            &mut |lost, is_directory| {
                deleted.push(&manifest::join(&entry.name, lost), is_directory)
            },
        )?;
        under += counted.under;
        let mut protected = false;
        match counted.result {
            Ok(()) => deleted.push(&entry.name, true)?,
            Err(error) => {
                protected = fsys::is_protected(&error);
                fail(error.to_string());
            }
        }
        entries.push(Replacing {
            id: entry.id,
            deleted: deleted.len() - before,
            protected,
        });
    }
    Ok((replaced, under))
}

/// Holds the compared parts of each directory whose extras `sync` deletes,
/// one that the comparison opened, until its last, past the bound on disk;
/// then gives them in order, its extras, and what goes with them, with its
/// first, so that the decider deals with them before anything of its parts.
/// What else is compared goes on at once.
struct Holding<'a> {
    delete: bool,
    spill: Spill,
    shown: &'a Shown,
    held: HashMap<Vec<u8>, HeldParts>,
}

/// A directory's parts held: its directory, as the comparison opened it,
/// what was announced of it, which goes with its first, and its parts, but
/// for those, in order; and what a dry run would delete for them, in
/// order too, apart, as it may be more than a part takes.
struct HeldParts {
    directory: Option<Arc<OwnedFd>>,
    announced: Option<Box<Announced>>,
    parts: Keyed,
    deleted: Extras,
}

/// A part held, as it is kept: all a part has but its path, its directory,
/// and what comes with a last part only.
#[derive(serde::Serialize, serde::Deserialize)]
struct HeldPart {
    entries: Vec<Entry>,
    verdicts: Vec<Verdict>,
    failures: Vec<(FileId, String)>,
    unopened: Option<String>,
    present: Vec<bool>,
    replacing: Vec<Replacing>,
    let_in: bool,
}

impl<'a> Holding<'a> {
    fn new(delete: bool, spill: Spill, shown: &'a Shown) -> Self {
        Self {
            delete,
            spill,
            shown,
            held: HashMap::new(),
        }
    }

    /// Takes what was compared, and gives what goes on now to `give`, one
    /// at a time, those held as each is read back: whether it took them
    /// all, the decider not gone.
    fn take(&mut self, event: Event, mut give: impl FnMut(Event) -> bool) -> Result<bool> {
        let Event::Compared(done) = event else {
            return Ok(give(event));
        };
        let held = self.held.contains_key(&done.path);
        // Only a directory there has extras for `sync` to delete.
        if !(held || self.delete && done.directory.is_some()) {
            return Ok(give(Event::Compared(done)));
        }
        if !done.last {
            let held = self
                .held
                .entry(done.path.clone())
                .or_insert_with(|| HeldParts {
                    directory: done.directory.clone(),
                    announced: done.announced,
                    parts: Keyed::new(&self.spill),
                    deleted: Extras::new(&self.spill),
                });
            let mut replacing = Vec::new();
            if let Some(replaced) = done.replaced {
                let mut replaced = replaced.with_context(|| {
                    format!("compare {}", self.shown.path(&done.path, true).printable())
                })?;
                let count = replaced.deleted.len();
                replaced.deleted.give(count, &mut held.deleted)?;
                replacing = replaced.entries;
            }
            let number = (held.parts.len() as u64).to_be_bytes();
            let part = HeldPart {
                entries: done.entries,
                verdicts: done.verdicts.verdicts,
                failures: done.verdicts.failures,
                unopened: done.verdicts.unopened,
                present: done.present,
                replacing,
                let_in: done.let_in,
            };
            held.parts.push(&number, &postcard::to_stdvec(&part)?)?;
            return Ok(true);
        }
        let Some(HeldParts {
            directory,
            mut announced,
            mut parts,
            mut deleted,
        }) = self.held.remove(&done.path)
        else {
            return Ok(give(Event::Compared(done)));
        };
        // The extras, and what goes with them, with the first part.
        let mut last = done;
        let mut with_first = Some((
            last.extras.take(),
            std::mem::take(&mut last.unreadable),
            std::mem::take(&mut last.kept),
            std::mem::take(&mut last.undeleted),
        ));
        while let Some((_, part)) = parts.next_record()? {
            let part: HeldPart = postcard::from_bytes(&part).context("a part held")?;
            let (extras, unreadable, kept, undeleted) = with_first.take().unwrap_or_default();
            let mut replaced = None;
            if !part.replacing.is_empty() {
                let mut theirs = Extras::new(&self.spill);
                let count = part.replacing.iter().map(|one| one.deleted).sum();
                deleted.give(count, &mut theirs)?;
                replaced = Some(Ok(Replaced {
                    entries: part.replacing,
                    deleted: theirs,
                }));
            }
            let given = give(Event::Compared(Compared {
                path: last.path.clone(),
                entries: part.entries,
                last: false,
                announced: announced.take(),
                directory: directory.clone(),
                verdicts: Verdicts {
                    verdicts: part.verdicts,
                    failures: part.failures,
                    unopened: part.unopened,
                },
                present: part.present,
                extras,
                unreadable,
                kept,
                undeleted,
                replaced,
                unnamed: last.unnamed,
                let_in: part.let_in,
                refused: false,
            }));
            if !given {
                return Ok(false);
            }
        }
        if let Some((extras, unreadable, kept, undeleted)) = with_first {
            last.extras = extras;
            last.unreadable = unreadable;
            last.kept = kept;
            last.undeleted = undeleted;
        }
        Ok(give(Event::Compared(last)))
    }
}

/// What was announced of each directory, by the part of its parent's that
/// has it as an entry, kept until it is entered, to go with its first part,
/// or its Unlistable: held by the directory it is in, by name, within the
/// bound, past it on disk, and let go of once all it announced are entered.
struct Announcements {
    spill: Spill,
    of: HashMap<Vec<u8>, Announcing>,
    /// The directories entered whose last part has not come.
    entered: HashSet<Vec<u8>>,
}

/// What a directory announced, by name, and how many of those are not
/// entered yet.
struct Announcing {
    own: Keyed,
    left: usize,
    /// Its last part came: it announces nothing more.
    ended: bool,
}

/// A directory's entry, as the part of its parent's that announced it has
/// it, and whether that part changes it.
#[derive(serde::Serialize, serde::Deserialize)]
pub(super) struct Announced {
    pub(super) entry: Entry,
    pub(super) changed: bool,
}

impl Announcements {
    fn new(spill: Spill) -> Self {
        Self {
            spill,
            of: HashMap::new(),
            entered: HashSet::new(),
        }
    }

    /// Takes what was compared: a directory's first part, or its
    /// Unlistable, is given what was announced of it, and what a part
    /// announces is kept.
    fn take(&mut self, event: &mut Event) -> Result<()> {
        let done = match event {
            Event::Compared(done) => done,
            Event::Unlistable { path, announced } => {
                *announced = self.announced(path)?;
                return Ok(());
            }
            _ => return Ok(()),
        };
        if !self.entered.contains(&done.path) {
            done.announced = self.announced(&done.path)?;
            if !done.last {
                self.entered.insert(done.path.clone());
            }
        } else if done.last {
            self.entered.remove(&done.path);
        }
        for (entry, &verdict) in done.entries.iter().zip(&done.verdicts.verdicts) {
            if entry.kind == Kind::Directory {
                let announcing = self
                    .of
                    .entry(done.path.clone())
                    .or_insert_with(|| Announcing {
                        own: Keyed::new(&self.spill),
                        left: 0,
                        ended: false,
                    });
                let announced = Announced {
                    entry: entry.clone(),
                    changed: verdict != Verdict::Same,
                };
                announcing
                    .own
                    .push(&entry.name, &postcard::to_stdvec(&announced)?)?;
                announcing.left += 1;
            }
        }
        if done.last
            && let Some(announcing) = self.of.get_mut(&done.path)
        {
            announcing.ended = true;
            if announcing.left == 0 {
                self.of.remove(&done.path);
            }
        }
        Ok(())
    }

    /// What was announced of the directory at `path`, as it is entered;
    /// nothing of the root.
    fn announced(&mut self, path: &[u8]) -> Result<Option<Box<Announced>>> {
        let Some((parent, name)) = parent_and_name(path) else {
            return Ok(None);
        };
        let not_announced = || {
            anyhow!(
                "{} entered, which no part announced",
                crate::printable::path(path)
            )
        };
        let announcing = self.of.get_mut(parent).ok_or_else(not_announced)?;
        let announced = announcing.own.get(name)?.ok_or_else(not_announced)?;
        announcing.left -= 1;
        if announcing.ended && announcing.left == 0 {
            self.of.remove(parent);
        }
        Ok(Some(
            postcard::from_bytes(&announced).context("a directory announced")?,
        ))
    }
}

/// A directory of the manifest, compared by a worker.
pub(super) struct Compared {
    pub(super) path: Vec<u8>,
    pub(super) entries: Vec<Entry>,
    /// The directory's last part.
    pub(super) last: bool,
    /// On its first part, but the root's: what was announced of it.
    pub(super) announced: Option<Box<Announced>>,
    /// The Destination's directory, as the comparison opened and listed it:
    /// what is deleted from it is deleted from that very directory, however
    /// its path has changed since. None if it was not there.
    pub(super) directory: Option<Arc<OwnedFd>>,
    pub(super) verdicts: Verdicts,
    /// For each entry, whether the directory had something by its name, as
    /// listed.
    pub(super) present: Vec<bool>,
    /// For `sync`, with the directory's last part: what the Destination has
    /// that the Source does not; in a dry run, what of it a run would
    /// delete.
    pub(super) extras: Option<io::Result<Extras>>,
    /// For `sync`, with the directory's last batch: the names in it, in any
    /// batch, the Source could not read, whose aliases are not deleted.
    pub(super) unreadable: Vec<Vec<u8>>,
    /// In a dry run of `sync`, with the directory's last part: the extras a
    /// run would keep, as what the Source could not read, under another
    /// name.
    pub(super) kept: Vec<Vec<u8>>,
    /// In a dry run of `sync`, with the directory's last part: the extras a
    /// run would not delete, and why.
    pub(super) undeleted: Vec<((Vec<u8>, bool), io::Error)>,
    /// In a dry run of `sync`: the entries a directory is in the way of, if
    /// any, and what of it a run would delete; an error if that could not be
    /// kept on disk.
    pub(super) replaced: Option<io::Result<Replaced>>,
    /// In a run of `sync`, with the directory's last part, where it has
    /// extras: files are written in it without a name, so not under a
    /// temporary one, beside the extras deleted.
    pub(super) unnamed: bool,
    /// Its permissions were changed to work in it: they are set again when it
    /// is finished, or given back if it is not.
    pub(super) let_in: bool,
    /// It is the Source's root, which the comparison did not go into.
    pub(super) refused: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::destination::tests::entry;

    /// What is in the way of a part's first entry, `first`: more of it for
    /// each part.
    fn in_the_way_of(first: FileId) -> Vec<(Vec<u8>, bool)> {
        (0..=first)
            .map(|lost| (format!("f{first:05}/{lost:05}").into_bytes(), lost % 2 == 0))
            .collect()
    }

    /// A part of `dir` as compared, of files numbered from `first`, in a
    /// directory the comparison opened if `opened`.
    fn part(dir: &[u8], first: FileId, count: u64, last: bool, opened: bool) -> Compared {
        let entries: Vec<Entry> = (first..first + count)
            .map(|id| entry(id, format!("f{id:05}").as_bytes(), Kind::File, id))
            .collect();
        Compared {
            path: dir.to_vec(),
            announced: None,
            present: vec![true; entries.len()],
            verdicts: Verdicts {
                verdicts: vec![Verdict::Content; entries.len()],
                failures: vec![(first, "could not".to_owned())],
                unopened: None,
            },
            entries,
            last,
            directory: opened.then(|| Arc::new(OwnedFd::from(std::fs::File::open("/").unwrap()))),
            extras: None,
            unreadable: Vec::new(),
            kept: Vec::new(),
            undeleted: Vec::new(),
            replaced: Some(Ok(Replaced {
                entries: vec![Replacing {
                    id: first,
                    deleted: in_the_way_of(first).len(),
                    protected: false,
                }],
                deleted: Extras::of(in_the_way_of(first)),
            })),
            unnamed: last,
            let_in: first == 1,
            refused: false,
        }
    }

    /// What the check of the manifest cannot keep on disk fails this side,
    /// naming `TMPDIR`; anything else it refuses is the Source's invalid
    /// manifest.
    #[test]
    fn the_check_not_keeping_its_own_is_no_invalid_manifest() {
        let temp = tempfile::tempdir().unwrap();
        let mut check = manifest::Check::new(Spill {
            limits: crate::sorted::Limits { held: 1, fan_in: 4 },
            temp: temp.path().join("missing"),
        });
        check.root(&entry(0, b"", Kind::Directory, 0)).unwrap();
        check.enter(0).unwrap();
        let directory = entry(1, b"a", Kind::Directory, 0);
        let error = format!("{:#}", refused(check.entry(&directory).unwrap_err()));
        assert!(!error.contains("invalid manifest"), "{error}");
        assert!(error.contains("keep the directories announced"), "{error}");
        assert!(error.contains("TMPDIR"), "{error}");
        let error = format!("{:#}", refused(check.enter(7).unwrap_err()));
        assert!(
            error.contains("the Source sent an invalid manifest"),
            "{error}"
        );
    }

    /// What a part given on says of itself, to compare.
    fn shown(event: &Event) -> String {
        let Event::Compared(done) = event else {
            return "other".to_owned();
        };
        format!(
            "{} {:?} last {} verdicts {:?} failures {:?} present {} replaced {:?} \
             unnamed {} let_in {:?} extras {:?} unreadable {:?} kept {:?} opened {} \
             announced {:?}",
            crate::printable::path(&done.path),
            done.entries
                .iter()
                .map(|entry| entry.id)
                .collect::<Vec<_>>(),
            done.last,
            done.verdicts.verdicts.len(),
            done.verdicts.failures,
            done.present.len(),
            done.replaced,
            done.unnamed,
            done.let_in,
            done.extras
                .as_ref()
                .map(|extras| extras.as_ref().map(Extras::len).ok()),
            done.unreadable,
            done.kept,
            done.directory.is_some(),
            done.announced
                .as_ref()
                .map(|announced| (announced.entry.id, announced.changed)),
        )
    }

    /// The parts of a directory whose extras `sync` deletes are held until
    /// its last, then given in order, its extras, and what goes with them,
    /// with its first; past the bound, they are held on disk, and come back
    /// the same. Others go on at once.
    #[test]
    fn parts_of_a_directory_whose_extras_are_deleted_are_held_until_its_last() {
        let temp = tempfile::tempdir().unwrap();
        let shown_as = Shown::default();
        for held in [crate::sorted::HELD, 500] {
            let spill = Spill {
                limits: crate::sorted::Limits { held, fan_in: 4 },
                temp: temp.path().to_owned(),
            };
            let mut holding = Holding::new(true, spill, &shown_as);
            let mut given = Vec::new();
            for index in 0..5 {
                let mut done = part(b"d", 1 + index * 10, 10, index == 4, true);
                if index == 0 {
                    done.announced = Some(Box::new(Announced {
                        entry: entry(0, b"d", Kind::Directory, 0),
                        changed: true,
                    }));
                }
                if index == 4 {
                    done.extras = Some(Ok(Extras::of(vec![(b"old".to_vec(), false)])));
                    done.unreadable = vec![b"u".to_vec()];
                    done.kept = vec![b"k".to_vec()];
                }
                let mut now = Vec::new();
                let taken = holding.take(Event::Compared(done), |event| {
                    now.push(event);
                    true
                });
                assert!(taken.unwrap());
                if index < 4 {
                    assert!(now.is_empty(), "part {index} given on");
                }
                given.extend(now);
            }
            let shown: Vec<String> = given.iter().map(shown).collect();
            assert_eq!(shown.len(), 5, "{held}");
            assert_eq!(
                shown[0],
                "d [1, 2, 3, 4, 5, 6, 7, 8, 9, 10] last false verdicts 10 failures \
                 [(1, \"could not\")] present 10 replaced \
                 Some(Ok(Replaced { entries: [Replacing { id: 1, deleted: 2, protected: false }], \
                 deleted: 2 extras })) unnamed true let_in true \
                 extras Some(Some(1)) unreadable [[117]] kept [[107]] opened true \
                 announced Some((0, true))",
                "{held}"
            );
            for later in &shown[1..] {
                assert!(later.contains("announced None"), "{later}");
            }
            for later in &shown[1..4] {
                assert!(later.contains("last false"), "{later}");
                assert!(later.contains("extras None"), "{later}");
                assert!(later.contains("let_in false"), "{later}");
            }
            assert!(shown[4].starts_with("d [41,"), "{}", shown[4]);
            assert!(shown[4].contains("last true"), "{}", shown[4]);
            assert!(shown[4].contains("extras None"), "{}", shown[4]);
            assert!(holding.held.is_empty());
            // What is in the way of each comes back with it.
            for (index, event) in given.into_iter().enumerate() {
                let Event::Compared(done) = event else {
                    panic!("a part");
                };
                let mut replaced = done.replaced.unwrap().unwrap();
                let first = 1 + index as u64 * 10;
                assert_eq!(
                    replaced.deleted.next_chunk(100).unwrap(),
                    in_the_way_of(first),
                    "{held}"
                );
            }
        }
        assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 0);

        // Not deleting, or a directory the comparison did not open: at once.
        for (delete, opened) in [(false, true), (true, false)] {
            let mut holding = Holding::new(delete, Spill::default(), &shown_as);
            let mut now = 0;
            let done = Event::Compared(part(b"d", 1, 3, false, opened));
            assert!(
                holding
                    .take(done, |_| {
                        now += 1;
                        true
                    })
                    .unwrap()
            );
            assert_eq!(now, 1);
        }
    }

    /// The parts held are given one at a time as each is read back, and
    /// no more once the decider is gone.
    #[test]
    fn parts_held_are_given_one_at_a_time_until_the_decider_is_gone() {
        let temp = tempfile::tempdir().unwrap();
        let spill = Spill {
            limits: crate::sorted::Limits { held: 1, fan_in: 4 },
            temp: temp.path().to_owned(),
        };
        let shown_as = Shown::default();
        let mut holding = Holding::new(true, spill, &shown_as);
        for index in 0..4 {
            let done = Event::Compared(part(b"d", 1 + index * 10, 10, false, true));
            assert!(holding.take(done, |_| unreachable!()).unwrap());
        }
        let mut given = 0;
        let last = Event::Compared(part(b"d", 41, 10, true, true));
        let taken = holding.take(last, |_| {
            given += 1;
            given < 2
        });
        assert!(!taken.unwrap());
        assert_eq!(given, 2);
        assert!(holding.held.is_empty());
    }

    /// What a part announces of each directory in it comes with that one's
    /// first part, or its Unlistable, once, its entry and whether the part
    /// changes it, past the bound from disk; nothing comes with the root, or
    /// a later part; each directory's are let go of once all are entered;
    /// one no part announced fails.
    #[test]
    fn what_was_announced_of_a_directory_comes_with_its_first_part() {
        let temp = tempfile::tempdir().unwrap();
        for held in [crate::sorted::HELD, 1] {
            let spill = Spill {
                limits: crate::sorted::Limits { held, fan_in: 4 },
                temp: temp.path().to_owned(),
            };
            let mut announcements = Announcements::new(spill);
            let directories = |path: &[u8], names: &[(&[u8], FileId, Verdict)], last| {
                let mut done = part(path, 0, 0, last, true);
                for &(name, id, verdict) in names {
                    done.entries.push(entry(id, name, Kind::Directory, 0));
                    done.verdicts.verdicts.push(verdict);
                }
                Event::Compared(done)
            };
            let taken = |announcements: &mut Announcements, mut event: Event| {
                announcements.take(&mut event).unwrap();
                match event {
                    Event::Compared(done) => done.announced,
                    Event::Unlistable { announced, .. } => announced,
                    _ => unreachable!(),
                }
                .map(|announced| (announced.entry.id, announced.changed))
            };
            let at = &mut announcements;
            let first = directories(
                b"",
                &[(b"a", 1, Verdict::Content), (b"b", 2, Verdict::Same)],
                false,
            );
            assert_eq!(taken(at, first), None);
            let last = directories(b"", &[(b"c", 3, Verdict::Attributes)], true);
            assert_eq!(taken(at, last), None);
            assert_eq!(taken(at, directories(b"c", &[], false)), Some((3, true)));
            let more = directories(b"c", &[(b"x", 4, Verdict::Same)], false);
            assert_eq!(taken(at, more), None);
            assert_eq!(taken(at, directories(b"c", &[], true)), None);
            let unlistable = Event::Unlistable {
                path: b"b".to_vec(),
                announced: None,
            };
            assert_eq!(taken(at, unlistable), Some((2, false)));
            assert_eq!(taken(at, directories(b"c/x", &[], true)), Some((4, false)));
            assert!(!at.of.contains_key(b"c".as_slice()));
            assert_eq!(taken(at, directories(b"a", &[], true)), Some((1, true)));
            assert!(at.of.is_empty() && at.entered.is_empty());
            let mut stray = directories(b"a/y", &[], true);
            assert!(at.take(&mut stray).is_err());
        }
    }
}
