//! Ferry's monitor on a host: what a host's first session becomes once Ferry
//! is there, so that nothing else Ferry runs on the host needs a session of
//! its own, each of which runs the user's login shell and its startup files;
//! and the top of what Ferry runs there, which it starts, watches, and ends.
//! See [Monitors](../../docs/design/architecture.md#monitors), and
//! [Connections](../../docs/design/architecture.md#connections).
//!
//! It listens on a Unix socket, which the client reaches as it reaches a
//! server's: straight, over a channel SSH forwards to it, or by a joining
//! process, where SSH will not forward to a socket. It says where, and its
//! build, on its standard output, in lines that a run's tag marks among what
//! the host's shell prints there. The first connection the client makes is
//! the one it follows the monitor by, within the silence: the link between
//! the client's monitor and this one, for their health, as a heartbeat each
//! way, and for control, as the client saying to stop, and this one saying
//! how each thing it started ended, and when one was paused. On each other
//! connection, the client asks it to start one thing, a worker, which then
//! has the connection as its input and output: no shell, nor what one left
//! running, can write to it; and its standard error as its lifeline, which
//! breaks once the monitor is gone, however it went.
//!
//! What to do is the core's to say; see [`crate::monitor`]. It has each
//! thing as a scope before that is started, so that a stop, or the link
//! lost, whenever it comes, misses nothing that was; once told to stop, or
//! once the link is lost, nothing more is started. Once the link is
//! lost, as when nothing came on it for the silence, or it ended, or the
//! client was gone before it ever followed, which closes the first session's
//! output, the monitor sends what it started SIGTERM, gives it the grace,
//! kills what is left, and ends.

use std::collections::{HashMap, HashSet};
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use crossbeam_channel::{Receiver, Sender};

use super::{Action, Core, Lost, New, Note, Phase, ROOT, Role, ScopeId, Signal, Timing};
use crate::build_info;
use crate::interrupt;
use crate::protocol::{self, Launch, Monitor, SudoAsks};
use crate::transport::child::{self, Child, Handle};
use crate::transport::join::{Listening, Silent};
use crate::transport::lifeline;
use crate::transport::pipes::{self, PipeWriter};
use crate::transport::scope::Scope;
use crate::transport::start;
use crate::transport::wire::Wire;

/// The kind of the lines the monitor says where it is in.
pub const LINE: &str = "monitor";

/// The most of what something run to its end says on standard error that
/// goes to the client.
const SAID: usize = 64 << 10;

/// What the monitor's core hears of, from the threads that watch.
enum Event {
    /// The client follows the monitor: the link is there.
    Followed,
    /// Something came on the link.
    Heard,
    /// What a worker's stream carried from the client's side came then, as
    /// the worker told on its lifeline: word from the client too.
    Carried(Instant),
    /// The client said to stop.
    Stop,
    /// The client asked how what the monitor started looks from outside.
    Look,
    /// The client heard nothing of `id` on the connection to start it on,
    /// which ended.
    Unanswered(u32),
    /// The link is lost.
    Lost(Lost),
    /// Something is to be started, as `id`: once the core has it, its scope
    /// goes to `go`; or why it is not to be, as once the monitor was told to
    /// stop.
    Launching {
        id: u32,
        go: Sender<Result<ScopeId, &'static str>>,
    },
    /// It was started.
    Launched { scope: ScopeId, child: Handle },
    /// It could not be.
    NotLaunched(ScopeId),
    /// It ended, and the client was told how.
    Told(ScopeId),
    /// The client's first connection went wrong, before it followed.
    Failed(anyhow::Error),
}

/// What the threads share: the link's writing end, once it came, and the
/// scope everything waits in, which ends as the link is lost.
struct Shared {
    following: Mutex<Option<PipeWriter>>,
    scope: Scope,
}

/// Runs the monitor, its lines marked with `tag`, until it ends, as the
/// link is lost.
pub fn run(tag: &str) -> Result<()> {
    // Both, until the client's first connection says which it reaches.
    let listening = Listening::open(false, true, true)?;
    let mut session = start::Session::standard()?;
    let socket = listening.socket().expect("listening on a socket");
    let (port, secret) = listening.port().expect("listening on a port");
    let lines = [
        format!("build={}", build_info::identity()).into_bytes(),
        [b"socket=".as_slice(), socket.as_os_str().as_bytes()].concat(),
        format!("port={port}").into_bytes(),
        format!("secret={secret}").into_bytes(),
    ];
    for line in &lines {
        session.say(tag, LINE, line)?;
    }
    session.say(tag, start::DONE, lines.len().to_string().as_bytes())?;
    let timing = Timing::wanted();
    let (events_in, events) = crossbeam_channel::unbounded();
    let (children_in, children) = crossbeam_channel::unbounded();
    let shared = Arc::new(Shared {
        following: Mutex::new(None),
        scope: Scope::new()?,
    });
    // The client holds the first session for as long as it keeps it: once
    // it lets go, it is gone, or done.
    {
        let events_in = events_in.clone();
        crate::threads::spawn("session", move || {
            session.wait_let_go();
            let _ = events_in.send(Event::Lost(Lost::Ended));
        });
    }
    {
        let shared = Arc::clone(&shared);
        crate::threads::spawn("accept", move || {
            accept(&listening, &shared, &events_in, &children_in)
        });
    }
    if let Some(build) = own_build() {
        let shared = Arc::clone(&shared);
        let every = crate::inject::build_used().unwrap_or(USED_EVERY);
        crate::threads::spawn("build-used", move || {
            while shared.scope.sleep(every) {
                // Should it fail, the build is as old as it was: a transfer
                // is not failed for it.
                let _ = used(&build);
            }
        });
    }
    drive(timing, &events, &children, &shared)
}

/// How often the monitor marks its build used: well within the hour an
/// install keeps one that was; see [`crate::prepare::install::keep_recent`].
const USED_EVERY: Duration = Duration::from_secs(600);

/// The directory of the build that runs here, where an install put it, as
/// `bin/<build>` in Ferry's directory; none where this is a program of
/// yours, as `--remote-ferry` names, whose directory is no matter of
/// Ferry's.
fn own_build() -> Option<PathBuf> {
    let program = std::env::current_exe().ok()?;
    let build = program.parent()?;
    let installed = program.file_name()? == "ferry"
        && build.file_name()? == build_info::identity().as_str()
        && build.parent()?.file_name()? == "bin";
    installed.then(|| build.to_owned())
}

/// Marks `build`, a build's directory, used now, as `touch` does, so that
/// an install by another client, which removes old builds, keeps it while
/// it runs: a watch, or a long transfer, starts servers from it later too.
fn used(build: &Path) -> io::Result<()> {
    let now = rustix::fs::Timespec {
        tv_sec: 0,
        tv_nsec: rustix::fs::UTIME_NOW,
    };
    Ok(rustix::fs::utimensat(
        rustix::fs::CWD,
        build,
        &rustix::fs::Timestamps {
            last_access: now,
            last_modification: now,
        },
        rustix::fs::AtFlags::empty(),
    )?)
}

/// Waits for connections until the link is lost, and takes each in turn.
fn accept(
    listening: &Listening,
    shared: &Arc<Shared>,
    events: &Sender<Event>,
    children: &child::Told,
) {
    let mut kept = false;
    loop {
        // Until the client follows the monitor, its first connection, which
        // it follows the monitor by, going wrong, or saying nothing, ends
        // the monitor. After, one gone wrong is only that connection's
        // matter, and is closed, as is one on which nothing came, or whose
        // first packet does not come: neither holds up the rest, and the link
        // says whether the client is there.
        let followed = shared.following.lock().expect("not poisoned").is_some();
        let (via, wire) = match listening.accept(&shared.scope) {
            Ok(accepted) => accepted,
            Err(error) if followed && error.is::<Silent>() => continue,
            Err(error) if !followed => {
                let error = error.context("the client did not follow the monitor");
                let _ = events.send(Event::Failed(error));
                return;
            }
            // The link is lost: nothing more is taken.
            Err(_) => return,
        };
        // The first says which way the client reaches the monitor: the
        // other closes. One by the port gave its secret.
        if !kept {
            listening.keep(via);
            kept = true;
        }
        // Taken in turn, so that the client's first connection, the one it
        // follows the monitor by, is taken before any it opens after it; the
        // client writes what each is for at once.
        if let Err(error) = take(wire, shared, events, children)
            && !followed
        {
            let error = error.context("the client did not follow the monitor");
            let _ = events.send(Event::Failed(error));
            return;
        }
    }
}

/// Takes a connection: the link, first, then each asking it to start
/// something.
fn take(
    mut wire: Wire,
    shared: &Arc<Shared>,
    events: &Sender<Event>,
    children: &child::Told,
) -> Result<()> {
    // What it is for comes first, within the silence from now.
    wire.within(Some(Timing::wanted().silence));
    let packet = protocol::receive(&mut wire)?.context("a connection closed at once")?;
    wire.within(None);
    match packet.decode::<Monitor>()? {
        Monitor::Follow { compress } => {
            let mut follower = shared.following.lock().expect("not poisoned");
            if follower.is_some() {
                bail!("the monitor is followed already");
            }
            // What a joining process handed over is held as long as the
            // monitor is followed by it: the joining process waits for it,
            // and its session, which `sshd` ends with it, closes the input
            // it handed over. The heartbeat goes on its pipe, among the rest.
            let mut connection = pipes::Connection::open(vec![wire], &pipes::link(compress))?;
            let mut reading = connection.reader(pipes::CONTROL);
            *follower = Some(connection.writer(pipes::CONTROL));
            drop(follower);
            let _ = events.send(Event::Followed);
            let events = events.clone();
            let shared = Arc::clone(shared);
            crate::threads::spawn("follow", move || {
                // Kept until the link is read to its end, or breaks.
                let _connection = connection;
                // Whatever comes is word from the client; it ends as the
                // client is done, or as the link breaks.
                loop {
                    let packet = match protocol::receive(&mut reading) {
                        Ok(Some(packet)) => packet,
                        Ok(None) | Err(_) => break,
                    };
                    let event = match packet.decode::<Monitor>() {
                        Ok(Monitor::Stop) => Event::Stop,
                        Ok(Monitor::Look) => Event::Look,
                        Ok(Monitor::Unanswered { id }) => Event::Unanswered(id),
                        Ok(Monitor::Beat) => {
                            crate::inject::beat("host heard");
                            Event::Heard
                        }
                        // Answered at once, as the client times it.
                        Ok(Monitor::Ping { id }) => {
                            tell(&shared, &Monitor::Pong { id });
                            Event::Heard
                        }
                        _ => Event::Heard,
                    };
                    if events.send(event).is_err() {
                        return;
                    }
                }
                let _ = events.send(Event::Lost(Lost::Ended));
            });
            Ok(())
        }
        Monitor::Launch { id, what } => {
            if shared.following.lock().expect("not poisoned").is_none() {
                bail!("asked to start something before being followed");
            }
            let mut command = command(&what)?;
            let not_started = |reason: String| tell(shared, &Monitor::NotStarted { id, reason });
            // The core has it before it is started: whatever it hears of
            // next, as a stop, is for this too.
            let (go, going) = crossbeam_channel::bounded(1);
            let _ = events.send(Event::Launching { id, go });
            let scope = match going.recv().unwrap_or(Err(STOPPED)) {
                Ok(scope) => scope,
                Err(why) => {
                    not_started(why.to_owned());
                    return Ok(());
                }
            };
            // What is run to its end says on standard error why it failed, as
            // `sudo` of a password, for the client to show; a server's own
            // goes where the monitor's does. Either way, its standard error
            // is its lifeline: once the monitor is gone, however it went, a
            // server sees it, and stops. The connection is its input and
            // output; what is left of it, the monitor holds.
            let ran_to_its_end = !matches!(what, Launch::Server { .. });
            let spawned = lifeline::pair().and_then(|(lifeline, stderr)| {
                let held = wire.give_to(&mut command)?;
                command.stderr(stderr);
                Ok((
                    Child::spawn(&mut command, Some(children.clone()))?,
                    lifeline,
                    held,
                ))
            });
            // Its copies of the connection go: the child's are the only ones.
            drop(command);
            let (child, lifeline, held) = match spawned {
                Ok(spawned) => spawned,
                Err(error) => {
                    let _ = events.send(Event::NotLaunched(scope));
                    not_started(error.to_string());
                    return Ok(());
                }
            };
            crate::inject::stall_if("launched");
            let _ = events.send(Event::Launched {
                scope,
                child: child.handle(),
            });
            let shared = Arc::clone(shared);
            let events = events.clone();
            crate::threads::spawn("output", move || {
                // What it says, read as it says it, all of it, so that it
                // never waits for room to say more: kept up to a size for
                // the client, or passed on. What its stream carried from
                // the client's side is word from the client.
                let mut said = Vec::new();
                lifeline.read(
                    |part| {
                        if ran_to_its_end {
                            let room = SAID.saturating_sub(said.len());
                            said.extend_from_slice(&part[..part.len().min(room)]);
                        } else {
                            let _ = io::stderr().write_all(part);
                        }
                    },
                    |ago| {
                        if let Some(at) = Instant::now().checked_sub(ago) {
                            let _ = events.send(Event::Carried(at));
                        }
                    },
                );
                let status = child.wait();
                // What a joining process handed over is held until the child
                // is done with it: the joining process waits for it.
                drop(held);
                let (code, signal) = (status.code(), status.signal());
                tell(
                    &shared,
                    &Monitor::Ended {
                        id,
                        code,
                        signal,
                        said,
                    },
                );
                let _ = events.send(Event::Told(scope));
            });
            Ok(())
        }
        other => bail!("expected to be followed, or asked to start something, got {other:?}"),
    }
}

/// Why nothing is started once the monitor was told to stop.
const STOPPED: &str = "stopped, as asked";

/// Why what the client could not ask for is not started.
const UNASKED: &str = "its connection ended before it was asked for";

/// What the monitor started, or is starting, as the client names it, until
/// the client is told how it ended.
struct Started {
    id: u32,
    /// Once it is started, until it ends.
    child: Option<Handle>,
    /// The signal it is to be sent once it is, the core having said so
    /// before.
    due: Option<Signal>,
}

impl Started {
    /// Sends it `signal`, or once it is started.
    fn signal(&mut self, signal: Signal) {
        match &self.child {
            None => self.due = Some(signal),
            Some(child) => child.signal(match signal {
                Signal::Term => child::Signal::Term,
                Signal::Kill => child::Signal::Kill,
            }),
        }
    }
}

/// The monitor's core, driven by what the threads hear, and by the time:
/// what it says to do is done here, until it says the monitor is over.
fn drive(
    timing: Timing,
    events: &Receiver<Event>,
    children: &Receiver<(u32, child::Event)>,
    shared: &Arc<Shared>,
) -> Result<()> {
    let mut driver = Driver {
        core: Core::host(timing, Instant::now()),
        timing,
        shared,
        launched: HashMap::new(),
        scopes: HashMap::new(),
        early: HashMap::new(),
        refused: HashSet::new(),
        beating: false,
    };
    loop {
        let timeout = driver
            .core
            .next()
            .map_or(Duration::from_secs(3600), |next| {
                next.saturating_duration_since(Instant::now())
            });
        crossbeam_channel::select! {
            recv(events) -> event => driver.hear(event.unwrap_or(Event::Lost(Lost::Ended)))?,
            recv(children) -> told => {
                if let Ok((pid, event)) = told {
                    driver.child(pid, event);
                }
            },
            default(timeout) => {},
        }
        driver.core.tick(Instant::now());
        for action in driver.core.take() {
            driver.act(action);
        }
    }
}

/// The thread that drives the core, and what it keeps of what was started.
struct Driver<'a> {
    core: Core,
    timing: Timing,
    shared: &'a Arc<Shared>,
    /// What was started, or is being, by its scope.
    launched: HashMap<ScopeId, Started>,
    /// The scope of each that runs, by its process ID.
    scopes: HashMap<u32, ScopeId>,
    /// What one did before it was known by its process ID.
    early: HashMap<u32, Vec<child::Event>>,
    /// What the client was told is not started, though what its connection
    /// brought may yet ask for it.
    refused: HashSet<u32>,
    beating: bool,
}

impl Driver<'_> {
    /// Takes what a thread heard; fails with why the client never followed.
    fn hear(&mut self, event: Event) -> Result<()> {
        let now = Instant::now();
        match event {
            Event::Followed => {
                self.core.phase(ROOT, Phase::Linked, now);
                if !self.beating {
                    self.beating = true;
                    beat(self.timing, self.shared);
                }
            }
            Event::Heard => self.core.heard(ROOT, now),
            Event::Carried(at) => self.core.heard(ROOT, at),
            Event::Stop => {
                self.core.heard(ROOT, now);
                self.core.stop(now);
            }
            Event::Look => {
                self.core.heard(ROOT, now);
                for Started { id, child, .. } in self.launched.values() {
                    if let Some(child) = child {
                        let outside = super::look::outside(child.id());
                        tell(self.shared, &Monitor::Looked { id: *id, outside });
                    }
                }
            }
            Event::Unanswered(id) => {
                self.core.heard(ROOT, now);
                if !self.launched.values().any(|started| started.id == id) {
                    self.refused.insert(id);
                    let reason = UNASKED.to_owned();
                    tell(self.shared, &Monitor::NotStarted { id, reason });
                }
            }
            Event::Lost(how) => self.core.lose(ROOT, how, now),
            Event::Launching { id, go } => {
                let _ = go.send(self.launching(id, now));
            }
            Event::Launched { scope, child } => {
                let pid = child.id();
                self.scopes.insert(pid, scope);
                if let Some(started) = self.launched.get_mut(&scope) {
                    started.child = Some(child);
                    if let Some(signal) = started.due.take() {
                        started.signal(signal);
                    }
                }
                for event in self.early.remove(&pid).unwrap_or_default() {
                    self.child(pid, event);
                }
            }
            Event::NotLaunched(scope) => {
                self.core.exited(scope, now);
                self.core.let_go(scope);
                self.launched.remove(&scope);
            }
            Event::Told(scope) => {
                self.launched.remove(&scope);
            }
            Event::Failed(error) => return Err(error),
        }
        Ok(())
    }

    /// Has the core have `id`, which is to be started, as a scope: that, or
    /// why it is not to be.
    fn launching(&mut self, id: u32, now: Instant) -> Result<ScopeId, &'static str> {
        if self.refused.remove(&id) {
            return Err(UNASKED);
        }
        let new = New::Process {
            pid: 0,
            role: Role::Worker,
        };
        let scope = self.core.open(ROOT, new, now);
        // Ended as it was opened: it would only be started to be stopped.
        if self.core.ending(scope).is_some() {
            self.core.exited(scope, now);
            self.core.let_go(scope);
            return Err(STOPPED);
        }
        let (child, due) = (None, None);
        self.launched.insert(scope, Started { id, child, due });
        Ok(scope)
    }

    /// What the process `pid`, which the monitor started, did.
    fn child(&mut self, pid: u32, event: child::Event) {
        let Some(&scope) = self.scopes.get(&pid) else {
            self.early.entry(pid).or_default().push(event);
            return;
        };
        match event {
            child::Event::Paused => self.core.paused(scope),
            child::Event::Resumed => self.core.resumed(scope),
            child::Event::Exited(_) => {
                self.core.exited(scope, Instant::now());
                // Nothing more is seen of it, nor sent it, nor kept, once
                // the client is told, as a watch starts servers round after
                // round.
                if let Some(started) = self.launched.get_mut(&scope) {
                    started.child = None;
                }
                self.scopes.remove(&pid);
                self.core.let_go(scope);
            }
        }
    }

    /// Does what the core said.
    fn act(&mut self, action: Action) {
        let id = |scope: &ScopeId| self.launched.get(scope).map(|started| started.id);
        match action {
            Action::Signal(scope, signal) => {
                if let Some(started) = self.launched.get_mut(&scope) {
                    started.signal(signal);
                }
            }
            // What waits for the link, or for connections, stops.
            Action::End(ROOT, _) => self.shared.scope.end("the link to the client was lost"),
            Action::Note(Note::Paused(scope)) => {
                if let Some(id) = id(&scope) {
                    tell(self.shared, &Monitor::Paused { id });
                }
            }
            Action::Note(Note::Resumed(scope)) => {
                if let Some(id) = id(&scope) {
                    tell(self.shared, &Monitor::Resumed { id });
                }
            }
            Action::Note(Note::Awaiting(scopes)) => {
                let ids = scopes.iter().filter_map(id).collect();
                tell(self.shared, &Monitor::Awaiting { ids });
            }
            // The socket it listened on goes, as on a signal.
            Action::Over(_) => interrupt::stop(0),
            // A host's monitor goes in no rounds.
            Action::End(..)
            | Action::RoundOver(_)
            | Action::Close(_)
            | Action::SendStop(_)
            | Action::Ask(_)
            | Action::Note(Note::Stopping { .. } | Note::Abandoned(_)) => {}
        }
    }
}

/// Sends the client a heartbeat on the link every beat, in a thread of its
/// own, until the link is lost.
fn beat(timing: Timing, shared: &Arc<Shared>) {
    let shared = Arc::clone(shared);
    crate::threads::spawn("heartbeat", move || {
        loop {
            crate::inject::beat("host sent");
            tell(&shared, &Monitor::Beat);
            if !shared.scope.sleep(timing.beat) {
                return;
            }
        }
    });
}

/// Tells the client `message` on the link, should it still be there.
fn tell(shared: &Shared, message: &Monitor) {
    let mut follower = shared.following.lock().expect("not poisoned");
    if let Some(out) = follower.as_mut() {
        let _ = protocol::send(out, message).and_then(|()| Ok(out.flush()?));
    }
}

/// The command that starts `what`: this binary, through `sudo` should it ask
/// to be.
fn command(what: &Launch) -> Result<Command> {
    let program = std::env::current_exe().context("find the ferry binary")?;
    let through_sudo = |asks: &SudoAsks, arguments: &[&str]| {
        let mut command = Command::new("sudo");
        match asks {
            SudoAsks::Nothing => command.args(["-n", "--"]),
            SudoAsks::Password => command.args(["-k", "-S", "-p", "", "--"]),
        };
        command.arg(&program).args(arguments);
        command
    };
    let mut command = match what {
        Launch::Server { sudo: None, port } => {
            let mut command = Command::new(&program);
            command.args(["server", "--lifeline"]);
            if *port {
                command.arg("--port");
            }
            command
        }
        Launch::Server {
            sudo: Some(asks),
            port: false,
        } => through_sudo(asks, &["server", "--sudo", "--lifeline"]),
        Launch::Server {
            sudo: Some(asks),
            port: true,
        } => through_sudo(asks, &["server", "--sudo", "--lifeline", "--port"]),
        Launch::SudoCheck { asks } => through_sudo(asks, &["build-id"]),
        Launch::Fixture { arguments } => {
            let mut command = Command::new(&program);
            command
                .args(["fixture", "--until-stdin-closes"])
                .args(arguments);
            command
        }
    };
    crate::limits::restore_in_child(&mut command);
    interrupt::unblock_in_child(&mut command);
    Ok(command)
}
