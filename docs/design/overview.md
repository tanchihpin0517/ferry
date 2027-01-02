# Ferry design overview

[中文](overview.zh-TW.md)

Status: **draft, under discussion.** Each section says whether it is decided,
proposed, or still open. A proposal is a starting point, not a decision.

## Goal

Ferry replaces rsync. The first thing it has to be better at is speed.

## Design documents

- [Architecture](architecture.md): the client, the servers, the peers, and how
  they connect.
- [Pipeline](pipeline.md): how data moves through a transfer.
- [Parity with rsync](rsync-parity.md): how the tests check that Ferry
  leaves what rsync leaves.
- [Protocol](protocol.md): every connection of a transfer, how it is made,
  and what goes on it, to the byte.
- [Dashboard](dashboard.md): what the client shows while a transfer runs.
- [Profiling](profiling.md): where the time of a transfer's threads goes, and
  where each is when it hangs.
- [Future improvements](future.md): what Ferry may do better later, none of
  it scheduled yet.

Changes to the design still being worked out are drafts, in
`docs/drafts/`, until decided and written here.

## Terms

| Term | Meaning |
|---|---|
| client | The `ferry` command you run. It prepares, starts the two servers of a transfer, makes the stream between them, and shows what they report. It lives as long as the command does |
| server | A `ferry server` process that the client starts through a transport, on a host or on this machine. It runs one peer, and exits when its control connection closes |
| peer | One side of a transfer, always run in a server |
| Source, Destination | The peer that reads the files, and the peer that writes them |
| pipe | What a connection carries once ready, one for each kind of content, one way, in order, reliable: a program writes it as it would a file, waiting while its window is used up, and the other reads what came. The stream has control, the manifest, the data and the answers; a control connection, control and the reports. How it goes, and whether it is compressed, is the transport's |
| record | One thing on the manifest, the data or the answers: its length, then its encoding. On the data, a file whole, a segment, the hash of a file in segments, a file that could not be opened, or the data's end |
| segment | 2 MiB of a file larger than that, from a multiple of 2 MiB, with the chaining value of its part of the file's hash; the hash, merged from them, goes in a record of its own after the last. A file of up to 2 MiB goes whole, in one record |
| chunk | Up to 2 MiB of the data pipe, cut by the transport whatever the records, compressed on its own with zstd where the connection is, and numbered, so that it may go on any stream |
| packet | A message on a pipe of messages, control or the reports, and the handshake before a connection is ready: `[type][length][payload]` |

## Decided

**The order of the principles.** Where two conflict, the one first here wins:

1. **Reliability:** every file complete and correct; a mistyped path, such
   as roots that overlap or a `sync` into `/` or a home directory, does no
   harm. A trailing slash is no mistype: it means what it means to rsync,
   and changes what happens.
2. **The result is rsync's:** the same input, a trailing slash and all,
   leaves the same result, and exit status, as rsync.
3. **Speed:** of the transfer, once it starts.

The sections below say each in full.

### Reliability comes first, then speed

Ferry is reliable before it is fast. When the two conflict, reliability wins.

**Everything a transfer needs is ready before it starts.** Every connection is
open and logged in, and every host has its server running, before Ferry scans,
compares, or touches a file. Anything that needs you, such as a password, an
OTP, or the question before a first install, is asked at the start, so a
transfer that has started never stops to wait for you, and never fails halfway
for want of a connection it could have opened first. Preparing takes the time
it needs: none of it is overlapped with the transfer to save time.

**Speed is the speed of the transfer once it starts.** From then on, when
speed conflicts with other goals, speed wins unless a section below says
otherwise. rsync is slow for two structural reasons, and Ferry addresses both:

1. **It runs on one thread.** Ferry parallelises every stage of a transfer.
2. **It handles one file at a time.** Ferry sends many small files together
   and unpacks them on the receiving side.

### Where rsync does the same, the result is rsync's

Users come from rsync. Given the same SOURCE, DESTINATION, and options,
what Ferry leaves in DESTINATION, and the status it exits with, are what
`rsync -a SOURCE DESTINATION` would leave and exit with, SOURCE and
DESTINATION as written, a trailing slash and all, or with `--delete` for
`sync`. What Ferry says on the way is its own: messages,
warnings, progress, the dashboard, and how it asks.

- **A difference is decided, not happened upon.** Each is listed below, with
  why, and checked by a test.
- **What rsync does is found by running it,** not remembered.
- **Reliability comes first:** refusing overlapping roots, and asking before
  a `sync` into a home directory, are differences for it. Otherwise, this
  comes before speed: a way to go faster that would leave another result is
  a decision, made as above.

`tests/rsync.rs` runs both on the same trees, on every push, and compares
what they leave and how they exit; see
[Parity with rsync](rsync-parity.md). Where Ferry differs on purpose:

| Case | rsync | Ferry | Why |
|---|---|---|---|
| An owner root cannot set, as where it is squashed | leaves the permissions and mtime unset, the file `0700`; exits 23 | takes setuid, and setgid, away, sets the rest, and warns; exits 0 | the file would otherwise run as root here; set otherwise, it is not sent again every run |
| DESTINATION inside SOURCE, or the reverse | copies SOURCE into itself, or deletes it | refuses | a mistyped path |
| `sync` past a directory it could not read | deletes nothing more | keeps only what has the name of what it could not read, and deletes the rest | a read error is no reason to keep everything else |
| `sync` into `/` or a home directory | does it | asks; refuses without a terminal | a mistyped path |
| A rule no path can match, as `./build` or `a//b` | takes it, and matches nothing with it | refuses it, with status 2 | a mistyped rule: what it was to keep from `sync` would be deleted |
| `copy` with `--delete-excluded` | deletes, as `--delete-excluded` implies `--delete` | refuses it, saying to use `sync` | `copy` deletes nothing |
| `sync` from a file, or from a symlink named without a trailing slash | copies it into DESTINATION, deleting nothing | refuses, saying to use `copy`, or the slash | `sync` makes a directory the same as another; see [Two commands](#two-commands-copy-and-sync-in-rsyncs-notation) |
| A transfer refused before it starts, as a directory onto a file | exits 3 | exits 1 | Ferry's 3 is `ferry update --check` finding a newer release |
| SOURCE `host:~`, without a trailing slash | an entry named `~` in the home directory, as rsync escapes a lone `~` before the shell there reads it; as DESTINATION, it is the home directory | the home directory itself, copied in by its name, as its path is; as DESTINATION, the home directory | `~` is the home directory to the shell, to rsync as DESTINATION, and in `host:~/…`; a trailing slash then says what it says of any path |
| A SOURCE that cannot be read, as one that does not exist, onto DESTINATION named with a trailing slash | makes DESTINATION, if it is missing, and exits 23; refuses a file there, and exits 3 | says it cannot read SOURCE, before anything, and exits 23 | nothing is done for a transfer that cannot begin, and SOURCE is checked first, before any host is reached |

### Every file is complete and correct

A file at its final path on the receiver is either the old version or the
complete, verified new version, however Ferry stops: finished, failed,
interrupted, or killed. Where this conflicts with speed, integrity wins. A
power loss, or a crash of the system, can still lose what Ferry wrote just
before it; see the third rule.

1. **Atomic per file.** Ferry writes each file where nothing sees it, and
   gives it its final name only when the file is complete. On Linux, where
   the filesystem can, a file has no name while it is written (`O_TMPFILE`),
   and takes its own with `linkat`; where something has that name, the file
   takes a temporary one first, and is renamed over it. Elsewhere, as on
   macOS or NFS, each file is written to a temporary name in the same
   directory, such as `.foo.ferry-XXXX`, and renamed. There is no in-place
   mode.
   When a run is interrupted, or fails, as when the Source fails or a
   connection drops, the Destination deletes the temporary files of the
   files it did not finish. A file without a name goes with the process,
   however it ends; only the Destination itself crashing, or being killed,
   can leave a temporary name behind: where files are written under one, or,
   on Linux, in the moment between a file taking one and being renamed over
   what has its name, its content whole by then. No call gives a file
   without a name one that is taken, so that moment cannot be spared, and it
   is no longer than the two calls, one after the other. `sync` deletes what
   was left, as what the Source does not have; `copy` does not, as it
   deletes nothing, and cannot tell it from another Ferry's at work there.
2. **Verified end to end.** The sender hashes each file with BLAKE3 as it reads
   it, and the receiver hashes it as it writes. The file takes its name only if
   the two hashes match. A file is read up to the size it had when it was opened,
   as rsync does; one that shrinks while it is read, or whose reading fails,
   is reported as an error, and nothing is sent again. One that changes while
   it is read keeps the mtime it had when it was opened, so the next run
   finds it changed, unless its mtime then is the same to `--modify-window`:
   a change in place that keeps its size, by default within the same second
   as that mtime, goes unnoticed, and the copy keeps what was read, old and
   new together, as rsync's does. `--modify-window -1` compares nanoseconds.
3. **Not synced.** Ferry does not `fsync` what it writes, as rsync does not
   unless given `--fsync`: the system writes it to storage when it will, on
   Linux by default within about half a minute. So a power loss, or a crash
   of the system, soon after a transfer may lose what it wrote: a file may be
   at its name but empty, or hold only part of its content, with the old
   version it replaced gone; or the name may be gone. Ferry itself stopping,
   however it stops, is not one of them: what it wrote is in the system's
   cache, and reaches storage all the same. A file under a temporary name
   is closed before it takes its name, and fails if closing it does, as
   rsync checks it: on NFS, closing a file sends the server what is left
   and waits for it to be stored, so an error there, as the server's drive
   being full, fails the file. An error met writing back after that, as a
   failing disk here, goes unseen, and the file is counted copied: `fsync`
   is where it would be told. `--fsync` is taken, but not built: given, it
   is refused.
   How Ferry synced every file until 0.16, what that cost, why it was
   taken out, and the ways to bring it back, are in
   [Future improvements](future.md#syncing-what-is-written-fsync).

Ferry does not make the destination tree as a whole atomic. An interrupted run
can leave a mix of old and new files, each one complete. Running Ferry again
brings the destination to the correct state.

### The first version covers at least `rsync -a`

`rsync -a` means `-rlptgoD`, and Ferry's first version preserves all of it:

| rsync | What is preserved |
|---|---|
| `-r` | directories, recursively, including empty ones |
| `-l` | symlinks, copied as links rather than followed |
| `-p` | permission bits, including setuid, setgid, and sticky |
| `-t` | mtime, to the nanosecond where both filesystems allow it |
| `-g` | group |
| `-o` | owner |
| `-D` | device files, FIFOs, and sockets |

Metadata is applied to the file before it takes its name, so the new
content and its metadata appear together. Owner and group are set before the
mode, because `chown` clears setuid and setgid. A directory's mtime is set
after everything inside it is written, deepest directories first, because
writing into a directory changes its mtime.

The receiver never follows a symlink that already exists in the destination
while it writes. Each path is resolved one component at a time with `openat`
and `O_NOFOLLOW`, so a link in the destination cannot redirect a write outside
it. Owners, permissions, and mtimes are set the same way, never through a
link: an entry swapped for a symlink after it was compared fails, rather than
have a file outside changed. A hard link is another matter: an entry swapped
for a hard link to a file outside has that file's attributes set, as a hard
link is that file. Linux refuses to make a hard link to a file one does not
own, where `fs.protected_hardlinks` is on, as most distributions have it;
macOS has no such guard.

If Ferry lacks the privilege to set something, it skips that item and warns,
where rsync stays silent. Examples: a user who is not root cannot set another
user as owner, cannot set a group they do not belong to, cannot set the
group, permissions, or mtime of an entry another user owns, and cannot
create device files; root cannot set an owner where it is squashed, as on
NFS; and FAT keeps no permissions. The file itself is still transferred.

### Two commands, `copy` and `sync`, in rsync's notation

Ferry has its own CLI, not an rsync-compatible one, in the way ripgrep relates
to grep. Instead of rsync's `--delete`, the choice is the command:

| Command | Makes DESTINATION | As rsync |
|---|---|---|
| `ferry copy SOURCE DESTINATION` | hold everything in SOURCE, keeping anything else it has | `rsync -a SOURCE DESTINATION` |
| `ferry sync SOURCE DESTINATION` | the same as SOURCE, deleting anything else it has | `rsync -a --delete SOURCE DESTINATION` |

SOURCE and DESTINATION are read as rsync reads them, a trailing slash and
all, decided on 2026-11-02:

- **SOURCE without one is copied as itself:** from `data` to `backup`,
  `data/x` becomes `backup/data/x`, and `sync` deletes only in
  `backup/data`. A symlink is copied as one.
- **SOURCE with one is its contents:** from `data/`, `data/x` becomes
  `backup/x`, and `sync` makes `backup` itself the same as `data`.
- **DESTINATION with one is a directory:** a file copied onto `new/` goes
  into it, made if it is not there.

Until then, Ferry took every SOURCE as its contents, and a slash on either
side meant nothing, so that a slash added or dropped by mistake, as tab
completion adds one, changed nothing. But users come from rsync, and know
its notation: a `sync` written from its habit, as `ferry sync data
/mnt/backup`, meant to put `data` in `/mnt/backup`, then made `/mnt/backup`
the same as `data`, deleting everything else in it. Now the slash a tab
completes does what it does to rsync. What `sync` asks about first, `/` and
a home directory, it asks about where it would delete: `ferry sync data ~`
deletes only in `~/data`, and is not asked about.

Each command takes one SOURCE.

### A watch: `--watch SECONDS`, round after round

Decided on 2026-11-03, in place of the non-goal it was: `copy` and `sync`
keep watching SOURCE with `--watch SECONDS`, and transfer again as it
changes, one way still, until stopped, or a round fails; see
[Watching](../cli.md#watching).

- **A round is a transfer.** Each lists SOURCE whole and compares it with
  DESTINATION, as without `--watch`, so a round is as correct as a
  transfer, and a change missed is carried over by the next round any
  change starts. What is made ready once stays, each host's SSH connection
  among them; each round's servers are new.
- **Events first, a rescan where there are none.** A watcher where SOURCE
  is is told of each change by the system, and a round comes at the first
  point, each SECONDS from the end of the round before, at which something
  changed; 0 at once. Where changes cannot all be seen, as on a network
  filesystem, which says nothing of what another machine changes, every
  point is a round.
- **One SSH connection still, and a drop fails the watch**, as it does a
  transfer: nothing logs in again.

Why so, of the ways weighed:

- **Events, and a rescan only where there are none,** as Ferry is used
  both to edit here and copy onto a cluster, where a change should go at
  once, and to bring home what machines on a cluster write, onto a network
  filesystem whose changes made elsewhere no event says. Rescanning alone
  would have served both, more slowly, and with a load on such a
  filesystem's metadata server each round, whatever changed.
- **A whole round on each change, not only what changed:** a round is
  then a transfer, as correct as one, and an event missed, as a change made
  through `mmap`, which inotify does not report, is carried over by the
  next round any change starts. Comparing only what changed is a
  [future improvement](future.md#a-watch-that-compares-only-what-changed).
  So no full round comes on time where events are trusted: Apple's guide
  to FSEvents, and Syncthing's, advise one now and then, for an event
  missed that a later one would not make up for.
- **What stays between rounds is what was made ready once,** not the
  servers: logging in each round would cost a session each, 10 to 16 s on
  nano4, and an OTP; servers kept across rounds would need messages to
  start a round again, and their state put back. The watcher is a server
  of a third role, which a host's monitor starts as it starts the others,
  so that a round stays a transfer.
- **SECONDS says when a round may come,** events gathered in between, with
  no default: `--watch 0` is at once.

How others do it:

| Tool | What tells it of a change | Then |
|---|---|---|
| lsyncd | inotify, or fsevents | events gathered for `delay` seconds, or 1000 of them, then rsync; a whole rsync at its start |
| Mutagen | macOS: one recursive watch on the root; Linux: a poll, every 10 s by default, with a few inotify watches on what changed last; polling where native watching fails | not said |
| Syncthing | a filesystem watcher, and a whole scan every hour | changes gathered for 10 s before a scan, deletions a minute more; a whole scan kept on beside the watcher, which may miss a change |

From [lsyncd](https://lsyncd.github.io/lsyncd/manual/config/layer4/),
[Mutagen](https://mutagen.io/documentation/synchronization/watching/) and
[Syncthing](https://docs.syncthing.net/users/syncing.html)'s documents, as
of 2026-11-03. inotify, by
[inotify(7)](https://man7.org/linux/man-pages/man7/inotify.7.html), does
not catch what another machine changes on a network filesystem, needs a
watch for each directory, and says when its queue overflowed, events lost;
FSEvents, by Apple's 2012 guide, watches a tree with one, and says when a
directory must be scanned again. A round comes for either.

Measured on 2026-11-03, a release build, a new file in SOURCE each second,
from writing it to the end of the round that copied it, by
`.scratch/watch-measure/measure.py`, trees of 1-byte files, ten a
directory:

| Files | Here to here, ext4, cache warm | Here to fatcat, very busy |
|---|---|---|
| 1 | 0.12 s | 1.4 s, up to 5.3 |
| 10,000 | 0.20 s | 2.9 s, up to 9.8 |
| 100,000 | 0.31 s | 2.8 s, up to 7.9 |

0.05 s of each is the watcher gathering what changed. fatcat's load was
about 45 on 56 cores, and a one-shot `sync` of one file there took 0.8 to
4.4 s meanwhile: those say how busy it was, not what a round costs. The
watcher watched 100,000 files in 10,000 directories 0.19 s after the watch
started, here. nano4 was not measured, as a new connection there needs an
OTP.

### Names are looked up with `getent` on Linux

Linux releases are static musl builds, which cannot see LDAP or SSSD accounts,
so owners and groups are mapped by name through the system's `getent`; see
[Static musl builds on Linux](architecture.md#names-are-looked-up-with-getent).

## Proposed

### Equivalents for common rsync invocations

Common rsync invocations need a documented equivalent. If drop-in
compatibility turns out to matter, a compatibility shim can be added later.

### Behaviour of `-a` metadata

- **`-a` is the default.** Ferry preserves everything above without a flag.
- **Owner and group are mapped by name, as in rsync.** The manifest carries
  numeric IDs; before the first entry that uses an ID, the Source sends its
  name, once. The Destination maps each name to its own ID; an unknown name
  keeps its number. `--numeric-ids` sends no names. IDs 0 are never mapped.
- **What cannot be set is not a difference.** An owner this process cannot
  set, or the permissions or mtime of an entry another user owns. Otherwise
  every such entry would look changed on every run.
- **Privilege warnings are summarised.** Without root, every file may fail to
  keep its owner, so one warning per file would bury everything else. Ferry
  reports one warning per kind, with a count and a few example paths: an
  owner, permissions, or an mtime that could not be set, setuid or setgid
  taken away because the owner they run as could not be set, and sockets
  and devices that could not be created.
  Listing every path with `--verbose` is still to come.
- **Device numbers are copied as they are.** Major and minor numbers are
  encoded differently on Linux and macOS, so a device file copied between them
  is unlikely to be meaningful.

### Behaviour of `ferry sync`

**Built as described.**

- **Deletion runs during the transfer, a directory at a time,** as rsync's
  does by default. A name the Source lists but cannot read is still in the
  manifest, as unreadable, and the Destination leaves what it has of that
  name as it is: a read error on the source never makes a file look extra.
  rsync instead stops deleting altogether after an I/O error, since it does
  not know which name it lost. A transfer that stops partway may leave the Destination
  with less than it had; running it again completes it.
- **Extra files are found during the transfer, one directory at a time.** When
  the Destination has a directory's complete listing from the manifest, it
  reads its own copy of that directory and records the entries the Source
  does not have, and deletes them then, before anything of that directory
  is made, keeping nothing of it.
- **`ferry sync --dry-run` lists what would be deleted**, as well as what
  would be transferred, in manifest order. What a run would keep, or fail,
  a dry run warns of, or fails, the same, and exits with the same status, as
  rsync's does, as far as it can be known without changing anything.
- **SOURCE and DESTINATION may not overlap.** Each server tells the client
  what its root is, as its kernel knows it: its device and inode, and those
  of each directory above it. A DESTINATION that is SOURCE, is inside it, or
  holds it is refused before anything changes, for `copy` and `sync` alike,
  and in a dry run too: syncing a directory into one it holds would delete
  it. The same is checked as the transfer goes, so that a mount that makes
  one root appear inside the other stops the transfer: the Source's scan
  never goes into the Destination's root, nor, where it is yet to be made,
  into the directory it goes in, and the Destination never goes
  into the Source's root, nor deletes it or a directory above it. Devices
  and inodes are compared only when both servers run on the same kernel.
- **Two hosts that share a NAS over NFS are checked the same, on Linux.**
  Where the two sides are at different places, each server also says what
  NFS knows its root, and each directory above it, by: its inode and its
  file handle, which `name_to_handle_at` gives anyone, the same on every
  client of an export, and never another file's, nor the same name's once
  it is made again. An inode alone does not do, as the root of every Btrfs
  subvolume has the same, nor does the filesystem's ID, which is 0 on NFS. A
  client keeps for a while what a name was, so each directory is asked for
  anew, from the top, before the next is looked up in it, or another
  host's change would be missed. During the transfer, a handle is asked for
  only of a directory whose inode is one looked for. Where both roots are on
  NFS and a handle cannot be had, `sync` warns, once, and goes on, as most
  such roots are apart. Not caught: other network filesystems, whose handles
  are their kernel's own or not had; macOS, which has no such call; a host
  that is the NAS itself, whose files are not on NFS there; and one
  directory through two exports, as the handle holds the export's ID. That
  ID may be set by hand, `fsid=`, and two NAS given the same may have one
  handle for the two exported directories themselves, which are then refused
  though they are apart.
- **A DESTINATION that sync would empty by mistake is asked about.** `sync`
  into `/`, into a home directory, or into a directory that holds one, such
  as `host:` alone, asks first; without a terminal it is refused unless
  given `--allow-dangerous-destination`. `--yes` does not agree to it. A dry
  run only warns. `copy` deletes nothing, and is not asked.
- Deletion follows the same symlink rule as writing: it never follows a link
  out of the destination.
- **Deletion goes into mount points, as rsync's does, unless `-x`.** An
  extra directory that is a mount point, or holds one, is deleted with what
  the other filesystem holds. With `-x`, nothing is deleted in a directory
  on another filesystem than the Destination's root, nor such a directory;
  one that holds such a directory is kept, with it, and the rest of it
  deleted, with a warning. The scan stops at a mount point under `-x` too,
  sending the mount point but not what it holds, as rsync's `-x` does.

### Later, with room left for them in the design

- hardlinks (rsync `-H`)
- sparse files (rsync `-S`)
- xattrs (rsync `-X`)
- `--verify`, re-reading each written file from disk, for errors in the disk
  or filesystem, at the cost of reading everything twice
- `--fsync`, syncing what is written, so that a power loss soon after loses
  nothing: taken now, and refused until it is built; see
  [Future improvements](future.md#syncing-what-is-written-fsync)

### Not planned

ACLs (rsync `-A`), atime (`-U`), creation time (`-N`), and file flags. POSIX
ACLs and macOS or NFSv4 ACLs do not map onto each other.

### Scope: one-way only

Ferry makes the destination match the source. These are non-goals:

- two-way sync (the domain of unison and Syncthing); `--watch` is one way
  only, DESTINATION made to match SOURCE as it changes
- an atomic switch of the whole destination tree
- resuming a partly transferred file: an interrupted file is sent again from
  the start. This may be revisited if it is needed.
- delta transfer: a changed file is sent whole, as with rsync's `--whole-file`.

## Open questions

1. **Typical workload.** How many files, what size distribution, and over what
   network: LAN, across data centres, or between clusters such as NCHC?
2. **Where rsync hurts in practice.** Is it a huge number of files taking a
   long time, or large files not filling the bandwidth?
