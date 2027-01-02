//! Ferry's monitor on a host, as the client has it: the host's first
//! session, become [`crate::monitor::host`]. The client follows it on one
//! connection, which it lives as long as, and asks it on each other to start
//! one thing, which then has that connection as its input and output: a
//! server. It says on the connection it is followed by, the link, how each
//! ended. A heartbeat goes on the link each way every
//! [`BEAT`](crate::monitor::BEAT), so that either side takes the other for
//! gone once nothing came on it for [`SILENCE`](crate::monitor::SILENCE), as
//! a connection that dropped without a word would leave it: neither waits
//! for `sshd` to find that, which may take hours. See
//! [Monitors](../../docs/design/architecture.md#monitors).

use std::collections::HashMap;
use std::io::{Read, Write};
use std::os::unix::process::ExitStatusExt;
use std::process::ExitStatus;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};

use super::child::Child;
use super::pipes::{self, PipeWriter};
use super::wire::Wire;
use super::{ControlConnection, FirstSession, NotForwarded, Program, Reach, Transport};
use crate::monitor::client::Node;
use crate::monitor::{Lost, Phase, Timing};
use crate::protocol::{self, Launch, Monitor as Message, SudoAsks};
use crate::remote::shell::quote;

/// The monitor on a host.
pub struct Monitor {
    transport: Arc<Transport>,
    /// Where it runs, as a message names it.
    place: String,
    /// The ways to reach it, in the order tried: its socket, then its port;
    /// or, where what reaches it joins it through the shell, that alone.
    reaches: Vec<Reach>,
    /// The way that reached it first, which the rest take.
    reach: Mutex<Option<Reach>>,
    /// The connection it is followed by: closed, it ends.
    following: Mutex<Option<Following>>,
    /// The first session, which it runs in.
    session: Mutex<Option<FirstSession>>,
    /// How what it started ended, as it said.
    said: Arc<Said>,
    /// The ID of the next thing it starts.
    next: AtomicU32,
    /// The level the link to it is compressed at, if it is.
    compress: Option<i32>,
    /// The round trip to it, once it is timed.
    round_trip: Arc<OnceLock<Option<Duration>>>,
}

/// What the monitor said of what it started, and whether it is gone.
#[derive(Default)]
struct Said {
    state: Mutex<SaidState>,
    changed: Condvar,
}

#[derive(Default)]
struct SaidState {
    /// How each ended, once it has, by its ID: of those a [`Launched`] is
    /// there to ask for, and no others, as a watch starts servers round
    /// after round.
    ended: HashMap<u32, Option<EndedSo>>,
    /// The servers it started, as the client's monitor has them, by ID: told
    /// what the monitor says of each, until it ended. Each holds a
    /// descriptor.
    workers: HashMap<u32, Node>,
    /// The connection it is followed by ended: it says nothing more.
    gone: bool,
    /// Why that connection was taken for broken, if it was, rather than
    /// ending.
    broke: Option<String>,
    /// When the answer to each `Ping` came, by its ID.
    pongs: HashMap<u32, Instant>,
}

/// How something the monitor started ended, and what it said on standard
/// error, or why it could not be started.
type EndedSo = std::result::Result<(ExitStatus, Vec<u8>), String>;

impl SaidState {
    /// What `id` is ended `so`: kept for what waits for it, if anything
    /// does, as first said. Returns the server it is, of which nothing more is said.
    fn ended(&mut self, id: u32, so: EndedSo) -> Option<Node> {
        if let Some(ended) = self.ended.get_mut(&id) {
            ended.get_or_insert(so);
        }
        self.workers.remove(&id)
    }
}

/// The connection the monitor is followed by, as the client writes it: its
/// writing end, shared with what sends the heartbeat, and taken to close it;
/// and what carries it.
struct Following {
    writing: Arc<Mutex<Option<PipeWriter>>>,
    carrier: Option<Child>,
}

impl Monitor {
    /// Has the host's first session, `session`, become the monitor, running
    /// `program`, and follows it once it says where it is. Given `join`,
    /// what the client opens to it runs what that makes of its socket.
    pub fn start(
        transport: Arc<Transport>,
        mut session: FirstSession,
        program: &str,
        join: impl Fn(&str) -> Option<String>,
        compress: Option<i32>,
    ) -> Result<Arc<Self>> {
        let place = transport.place().to_owned();
        let tag = session.tag().to_owned();
        // An install that read the rest of the session's input became the
        // monitor on its own.
        if !session.becoming_monitor() {
            session.send(&format!(
                "ferry_become {} monitor --tag {}",
                quote(program),
                quote(&tag)
            ))?;
        }
        let lines = session
            .read_part()
            .with_context(|| format!("Ferry's monitor on {place} did not start"))?;
        session.became_monitor();
        // It is to be followed within the silence.
        transport.node().phase(Phase::Linking);
        let value = |key: &str| {
            lines.iter().find_map(|line| {
                (line.kind == crate::monitor::host::LINE)
                    .then(|| line.content.strip_prefix(format!("{key}=").as_bytes()))
                    .flatten()
                    .map(|value| String::from_utf8_lossy(value).into_owned())
            })
        };
        let build = value("build").context("the monitor did not say its build")?;
        let ours = crate::build_info::identity();
        if build != ours {
            bail!("the monitor on {place} is build {build}, but the client is build {ours}");
        }
        let socket = value("socket").context("the monitor did not say where it is")?;
        let reaches = match join(&socket) {
            Some(join) => vec![Reach::Join(join)],
            None => {
                let number = value("port")
                    .and_then(|port| port.parse().ok())
                    .context("the monitor did not say its port")?;
                let secret = value("secret").context("the monitor did not say its secret")?;
                vec![Reach::Socket(socket), Reach::Port { number, secret }]
            }
        };
        let monitor = Arc::new(Self {
            transport,
            place,
            reaches,
            reach: Mutex::new(None),
            following: Mutex::new(None),
            session: Mutex::new(Some(session)),
            said: Arc::new(Said::default()),
            next: AtomicU32::new(0),
            compress,
            round_trip: Arc::new(OnceLock::new()),
        });
        monitor.follow()?;
        Ok(monitor)
    }

    /// The round trip to the host's monitor, over the link, timed once, as
    /// it is followed, while the servers start, so that no one waits for it
    /// alone, and a watch's later rounds not at all; none once the link is
    /// gone. What waits for the answer waits as the link lives, as the
    /// heartbeat says.
    pub fn round_trip(&self) -> Option<Duration> {
        *self.round_trip.wait()
    }

    /// Opens the connection the monitor is followed by, the first way that
    /// reaches it, which the rest then take, and reads what it says there
    /// until it ends.
    fn follow(&self) -> Result<()> {
        let host = self.transport.node().clone();
        let link = self.transport.link().clone();
        let name = format!("the link to {}", self.place);
        let mut reached = None;
        for reach in &self.reaches {
            match self.transport.connect(reach, &link, &name) {
                Ok(wire) => {
                    reached = Some((reach.clone(), wire));
                    break;
                }
                Err(error) if error.is::<NotForwarded>() => {}
                Err(error) => return Err(error),
            }
        }
        let Some((reach, mut carried)) = reached else {
            bail!(
                "{}: SSH forwarded a channel neither to Ferry's socket there nor to its port, \
                 as where sshd forwards nothing; --remote-join has what reaches it join it \
                 through the shell on the host instead",
                self.place
            );
        };
        *self.reach.lock().expect("not poisoned") = Some(reach);
        let compress = self.compress;
        protocol::send(&mut carried, &Message::Follow { compress })
            .with_context(|| format!("follow the monitor on {}", self.place))?;
        // Once it knows what the connection is for, the monitor goes on its
        // pipe, control, and so does the client, with the heartbeat among the
        // rest: it is the host's Liveness from now on, and what telling its
        // monitor to stop goes on.
        let scope = link.scope().clone();
        let carrier = carried.take_carrier();
        let mut connection =
            pipes::Connection::open_within(carried, &pipes::link(compress), scope.child()?)
                .with_context(|| format!("follow the monitor on {}", self.place))?;
        let mut reading = connection.reader(pipes::CONTROL);
        let writing = Arc::new(Mutex::new(Some(connection.writer(pipes::CONTROL))));
        host.phase(Phase::Linked);
        beat(Timing::wanted(), &writing, scope.clone());
        {
            let writing = Arc::clone(&writing);
            host.on_look(move || {
                let mut out = writing.lock().expect("not poisoned");
                if let Some(out) = out.as_mut() {
                    let _ = protocol::send(out, &Message::Look).and_then(|()| Ok(out.flush()?));
                }
            });
        }
        {
            let writing = Arc::clone(&writing);
            host.on_stop(move || {
                let mut out = writing.lock().expect("not poisoned");
                if let Some(out) = out.as_mut() {
                    let _ = protocol::send(out, &Message::Stop).and_then(|()| Ok(out.flush()?));
                }
            });
        }
        {
            // Closed once what works on the host is done: the monitor there
            // then ends, and so does what carries the link.
            let writing = Arc::clone(&writing);
            link.on_close(move || {
                if let Some(writing) = writing.lock().expect("not poisoned").take() {
                    writing.close();
                }
            });
        }
        let said = Arc::clone(&self.said);
        let heard = self.transport.heard();
        crate::threads::spawn("follow", move || {
            // Kept until the link is read to its end, or breaks.
            let _connection = connection;
            let broke = loop {
                let packet = match protocol::receive(&mut reading) {
                    Ok(Some(packet)) => packet,
                    Ok(None) => break None,
                    Err(error) => break Some(format!("{error:#}")),
                };
                host.heard();
                if let Some(heard) = &heard {
                    *heard.lock().expect("not poisoned") = Some(Instant::now());
                }
                let worker = |id: u32| {
                    said.state
                        .lock()
                        .expect("not poisoned")
                        .workers
                        .get(&id)
                        .cloned()
                };
                let (id, ended) = match packet.decode::<Message>() {
                    Ok(Message::Paused { id }) => {
                        if let Some(worker) = worker(id) {
                            worker.paused();
                        }
                        continue;
                    }
                    Ok(Message::Resumed { id }) => {
                        if let Some(worker) = worker(id) {
                            worker.resumed();
                        }
                        continue;
                    }
                    Ok(Message::Beat) => {
                        crate::inject::beat("client heard");
                        continue;
                    }
                    Ok(Message::Pong { id }) => {
                        let mut state = said.state.lock().expect("not poisoned");
                        state.pongs.insert(id, Instant::now());
                        said.changed.notify_all();
                        continue;
                    }
                    Ok(Message::Looked { id, outside }) => {
                        if let Some(worker) = worker(id) {
                            worker.looked(outside);
                        }
                        continue;
                    }
                    Ok(Message::Ended {
                        id,
                        code,
                        signal,
                        said,
                    }) => {
                        let raw = match (code, signal) {
                            (Some(code), _) => (code & 0xff) << 8,
                            (None, Some(signal)) => signal & 0x7f,
                            (None, None) => 0xff << 8,
                        };
                        (id, Ok((ExitStatus::from_raw(raw), said)))
                    }
                    Ok(Message::NotStarted { id, reason }) => (id, Err(reason)),
                    _ => continue,
                };
                let status = ended.as_ref().ok().map(|(status, _)| *status);
                // The client's monitor hears of it before what waits for it
                // does.
                let mut state = said.state.lock().expect("not poisoned");
                if let Some(worker) = state.ended(id, ended) {
                    match status {
                        Some(status) => worker.ended(status),
                        None => worker.not_started(),
                    }
                }
                drop(state);
                said.changed.notify_all();
            };
            // Ended, or broken, the link says no more: its monitor is gone,
            // which the client's monitor may have found first.
            host.lose(Lost::Ended);
            let mut state = said.state.lock().expect("not poisoned");
            state.gone = true;
            state.broke = broke;
            drop(state);
            said.changed.notify_all();
        });
        {
            let (writing, said) = (Arc::clone(&writing), Arc::clone(&self.said));
            let round_trip = Arc::clone(&self.round_trip);
            crate::threads::spawn("round-trip", move || {
                let _ = round_trip.set(time(&writing, &said));
            });
        }
        *self.following.lock().expect("not poisoned") = Some(Following { writing, carrier });
        Ok(())
    }

    /// A new connection to the monitor, the way that reached it first, what
    /// carries it a scope of `under`'s, `name`d.
    fn connect(&self, under: &Node, name: &str) -> Result<Wire> {
        let reach = self.reach.lock().expect("not poisoned").clone();
        let reach = reach.context("the monitor is not followed")?;
        self.transport
            .connect(&reach, under, name)
            .with_context(|| format!("reach the monitor on {}", self.place))
    }

    /// Whether the monitor is reached by its port: then so are the servers
    /// it starts.
    fn by_port(&self) -> bool {
        matches!(
            *self.reach.lock().expect("not poisoned"),
            Some(Reach::Port { .. })
        )
    }

    /// Has the monitor start a server, through `sudo` as `sudo` says,
    /// writing `first` to it before anything else, as the password `sudo`
    /// reads; returns its control connection. The server is `worker`, as
    /// the client's monitor has it, told what the monitor says of it.
    pub fn server(
        self: &Arc<Self>,
        sudo: Option<SudoAsks>,
        first: &[u8],
        worker: &Node,
    ) -> Result<ControlConnection> {
        let port = self.by_port();
        let (wire, program) = self.launch(Launch::Server { sudo, port }, first, Some(worker))?;
        Ok(ControlConnection::new(&self.place, program, wire, worker))
    }

    /// Has the monitor run `what`, which reads nothing but `first`, until
    /// it ends; returns what it wrote, what it said, and how it ended. Its
    /// input stays open until then, as something that stops once its input
    /// closes would.
    pub fn run(self: &Arc<Self>, what: Launch, first: &[u8]) -> Result<Ran> {
        let (mut wire, program) = self.launch(what, first, None)?;
        let Program::Launched {
            mut carrier,
            launched,
        } = program
        else {
            unreachable!("the monitor starts it");
        };
        let mut output = Vec::new();
        let _ = wire.read_to_end(&mut output);
        // Ended, its connection may never have brought the asking.
        launched.unanswered();
        let ended = launched.ended(&mut carrier, Some(Timing::wanted().silence));
        // What carries its connection ends as the connection has: waited
        // for, unless the host is lost meanwhile.
        if let Some(carrier) = &carrier {
            let _ = carrier.wait_in(self.transport.link().scope(), None);
        }
        wire.end();
        if let Some(carrier) = carrier {
            carrier.kill();
            carrier.wait();
        }
        Ok(match ended? {
            Ok((status, said)) => Ran::Ended {
                status,
                output,
                said,
            },
            Err(reason) => Ran::NotStarted(reason),
        })
    }

    /// Has the monitor start `what`, writing `first` to it before anything
    /// else; returns the connection, its input and output, and what was
    /// started. What it starts is `worker`, if given, as the client's
    /// monitor has it, and what carries its connection a scope of it; else
    /// that is of the link's.
    pub(super) fn launch(
        self: &Arc<Self>,
        what: Launch,
        first: &[u8],
        worker: Option<&Node>,
    ) -> Result<(Wire, Program)> {
        let under = worker.unwrap_or(self.transport.link());
        let name = format!("the channel to {}", self.place);
        let mut wire = self.connect(under, &name)?;
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        {
            let mut state = self.said.state.lock().expect("not poisoned");
            state.ended.insert(id, None);
            if let Some(worker) = worker {
                state.workers.insert(id, worker.clone());
            }
        }
        let launched = Launched {
            id,
            monitor: Arc::clone(self),
        };
        protocol::send(&mut wire, &Message::Launch { id, what })
            .and_then(|()| Ok(wire.write_all(first)?))
            .with_context(|| format!("ask the monitor on {} to start a server", self.place))?;
        let carrier = wire.take_carrier();
        Ok((wire, Program::Launched { carrier, launched }))
    }
}

impl Drop for Monitor {
    /// The link closed, and what carries it, and the first session the
    /// monitor runs in, ended, should they not be already: the client's
    /// monitor closes the link in order once all on the host is done, and
    /// waits for them to end, so that this is only for what ends without it,
    /// as on a failure, or `ferry test`'s end.
    fn drop(&mut self) {
        if let Some(following) = self.following.lock().expect("not poisoned").take() {
            let Following { writing, carrier } = following;
            if let Some(writing) = writing.lock().expect("not poisoned").take() {
                writing.close();
            }
            if let Some(carrier) = carrier.as_ref() {
                carrier.kill();
                carrier.wait();
            }
        }
        drop(self.session.lock().expect("not poisoned").take());
    }
}

/// Sends the monitor a heartbeat on the link every beat, in a thread of its
/// own, until the link is closed, or broken, or its scope ends.
fn beat(timing: Timing, writing: &Arc<Mutex<Option<PipeWriter>>>, scope: super::scope::Scope) {
    let writing = Arc::clone(writing);
    crate::threads::spawn("heartbeat", move || {
        while scope.sleep(timing.beat) {
            let mut out = writing.lock().expect("not poisoned");
            let Some(out) = out.as_mut() else {
                return;
            };
            crate::inject::beat("client sent");
            if protocol::send(out, &Message::Beat)
                .and_then(|()| Ok(out.flush()?))
                .is_err()
            {
                return;
            }
        }
    });
}

/// Times the round trip on the link that `writing` writes, its answers
/// noted in `said`: the least of [`PINGS`], each answered at once, as what
/// else the client and the host do meanwhile may hold one up, and none
/// makes one shorter; none once the link is gone.
fn time(writing: &Mutex<Option<PipeWriter>>, said: &Said) -> Option<Duration> {
    let mut least: Option<Duration> = None;
    for id in 0..PINGS {
        let sent = Instant::now();
        {
            let mut out = writing.lock().expect("not poisoned");
            let out = out.as_mut()?;
            crate::inject::beat("client pinged");
            protocol::send(out, &Message::Ping { id })
                .and_then(|()| Ok(out.flush()?))
                .ok()?;
        }
        let mut state = said.state.lock().expect("not poisoned");
        let came = loop {
            if let Some(came) = state.pongs.remove(&id) {
                break came;
            }
            if state.gone {
                return None;
            }
            state = said.changed.wait(state).expect("not poisoned");
        };
        let round_trip = came.saturating_duration_since(sent);
        least = Some(least.map_or(round_trip, |least| least.min(round_trip)));
    }
    least
}

/// How many times the round trip to a host is timed.
const PINGS: u32 = 3;

/// What came of something the monitor ran to its end.
pub enum Ran {
    /// It ran, wrote `output`, said `said` on standard error, and ended so.
    Ended {
        status: ExitStatus,
        output: Vec<u8>,
        said: Vec<u8>,
    },
    /// It could not be started, for this reason.
    NotStarted(String),
}

/// Something the monitor started, as the client waits for it to end: how it
/// did is kept while this is.
pub struct Launched {
    id: u32,
    monitor: Arc<Monitor>,
}

impl Drop for Launched {
    fn drop(&mut self) {
        if let Ok(mut state) = self.monitor.said.state.lock() {
            state.ended.remove(&self.id);
        }
    }
}

impl Launched {
    /// Its connection ended, or broke, before it answered, or as it ended:
    /// the monitor says that it was not started, should it not have been,
    /// where no one would say how it ended.
    pub(super) fn unanswered(&self) {
        let following = self.monitor.following.lock().expect("not poisoned");
        let Some(writing) = following.as_ref().map(|link| Arc::clone(&link.writing)) else {
            return;
        };
        drop(following);
        let mut out = writing.lock().expect("not poisoned");
        if let Some(out) = out.as_mut() {
            let _ = protocol::send(out, &Message::Unanswered { id: self.id })
                .and_then(|()| Ok(out.flush()?));
        }
    }

    /// Waits until the monitor says how it ended. Should the monitor be
    /// gone first, as when its SSH connection dropped, `carrier`, what
    /// carries its connection, says why. Given `within`, the monitor is to
    /// say so by then, or it never will, and its end is waited for no more.
    pub(super) fn wait(
        &self,
        carrier: &mut Option<Child>,
        within: Option<Duration>,
    ) -> Result<ExitStatus> {
        self.ended(carrier, within)?
            .map(|(status, _)| status)
            .map_err(|reason| anyhow!("it could not be started: {reason}"))
    }

    /// Waits until the monitor says how it ended, or why it could not be
    /// started; as [`Launched::wait`].
    fn ended(&self, carrier: &mut Option<Child>, within: Option<Duration>) -> Result<EndedSo> {
        let said = &self.monitor.said;
        let due = within.map(|within| (Instant::now() + within, within));
        let mut state = said.state.lock().expect("not poisoned");
        loop {
            if let Some(ended) = state.ended.get_mut(&self.id).and_then(Option::take) {
                return Ok(ended);
            }
            if state.gone {
                drop(state);
                return Err(self.gone(carrier));
            }
            let Some((due, within)) = due else {
                state = said.changed.wait(state).expect("not poisoned");
                continue;
            };
            let left = due.saturating_duration_since(Instant::now());
            if left.is_zero() {
                if let Some(worker) = state.workers.remove(&self.id) {
                    worker.not_started();
                }
                bail!(
                    "Ferry's monitor on {} did not say how it ended within {} s",
                    self.monitor.place,
                    within.as_secs()
                );
            }
            state = said
                .changed
                .wait_timeout(state, left)
                .expect("not poisoned")
                .0;
        }
    }

    /// Why the monitor went before saying how this ended: its SSH connection
    /// dropped, as `ssh` says, with 255, once it ends too, as it does once
    /// the client's monitor takes the host for lost; or else it ended.
    fn gone(&self, carrier: &mut Option<Child>) -> anyhow::Error {
        if let Some(carrier) = carrier
            && let Ok(Some(status)) = carrier.wait_in(self.monitor.transport.link().scope(), None)
            && status.code() == Some(255)
        {
            return anyhow!("the SSH connection its server ran over dropped");
        }
        let broke = self
            .monitor
            .said
            .state
            .lock()
            .expect("not poisoned")
            .broke
            .clone();
        match broke {
            Some(why) => anyhow!(
                "Ferry's monitor on {} was taken for gone before it said how the server did: {why}",
                self.monitor.place
            ),
            None => anyhow!(
                "Ferry's monitor on {} ended before it said how the server did",
                self.monitor.place
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Nothing is kept of a server that ended, but how it did, and that
    /// only while something may ask.
    #[test]
    fn nothing_is_kept_of_what_ended() {
        let mut state = SaidState::default();
        let ended = || Ok((ExitStatus::from_raw(0), Vec::new()));
        for id in 0..2 {
            state.workers.insert(id, Node::detached().unwrap());
        }
        // The first is asked after; the second no more.
        state.ended.insert(0, None);
        for id in 0..2 {
            assert!(state.ended(id, ended()).is_some());
        }
        assert!(state.workers.is_empty());
        assert_eq!(state.ended.keys().collect::<Vec<_>>(), [&0]);
        assert!(state.ended[&0].is_some());
        // Said again, or of what was no server, it is no one's.
        assert!(state.ended(7, ended()).is_none());
        assert_eq!(state.ended.len(), 1);
    }
}
