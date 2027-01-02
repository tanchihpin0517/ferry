//! Faults put in on purpose, for tests to see what a bug or a failure does:
//! read from the environment in a debug build only; a release build reads
//! neither.
//!
//! - `FERRY_TEST_PANIC=<role>`: each stage of that role panics as it starts,
//!   such as `stat` or `reader`; `welcome`, a server as it answers the
//!   client's hello, before the transfer starts; `decide`, the Destination's
//!   decider as it takes a part, its executors at work.
//! - `FERRY_TEST_FAIL=<point>`: Ferry fails where it passes that point:
//!   `data-encode`, where a record of the data is encoded; `write`, where a writer
//!   writes a whole file; `unnamed`, where a file is made without a name, as
//!   a filesystem that makes none does, so that it is made under a
//!   temporary name; `close`, where a file written under a temporary name is
//!   closed, as on NFS, which tells there an error writing it back, each
//!   file then made under a temporary name, as with `unnamed`.
//! - `FERRY_TEST_MAX_PAYLOAD=<bytes>`: the largest payload a packet may
//!   have, instead of [`crate::protocol::MAX_PAYLOAD`], so that a test can
//!   pass it with a smaller tree. Every message must still fit, so it is for
//!   tests that send little but names, and is no less than 2 MiB.
//! - `FERRY_TEST_MASTER_WAIT=<seconds>`: how long a quiet SSH login waits
//!   for a ControlMaster that never answers, instead of 30 s.
//! - `FERRY_TEST_STILL=<seconds>`: how long nothing moves before the client
//!   says where every thread is, instead of 60 s.
//! - `FERRY_TEST_SILENCE=<seconds>`: the monitors' one silence, instead of
//!   30 s: how long nothing may come from a host, or from the client on a
//!   host, before it is taken for lost; how long what is waited for before
//!   the heartbeat may take; and the grace of a host that lost its
//!   connection. The heartbeat goes six times within it.
//! - `FERRY_TEST_BUILD_USED=<seconds>`: how often a host's monitor marks the
//!   build it runs used, instead of 10 minutes.
//! - `FERRY_TEST_STALL=<role>`: each stage of that role waits 5 s as it
//!   starts, as one held up would; `follow`, each of the client's that read what a server
//!   says, which is heard late then; `signals`, the thread that takes them,
//!   so that a signal waits meanwhile; `signal-taken`, the same thread once
//!   it has taken a signal, before it does anything about it.
//! - `FERRY_TEST_STREAMS=<count>`: how many streams the client makes
//!   between the two servers, 1 to 8, rather than 1.
//! - `FERRY_TEST_CUT_STREAM=<index>`: the client cuts that stream short as
//!   it makes it, before anything goes on it, as a dropped connection would.
//! - `FERRY_TEST_BEAT_LOG=<path>`: each heartbeat on a link, as it is sent
//!   and as it is heard, at either end, noted in that file as `client sent`,
//!   `host heard` and so on, and each ping of the client's, as `client
//!   pinged`, with the time on the monotonic clock, which
//!   every process on one machine shares: for its delay behind the data to
//!   be measured, both ends on one machine, the network between simulated.
//! - `FERRY_TEST_REMOVE_DEPTH=<directories>`: how deep a tree is deleted,
//!   instead of [`crate::fsys::REMOVE_DEPTH`], so that a test can go past it
//!   with a tree any filesystem holds, and quickly: thousands of levels are
//!   slow on a Mac, and too long a path for overlayfs.
//! - `FERRY_TEST_NAMES_HELD=<bytes>`: how many bytes of a directory's names,
//!   with what each costs beside, are held before they are sorted on disk,
//!   instead of [`crate::sorted::HELD`], so that a test can go past it with
//!   a directory of a few hundred names.
//! - `FERRY_TEST_STAT_FAILS=<name>`: looking at what has that name, in any
//!   directory, fails with `EIO`, as on a network filesystem for a moment,
//!   where opening and deleting it do not.
//! - `FERRY_TEST_UNWATCHED=1`: the watcher takes SOURCE for on a
//!   filesystem whose changes it cannot all see, as NFS.
//! - `FERRY_TEST_WATCHES=<count>`: the watcher adds at most that many
//!   watches, as if the limit on them were reached there.
//! - `FERRY_TEST_KERNEL=<role>`: the server of that role, `source` or
//!   `destination`, says it is on another kernel than it is, as a server on
//!   another host would, so that both sides of a transfer between two hosts
//!   run on one machine.
//! - `FERRY_TEST_NFS=<path>`: what is at that canonical path, or under it,
//!   and nothing else, is taken for on NFS, on Linux, its handle made up
//!   where its filesystem gives none; with `FERRY_TEST_FAIL=handle`, none
//!   can be had.
//!
//! A server started on this machine inherits the client's environment, so a
//! test sets them for the command it runs.

use std::sync::OnceLock;

use anyhow::{Result, bail};

use crate::protocol::Role;

static PANIC: OnceLock<Option<String>> = OnceLock::new();
static FAIL: OnceLock<Option<String>> = OnceLock::new();
static MAX_PAYLOAD: OnceLock<Option<u32>> = OnceLock::new();
static MASTER_WAIT: OnceLock<Option<u64>> = OnceLock::new();
static STILL: OnceLock<Option<u64>> = OnceLock::new();
static SILENCE: OnceLock<Option<u64>> = OnceLock::new();
static BUILD_USED: OnceLock<Option<u64>> = OnceLock::new();
static STALL: OnceLock<Option<String>> = OnceLock::new();
static REMOVE_DEPTH: OnceLock<Option<usize>> = OnceLock::new();
static NAMES_HELD: OnceLock<Option<usize>> = OnceLock::new();
static BEAT_LOG: OnceLock<Option<String>> = OnceLock::new();
static STREAMS: OnceLock<Option<String>> = OnceLock::new();
static CUT_STREAM: OnceLock<Option<String>> = OnceLock::new();
static STAT_FAILS: OnceLock<Option<String>> = OnceLock::new();
static UNWATCHED: OnceLock<Option<String>> = OnceLock::new();
static WATCHES: OnceLock<Option<String>> = OnceLock::new();
static KERNEL: OnceLock<Option<String>> = OnceLock::new();
#[cfg(target_os = "linux")]
static NFS: OnceLock<Option<String>> = OnceLock::new();

/// The value of `variable`, in a debug build, read once.
fn wanted(cell: &'static OnceLock<Option<String>>, variable: &str) -> Option<&'static str> {
    if !cfg!(debug_assertions) {
        return None;
    }
    cell.get_or_init(|| std::env::var(variable).ok()).as_deref()
}

/// Panics, if `FERRY_TEST_PANIC` names `role`.
pub fn panic_if(role: &str) {
    if wanted(&PANIC, "FERRY_TEST_PANIC") == Some(role) {
        panic!("a panic put in for a test");
    }
}

/// Fails, if `FERRY_TEST_FAIL` names `point`.
pub fn fail_if(point: &str) -> Result<()> {
    if failing(point) {
        bail!("a failure put in for a test, at {point}");
    }
    Ok(())
}

/// Whether `FERRY_TEST_FAIL` names `point`: for a failure that is not an
/// error, but a way taken instead of another.
pub fn failing(point: &str) -> bool {
    wanted(&FAIL, "FERRY_TEST_FAIL") == Some(point)
}

/// Fails, if `FERRY_TEST_STAT_FAILS` is `name`.
pub fn stat_fails(name: &[u8]) -> std::io::Result<()> {
    match wanted(&STAT_FAILS, "FERRY_TEST_STAT_FAILS") {
        Some(failing) if failing.as_bytes() == name => Err(rustix::io::Errno::IO.into()),
        _ => Ok(()),
    }
}

/// The largest payload a packet may have, if `FERRY_TEST_MAX_PAYLOAD` sets
/// one: read once, as every packet asks.
pub fn max_payload() -> Option<u32> {
    if !cfg!(debug_assertions) {
        return None;
    }
    *MAX_PAYLOAD.get_or_init(|| {
        let bytes = std::env::var("FERRY_TEST_MAX_PAYLOAD").ok()?;
        Some(
            bytes
                .parse()
                .expect("FERRY_TEST_MAX_PAYLOAD is a number of bytes"),
        )
    })
}

/// How deep a tree is deleted, if `FERRY_TEST_REMOVE_DEPTH` says.
pub fn remove_depth() -> Option<usize> {
    if !cfg!(debug_assertions) {
        return None;
    }
    *REMOVE_DEPTH.get_or_init(|| {
        let depth = std::env::var("FERRY_TEST_REMOVE_DEPTH").ok()?;
        Some(
            depth
                .parse()
                .expect("FERRY_TEST_REMOVE_DEPTH is a number of directories"),
        )
    })
}

/// How many bytes of a directory's names are held before they are sorted
/// on disk, as `FERRY_TEST_NAMES_HELD` says, in a debug build.
pub fn names_held() -> Option<usize> {
    if !cfg!(debug_assertions) {
        return None;
    }
    *NAMES_HELD.get_or_init(|| {
        let held = std::env::var("FERRY_TEST_NAMES_HELD").ok()?;
        Some(
            held.parse()
                .expect("FERRY_TEST_NAMES_HELD is a number of bytes"),
        )
    })
}

/// How long a quiet SSH login waits for a ControlMaster, if
/// `FERRY_TEST_MASTER_WAIT` says.
pub fn master_wait() -> Option<std::time::Duration> {
    if !cfg!(debug_assertions) {
        return None;
    }
    MASTER_WAIT
        .get_or_init(|| {
            let seconds = std::env::var("FERRY_TEST_MASTER_WAIT").ok()?;
            Some(
                seconds
                    .parse()
                    .expect("FERRY_TEST_MASTER_WAIT is a number of seconds"),
            )
        })
        .map(std::time::Duration::from_secs)
}

/// Seconds read once from `variable`, in a debug build.
fn seconds(cell: &'static OnceLock<Option<u64>>, variable: &str) -> Option<std::time::Duration> {
    if !cfg!(debug_assertions) {
        return None;
    }
    cell.get_or_init(|| {
        let seconds = std::env::var(variable).ok()?;
        Some(
            seconds
                .parse()
                .unwrap_or_else(|_| panic!("{variable} is a number of seconds")),
        )
    })
    .map(std::time::Duration::from_secs)
}

/// How long nothing moves before the client says where every thread is, if
/// `FERRY_TEST_STILL` says.
pub fn still() -> Option<std::time::Duration> {
    seconds(&STILL, "FERRY_TEST_STILL")
}

/// How long nothing may come on the stream, or on a server's control
/// connection, if `FERRY_TEST_SILENCE` says.
pub fn silence() -> Option<std::time::Duration> {
    seconds(&SILENCE, "FERRY_TEST_SILENCE")
}

/// How often a host's monitor marks its build used, if
/// `FERRY_TEST_BUILD_USED` says.
pub fn build_used() -> Option<std::time::Duration> {
    seconds(&BUILD_USED, "FERRY_TEST_BUILD_USED")
}

/// How many streams the client makes, if `FERRY_TEST_STREAMS` says.
pub fn streams() -> Option<u8> {
    let count: u8 = wanted(&STREAMS, "FERRY_TEST_STREAMS")?
        .parse()
        .expect("FERRY_TEST_STREAMS is a count");
    assert!((1..=8).contains(&count), "FERRY_TEST_STREAMS is 1 to 8");
    Some(count)
}

/// Whether the watcher takes SOURCE for on a filesystem whose changes it
/// cannot all see, as `FERRY_TEST_UNWATCHED` says.
pub fn unwatched() -> bool {
    wanted(&UNWATCHED, "FERRY_TEST_UNWATCHED") == Some("1")
}

/// How many watches the watcher may add, if `FERRY_TEST_WATCHES` says.
pub fn watches() -> Option<usize> {
    wanted(&WATCHES, "FERRY_TEST_WATCHES")
        .map(|count| count.parse().expect("FERRY_TEST_WATCHES is a count"))
}

/// Whether the server of `role` says it is on another kernel, as
/// `FERRY_TEST_KERNEL` says.
pub fn on_another_kernel(role: Role) -> bool {
    let role = match role {
        Role::Source => "source",
        Role::Destination => "destination",
        Role::Watcher => return false,
    };
    wanted(&KERNEL, "FERRY_TEST_KERNEL") == Some(role)
}

/// Whether `FERRY_TEST_KERNEL` puts the two servers on different kernels.
pub fn apart() -> bool {
    wanted(&KERNEL, "FERRY_TEST_KERNEL").is_some()
}

/// Whether what `file` has open is taken for on NFS, or not, if
/// `FERRY_TEST_NFS` says.
#[cfg(target_os = "linux")]
pub fn on_nfs(file: impl std::os::fd::AsFd) -> Option<bool> {
    use std::os::fd::AsRawFd;
    wanted(&NFS, "FERRY_TEST_NFS").map(|nfs| {
        let file = format!("/proc/self/fd/{}", file.as_fd().as_raw_fd());
        std::fs::read_link(file).is_ok_and(|path| path.starts_with(nfs))
    })
}

/// The stream the client cuts short, if `FERRY_TEST_CUT_STREAM` says.
pub fn cut_stream() -> Option<u8> {
    wanted(&CUT_STREAM, "FERRY_TEST_CUT_STREAM").map(|index| {
        index
            .parse()
            .expect("FERRY_TEST_CUT_STREAM is a stream's number")
    })
}

/// Notes a heartbeat, `what` happened to it, as `client sent`, with the time
/// on the monotonic clock, if `FERRY_TEST_BEAT_LOG` names a file to note it
/// in: in one write, which appending keeps whole among others'.
pub fn beat(what: &str) {
    let Some(path) = wanted(&BEAT_LOG, "FERRY_TEST_BEAT_LOG") else {
        return;
    };
    let now = rustix::time::clock_gettime(rustix::time::ClockId::Monotonic);
    let line = format!(
        "{what} {}\n",
        now.tv_sec as u128 * 1_000_000_000 + now.tv_nsec as u128
    );
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = std::io::Write::write_all(&mut file, line.as_bytes());
    }
}

/// Waits 5 s, if `FERRY_TEST_STALL` names `role`.
pub fn stall_if(role: &str) {
    if wanted(&STALL, "FERRY_TEST_STALL") == Some(role) {
        std::thread::sleep(std::time::Duration::from_secs(5));
    }
}
