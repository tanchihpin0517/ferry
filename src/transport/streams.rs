//! The streams between a transfer's two servers, as the client makes them:
//! each a socket pair, whose ends it hands over, never touching what goes
//! on them. A
//! server on this machine is handed its end through its socket; one on a
//! host reaches its end as the input and output of a channel over its SSH
//! connection, which reaches the server's socket straight, or runs a
//! joining process. Between two hosts, the two channels are joined back to
//! back: the kernel carries the bytes from one `ssh` to the other. See
//! [Connections](../../docs/design/architecture.md#connections).
//!
//! What each server reads first, the client writes into the other end
//! before it hands either over: what a server's socket takes first, as the
//! byte that says a channel came straight, and the header that says it is
//! the stream; then the start mark, where the other server is on this
//! machine and writes nothing before its peer does. A server on a host
//! writes the start mark as the stream comes straight, or its joining
//! process does, after what the host's shell printed: each server skips to
//! it, so that one start mark goes each way.
//!
//! A transfer has K streams, numbered from 0, as its header says: the first
//! carries all but the data's chunks, which any carries, so that a long round trip,
//! over which one SSH channel's window holds the data back, is filled by
//! several, all over the host's one SSH connection. Should any break, the
//! transfer fails, and nothing makes it again.

use std::io::{BufReader, Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Instant;

use anyhow::{Context, Result, bail};
use rustix::event::PollFlags;

use super::child::Child;
use super::join::{self, Kind, STRAIGHT};
use super::scope::{Scope, Waited};
use super::{Compression, Half, Held, NO_MORE_SESSIONS, Opens, Transport, start};
use crate::monitor::client::Node;
use crate::monitor::{Role, Timing};
use crate::profile::State;
use crate::protocol::Welcome;

/// How many streams a transfer needs, where the round trip to the farthest
/// host is `round_trip`: one SSH channel carries at most its window, 2 MiB,
/// each round trip, so a stream for each 2 ms of it carries about 1 GB/s
/// together, as much as the one core an SSH connection is ciphered on does;
/// at least one, and at most [`join::STREAMS`]. One on this machine.
///
/// More than it needs is a little slower, as 14% over 10 Gbit/s at 1 ms with
/// eight; and where the connection is slow, each has some data waiting in
/// `ssh`, which a shell on the connection, the heartbeat and a stop wait
/// behind: see the design's measurements.
pub fn count_for(round_trip: Option<std::time::Duration>) -> u8 {
    let Some(round_trip) = round_trip else {
        return 1;
    };
    let each = std::time::Duration::from_millis(2);
    let count = round_trip.as_nanos().div_ceil(each.as_nanos());
    count.clamp(1, u128::from(join::STREAMS)) as u8
}

/// The most streams a transfer has, its servers at `source` and
/// `destination`; `joined`, they join a server on a host through the shell
/// there, as with `--remote-join`, and each is a session of the host's one
/// SSH connection there, which a channel SSH forwards is not.
///
/// `sshd` lets a connection have 10 sessions, its `MaxSessions`, unless told
/// otherwise. The host's first session, the link to its monitor, and a
/// server's control connection take one each, and a watch's watcher one
/// more; and the connection may be your own ControlMaster's, with shells of
/// yours on it. So there are four streams, which leaves two sessions at
/// least; and where both servers are on hosts, two, as [`start_channels`] cannot go
/// on with fewer there; or one, where two names of hosts lead to one SSH
/// connection, which has all of both.
pub fn most(source: &Transport, destination: &Transport, joined: bool) -> Result<u8> {
    Ok(match (source, destination) {
        _ if !joined => join::STREAMS,
        (Transport::Local(_), Transport::Local(_)) => join::STREAMS,
        (Transport::Ssh(source), Transport::Ssh(destination)) => {
            let one_host = source.ssh.host() == destination.ssh.host();
            let socket = |held: &Held| held.ssh.control_path(held.host.scope());
            if one_host {
                2
            } else {
                let source = socket(source)?;
                let one_connection = source.is_some() && source == socket(destination)?;
                if one_connection { 1 } else { 2 }
            }
        }
        _ => 4,
    })
}

/// A server, as the stream reaches it.
pub struct Server {
    pub transport: Arc<Transport>,
    pub welcome: Welcome,
    /// What a channel runs to join it, for a host whose `sshd` will not
    /// forward to a socket.
    pub join: Option<String>,
    /// The server, as the client's monitor has it: what carries the stream
    /// to it is a scope of it.
    pub worker: Node,
}

impl Server {
    /// How the stream reaches it, and the scope it is reached in.
    fn half(&self) -> (Half, Node) {
        (
            self.transport.half(&self.welcome, self.join.as_deref()),
            self.worker.clone(),
        )
    }
}

/// The stream, as the client keeps it: the processes of the channels that
/// carry it to hosts.
pub struct Streams {
    carriers: Vec<Child>,
}

/// The channels of the streams to a host's server, each running a process
/// that joins it, and started: made before either server is told how many
/// streams to expect, as `sshd` may let through fewer sessions than asked
/// for. Nothing went on them yet but the start mark.
pub struct Started {
    channels: Vec<Channel>,
}

impl Started {
    /// How many there are.
    pub fn count(&self) -> u8 {
        self.channels.len() as u8
    }
}

/// A channel to a host's server that has started.
struct Channel {
    /// The end that goes to the server on this machine.
    end: UnixStream,
    /// The channel's own end, its input and output, which the client writes
    /// what the server on this machine reads first on.
    own: UnixStream,
    process: Child,
}

/// Starts the channels of `count` streams between `source` and
/// `destination`, where one of them is on a host and is joined through the
/// shell there, the other on this machine: those that `sshd` lets through,
/// one at least. None for any other: a channel SSH forwards takes no
/// session, and between two hosts, where each channel has the other's input
/// as its output, neither's start mark is the client's to read.
pub fn start_channels(source: &Server, destination: &Server, count: u8) -> Result<Option<Started>> {
    let there = match (&source.half().0, &destination.half().0) {
        (Half::There { opens, .. }, Half::Here(_)) if opens.joins() => source,
        (Half::Here(_), Half::There { opens, .. }) if opens.joins() => destination,
        _ => return Ok(None),
    };
    let halves = (0..count).map(|_| there.half()).collect();
    start_joining(halves, there.transport.place()).map(Some)
}

/// Starts a channel for each of `halves`, which joins the server at `place`,
/// all at once, and waits until each has started, or ended, refused a
/// session.
fn start_joining(halves: Vec<(Half, Node)>, place: &str) -> Result<Started> {
    let asked = halves.len();
    // All at once; any left, as one fails, ended as this is dropped.
    let mut starting = Streams {
        carriers: Vec::new(),
    };
    let mut ends = Vec::new();
    for (half, worker) in halves {
        let (end, own) = UnixStream::pair().context("make the stream")?;
        let given = own.try_clone().context("make the stream")?;
        let Half::There { mut command, .. } = half else {
            unreachable!("only a host's server is joined by a channel");
        };
        // The transfer goes on without one refused, so long as one is not.
        let (process, node) = channel(&mut command, given, &worker, Role::Channel, SESSION)?;
        starting.carriers.push(process);
        ends.push((end, own, node));
    }
    let silence = Timing::wanted().silence;
    let due = Instant::now() + silence;
    let mut late = false;
    let mut channels = Vec::new();
    for (end, own, node) in ends {
        let process = starting.carriers.remove(0);
        // A byte at a time, exactly to the mark; the server writes nothing
        // more until it is told to go on. One refused ends with no mark.
        let skipped = start::skip(&mut BufReader::with_capacity(
            1,
            While {
                from: &end,
                // It ends as the transfer does too, which kills it.
                scope: process.running(),
                due,
            },
        ));
        match skipped {
            Ok(skipped) if skipped.found => {
                super::say_skipped(place, &skipped.before);
                channels.push((Channel { end, own, process }, node));
            }
            skipped => {
                late |= skipped.is_err_and(|error| error.kind() == std::io::ErrorKind::TimedOut);
                process.kill();
                process.wait();
            }
        }
    }
    let started = channels.len();
    if started == 0 && late {
        bail!(
            "{place}: no session for the stream started within {} s",
            silence.as_secs()
        );
    }
    if started == 0 {
        bail!(
            "{place}: no session started for the stream, as where {NO_MORE_SESSIONS}: with \
             --remote-join, a transfer takes four, or more"
        );
    }
    if started < asked {
        crate::status::say(format_args!(
            "{place}: only {started} of the streams' {asked} sessions started, as where \
             {NO_MORE_SESSIONS}; the transfer goes on with {started}"
        ));
    }
    // From now on, as those that never started may have taken the silence,
    // within which the server is to have the rest.
    let channels = channels.into_iter().map(|(channel, node)| {
        node.carries();
        channel
    });
    Ok(Started {
        channels: channels.collect(),
    })
}

/// What the client's monitor calls a channel that is a session.
const SESSION: &str = "the stream's session";

/// Starts `command`, whose input and output are `end`, a channel to the
/// server `worker` is: a scope of it, `name`d, in the role it has.
fn channel(
    command: &mut Command,
    end: UnixStream,
    worker: &Node,
    role: Role,
    name: &str,
) -> Result<(Child, Node)> {
    let input = end.try_clone().context("hand the stream over")?;
    let child = Child::spawn(
        command
            .stdin(Stdio::from(OwnedFd::from(input)))
            .stdout(Stdio::from(OwnedFd::from(end)))
            .stderr(Stdio::inherit()),
        Some(worker.told()),
    )
    .with_context(|| format!("start {:?}", command.get_program()))?;
    crate::inject::stall_if("opened-stream");
    let node = worker.process(&child, role, name)?;
    Ok((child, node))
}

/// A socket, read while a scope lasts, and until it is due.
struct While<'a> {
    from: &'a UnixStream,
    scope: &'a Scope,
    due: Instant,
}

impl Read for While<'_> {
    fn read(&mut self, into: &mut [u8]) -> std::io::Result<usize> {
        self.scope
            .wait(
                self.from,
                PollFlags::IN,
                Some(self.due),
                State::ReadConnection,
            )
            .and_then(|waited| match waited {
                Waited::TimedOut => Err(std::io::ErrorKind::TimedOut.into()),
                Waited::Ready => Ok(()),
            })?;
        self.from.read(into)
    }
}

impl Drop for Started {
    /// Ends every channel's process, as on a failure before the streams are
    /// made.
    fn drop(&mut self) {
        for channel in &self.channels {
            channel.process.kill();
            channel.process.wait();
        }
    }
}

/// Makes the `count` streams between `source` and `destination`, over the
/// channels `started`, if they were started already, as many. With `cut`, the first is cut short as soon as it is handed over, both ways, as
/// a dropped connection would cut it, and the transfer fails: for `ferry
/// test`; and so is the one `FERRY_TEST_CUT_STREAM` names, for a test.
pub fn open(
    source: &Server,
    destination: &Server,
    cut: bool,
    count: u8,
    started: Option<Started>,
    compression: Compression,
) -> Result<Streams> {
    let mut streams = Streams {
        carriers: Vec::new(),
    };
    let cut_one = crate::inject::cut_stream();
    let mut channels = started.map_or_else(Vec::new, |mut started| {
        std::mem::take(&mut started.channels)
    });
    channels.reverse();
    for index in 0..count {
        let cut = (cut && index == 0) || cut_one == Some(index);
        let halves = (source.half(), destination.half());
        match channels.pop() {
            Some(channel) => streams.go_on(index, halves, channel, cut, compression)?,
            None => streams.make(index, halves.0, halves.1, cut, compression)?,
        }
    }
    Ok(streams)
}

impl Streams {
    /// Makes the stream numbered `index`, whose ends `source_half` and
    /// `destination_half` take, each reached in its server's scope, cut
    /// short with `cut`: each end is shut for writing, so that each server
    /// reads what came before, then the end. Not shut for reading: macOS
    /// would discard what the server had not read yet, as its first bytes,
    /// which a dropped connection never takes back.
    fn make(
        &mut self,
        index: u8,
        (source_half, source): (Half, Node),
        (destination_half, destination): (Half, Node),
        cut: bool,
        compression: Compression,
    ) -> Result<()> {
        // Compressed if it reaches a host, at either end.
        let remote = [&source_half, &destination_half]
            .iter()
            .any(|half| matches!(half, Half::There { .. }));
        let compress = compression.level(remote);
        // The Source's end, and the Destination's.
        let (one, other) = UnixStream::pair().context("make the stream")?;
        (&other)
            .write_all(&first(index, &source_half, &destination_half, compress))
            .and_then(|()| {
                (&one).write_all(&first(index, &destination_half, &source_half, compress))
            })
            .context("start the stream")?;
        let cutting = cut
            .then(|| Ok::<_, std::io::Error>((one.try_clone()?, other.try_clone()?)))
            .transpose()
            .context("make the stream to cut")?;
        self.hand(one, source_half, &source)?;
        self.hand(other, destination_half, &destination)?;
        if let Some((one, other)) = cutting {
            let _ = one.shutdown(std::net::Shutdown::Write);
            let _ = other.shutdown(std::net::Shutdown::Write);
        }
        Ok(())
    }

    /// Makes the stream numbered `index` over `channel`, which has started:
    /// each server reads first what it would on one made whole, the start
    /// mark the client read among it, and the server on this machine is
    /// handed its end. Cut short with `cut`, as [`Streams::make`] cuts one.
    fn go_on(
        &mut self,
        index: u8,
        ((source_half, source), (destination_half, destination)): ((Half, Node), (Half, Node)),
        channel: Channel,
        cut: bool,
        compression: Compression,
    ) -> Result<()> {
        let (here, worker, there) = match source_half {
            Half::Here(_) => (source_half, source, destination_half),
            Half::There { .. } => (destination_half, destination, source_half),
        };
        let Channel { end, own, process } = channel;
        self.carriers.push(process);
        let compress = compression.level(true);
        let mut to_here = first(index, &here, &there, compress);
        start::write(&mut to_here).expect("a vector takes it");
        (&own)
            .write_all(&to_here)
            .and_then(|()| (&end).write_all(&first(index, &there, &here, compress)))
            .context("start the stream")?;
        if cut {
            let _ = own.shutdown(std::net::Shutdown::Write);
            let _ = end.shutdown(std::net::Shutdown::Write);
        }
        // The channel's process alone holds its end from now on, so that the
        // server here reads to the end as that ends.
        drop(own);
        self.hand(end, here, &worker)
    }

    /// Hands `end` over as `half` says, to the server `worker` is: to one
    /// on this machine through its socket, or as the input and output of a
    /// channel's process, a scope of `worker`'s.
    fn hand(&mut self, end: UnixStream, half: Half, worker: &Node) -> Result<()> {
        match half {
            Half::Here(socket) => join::hand(&socket, &end, worker.scope()),
            Half::There { mut command, opens } => {
                let session = opens.joins();
                let name = if session {
                    SESSION
                } else {
                    "the stream's channel"
                };
                let role = Role::Stream { session };
                let (child, _) = channel(&mut command, end, worker, role, name)?;
                self.carriers.push(child);
                Ok(())
            }
        }
    }
}

/// What the server that `half` reaches reads first on the stream numbered
/// `index`, compressed at `compress`, whose other end `other` reaches.
fn first(index: u8, half: &Half, other: &Half, compress: Option<i32>) -> Vec<u8> {
    let mut first = Vec::new();
    match half {
        Half::There {
            opens: Opens::Straight,
            ..
        } => first.push(STRAIGHT),
        Half::There {
            opens: Opens::Secret(secret),
            ..
        } => first.extend_from_slice(secret.as_bytes()),
        _ => {}
    }
    join::write_header(&mut first, Kind::Stream(index), compress).expect("a vector takes it");
    if let Half::Here(_) = other {
        start::write(&mut first).expect("a vector takes it");
    }
    first
}

impl Drop for Streams {
    /// Ends every channel's process still there, as on a failure.
    fn drop(&mut self) {
        for child in &self.carriers {
            child.kill();
            child.wait();
        }
    }
}

#[cfg(test)]
#[allow(
    clippy::disallowed_methods,
    reason = "a test starts threads as it likes"
)]
mod tests {
    use std::io::Read;
    use std::os::unix::ffi::OsStrExt;
    use std::process::Command;

    use super::*;
    use crate::transport::Joining;
    use crate::transport::wire::Wire;

    /// Makes the stream, its halves as given; with `cut`, cut short.
    fn open_halves(source_half: Half, destination_half: Half, cut: bool) -> Result<Streams> {
        let mut streams = Streams {
            carriers: Vec::new(),
        };
        let detached = || crate::monitor::client::Node::detached().unwrap();
        streams.make(
            0,
            (source_half, detached()),
            (destination_half, detached()),
            cut,
            crate::transport::Compression::default(),
        )?;
        Ok(streams)
    }

    /// [`open_halves`], in a thread of its own, as each end handed to a
    /// server here waits for the server, the test, to take it.
    fn opening(
        source_half: Half,
        destination_half: Half,
        cut: bool,
    ) -> std::thread::JoinHandle<Result<Streams>> {
        std::thread::spawn(move || open_halves(source_half, destination_half, cut))
    }

    /// A server's socket on this machine, and how a stream reaches it.
    fn here() -> (Joining, Half) {
        let joining = join::listen(false).unwrap();
        let half = Half::Here(joining.socket().to_owned());
        (joining, half)
    }

    /// A channel's process, as `sh` runs `script`, its first bytes, as a
    /// server would read them, written to `first`.
    fn there(script: &str, first: &std::path::Path, straight: bool) -> Half {
        let mut command = Command::new("sh");
        command.arg("-c").arg(script).env("FIRST", first);
        let opens = if straight {
            Opens::Straight
        } else {
            Opens::Joining
        };
        Half::There { command, opens }
    }

    /// The stream a server took, its header read.
    fn taken(joining: &Joining) -> Wire {
        let mut wire = joining
            .accept(&crate::transport::scope::Scope::new().unwrap())
            .unwrap();
        let (kind, _) = join::read_header(&mut wire).unwrap();
        assert_eq!(kind, Kind::Stream(0), "not the first stream");
        wire
    }

    /// Skips to the start mark, which must come.
    fn started(wire: &mut Wire) -> Vec<u8> {
        let skipped = start::skip(wire).unwrap();
        assert!(skipped.found, "no start mark");
        skipped.before
    }

    /// A stream for each 2 ms of the round trip, from one to eight.
    #[test]
    fn streams_go_with_the_round_trip() {
        let ms = std::time::Duration::from_millis;
        for (round_trip, count) in [
            (None, 1),
            (Some(ms(0)), 1),
            (Some(ms(1)), 1),
            (Some(ms(2)), 1),
            (Some(ms(3)), 2),
            (Some(ms(5)), 3),
            (Some(ms(14)), 7),
            (Some(ms(15)), 8),
            (Some(ms(120)), 8),
            (Some(ms(250)), 8),
        ] {
            assert_eq!(count_for(round_trip), count, "{round_trip:?}");
        }
    }

    /// Streams that join a server through a host's shell take a session
    /// each of the ten `sshd` lets a connection have; those SSH forwards
    /// take none.
    #[test]
    fn streams_that_take_a_session_each_are_few() {
        let node = || crate::monitor::client::Node::detached().unwrap();
        let host = |name: &str| {
            Transport::Ssh(
                crate::transport::Held::detached(
                    name,
                    crate::transport::ssh::Configured::default(),
                )
                .unwrap(),
            )
        };
        let here = Transport::Local(node());
        for (source, destination, joined_most) in [
            (&here, &host("a.invalid"), 4),
            (&host("a.invalid"), &here, 4),
            (&host("a.invalid"), &host("b.invalid"), 2),
            (&host("a.invalid"), &host("a.invalid"), 2),
            (&here, &here, 8),
        ] {
            assert_eq!(most(source, destination, true).unwrap(), joined_most);
            assert_eq!(most(source, destination, false).unwrap(), 8);
        }
        // Two names that lead to one connection, where there is an `ssh` to
        // say so: the user's own, given and not.
        let user = Command::new("id").arg("-un").output().unwrap();
        let named = format!("{}@a.invalid", String::from_utf8_lossy(&user.stdout).trim());
        let (named, plain) = (host(&named), host("a.invalid"));
        if let Transport::Ssh(held) = &plain
            && held.ssh.control_path(held.host.scope()).unwrap().is_some()
        {
            assert_eq!(most(&named, &plain, true).unwrap(), 1);
        }
    }

    /// Two servers on this machine are each handed an end of the stream,
    /// with the start mark, as neither writes one; what one writes, the
    /// other reads.
    #[test]
    fn two_servers_here_are_each_handed_an_end() {
        let (source, source_half) = here();
        let (destination, destination_half) = here();
        let welcome = |joining: &Joining| Welcome {
            socket: joining.socket().as_os_str().as_bytes().to_vec(),
            port: None,
            root: crate::protocol::RootIdentity::default(),
        };
        let _ = (source_half, destination_half);
        let server = |joining: &Joining| Server {
            transport: Arc::new(Transport::Local(
                crate::monitor::client::Node::detached().unwrap(),
            )),
            welcome: welcome(joining),
            join: None,
            worker: crate::monitor::client::Node::detached().unwrap(),
        };
        let (to_source, to_destination) = (server(&source), server(&destination));
        let opening = std::thread::spawn(move || {
            open(
                &to_source,
                &to_destination,
                false,
                1,
                None,
                Compression::default(),
            )
        });
        let mut source_wire = taken(&source);
        let mut destination_wire = taken(&destination);
        let streams = opening.join().unwrap().unwrap();
        assert_eq!(started(&mut source_wire), b"");
        assert_eq!(started(&mut destination_wire), b"");
        source_wire.write_all(b"frames").unwrap();
        let mut frames = [0u8; 6];
        destination_wire.read_exact(&mut frames).unwrap();
        assert_eq!(&frames, b"frames");
        drop(streams);
    }

    /// The stream cut short is there, and ends at once, both ways, what
    /// came before it ends still read: its header, and the start mark.
    #[test]
    fn a_stream_cut_short_ends_both_ways() {
        let (source, source_half) = here();
        let (destination, destination_half) = here();
        let opening = opening(source_half, destination_half, true);
        let wires = [taken(&source), taken(&destination)];
        let streams = opening.join().unwrap().unwrap();
        for mut wire in wires {
            started(&mut wire);
            let mut rest = Vec::new();
            wire.read_to_end(&mut rest).unwrap();
            assert_eq!(rest, b"");
        }
        drop(streams);
    }

    /// A server on a host, reached straight, reads the byte that says so
    /// and the header that says it is the stream, then the start mark from
    /// the client, as the other server, here, writes none; it answers with
    /// its own.
    #[test]
    fn a_server_reached_straight_reads_what_says_so() {
        let temp = tempfile::tempdir().unwrap();
        let first = temp.path().join("first");
        let (source, source_half) = here();
        // A server on a host, as SSH would carry it: it answers with the
        // start mark, then sends back all that comes after its first bytes.
        let script = "dd bs=1 count=3 of=\"$FIRST\" 2>/dev/null; \
                      printf '\\000ferry: start\\000'; exec cat";
        let opening = opening(source_half, there(script, &first, true), false);
        let mut wire = taken(&source);
        let streams = opening.join().unwrap().unwrap();
        // Its answer is the start mark the server here skips to.
        assert_eq!(started(&mut wire), b"");
        wire.write_all(b"frames").unwrap();
        // Back from it: the start mark the client wrote it, then the frames.
        let mut back = vec![0u8; start::MARK.len() + 6];
        wire.read_exact(&mut back).unwrap();
        assert_eq!(back, [start::MARK, b"frames"].concat());
        // Reaching a host, it is compressed, at level 1.
        assert_eq!(std::fs::read(&first).unwrap(), [STRAIGHT, 0, 1]);
        drop(wire);
        drop(streams);
    }

    /// Two servers on hosts are joined back to back: each reads its own
    /// first bytes, then the other's start mark and what the other sends.
    #[test]
    fn two_servers_there_are_joined_back_to_back() {
        let temp = tempfile::tempdir().unwrap();
        let (first, got) = (temp.path().join("first"), temp.path().join("got"));
        let script = |name: &str| {
            format!(
                "dd bs=1 count=3 of=\"$FIRST\".{name} 2>/dev/null; \
                 printf '\\000ferry: start\\000from {name}'; \
                 dd bs=1 count=20 of=\"$GOT\".{name} 2>/dev/null"
            )
        };
        let half = |name: &str| {
            let Half::There { mut command, .. } = there(&script(name), &first, true) else {
                unreachable!()
            };
            command.env("GOT", &got);
            Half::There {
                command,
                opens: Opens::Straight,
            }
        };
        let streams = open_halves(half("A"), half("B"), false).unwrap();
        // Each channel's process ends as it is done with its end.
        for carrier in &streams.carriers {
            carrier.wait();
        }
        drop(streams);
        for (name, other) in [("A", "B"), ("B", "A")] {
            let read = |path: &std::path::Path| {
                std::fs::read(format!("{}.{name}", path.display())).unwrap()
            };
            assert_eq!(read(&first), [STRAIGHT, 0, 1], "{name}");
            assert_eq!(
                read(&got),
                [start::MARK, format!("from {other}").as_bytes()].concat(),
                "{name}"
            );
        }
    }

    /// A joining process on a host, after what its shell printed, writes the
    /// start mark, which the server here skips to; it reads the header, with
    /// no byte before it.
    #[test]
    fn a_joining_process_writes_the_start_mark() {
        let temp = tempfile::tempdir().unwrap();
        let first = temp.path().join("first");
        let (source, source_half) = here();
        let script = "echo noise; printf '\\000ferry: start\\000'; \
                      dd bs=1 count=2 of=\"$FIRST\" 2>/dev/null; exec cat";
        let opening = opening(source_half, there(script, &first, false), false);
        let mut wire = taken(&source);
        let streams = opening.join().unwrap().unwrap();
        assert_eq!(started(&mut wire), b"noise\n");
        // The client's start mark comes back once the header is read.
        let mut back = vec![0u8; start::MARK.len()];
        wire.read_exact(&mut back).unwrap();
        assert_eq!(back, start::MARK);
        assert_eq!(std::fs::read(&first).unwrap(), [0, 1]);
        drop(wire);
        drop(streams);
    }
}
