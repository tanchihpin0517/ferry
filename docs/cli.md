# Ferry CLI

[中文](cli.zh-TW.md)

How the `ferry` command behaves today. The [design](design/overview.md)
describes where it is going, and [TODO.md](../TODO.md) the order the rest is
built in. Anything not described here is not built yet.

## Synopsis

```text
ferry copy [OPTIONS] SOURCE DESTINATION
ferry sync [OPTIONS] SOURCE DESTINATION
ferry test [OPTIONS] SOURCE DESTINATION
ferry update [--check | --version VERSION]
```

| Command | Makes DESTINATION |
|---|---|
| `copy` | hold everything in SOURCE, keeping anything else it has, as `rsync -a SOURCE DESTINATION` |
| `sync` | the same as SOURCE, deleting anything else it has, as `rsync -a --delete SOURCE DESTINATION` |

A trailing slash means what it means to rsync. On SOURCE:

- **Without one**, SOURCE is copied as itself: from `data` to `backup`,
  `data/x` becomes `backup/data/x`. A directory goes into DESTINATION, which
  is made if it is not there; `sync` then deletes only in `backup/data`,
  and leaves what else `backup` has. A symlink is copied as a symlink, even
  one to a directory.
- **With one**, or ending with `/.`, or `.` or `..` itself, SOURCE's
  contents are copied into DESTINATION itself: from `data/` to `backup`,
  `data/x` becomes `backup/x`, and `sync` makes `backup` the same as `data`,
  deleting anything else it has. A symlink to a directory is gone into.

On DESTINATION, a trailing slash says it is a directory: a file copied onto
`new/`, where there is nothing yet, goes into a new directory `new`, as
`new/NAME`, and onto `file/`, where `file` is a file, is refused. Without
one, a file copied where there is nothing, or onto another file, takes
DESTINATION's name.

A slash is easy to add or drop by mistake, as tab completion adds one after
a directory's name: `ferry sync data/ backup`, where `ferry sync data backup`
was meant, deletes everything in `backup` that `data` does not have, as
rsync's would. `sync` asks first only where DESTINATION is `/`, a home
directory, or a directory that holds one; see below.

`copy` copies what `rsync -a` does: regular files, directories, symlinks,
FIFOs, sockets, and devices, with their permissions (setuid, setgid, and
sticky included), mtimes to the nanosecond, and owners. `sync` does the same,
and then deletes from DESTINATION whatever SOURCE does not have.

Each file is written where nothing sees it, checked against the source's
BLAKE3 hash, and only then given its name, so a file at its final name is
always complete: on Linux, where the filesystem can, it has no name until
then; elsewhere, as on macOS or NFS, it is written to a temporary name beside
it, and renamed into place. A symlink, file, or empty directory where a
directory or file belongs is replaced. A directory with anything in it, where
a file belongs, is left alone by `copy`: that file fails, and the rest is
copied, and a dry run says the same. `sync` removes the directory, with all
it holds, and a dry run lists it as `deleting name/`.

SOURCE and DESTINATION themselves are looked at first, before anything
changes. `sync` works only from a directory into a directory, or into a
DESTINATION that is not there yet; a file is refused, with a pointer to
`copy`, and so is a symlink named without a trailing slash, with a pointer
to the slash, where rsync's copies either into DESTINATION and deletes
nothing. `copy` refuses a directory onto anything but a directory, and
copies a file onto a directory, or onto DESTINATION ending with `/`, into
it, as `DESTINATION/NAME`, as rsync does.

SOURCE and DESTINATION may not overlap. A DESTINATION that is SOURCE, is
inside it, or holds it is refused, for `copy` and `sync` alike, and in a dry
run too: `ferry sync a/sub/ a` would delete the Source, and `ferry copy a/
a/sub` copy it into itself. The two are compared as their kernel knows them,
by device and inode, so a symlink or another spelling of the same directory
is refused as well. The check is made again as the transfer goes, so that a
mount that makes one appear inside the other stops it.

Two hosts that share a NAS over NFS are checked the same, both on Linux:
`ferry sync a:/nas/project/ b:/nas` is refused, wherever each has the NAS
mounted. The two are compared there by their inodes and NFS file handles,
which are the same on both. Where both are on NFS and a handle cannot be
had, as from an old kernel, `sync` warns, and goes on. An overlap of two
hosts is not caught:

- on any other network filesystem, such as SMB, Lustre or WekaFS;
- where either host runs macOS;
- where one of the two hosts is the NAS itself, which has the files on its
  own disk, not over NFS;
- where the two mount the same files through different exports.

Nor is a directory inside SOURCE that is mounted in DESTINATION, on one
machine or two: `sync` deletes in it as in any other. The other way round,
two NAS whose exports were given the same number, `fsid=` in
`/etc/exports`, may be taken for one where SOURCE or DESTINATION is the
exported directory itself: name a directory in it instead.

`sync` asks before it deletes in `/`, in a home directory, or in a directory
that holds one, such as `/home`, or `host:` alone, which is the home
directory on `host`: easy to name by mistake, and a sync there deletes
everything SOURCE does not have. Without a terminal to ask on, it is
refused unless given `--allow-dangerous-destination`; `--yes` does not agree
to it. A dry run only warns. `copy` deletes nothing, and is not asked about.
A mount point, such as `/mnt/backup`, is not asked about either. What is
asked about is where `sync` deletes: `ferry sync data/ ~` is, and `ferry
sync data ~`, which deletes only in `~/data`, is not.

`sync` deletes as it goes, a directory at a time, as soon as it has compared
it, as rsync does by default. What SOURCE lists but cannot read is still in
its listing, as unreadable: DESTINATION's entry of that name is left as it
is, neither copied over nor deleted, and the path is reported. A directory
SOURCE cannot list has nothing listed, so nothing in it is deleted either.
Nor is anything in DESTINATION that Ferry cannot look at, as where a network
filesystem fails for a moment, and so cannot tell whether the rules or `-x`
keep it: it stays, with the directories that hold it, and is reported, and
the exit status is 23.

A transfer that stops partway may so leave DESTINATION with less than it
had: what was deleted, and not yet what replaces it, as when a file moved
from a directory compared early to one compared late. SOURCE is never
changed; running `sync` again completes it.

Deleting never follows a symlink: a link is deleted, not what it points to.

A file is read up to the size it had when it was opened, as rsync does: what
it gains while it is read is left for the next run, which finds it changed.
One changed in place while it is read, keeping its size, is found changed by
the next run only if its mtime moved by more than `--modify-window`: by
default, a change within the same second as the mtime it had when it was
opened goes unnoticed, and the copy keeps what was read, old and new
together, as rsync's does; `--modify-window -1` compares nanoseconds. One
that shrinks while it is read, or whose reading fails, fails;
nothing is sent again. Each entry that fails is reported as it fails, and
the copy ends with a count of them and exit status 23, as rsync's partial
transfer:

```text
ferry: cannot copy notes.txt: a directory that is not empty is where this belongs
ferry: 1 entry could not be copied
```

A path said, of what could not be read, copied or deleted, or of what is
warned of, is from the transfer's root, as a dry run lists it: from SOURCE
`docs`, without a trailing slash, the line above says `docs/notes.txt`; from
`docs/`, `notes.txt`.

Owners are mapped by name, as in rsync: the source sends the name of each
user and group ID it uses, once, and the destination gives the entry the ID
that name has there. A name that does not exist there, or one that was not
sent, keeps its number; `--numeric-ids` keeps every number. User and group 0
are never mapped: root is root everywhere. On Linux, names are looked up with
the system's `getent`, so accounts in LDAP or SSSD are found.

Without root, a process can give an entry only its own user, and only a group
it belongs to. Whatever else it cannot set, it leaves, without a word, as
rsync does: copying to a host as another user, without root, makes the files
that user's, with the source's group where the user belongs to it, and that
user's own group otherwise.

To keep every owner on a host, log in as root, or pass `--remote-sudo`: log in
as yourself, and the server on the host runs as root through `sudo`. Probing
and installing stay the login user's, so Ferry is installed in their home as
usual. If `sudo` needs a password, Ferry asks for it here, once a host,
without showing it, or takes it from `FERRY_SUDO_PASSWORD`; checks it on the
host; and gives it to each server's `sudo` on standard input (`sudo -k -S`),
so it is never on a command line. This machine's side is not affected: run
`sudo ferry` for that. A host whose sudo sets `requiretty` cannot be used so.

What is sent is compressed with zstd: the files' bytes in chunks of up to
2 MiB, each on its own, so that small files next to each other compress
together, and a large file a piece at a time; the list of files, and the
rest, each as one stream. A chunk that does not shrink, such as one of
already compressed data, is sent as it is. The level is 1, the fastest;
`--compress-level` sets another, and `--no-compress` sends everything as it
is. Between two sides on this machine, where nothing crosses a network,
nothing is compressed, unless `--compress-level` asks for it.

Ferry does not `fsync` what it writes, as rsync does not unless given
`--fsync`: the system writes it to storage when it will, on Linux by default
within about half a minute. A power loss, or a crash of the system, soon
after a transfer may lose what it wrote: a file at its name may be empty, or
hold only part of its content, with the old one it replaced gone too. Ferry
stopping, however it stops, loses nothing so: what it wrote is in the
system's cache. On NFS, closing a file waits for the server to store it,
and a file that fails to close, as on a full drive there, fails, as
rsync's does; an error met writing back later, as a failing disk, goes
unseen, and the file is counted copied. Where a power loss right after
must not lose it, run `sync` on the Destination's machine after the
transfer: on Linux, it waits until everything is on storage. `--fsync` is
not built yet, and is refused.

On Ctrl-C, or `SIGTERM` or `SIGHUP`, Ferry stops: each server, on this
machine and on each host, is told to, removes the temporary files of files
not finished, gives the directories it made writable to work in, which their
owner may not write in, the permissions they had, and ends, and Ferry waits
for them, saying what it still waits
for once that takes over a second, and how each looks from outside; a
second Ctrl-C within 3 seconds stops at once, and a later one says again
what it waits for. The `ssh` Ferry started to hold each SSH connection is
then ended, as it is when the transfer fails, as when the Source fails or a
connection drops. When Ferry is killed with `SIGKILL`, the servers stop and
clean up all the same, finding Ferry gone, at once on this machine, and on a
host once its connection ends, or within 30 seconds of silence; only the
`ssh` holding the connection stays. Files already in place are
complete, so the next run sends only what is missing. A server that is
stopped, as by Ctrl-Z or `SIGSTOP`, is said to be, and waited for.

Only the server at DESTINATION itself killed outright, with no chance to
clean up, can leave something behind: by `SIGKILL`, as from the system out
of memory, by the machine going down, or by a second Ctrl-C within 3
seconds of the first. A file still being written without a name goes with
it. What may stay is a temporary file, beside the one it was for, named
`.NAME.ferry-` and 16 hexadecimal digits, or, for a long name, `.ferry-` and
the digits:

- on Linux, where files are written without a name, only as one replaces
  what is there, or a symlink or special file is made: it has the temporary
  name for the moment before it is renamed, and its content is whole, and so
  is what it was to replace, but for what the machine, going down, had not
  yet put on storage;
- where files are written under a temporary name, as on macOS or NFS, each
  file being written, in part.

The next `sync` deletes them, as it does whatever SOURCE does not have,
unless a rule leaves them out. `copy`, which deletes nothing, leaves them:
it cannot tell them from those of another Ferry at work there. To remove
them by hand, make sure no Ferry is writing to DESTINATION, list them, look
at the list, and then run the same with `-delete` at its end:

```sh
find DESTINATION -name '.*ferry-????????????????'
```

A directory Ferry made writable to work in may stay so too; the next run
that goes into it gives it SOURCE's permissions.

Sockets and devices that cannot be created without privilege are left out,
with a warning once, a count, and a few of the paths:

```text
ferry: warning: 2 entries were not created: creating sockets and devices needs privilege (dev/null, run/app.sock)
```

So, one warning per kind, are an owner, permissions, or an mtime that could
not be set, as on an entry another user owns, where root is squashed, or on
FAT, or an owner with no ID here, as in a container: the entry is still
copied. An entry whose owner root could not set loses its setuid bit, and
one whose group it could not set, its setgid bit, with a warning of its own:
it would otherwise run as root here, which the Source never let it. rsync
then leaves the permissions and mtime unset altogether. What cannot be set
is not counted as a difference, so it does not make an entry look changed on
every run.

```text
ferry copy --dry-run ./data ./backup
ferry copy --dry-run ./data workbox:/scratch
ferry copy --dry-run ./data/ me@workbox:data
```

## Locations

A location is a local path or a path on a host, written as scp and rsync write
it:

| Written as | Means |
|---|---|
| `path`, `./path`, `/abs/path` | a local path |
| `host:path`, `user@host:path` | `path` on `host`, over SSH |
| `[address]:path`, `user@[address]:path` | `path` on the host at an IPv6 address, as scp and rsync write it |
| `host:` | the home directory on `host`, which `sync` asks about first |
| `host:relative` | `relative` to the home directory on `host` |
| `host:~` | the home directory on `host`, as its shell reads `~`: the path `$HOME` there. As SOURCE, without a trailing slash, it is the directory itself, copied into DESTINATION by its name, as any path is; `host:~/` is its contents, as `host:` is |
| `host:~/relative` | the same as `host:relative` |
| `host:./~/relative` | a directory named `~` in the home directory on `host` |

A colon before the first `/` makes the part before it a host. A local path with
such a colon, like `a:b`, is written `./a:b`. Another user's home directory,
`host:~user/path`, is not read yet, and is refused: write the path in full.
A local `~` is your shell's to expand, as it does before Ferry sees it. A host cannot start with `-`,
so it can never be read as an option to `ssh`. `host`
is anything `ssh` accepts, including a `Host` alias from `~/.ssh/config`.

Either SOURCE or DESTINATION, or both, may be on a host: copying to one is a
push, from one a pull, and between two, remote to remote, the data passing
through this machine. Whatever the sides, `ferry` itself prints what goes
wrong on either of them, so a pull reports what the host could not read, as a
push does.

## What is compared

SOURCE is a directory, a file, or a symlink. What it is compared with is
where it goes, as a trailing slash says: `ferry copy ./data ./backup`
compares `./data/x` with `./backup/data/x`, and `ferry copy ./data/
./backup` with `./backup/x`. A file is compared with what it goes onto.

A symlink named as SOURCE is followed only where it ends with a slash, and
points to a directory, as rsync goes into `SOURCE/`; otherwise it is copied
as a symlink, as rsync copies one. No other symlink is followed: a link inside
SOURCE is an entry of its own, compared as a link. A link inside DESTINATION is
never followed either, so nothing under a path through a link counts as
present. DESTINATION itself, a symlink to a directory, is gone into; a
symlink to anything else is replaced, as rsync does, and what it points to
is left as it is.

An entry is listed when DESTINATION lacks it, or has something different:

| SOURCE has | Its content is unchanged when DESTINATION has |
|---|---|
| a file | a file of the same size and mtime |
| a directory | a directory |
| a symlink | a symlink with the same target |
| a FIFO or a socket | the same kind |
| a device | a device of the same kind and number |

Files are compared as rsync's quick check compares them: by size and mtime,
without reading their content. mtimes are compared in whole seconds by
default, as in rsync, because some filesystems and tools keep coarser times
than others: FAT keeps 2 seconds, HFS+ 1 second, and some copies drop the
nanoseconds. Comparing nanoseconds there would list the same unchanged files
on every run. `--modify-window` changes this.

An entry whose content is unchanged is still listed if its permissions, or an
owner Ferry could set, differ; a copy then sets them without sending any
content. A directory, symlink, or special file whose mtime alone differs is
not listed, but a copy sets its mtime. A directory's contents are compared
entry by entry, so an unchanged directory can still have changed entries
listed under it.

## What is left out

`--exclude`, `--include`, `--exclude-from` and `--include-from` give rules,
as rsync's do, which match as rsync's match, decided on 2026-11-02:

- **Each entry is matched by its path from the transfer's root,** as a dry
  run lists it: for SOURCE without a trailing slash, its name first, as
  `data/sub/x`, and SOURCE itself as `data`, which a rule may leave out
  whole; with one, from inside SOURCE, as `sub/x`, the root never matched.
- **The rules are tried in the order given,** across the four options, and
  the first that matches an entry says whether it is left out; none, and it
  is not.
- **A pattern without a `/` matches a name at any depth:** `build` leaves
  out `build` and `a/build`, not `buildfile`. One that starts with `/`
  matches from the transfer's root. One with a `/` elsewhere, or a `**`,
  matches the end of a path, from the start of a name, at any depth:
  `sub/foo` matches `a/sub/foo` too, not `xsub/foo`, where `.gitignore`
  would match it from its own directory alone. One that ends with `/`
  matches only a directory, never a symlink to one.
- **Wildcards:** `*` matches anything but `/`; `**` anything; `?` one byte
  but `/`; `[...]` one of a set, and `[!...]` or `[^...]` one not in it,
  with ranges and classes such as `[[:digit:]]`; `\` takes the next byte as
  it is; `dir/***` matches `dir` and all under it.
- **A directory left out is not gone into,** so no rule after it matches
  what it holds: `--include='*/' --include='*.c' --exclude='*'` copies the
  `.c` files at any depth, with the directories that hold them, where
  without `--include='*/'` it copies nothing.
- **A pattern that starts with `- ` or `+ `** is an exclude, or an include,
  whatever the option.
- **A file of rules**, or standard input for `-`, has one a line: lines
  that start with `#` or `;` are comments, blank lines are left out, a
  carriage return before the newline is dropped, and spaces are kept.
- **A path a dry run lists** is from the same root as a rule: with a `/`
  before it, as `/data/sub/stale/`, it matches that entry alone, where as
  it is, with a `/` in it, it matches its like at any depth too. A listing
  of `-0`, whose lines start with `+ ` or `- `, reads otherwise as rules:
  there `-` is what a run would delete.

`sync` deletes none of what the rules leave out: what DESTINATION has that
they match stays, and so does a directory that holds such, though the rest
of what it holds is deleted, which a warning says; a file of SOURCE where
DESTINATION has such a directory fails. `--delete-excluded` deletes it all,
as rsync's does; `copy`, which deletes nothing, refuses it. A dry run warns
and fails as the run would, lists none of what is left out, nor the
directory that stays, but what in it would go, and counts what a run would
delete.

Refused before anything happens, with status 2: a pattern no path can
match, one with an empty part, or `.` or `..` for one, such as `./build`
or `a//b`, which rsync takes and matches nothing with, so that what it was
to keep from `sync` would be deleted; and `!`, which in rsync clears the
rules before it, not built yet. A file of rules that cannot be read fails,
with status 1.

rsync's `--filter`, its merge files and `-F`'s `.rsync-filter`, and `-C`
are not built.

## Options

`copy` and `sync` take the same options.

| Option | Effect |
|---|---|
| `-n`, `--dry-run` | List what would be transferred, without copying anything |
| `-0`, `--null` | With `--dry-run`, list each entry as `+ PATH`, or `- PATH` to delete, its bytes as they are, ending in a NUL: for a script |
| `--watch SECONDS` | Keep watching SOURCE, and transfer again as it changes, a round at most every SECONDS, until Ctrl-C or a round that fails; see [Watching](#watching). rsync has no such option |
| `--compress-level LEVEL` | Compress at this zstd level, from 1 to 19; 1 unless given. Given, a copy between two sides on this machine compresses too, which otherwise it does not |
| `--no-compress` | Send without compressing. Saves CPU on a network fast enough not to need it |
| `--progress` | Show progress and a summary even when standard error is not a terminal; on a terminal they are shown anyway |
| `--no-ui` | On a terminal, show the progress line instead of the dashboard |
| `--profile` | Before the summary, say where the threads of the client and of each server spent their time: which side, and which stage, held the transfer back. See [profiling](design/profiling.md) |
| `--profile-file FILE` | Also write where the threads of the client and of each server spent their time to `FILE`, as JSON, with each state's histogram. See [profiling](design/profiling.md) |
| `--fsync` | Not built yet: refused, with exit status 2. Ferry does not `fsync` what it writes; see [Synopsis](#synopsis) |
| `--no-fsync` | Does nothing, as nothing is fsynced: taken so that a command line written for Ferry 0.16 or before, which synced unless given it, still runs. rsync has no such option |
| `--numeric-ids` | Keep owners' numeric user and group IDs, instead of mapping them by name. As rsync's option of the same name |
| `-x`, `--one-file-system` | Stay on the filesystem each root is on. The scan goes into no directory on another, a mount point: the mount point is copied, as a directory, but not what it holds, and what the Destination has in it is left as it is. `sync` deletes nothing in a directory on another filesystem than the Destination's root, nor such a directory; one that holds such a directory is kept, with it, and the rest of what it holds is deleted, which a warning says, a dry run's as a run's. Without `-x`, both go into mount points, as rsync's do. As rsync's `-x`, given once. rsync's `-xx`, which leaves mount points out altogether, so that `sync` deletes what the Destination has at their names, is not built: `-x` given twice is refused |
| `--modify-window SECONDS` | Count mtimes up to `SECONDS` apart as the same. `0`, the default, compares whole seconds; `2` suits FAT; `-1` compares nanoseconds too; no other negative number is taken. As rsync's option of the same name |
| `-y`, `--yes` | Agree without asking to install Ferry on a host |
| `--exclude PATTERN` | Leave out what PATTERN matches: neither copied nor, by `sync`, deleted. Each `--exclude`, `--include`, `--exclude-from` and `--include-from` is a rule, or rules, tried in the order given; see [What is left out](#what-is-left-out) |
| `--include PATTERN` | Copy what PATTERN matches, though a rule after it leaves it out |
| `--exclude-from FILE` | Leave out what the patterns in FILE match, a line each; `-` reads standard input |
| `--include-from FILE` | Copy what the patterns in FILE match |
| `--delete-excluded` | With `sync`, delete from DESTINATION what the rules leave out too, as rsync's does. Refused with `copy` |
| `--allow-dangerous-destination` | Sync into DESTINATION without asking, even when it is `/`, a home directory, or a directory that holds one, such as `host:` alone; see [Synopsis](#synopsis). `--yes` does not agree to this |
| `--remote-sudo` | Run Ferry on a host as root, through `sudo`, so that it can keep every owner. As rsync's `--rsync-path="sudo rsync"`; see below |
| `--cpus N\|all` | Run on at most N cores of each machine, the client's and each host's, or on all of them; see [Cores](#cores). Default: 8 |
| `--listers N` | List, and compare, N directories at once on each side, from 1 to 64, rather than one: where each listing is a round trip, as on NFS, a tree of many small directories is gone through faster. A dry run then lists in no fixed order. Not for a first copy from a spinning disk, whose small files are then read from places far apart; see [pipeline](design/pipeline.md#1-scan). Default: 1 |
| `--remote-ferry PATH` | Run the Ferry binary at `PATH` on the host, instead of the build Ferry installs. `PATH` is relative to the home directory on the host unless it is absolute |
| `--remote-join` | Have each connection to a host's monitor, its servers' control connections among them, and the stream join it by running Ferry there, through the shell on the host, rather than reach it through SSH: for a host whose `sshd` forwards neither to a Unix socket nor to a port (`AllowStreamLocalForwarding no` and `AllowTcpForwarding no`). Where it forwards to a port only, Ferry reaches one on loopback without this. Each such connection costs a session, and a program the shell's startup files leave running may write into it; see [architecture](design/architecture.md#connections) |
| `-h`, `--help` | Print help; `--help` prints more than `-h` |
| `-V`, `--version` | Print the version |

## Output

`--dry-run` writes one entry per line to standard output, in a fixed order:
the root first, then each directory's entries sorted by name, depth first.
On a terminal, where the dashboard shows the run, the listing is not
written there, so that thousands of lines do not flood it: the dashboard
counts them and shows the latest few, and the end says how many there were.
Redirect standard output to see them, as with `> file` or `| less`, or pass
`--no-ui` to have them written to the terminal as they come.

- A directory ends with `/`.
- Paths are from the transfer's root, as rsync's dry run lists them: for a
  SOURCE that names a directory, without a trailing slash, each starts with
  its name and `/`, the root its name and `/`; for one that names a file or
  a symlink, the root is its name; with a slash, they are from inside
  SOURCE, the root `.`. Bytes that a terminal would act on, such as
  a newline or ESC, and bytes that are not UTF-8, are written as `\#` and
  three octal digits, as rsync writes them, and so is a name's first byte
  where the name starts with `deleting `, so that no name can forge a line.
  `-0` lists each entry as `+ PATH` or `- PATH` and a NUL instead, with its
  bytes as they are.
- A reader that stops early, as `head` does, ends the listing quietly, with
  status 0.

```text
$ ferry copy --dry-run ./data/ ./backup
.
a.txt
link
sub/
sub/b.txt
$ ferry copy --dry-run ./data ./backup
data/
data/a.txt
data/link
data/sub/
data/sub/b.txt
```

`sync --dry-run` also lists what it would delete, as `deleting path`, each
directory's extras before its other entries, in the order a run takes:
a run deletes what a directory has extra before it copies anything into it,
as rsync does, so that nothing it copies is ever taken for extra:

```text
$ ferry sync --dry-run ./data/ ./backup
deleting old.txt
deleting sub/stale/
```

A directory it would delete is listed alone, not what it holds, but the
summary counts all of it: to count, the dry run goes into each directory a
run would delete, as rsync's dry run does, which on a large tree takes
time. Where a directory would stay, as it holds what the rules leave out,
or, with `-x`, another filesystem, the dry run says so, as the run would,
and lists what in it would go instead: `deleting old/gone.txt`. A directory
it may not read counts as one, as only a run lets its owner in, and is
taken to go.

The exit status is the one the run would have, as far as it can be known
without changing anything: an entry that would fail, as a file where a
directory stays, is said, and not listed, and the dry run exits with 23.
What only trying finds, as a permission refused, a drive full, or, without
`-x`, a mount point where something is to be deleted or replaced, which the
system does not let go of, it does not say, as rsync's dry run does not; of a
mount point in a file's way with anything in it, `copy`'s says that it is not
empty, where the run says that it is busy. And listing what would go of a
directory that stays may take temporary files, where a run deletes as it
goes: past 64 MiB of names, in `TMPDIR`, without which the dry run stops, and
exits with 1.

An unchanged tree prints nothing.

On a terminal, a transfer shows a dashboard, a full screen that updates in
place: how far it has got, with the time left; the counts; each SSH
connection's rate and how long ago anything came on it; how full the queue
before each stage of the pipeline is, and which stage holds the others back;
for `sync`, how many entries it deleted, and the latest of what it deleted;
and the latest warnings. Ctrl-C cancels the transfer. When the transfer ends,
the terminal is put back as it was, and every warning, then the summary, is
written to standard error, what could not be read or copied after it. See the [dashboard's design](design/dashboard.md).

The summary is a block between two rules, so that it stands out from the
lines above it: how the transfer ended, with how long it took and from
where to where; then what was compared, and sent; and, for `sync`, how many
entries it deleted, even none. As rsync's `--stats` counts them, each entry
under a directory deleted counts, and so does each a directory held where
something else replaced it, though not the directory. It ended `✓ done`, or
`⚠ done` where something could not be read or copied, or `✗ failed`, or
`✗ stopped` by Ctrl-C; a dry run that ran to its end says `✓ dry run`, and
what it would send, and, for `sync`, how many entries it would delete,
`to delete`. On a terminal, how it ended is green, yellow or red,
unless `NO_COLOR` is set, and the rules are no wider than the terminal:

```text
ferry: cannot read secret: Permission denied (os error 13)
ferry: cannot read keys: Permission denied (os error 13)
───────────────────────────────────────────────────
 ⚠ done      5.4 s   ./data → fatcat:/backup
   compared  110,101 entries
   sent      100,000 files · 97.7 KiB · 18.2 KiB/s
───────────────────────────────────────────────────
ferry: 2 paths in ./data could not be read
```

Before the transfer starts, a line on standard error says what the client
is doing, with the time it has taken, once a step takes a moment: logging in
to a host, checking for Ferry there, downloading and uploading a release to
install, or starting a side's server. A dev build installed on a host is
built there with cargo, whose own progress shows instead:

```text
ferry: checking Ferry on fatcat… 4 s
ferry: uploading Ferry to fatcat: 3.1 MiB of 8.2 MiB… 2 s
```

With `--no-ui`, standard error shows progress on a line that updates in
place instead, and a summary when the transfer is over:

```text
110,101 entries · 76,448 of 100,000 files · 74.7 KiB · 14.9 KiB/s
───────────────────────────────────────────────────
 ✓ done      5.4 s   ./data → fatcat:/backup
   compared  110,101 entries
   sent      100,000 files · 97.7 KiB · 18.2 KiB/s
───────────────────────────────────────────────────
```

The entries counted are those scanned; the files, those whose content is
sent, out of those needed. Once compression saves something, the line says
how much, and once `sync` deletes something, how many entries it has
deleted. Scanning is usually faster than sending, so the totals settle early.
A dry run's line, as it may list nothing for a long time, shows how far its
comparison has got instead, and what holds it back: the side whose threads
work the most, and at what. Its listing goes to standard output, written out
as it comes on a terminal, the line cleared before it:

```text
312,450 compared · 12 to send · 1:42 · Source on fatcat: list directories
```

Where standard error is not a terminal, nothing is shown, unless `--progress`
asks for it; then a line is written every few seconds instead of redrawn.

With `--profile`, before the summary comes where the time went: for the
client and each server, each role of their threads on a line, with the
states it spent its time in. It shows which side, and which stage, held the
transfer back. See [profiling](design/profiling.md#the-profile).

Errors and warnings go to standard error, starting with `ferry:`. A path in
SOURCE that cannot be read is reported there, skipped, and counted. One
that vanished between being listed and being read is warned of and left
out, and fails nothing: `sync` deletes what DESTINATION has of it. An entry
of DESTINATION that cannot be compared, written, or finished fails alone,
and the rest is copied; but a DESTINATION drive that is full, out of quota,
or read-only stops the transfer at once, as every entry after would fail
the same way.

On Ctrl-\, `SIGQUIT`, or when nothing has moved for 60 s, no count either
server reports changed, standard error says where every thread of the
client and of each server is, and for how long it has been there; the
transfer goes on. See
[profiling](design/profiling.md#a-snapshot-of-every-thread).

## Watching

`--watch SECONDS` keeps SOURCE watched, and makes DESTINATION match it
again as it changes, round after round, until Ctrl-C, `SIGTERM` or
`SIGHUP`, or a round that fails. rsync has no such option.

```text
$ ferry sync --watch 10 ./proj/ nano4:proj
ferry: watching ./proj/: a round once it changes, at most every 10 s
```

- **Each round is a transfer**, as without `--watch`: SOURCE listed whole,
  compared with DESTINATION, what differs copied, and, with `sync`, what
  DESTINATION has besides deleted. What is made ready once stays for every
  round: each host's SSH connection, its probe, the install, Ferry's monitor
  there, and sudo's password. Each round starts its servers anew. Where
  DESTINATION is put is settled in the first round, and `sync` asks about a
  dangerous DESTINATION in the first round alone.
- **A round once SOURCE changes.** Before the first round, a watcher starts
  where SOURCE is, on its host or here, and the system tells it of each
  change there: inotify on Linux, a watch for each directory, and FSEvents
  on macOS. What is only opened or read is no change, so a round's own
  reading starts no other. The next round comes at the first point, every
  SECONDS from the end of the round before, at which something changed.
  With `--watch 0`, a round comes as soon as something changes; a change
  while a round goes counts for the next, which starts as soon as that one
  ends.
- **A round at every point where changes cannot all be seen**, whatever
  changed, as the watch says at its start: on Linux, a filesystem other
  than ext2 to ext4, XFS, Btrfs, tmpfs and overlayfs; on macOS, one the
  system does not call local. That is SOURCE's own, or one mounted under
  it, unless `-x` leaves it out. A network filesystem, as NFS, says nothing
  of what another machine changes on it. So it is too once the limit on
  inotify watches is reached, `fs.inotify.max_user_watches`, as each
  directory takes one; and once SOURCE, or, for a SOURCE that is not a
  directory, the directory that holds it, is deleted or moved. With
  `--watch 0`, each round then comes right after the one before.
- SECONDS is a whole number of seconds, from 0. There is no default.
- `--dry-run` is refused with it: a dry run changes nothing, so each round
  would list the same.
- **A round that could not read, copy or delete some of SOURCE**, or found
  some of it gone, as a transfer that exits with 23 or 24, goes on to the
  next. A round that fails ends the watch, with the status that round
  would exit with: 1 for a drive full or a connection dropped, 23 for a
  SOURCE that is not there to read any more. Stopped, the watch exits as
  any run does: 130 for Ctrl-C.
- **On a terminal**, the dashboard is up for the whole watch: each round
  as a transfer's, as `watching, round N`, and between rounds the round
  before's counts, with what the watch waits for where the bar was. Once it
  ends, what was said, then the last round's summary. Without the
  dashboard, each round shows as a transfer does, but a round that changed
  nothing says nothing.

Things to know:

- `sync --watch` deletes from DESTINATION what is deleted from SOURCE,
  within SECONDS of it: a mistake in SOURCE is carried over as quickly.
  Ferry has no `--max-delete`.
- A file being written as a round reads it is copied as it was when the
  round opened it, whole and checked, and again in the next round, as its
  mtime moved on. A change in place that keeps its size, within the same
  second as the mtime copied, goes unseen, as it does without `--watch`;
  `--modify-window -1` compares nanoseconds.
- What the rules leave out still starts a round when it changes, which
  then copies nothing; and a filesystem that cannot be watched, mounted
  under a directory the rules leave out, still has a round come at every
  point.
- The SSH connection to each host stays up for the whole watch. Should it
  drop, the watch fails, as a transfer does: nothing logs in again.
- A SOURCE that is not a directory is watched by the directory that holds
  it, as an editor saves a file by renaming a new one over it: what else
  changes there starts a round too, which copies nothing.
- A round that changed only permissions or times, and copied, deleted or
  failed nothing, says nothing without the dashboard; with it, `--profile`
  says where the last round's time went once the watch ends.

## Exit status

| Status | Means |
|---|---|
| 0 | Every entry of SOURCE was read and compared, and, without `--dry-run`, copied, but for what is warned of, such as devices that need privilege, or an owner that could not be set |
| 1 | The transfer failed, or never began: a host could not be reached, the roots overlap, a drive is full |
| 2 | The command line is wrong: an unknown option, an argument missing, or an option not built yet, as `--fsync` |
| 3 | `ferry update --check`: a newer release is out |
| 23 | Some entries could not be copied or deleted, or some paths in SOURCE could not be read, and the rest were copied, as rsync's partial transfer; or SOURCE itself could not be read, as one that does not exist, or a file named with a trailing slash, and nothing was done, as rsync exits for such a SOURCE |
| 24 | Every entry was copied, but some paths in SOURCE vanished as they were read, as rsync's vanished source files |
| 101 | An internal error: a bug in Ferry, said in a line that begins `ferry: internal error` |
| 128 + signal | Interrupted, such as 130 for Ctrl-C |

With `--watch`, a round that could not copy some of SOURCE goes on; the
watch ends with the status of the round that failed, or as it was stopped.
See [Watching](#watching).

## Remote hosts

Ferry runs the system's `ssh`, so everything in `~/.ssh/config` applies:
aliases, `User`, `Port`, `ProxyJump`, identities, agents, `ConnectTimeout`,
which is otherwise 10 s. A password or OTP is asked for in the terminal, as
`ssh` asks for it. Only what would break Ferry's own sessions is left out:
they run no `RemoteCommand` and no `LocalCommand`, and set up no forwarding,
which each of Ferry's masters would otherwise bind again, and hold for as
long as it lasts. Any login shell on the host will do, csh, tcsh, and fish
too: Ferry's commands reach it as one plain line, which it hands to `sh`.

On the host, the client opens one session, which probes the host, installs
Ferry if needed, and then becomes Ferry's monitor there. The monitor starts
a `ferry server` of exactly the client's build for each side there, on a
channel of the SSH connection that runs no shell, and watches it; the
server speaks to the client on it, and exits when it closes. A server of another build refuses
the connection and says which two builds met.

### Installing on a host

When the host does not have the client's build, the client installs it, in
the host's one session, before that becomes Ferry's monitor:

1. It probes the host over SSH for its machine ID, OS, architecture, installed
   builds, `cargo`, and what it can download and check a release with:
   `curl` or `wget`, and `sha256sum` or `shasum`. Every host of the run is
   probed, and every one that needs it asked about, then installed, before
   any server starts.
2. On a host where Ferry has never been installed, it asks first. Without a
   terminal to ask on, it refuses unless given `--yes`. A host that already
   has another build is not asked again.
3. A release build is downloaded by the host itself: its version's binary
   for the host's platform, from GitHub Releases, with `curl` or `wget`,
   checked against the SHA-256 that the release's `SHA256SUMS` lists for
   it, which the client fetches and keeps in `~/.ferry/releases/<version>/`.
   Where the host cannot download it, or check it, or nothing comes for 20
   seconds, the client downloads the binary itself, checks it against the
   same list, keeps it there, and uploads it over SSH instead, so the host
   needs neither network access nor a toolchain. Releases are for Linux and macOS on x86_64 and aarch64;
   on any other host, use `--remote-ferry`. The host installs a download or
   an upload only once its SHA-256, and an upload's size, match, and it
   runs there: one cut short installs nothing, and the next run installs it
   again.
4. A dev build uploads its source and builds it on the host with the host's
   `cargo`, so the host needs a Rust toolchain. Build output is shown as it
   happens. The client refuses if its source has changed since it was built:
   rebuild it, and run again. What the host built is installed only if it is
   the client's build. Two dev installs on one host build one after the
   other.

Only a binary from a GitHub release is a release build. One built from
source, even with `cargo install` or `--release`, is a dev build.

A host keeps the three most recently used builds. Using or installing a
build removes the others, but for any used in the last hour, or in use
still, as by a `--watch`. On a host with no `find` that tells how long ago
a build was used, all but the three are removed.

Ferry never changes the host's `PATH`, and never runs a `ferry` found there.

### The SSH connection

Each host is reached over one SSH connection, opened first, before anything
runs there, and only logged in. A password or OTP is asked for then, and
never during the transfer.

- **One login per host.** The SSH connection is your own `ControlMaster`,
  if your SSH configuration sets one up for the host (as `ssh -G` shows),
  or else one of Ferry's own. Either way, a later `ssh` to the host, from
  the same run or a run in the next ten minutes, reuses it without logging
  in again. The login is first tried without asking, which works with a
  key, and otherwise asked for in the terminal. Without a terminal, or if
  the login fails, the run stops before anything is copied, saying why, as
  `ssh` said it: that it needs a login only where `ssh` was refused one,
  and otherwise, say, that the host could not be found.
- **One session.** Each session on a host runs your login shell and its
  startup files, which may take seconds. Ferry opens one, and runs all
  else over channels, which run none, as `ssh -W` opens them: where `sshd`
  forwards to no Unix socket, to a port on loopback, each connection giving
  a secret first. Only with `--remote-join` does each connection run in a
  session of its own. `sshd` lets one SSH connection have 10 at once, its
  `MaxSessions`, unless told otherwise; Ferry then takes at most 9, and
  goes on with fewer streams where it lets through fewer, down to one,
  which takes 4 in all.
- **Encrypted with AES-GCM first.** On an SSH connection of its own, Ferry
  has `ssh` prefer `aes128-gcm@openssh.com`, about twice as fast as
  OpenSSH's own first choice where both processors have AES instructions,
  as nearly all do but those of some small ARM boards. Ferry sees only this
  machine's; should a host without them be slower for it, or should you
  want other ciphers, set `Ciphers` for it in `~/.ssh/config`, such as
  `Ciphers -aes128-gcm@openssh.com`, which takes it out: where your
  configuration, or the system's, makes the list another than `ssh`'s own,
  Ferry leaves it as it is.
- **No other login.** What Ferry runs on the host goes over this SSH
  connection or fails: it never logs in again by itself, nor asks for a
  password later.
- **Everything goes over it.** The host's one session, which probes the
  host, installs Ferry, and becomes Ferry's monitor; the servers the
  monitor starts; and the transfer's streams all go over the host's one
  SSH connection, so they all reach the same machine, though the host's name
  may lead to several, as a cluster's login nodes behind one name do.
  `--ssh-connections`, which opened several, is gone: a command line that
  still gives it is refused, with exit status 2.
- **A dropped SSH connection fails the transfer**, as rsync's does. A
  heartbeat goes each way every 5 seconds between the client and Ferry's
  monitor on the host, and anything else that comes, the data among it,
  counts as much, so a connection on which nothing at all comes, as when
  the network goes away or a laptop sleeps, is found within 30 seconds, and
  one that closes, at once; the host's monitor finds it too, and stops what it
  started there. The transfer then fails, saying why, such as `nothing came
  from fatcat for 30 s`; nothing is logged in again. Files already complete
  stay, and a rerun skips them. A server that is only slow, or waits on its
  disk, saying nothing, is never taken for gone.

## Cores

On Linux, Ferry runs on at most 8 of each machine's cores, unless `--cpus`
says otherwise: the client's, and each server's on its host, so that a
transfer on a host many share, such as a cluster's login node, leaves the
rest to the others there. The client's process ID picks the cores, for the
client and each server alike, so that several Ferrys on one machine are not
all on the same cores, and they are all on one NUMA node, where one has
enough: spread over two, a copy took half as long again. With 200,000 files
of 4 KiB on 96 cores, kept to 8 a copy was as fast or faster, and spent half
the CPU or less: more cores went mostly on threads waiting for each other in
the kernel. `--cpus all` runs on all of them. On macOS every core is used.

## Files

A release build and a dev build never share any of these: a release build
uses the names below, and a dev build the same names with `-dev`, such as
`~/.ferry-dev/`.

| Where | Path | Holds |
|---|---|---|
| client | `/tmp/ferry-<uid>/ssh/` | the sockets of Ferry's own SSH connections, one per host, mode 0700 |
| client, host | `/tmp/ferry-<uid>/join/`, or on Linux `$XDG_RUNTIME_DIR/ferry/join/` | while a server, or Ferry's monitor, runs, the socket the stream, or each connection to the monitor, reaches it by, mode 0700 |

Where another user made `/tmp/ferry-<uid>` first, which Ferry would not use,
it uses the first of `/tmp/ferry-<uid>-1` to `-9` that is yours alone, the
same each time.
| client | `~/.ferry/releases/<version>/` | downloaded release binaries, with their `SHA256SUMS` |
| host | `~/.ferry/hosts/<machine-id>/bin/<build>/ferry` | each installed build |
| host | `~/.ferry/hosts/<machine-id>/src/`, `build/` | a dev build's source and kept target directory |

The machine ID keeps apart the nodes of a cluster that share a home
directory. A host without one (`/etc/machine-id`, or `IOPlatformUUID` on
macOS) is refused.

## Environment

| Variable | Effect |
|---|---|
| `FERRY_HOME` | Ferry's directory, instead of `~/.ferry`. Must be absolute. On a host, set in the environment SSH gives the command |
| `HOME` | Where `~/.ferry` is, when `FERRY_HOME` is not set |
| `FERRY_SSH` | The command to run instead of `ssh`, such as `ssh -p 2222`, as rsync's `RSYNC_RSH`: split at spaces, but for words in quotes, and given `ssh`'s arguments after its own |
| `FERRY_SUDO_PASSWORD` | For `--remote-sudo`: the password `sudo` needs on each host, instead of asking for it. Read once, as Ferry starts, and passed to no program it runs |
| `NO_COLOR` | Set to anything, the dashboard shows no color |

Ferry raises its own limit on open files (`ulimit -n`) to the most the
system allows, the hard limit, on macOS no more than
`kern.maxfilesperproc`, and gives the programs it runs, such as `ssh`, the
limit it started with. Where that is still under 1024 on this machine, it
warns, and works within it, more slowly.

## `ferry update`

```text
ferry update [--check | --version VERSION]
```

Replaces this binary with the latest release, or with VERSION, older or
newer. It finds the latest release from where GitHub's `releases/latest`
leads, downloads the binary for this machine with `curl`, checks it against
the release's `SHA256SUMS`, and keeps it in `~/.ferry/releases/<version>/`,
as for a host, so that installing it on a host of the same platform later
costs no download. The binary is replaced by a rename in its own
directory, so an update that fails leaves the old one whole. Where that
directory is not writable, the update stops and says so.

Ferry never looks for a new release on its own; only `ferry update` does.
Hosts need nothing: the next transfer installs the new build there, as for
any build.

A dev build, built from source, refuses: update it from source.

| Option | Effect |
|---|---|
| `--check` | Only say whether a newer release is out: exit 3 if one is, 0 if not, 1 if the check failed |
| `--version VERSION` | Update to VERSION instead, such as `0.1.0` |

## `ferry test`

```text
ferry test [--yes] [--remote-ferry PATH] [--remote-join] [--scale SIZE --kind KIND] SOURCE DESTINATION
```

Runs the whole flow from SOURCE to DESTINATION on trees it creates, and
removes them afterwards. SOURCE and DESTINATION are directories, local or
`[user@]host:path`, and may be the same directory. Inside them the test
creates `ferry-test-<id>-source` and `ferry-test-<id>-destination`, and
removes only those: removal refuses a directory without the `.ferry-fixture`
marker that every test tree has.

```text
$ ferry test /tmp workbox:/tmp
ferry test: from /tmp/ferry-test-aecd29714c78-source to workbox:/tmp/ferry-test-aecd29714c78-destination
phase 1: prepare
  ok    workbox: ready (0.41s)
  ok    copy: a missing source fails before anything changes (0.01s)
  ok    copy: a server that does not start fails before anything changes (0.04s)
  …
phase 2: transfer
  ok    copy: a missing destination needs everything (0.12s)
  ok    copy: an identical destination needs nothing (0.10s)
  …
  ok    sync: a directory in the way fails one file, unless syncing (0.13s)
  ok    sync: other permissions are restored (0.11s)
37 passed, 0 failed, 0 skipped
```

The source tree holds a file, nested directories, an empty directory, a
symlink, a dangling symlink, and a FIFO, with fixed contents and mtimes down
to the nanosecond. Each scenario puts a known tree at the destination, runs
the real `ferry` command between the two places, and checks what it prints.
Every scenario runs with every transfer command, `copy` and `sync`.

The scenarios come in the two phases of a run (see the
[pipeline](design/pipeline.md)):

1. **Prepare.** First each host is made ready, with Ferry installed on it as
   for a transfer. Then come scenarios that must fail while preparing, such as
   a missing source, or a server that does not start: each must fail with the
   right error and leave the destination's tree exactly as it was. A scenario
   that needs a server on a host is skipped when both sides are on this
   machine.
2. **Transfer.** Scenarios that compare and copy. They run only if nothing
   failed in the first phase.

A scenario that needs something not built yet is skipped and says why. Once a command is skipped, its other
scenarios are skipped with it. The scenarios grow as Ferry does: every step
adds its own, to the phase it belongs to.

On a host, the test trees are created and removed by Ferry itself, through a
hidden `ferry fixture` subcommand, which Ferry's monitor there starts, as it
starts a transfer's servers, so a host needs nothing but SSH, and nothing the
host's shell prints comes into what it says. What the shell prints as the
host's one session starts is skipped, and said once, as for a transfer.
`--yes`, `--remote-ferry`, and `--remote-join` mean what they mean for a
transfer, and apply to every transfer the test runs.

The exit status is 0 when no scenario failed, and 1 otherwise.

### At scale

With `--scale SIZE`, such as `500M` or `20G` in binary units, and `--kind
KIND`, both needed, the test runs no scenarios. It transfers a tree of that
size and kind once, as a user would: on a terminal, each transfer shows its
dashboard, and its summary follows.

```text
$ ferry test /tmp workbox:/tmp --scale 1G --kind mixed
ferry test: 1.0 GiB of mixed, from /tmp/ferry-test-371f59084456c9-source to workbox:/tmp/ferry-test-371f59084456c9-destination
  ok    workbox: ready (0.82s)
  ok    generate: the source tree, 9,525 files in 579 directories, 46 symlinks, 1.0 GiB (7.42s)
─────────────────────────────────────────────────────────────────────────────────────────────────────────────────
 ✓ done      32.8 s   /tmp/ferry-test-371f59084456c9-source → workbox:/tmp/ferry-test-371f59084456c9-destination
   compared  10,152 entries
   sent      9,525 files · 1.0 GiB · 31.2 MiB/s
             19% saved by compression
─────────────────────────────────────────────────────────────────────────────────────────────────────────────────
  ok    copy: the tree is received, at 31.1 MiB/s (32.91s)
  ok    copy: the destination matches the source (1.03s)
  ok    change: the source, 96 rewritten, 96 touched, 96 deleted, docs/d7/d1/d1/ removed, 212 files, 10.2 MiB added (0.24s)
────────────────────────────────────────────────────────────────────────────────────────────────────────────────
 ✓ done      0.4 s   /tmp/ferry-test-371f59084456c9-source → workbox:/tmp/ferry-test-371f59084456c9-destination
   compared  10,264 entries
   sent      404 files · 14.3 MiB · 34.3 MiB/s
             27% saved by compression
────────────────────────────────────────────────────────────────────────────────────────────────────────────────
  ok    sync: the changes are received (0.53s)
  ok    sync: the destination matches the source (0.97s)
  ok    sync: nothing more is needed (0.15s)
8 passed, 0 failed
```

The steps run in order, and stop at the first that fails:

1. **Generate.** A tree of KIND at the source, with SIZE in its files (see
   below). The same KIND and SIZE make the same tree on every machine.
2. **Copy** it to the destination, which must then match the source.
3. **Change** the source, as a user would between two syncs: one directory
   removed, and of the files left, one in a hundred rewritten with other
   bytes of the same size, one given only an older mtime, and one deleted;
   and about 1% more added.
4. **Sync** it, and the destination must match the source again.
5. A dry run of the same sync must then list nothing.

The kinds are shaped as such data tends to be. File sizes spread as on real
filesystems, on a log-normal curve with a long tail; directories hold more
files or fewer, most of them few, and nest more or less deeply; and content
is text, which compresses as prose does, random bytes, which do not compress,
or blocks of the two in turn, which compress by about half.

| KIND | As | Files | Directories |
|---|---|---|---|
| `small` | source code, packages and environments, a dataset of small images | a few KiB each, 3% empty, a tenth with another's bytes, some symlinks; mostly text | deep, 8 files each by the median |
| `large` | checkpoints, videos, archives | 64 to 256 MiB each, mostly random, with a few small text files beside them | shallow, a few files each |
| `mixed` | a project, or a home directory | `code/` as `small`, a tenth of SIZE; `docs/`, files of all sizes up to 256 MiB, three tenths; `data/` as `large`, the rest | as each part |

At 1 GiB, `small` makes about 87,000 files in 5,000 directories, `large`
about 30, 8 of them large, and `mixed` about 9,500. `ferry fixture generate`, which the
benchmarks use, makes the same trees.

To match, the two trees must have the same digest: every entry's path, kind,
size, permissions, mtime to the nanosecond, and content, as the scenarios
compare them. Each side computes its own, through the hidden `ferry fixture
digest`, so nothing but the digest crosses the network.

After all the steps, both trees are removed. If a step fails, they are kept,
and their paths printed, to look into; remove them by hand.

The first Ctrl-C stops the test: the step running stops, on a host too, and
both trees are removed, whatever they were left with; the exit status is then
130. On the dashboard, Ctrl-C stops the transfer, and the test with it. A
second Ctrl-C exits at once, keeping whatever was not removed yet, at the
paths the first line gave.

## `ferry server`

A hidden subcommand: one side of a transfer. The client starts one for each
side, on a host through Ferry's monitor there, on this machine itself, and
makes the stream between the two. Its standard input and output are its
control connection: it shakes hands there, then goes on it in pipes, and
ends once the client ends it. With `--lifeline`, as its monitor
starts it, its standard error is its lifeline: it stops, as on `SIGTERM`,
once its monitor is gone. It then runs its peer over the stream to the
other server, which reaches it at a Unix socket, or, with `--port`, which
the monitor gives it where it was itself reached at a port, at a port on
loopback, giving a secret first. `ferry server --join <token>`, run where
SSH forwards to neither, hands its own standard input and output to the
server, or to the monitor, through a Unix socket, and waits until it is done
with them. Neither is meant to be run by hand.

## `ferry monitor`

A hidden subcommand: what a host's one session becomes once Ferry is there,
as `ferry monitor --tag TAG`. It listens on a Unix socket in a private
directory, and on a port on loopback, and says where, with the port's secret
and its build, on standard output, in lines marked with TAG; the client's
first connection decides which of the two it keeps, and it closes the other.
The client follows it on that connection, the link, and on each other has
it start one program, which then has the connection as its standard input
and output, and its standard error as its lifeline: `ferry server`, through
`sudo` with `--remote-sudo`; sudo's checks; or `ferry fixture`. It watches
each, and says on the link how each ended, when one was stopped or went on,
what one run to its end said on standard error, and, asked, how each looks
from outside. The link carries its one pipe once it has said what it is
for, with a heartbeat each way every 5 seconds. Told on it to stop, the
monitor sends what it started `SIGTERM`, and says how each ended. Once the
link ends, or nothing came on it for 30 seconds, or the client never
followed it within 30 seconds, the monitor sends what it started `SIGTERM`,
kills what is left after 30 seconds more, and ends. It is not meant to be
run by hand.
