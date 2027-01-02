//! The transport: how the client reaches the place of each side, this machine
//! or a host. Nothing else in Ferry runs `ssh`, or knows whether a place is
//! this machine or another; see the
//! [architecture](../../docs/design/architecture.md#transport).
//!
//! Opening a transport is the first thing that reaches a place: for a host, it
//! opens the SSH connection, only logged in, running nothing. A host has one
//! SSH connection, and only one: a host name may lead to several machines,
//! as a cluster's login nodes, and a second connection could reach another
//! one than the server's. Through it, the client then opens:
//!
//! - the host's **first session**, its only one, as each session runs the
//!   user's login shell and its startup files: it probes the host, installs
//!   Ferry there if it must, and becomes Ferry's [`monitor`];
//! - **control connections**: each a plain byte stream to one program, a
//!   server, which lives as long as its control connection; on a host, the
//!   monitor starts it on a channel to its socket, which no shell can write
//!   to;
//! - the **stream** between a transfer's two servers, over the SSH
//!   connection, which the client makes and hands to the servers, never
//!   touching what goes on it; see [`streams`]. Each server has it as a
//!   [`wire`], which carries what the peers send each other.
//!
//! Every connection, at either end, is read and written as a [`Wire`], and
//! nowhere else: whatever waits on one waits within its scope, which ends
//! as the place it reaches is lost.

pub mod child;
pub mod join;
pub mod lifeline;
pub mod monitor;
pub mod pipes;
pub mod scope;
pub mod ssh;
pub mod start;
pub mod streams;
pub mod wire;

use std::io::{BufReader, BufWriter, Read, Write};
use std::net::TcpStream;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail};

pub use join::{Joining, STRAIGHT, join, listen};

use crate::handshake;
use crate::interrupt;
use crate::monitor::client::Node;
use crate::monitor::{New, Phase, Role};
use crate::protocol::{self, Hello, Message, Welcome};
use crate::remote::Location;
use child::Child;
use scope::Scope;
use ssh::Ssh;
use wire::Wire;

/// How the client has each connection it makes compressed, as it reaches a
/// host or not: every pipe of one compressed is, at one zstd level.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Compression {
    /// `--no-compress`: none is.
    pub off: bool,
    /// `--compress-level`: each is, at this level, on this machine too.
    pub level: Option<i32>,
}

impl Compression {
    /// The level a connection is compressed at, if it is: one reaching a
    /// host at level 1, unless another is asked for; one on this machine
    /// only if one is.
    pub fn level(self, remote: bool) -> Option<i32> {
        if self.off {
            None
        } else {
            self.level.or(remote.then_some(1))
        }
    }
}

/// How a place is reached.
pub enum Transport {
    /// This machine: programs run as child processes, each a scope of the
    /// client's monitor under the given one.
    Local(Node),
    /// A host, over SSH: programs run in sessions of its SSH connection,
    /// already logged in, and held open for the whole run.
    Ssh(Held),
}

/// The SSH connection, logged in, and the `ssh -N` that holds it open, if
/// one does; and the host as the client's monitor has it, with the link to
/// its monitor under it, the connections that link carries.
pub struct Held {
    ssh: Ssh,
    holder: Option<Holder>,
    host: Node,
    link: Node,
    /// When anything last came from the host, on any of its connections.
    heard: Heard,
    /// When the host's monitor node was last told so.
    told: Mutex<Option<std::time::Instant>>,
}

#[cfg(test)]
impl Held {
    /// A host no one logged in to, for a test.
    fn detached(host: &str, configured: ssh::Configured) -> Result<Self> {
        Ok(Self {
            ssh: Ssh::new(host, configured, &Scope::new()?)?,
            holder: None,
            host: Node::detached()?,
            link: Node::detached()?,
            heard: Arc::new(Mutex::new(None)),
            told: Mutex::new(None),
        })
    }
}

/// How often, at most, the client's monitor is told that word came from a
/// host: it judges silences of seconds, and what comes of a dry run's
/// listing is a packet for every path, each an event for it, where the
/// remote dry run of 200,000 paths took 7 to 12% more CPU.
const TELL_HEARD: std::time::Duration = std::time::Duration::from_millis(100);

/// Whether word heard `at` is to be told, [`TELL_HEARD`] or more after what
/// was told last, `told`, which it then is.
fn due_to_tell(told: &Mutex<Option<std::time::Instant>>, at: std::time::Instant) -> bool {
    let mut told = told.lock().expect("not poisoned");
    if told.is_some_and(|told| at < told + TELL_HEARD) {
        return false;
    }
    *told = Some(at);
    true
}

impl Drop for Held {
    fn drop(&mut self) {
        if let Some(holder) = self.holder.take() {
            holder.end();
        }
    }
}

/// An `ssh -N` that logged in, and still ran once the master was up: the
/// master itself, where no `ControlPersist` moved that to the background.
struct Holder {
    child: Child,
    /// Ends it should Ferry exit on a signal: nothing else would, its input
    /// being none of Ferry's, and it would keep the master up.
    _ending: interrupt::EndOnExit,
}

impl Holder {
    /// Ends it, and waits for it.
    fn end(self) {
        self.child.kill();
        self.child.wait();
    }

    /// Ends one that may be asking for a password in the terminal: told to
    /// end, `ssh` first puts back the terminal's echo, which it turned off.
    /// One that does not within [`STOP_WAIT`] is killed.
    fn stop(self) {
        self.child.signal(child::Signal::Term);
        if self
            .child
            .wait_until(std::time::Instant::now() + STOP_WAIT)
            .is_none()
        {
            self.end();
        }
    }
}

impl Transport {
    /// Opens the transport to a location's place. For a host, this opens
    /// its SSH connection, and runs nothing there: it is only logged in,
    /// and held open. A password or an OTP is asked for here, if it needs
    /// one; if it cannot be opened, neither is the transport. A host is a
    /// scope of the client's monitor under `under`, logging in.
    pub fn open(location: &Location, under: &Node) -> Result<Self> {
        let Location::Remote { host, .. } = location else {
            return Ok(Self::Local(under.clone()));
        };
        let node = under.open(New::Host, host)?;
        let link = node.open(New::Plain, &format!("the link to {host}"))?;
        let configured = ssh::configured(host, node.scope())?;
        let ssh = Ssh::new(host, configured, node.scope())?;
        let holder = log_in(&ssh, node.scope())?;
        Ok(Self::Ssh(Held {
            ssh,
            holder,
            host: node,
            link,
            heard: Arc::new(Mutex::new(None)),
            told: Mutex::new(None),
        }))
    }

    /// The place, as messages name it.
    pub fn place(&self) -> &str {
        match self {
            Self::Local(_) => "this machine",
            Self::Ssh(held) => held.ssh.host(),
        }
    }

    /// The place as the client's monitor has it: a host, or, on this
    /// machine, what the transport was opened under.
    pub fn node(&self) -> &Node {
        match self {
            Self::Local(node) => node,
            Self::Ssh(held) => &held.host,
        }
    }

    /// Word came from the host at `at`: anything that came on one of its
    /// connections, the link to its monitor, a server's control connection,
    /// or the stream, as the server reading it said; nothing on this
    /// machine.
    pub fn heard_from(&self, at: std::time::Instant) {
        if let Self::Ssh(held) = self {
            {
                let mut heard = held.heard.lock().expect("not poisoned");
                if heard.is_none_or(|heard| heard < at) {
                    *heard = Some(at);
                }
            }
            if due_to_tell(&held.told, at) {
                held.host.heard_at(at);
            }
        }
    }

    /// When anything last came from a host; none on this machine.
    pub fn heard(&self) -> Option<Heard> {
        match self {
            Self::Local(_) => None,
            Self::Ssh(held) => Some(Arc::clone(&held.heard)),
        }
    }

    /// What carries the link to a host's monitor, and its first session, as
    /// the client's monitor has it: closed last, once what works on the host
    /// is done. On this machine, as [`Transport::node`].
    pub fn link(&self) -> &Node {
        match self {
            Self::Local(node) => node,
            Self::Ssh(held) => &held.link,
        }
    }

    /// A command that runs `script` with `sh` at the far end. Its standard
    /// input and output are the caller's to set; its standard error stays
    /// this process's, so that what goes wrong there shows.
    pub fn command(&self, script: &str) -> Command {
        match self {
            Self::Local(_) => {
                let mut command = Command::new("sh");
                crate::limits::restore_in_child(&mut command);
                interrupt::unblock_in_child(&mut command)
                    .arg("-c")
                    .arg(script);
                command
            }
            Self::Ssh(held) => held.ssh.script(script),
        }
    }

    /// Opens a control connection to the program `script` runs here, on
    /// this machine, as a server, its process a scope of `worker`'s, in a
    /// process group of its own, so that a Ctrl-C reaches the client alone,
    /// which stops it. Its standard error is its lifeline, which the client
    /// reads, and passes on.
    pub fn control(&self, script: &str, worker: &Node) -> Result<ControlConnection> {
        use std::os::unix::process::CommandExt;
        let (lifeline, stderr) = lifeline::pair().context("start the server")?;
        let mut command = self.command(script);
        command.process_group(0);
        let (mut wire, _) = carried(command, stderr, worker, Role::Worker, "its process")?;
        let child = wire.take_carrier().expect("a process");
        // What its stream carried, it tells the client on its control
        // connection too, which counts that.
        crate::threads::spawn("lifeline", move || {
            lifeline.read(
                |part| {
                    let _ = std::io::stderr().write_all(part);
                },
                |_| {},
            );
        });
        Ok(ControlConnection::new(
            self.place(),
            Program::Child(child),
            wire,
            worker,
        ))
    }

    /// Opens a host's first session, which runs `script`, whose lines are
    /// marked with `tag`; see [`FirstSession`]. What the host says is its
    /// Liveness from now on.
    pub fn first_session(&self, script: &str, tag: &str) -> Result<FirstSession> {
        let name = format!("the session on {}", self.place());
        let (wire, _) = carried(
            self.command(script),
            Stdio::inherit(),
            self.link(),
            Role::Carrier,
            &name,
        )
        .with_context(|| format!("reach {}", self.place()))?;
        self.node().phase(Phase::Hearing);
        Ok(FirstSession::start(self.place(), tag, wire, self.node()))
    }

    /// Reaches what listens at the far end, as `reach` says: its socket
    /// straight, as a channel SSH forwards to it over the SSH connection,
    /// which nothing else on the host can write to, or on this machine, a
    /// connection to it; its port on loopback, likewise, giving the secret
    /// first; or by running a joining process, through the shell on the host.
    /// Done once the far end has written the start mark: what listens
    /// answers one that came straight, or gave the secret, with it, and a
    /// joining process writes it as it starts, after what the shell printed.
    /// One SSH would not forward fails with [`NotForwarded`]; one on which
    /// the mark does not come within the silence fails too, and is ended, as
    /// where `ssh` waits for a password. What carries it is a scope of
    /// `under`'s, `name`d, and is ended with it, until the mark comes.
    fn connect(&self, reach: &Reach, under: &Node, name: &str) -> Result<Wire> {
        let (mut wire, carrier) = match reach {
            Reach::Socket(socket) => self.straight(socket, under, name)?,
            Reach::Port { number, secret } => self.to_port(*number, secret, under, name)?,
            Reach::Join(join) => self.joining(join, under, name)?,
        };
        let join = matches!(reach, Reach::Join(_));
        let silence = crate::monitor::Timing::wanted().silence;
        wire.within(Some(silence));
        let skipped = match start::skip(&mut wire) {
            Ok(skipped) => skipped,
            // Closed by the far end before what was written to it was read:
            // it ended, as much as one that closed at once.
            Err(error) if error.kind() == std::io::ErrorKind::ConnectionReset => start::Skipped {
                before: Vec::new(),
                found: false,
            },
            Err(error) if error.kind() == std::io::ErrorKind::TimedOut => {
                wire.end();
                bail!(
                    "{}: a channel did not open within {} s",
                    self.place(),
                    silence.as_secs()
                );
            }
            Err(error) => {
                wire.end();
                return Err(error)
                    .with_context(|| format!("{}: wait for a channel to start", self.place()));
            }
        };
        if join {
            say_skipped(self.place(), &skipped.before);
        }
        if !skipped.found {
            wire.end();
            match (self, reach) {
                (Self::Ssh(_), Reach::Socket(_) | Reach::Port { .. }) => {
                    return Err(NotForwarded.into());
                }
                // Each is a session then.
                (_, Reach::Join(_)) => bail!(
                    "{}: a channel ended before it started, as where {NO_MORE_SESSIONS}, \
                     or the Ferry it runs there is gone",
                    self.place()
                ),
                (Self::Local(_), _) => {
                    bail!("{}: a channel ended before it started", self.place())
                }
            }
        }
        wire.within(None);
        if let Some(carrier) = carrier {
            carrier.through();
        }
        Ok(wire)
    }

    /// What the dashboard shows of a host's SSH connection; none on this
    /// machine.
    pub fn traffic(&self) -> Option<Traffic> {
        match self {
            Self::Local(_) => None,
            Self::Ssh(held) => Some(Traffic {
                host: held.ssh.host().to_owned(),
                bytes: Arc::new(Mutex::new(0)),
                heard: Arc::clone(&held.heard),
            }),
        }
    }

    /// How the client reaches the server that sent `welcome` for a stream:
    /// on this machine, through its socket; on a host, by a channel over the
    /// SSH connection, which reaches its socket straight, or, given `join`,
    /// runs that; see [`streams`].
    pub fn half(&self, welcome: &Welcome, join: Option<&str>) -> Half {
        let socket = String::from_utf8_lossy(&welcome.socket).into_owned();
        match self {
            Self::Local(_) => Half::Here(PathBuf::from(socket)),
            Self::Ssh(held) => {
                let ssh = &held.ssh;
                match (join, &welcome.port) {
                    (Some(join), _) => Half::There {
                        command: ssh.script(join),
                        opens: Opens::Joining,
                    },
                    (None, Some(port)) => Half::There {
                        command: ssh.forward(&format!("127.0.0.1:{}", port.number)),
                        opens: Opens::Secret(port.secret.clone()),
                    },
                    (None, None) => Half::There {
                        command: ssh.forward(&socket),
                        opens: Opens::Straight,
                    },
                }
            }
        }
    }

    /// A wire over the SSH connection, or on this machine, that reaches the
    /// server's socket straight, its first byte written; and what carries
    /// it, if a process does.
    fn straight(&self, socket: &str, under: &Node, name: &str) -> Result<(Wire, Option<Node>)> {
        let (mut wire, carrier) = match self {
            Self::Local(_) => {
                let stream =
                    UnixStream::connect(socket).with_context(|| format!("connect to {socket}"))?;
                (Wire::socket(stream, &under.scope().child()?)?, None)
            }
            Self::Ssh(held) => channel(held.ssh.forward(socket), under, name)?,
        };
        // A wire that did not get through may close before this is written;
        // that is found, and said, as its start mark is waited for.
        let _ = wire.write_all(&[STRAIGHT]);
        Ok((wire, carrier))
    }

    /// A wire over the SSH connection, or on this machine, that reaches a
    /// port on loopback, the secret it wants written; and what carries it,
    /// if a process does.
    fn to_port(
        &self,
        number: u16,
        secret: &str,
        under: &Node,
        name: &str,
    ) -> Result<(Wire, Option<Node>)> {
        let (mut wire, carrier) = match self {
            Self::Local(_) => {
                let stream = TcpStream::connect(("127.0.0.1", number))
                    .with_context(|| format!("connect to port {number}"))?;
                (Wire::tcp(stream, &under.scope().child()?)?, None)
            }
            Self::Ssh(held) => channel(
                held.ssh.forward(&format!("127.0.0.1:{number}")),
                under,
                name,
            )?,
        };
        // As with one straight to a socket: one that did not get through is
        // found as its start mark is waited for.
        let _ = wire.write_all(secret.as_bytes());
        Ok((wire, carrier))
    }

    /// A wire over the SSH connection, or on this machine, that runs `join`,
    /// and what carries it.
    fn joining(&self, join: &str, under: &Node, name: &str) -> Result<(Wire, Option<Node>)> {
        let command = match self {
            Self::Local(_) => self.command(join),
            Self::Ssh(held) => held.ssh.script(join),
        };
        channel(command, under, name)
    }
}

/// How the client reaches what listens at the far end: a server, or the
/// monitor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reach {
    /// Straight to its socket.
    Socket(String),
    /// Straight to its port on loopback, giving the secret first.
    Port { number: u16, secret: String },
    /// By running this, a joining process, through the shell on the host.
    Join(String),
}

/// SSH did not forward a channel to what listens on a host, as where `sshd`
/// forwards to no socket, or to no port: it ended before its start mark.
#[derive(Debug)]
pub struct NotForwarded;

impl std::fmt::Display for NotForwarded {
    fn fmt(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
        formatter.write_str("SSH did not forward a channel to it")
    }
}

impl std::error::Error for NotForwarded {}

/// How the client reaches a server for one stream; see [`streams`].
pub enum Half {
    /// On this machine: the client hands it its end through its socket.
    Here(PathBuf),
    /// On a host: its end is the input and output of `command`, a channel
    /// SSH forwards, or one that runs a joining process, which first carries
    /// what `opens` says.
    There { command: Command, opens: Opens },
}

/// Why `sshd` may refuse a session, as messages say it after "as where".
pub const NO_MORE_SESSIONS: &str =
    "sshd's MaxSessions lets the SSH connection have no more sessions";

/// What a stream's channel to a host's server carries first, to reach it.
pub enum Opens {
    /// The byte that says it came straight to its socket.
    Straight,
    /// The secret its port wants.
    Secret(String),
    /// Nothing: a joining process reaches it.
    Joining,
}

impl Opens {
    /// Whether a joining process reaches it, in a session of its own.
    pub fn joins(&self) -> bool {
        matches!(self, Self::Joining)
    }
}

/// Starts `command`, a channel to what listens at the far end, as
/// [`carried`]: it is not through until it is told so.
fn channel(command: Command, under: &Node, name: &str) -> Result<(Wire, Option<Node>)> {
    let (wire, carrier) = carried(command, Stdio::inherit(), under, Role::Channel, name)?;
    Ok((wire, Some(carrier)))
}

/// Starts `command`, whose input and output are the wire to a program at
/// the far end, the process carrying it, which is given as well, as the
/// client's monitor has it: what it reads and writes is a scope of the
/// client's monitor under `under`, in the role it has, `name`d, so that its waits end as that does: a server whose SSH
/// connection is gone is let go of without waiting for its pipe to end, as
/// a ControlMaster that stopped answering still holds the pipe's other end,
/// which `ssh` handed it.
fn carried(
    mut command: Command,
    stderr: Stdio,
    under: &Node,
    role: Role,
    name: &str,
) -> Result<(Wire, Node)> {
    let child = Child::spawn(
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(stderr),
        Some(under.told()),
    )
    .with_context(|| format!("start {:?}", command.get_program()))?;
    crate::inject::stall_if(match role {
        Role::Carrier => "opened-session",
        Role::Channel | Role::Stream { .. } => "opened-channel",
        Role::Worker => "opened-server",
    });
    let carrier = under.process(&child, role, name)?;
    Ok((Wire::carried(child, carrier.scope())?, carrier))
}

/// Opens the SSH connection: quietly first, which needs nothing typed with a
/// key or a master still up, then asking in the terminal. Without a terminal
/// to ask in, it fails, saying why, as `ssh` said it: a login it needs only
/// where `ssh` was refused one. Once `scope` ends, as a Ctrl-C ends a
/// host's that is logging in, it ends, and asks for nothing. Returns the
/// `ssh -N` that holds it open, if one does.
fn log_in(ssh: &Ssh, scope: &Scope) -> Result<Option<Holder>> {
    let which = "the SSH connection";
    let wait = crate::inject::master_wait().unwrap_or(MASTER_WAIT);
    let up = || master_up(ssh.check(), scope, wait);
    let quietly = {
        let _shown = crate::status::show(format!("connecting to {}", ssh.host()));
        hold(up, ssh.hold_quietly(), true, scope, wait)
    };
    let error = match quietly {
        Ok(holder) => return Ok(holder),
        Err(error) => error,
    };
    // A Ctrl-C in the terminal goes to `ssh` too, which may have ended of it
    // before the monitor ends the scope.
    if !scope.sleep(LOOK) {
        scope.check()?;
    }
    // Asking would run it no better, nor have a master answer.
    if error.is::<CannotRun>() || error.is::<NoAnswer>() {
        return Err(error.context(format!("{}: {which}", ssh.host())));
    }
    let Ok(terminal) = std::fs::File::open("/dev/tty") else {
        if refused_a_login(&error) {
            bail!(
                "{}: {which} needs a login, and there is no terminal to type it in: {error:#}",
                ssh.host()
            );
        }
        bail!("{}: {which} failed: {error:#}", ssh.host());
    };
    let settings = crate::terminal::settings(&terminal);
    let asked = hold(up, ssh.hold(), false, scope, wait);
    // One killed as it asked leaves the terminal's echo off.
    if asked.is_err()
        && let Some(settings) = settings
    {
        crate::terminal::put_back(&terminal, &settings);
    }
    asked.with_context(|| {
        format!(
            "{}: {which}, which also failed without asking: {error:#}",
            ssh.host()
        )
    })
}

/// The program run instead of `ssh` could not be run at all.
#[derive(Debug)]
struct CannotRun(String);

impl std::fmt::Display for CannotRun {
    fn fmt(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for CannotRun {}

/// A ControlMaster is there, but does not say whether it is up: a login
/// would wait for it as well.
#[derive(Debug)]
struct NoAnswer(Duration);

impl std::fmt::Display for NoAnswer {
    fn fmt(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(
            formatter,
            "its ControlMaster did not answer `ssh -O check` for {} s",
            self.0.as_secs()
        )
    }
}

impl std::error::Error for NoAnswer {}

/// Whether `ssh`, as `hold` says it failed, was refused a login: a key it
/// did not have, or a password or code it could not ask for. Its exit status
/// says nothing of it, 255 for a host it could not reach as well.
fn refused_a_login(error: &anyhow::Error) -> bool {
    let said = format!("{error:#}");
    [
        "Permission denied",
        "Authentication failed",
        "keyboard-interactive",
        "password",
    ]
    .iter()
    .any(|sign| said.contains(sign))
}

/// How long a ControlMaster may take to answer: one asked whether it is up,
/// and that of a quiet login, which may hold a connection with no master to
/// share answering: `ssh` logged in, but something, such as a `FERRY_SSH`
/// that ignores `ControlPath`, keeps it from being shared.
const MASTER_WAIT: Duration = Duration::from_secs(30);

/// How often a login is looked at, until its master is up.
const LOOK: Duration = Duration::from_millis(100);

/// How long the scope may take to end after an `ssh` that a signal ended,
/// where a Ctrl-C ended both: the monitor is told of it first.
const SIGNAL_WAIT: Duration = Duration::from_secs(2);

/// A signal ended an `ssh`, as `status` says, if one did: a Ctrl-C in the
/// terminal, which goes to it too, may have ended it before the monitor ends
/// `scope`, which is waited for a while, so that it is not taken for an
/// `ssh` that failed, and another run.
fn stopped_with(status: std::process::ExitStatus, scope: &Scope) -> Result<()> {
    use std::os::unix::process::ExitStatusExt;
    if status.signal().is_some() && !scope.sleep(SIGNAL_WAIT) {
        scope.check()?;
    }
    Ok(())
}

/// How long an `ssh` told to end may take, before it is killed.
const STOP_WAIT: Duration = Duration::from_secs(2);

/// Whether the ControlMaster that `ssh` would share answers, as `check`, its
/// `ssh -O check`, says: [`NoAnswer`], if that does not end within `wait`,
/// as where the master hangs; the end of `scope`, should that come first.
fn master_up(mut check: Command, scope: &Scope, wait: Duration) -> Result<bool> {
    let Ok(check) = Child::spawn(
        check
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null()),
        None,
    ) else {
        return Ok(false);
    };
    let ended = check.wait_in(scope, Some(std::time::Instant::now() + wait));
    if let Ok(Some(status)) = ended {
        stopped_with(status, scope)?;
        return Ok(status.success());
    }
    check.kill();
    check.wait();
    ended?;
    Err(NoAnswer(wait).into())
}

/// Starts `holder`, an `ssh -N`, and waits until the ControlMaster is up, as
/// `up` says. `ssh -N` runs nothing, and logs in: with `ControlPersist`, it
/// then leaves the master running in the background and ends; without, it
/// is the master, and holds the connection open while it runs, so it is
/// returned. A master already up, the user's own or one Ferry left running,
/// needs none: given one, `ssh -N` asks it for a session, which starts a
/// login shell on the host. A `quiet` one says nothing in the terminal:
/// what `ssh` says goes to a file, read back for why it failed. It gives up
/// on a master that never comes, after `wait`; one that may ask in the
/// terminal waits as long as the one typing takes. Either is ended once
/// `scope` ends, or `up` fails.
fn hold(
    up: impl Fn() -> Result<bool>,
    mut holder: Command,
    quiet: bool,
    scope: &Scope,
    wait: Duration,
) -> Result<Option<Holder>> {
    if up()? {
        return Ok(None);
    }
    // A file, not a pipe: a master that `ssh` leaves in the background keeps
    // it, and a pipe would not end while it lasts.
    let said = if quiet { Some(said_file()?) } else { None };
    let stderr = match &said {
        Some(file) => Stdio::from(file.try_clone()?),
        None => Stdio::inherit(),
    };
    let child = Child::spawn(
        holder
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(stderr),
        None,
    )
    .map_err(|error| CannotRun(format!("cannot run {}: {error}", ssh::program_name())))?;
    let holder = Holder {
        _ending: interrupt::end_on_exit(&child),
        child,
    };
    let started = std::time::Instant::now();
    let failed = loop {
        let master = match up() {
            Ok(master) => master,
            Err(error) => break error,
        };
        if let Some(status) = holder.child.try_wait() {
            // Ended, it is no longer one to end on exit.
            drop(holder);
            stopped_with(status, scope)?;
            if master || up()? {
                // It left the master running in the background.
                return Ok(None);
            }
            let said = said.map(last_said).unwrap_or_default();
            if said.is_empty() {
                bail!("could not log in ({status})");
            }
            bail!("could not log in: {said} ({status})");
        }
        if master {
            return Ok(Some(holder));
        }
        if quiet && started.elapsed() > wait {
            break anyhow::anyhow!(
                "ssh logged in, but no ControlMaster answered for {} s to share the connection",
                wait.as_secs()
            );
        }
        if !scope.sleep(LOOK)
            && let Err(ended) = scope.check()
        {
            break ended.into();
        }
    };
    holder.stop();
    Err(failed)
}

/// A file for what a quiet `ssh` says, open, and already removed, private to
/// this user.
fn said_file() -> Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    let directory = crate::home::runtime_dir()?;
    loop {
        let path = directory.join(format!("ssh-said-{:016x}", rand_u64()));
        match std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
        {
            Ok(file) => {
                let _ = std::fs::remove_file(&path);
                return Ok(file);
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(error).with_context(|| format!("create {}", path.display()));
            }
        }
    }
}

/// A number unlikely to repeat, for a file's name.
fn rand_u64() -> u64 {
    use std::hash::{BuildHasher, RandomState};
    RandomState::new().hash_one(std::time::SystemTime::now())
}

/// The last few lines `ssh` said, in `file`, joined: why it failed.
fn last_said(mut file: std::fs::File) -> String {
    use std::io::Seek;
    let mut said = Vec::new();
    let _ = file.seek(std::io::SeekFrom::Start(0));
    let _ = file.read_to_end(&mut said);
    let said = String::from_utf8_lossy(&said);
    let lines: Vec<&str> = said
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    lines[lines.len().saturating_sub(3)..].join("; ")
}

/// Says what a host's shell printed before Ferry started, which was
/// skipped: once for each thing it printed, however many processes it
/// printed it for.
fn say_skipped(place: &str, before: &[u8]) {
    static SAID: Mutex<Vec<String>> = Mutex::new(Vec::new());
    let shown = start::shown(before);
    if shown.is_empty() {
        return;
    }
    let mut said = SAID.lock().expect("not poisoned");
    if said.contains(&shown) {
        return;
    }
    said.push(shown.clone());
    crate::status::say(format_args!(
        "{place}: the shell printed this before Ferry started, which Ferry \
         skipped; its startup files should print nothing to standard output \
         when it is not interactive: {shown}"
    ));
}

/// A host's first session, as the client has it: it probes the host,
/// installs Ferry there if it must, and becomes Ferry's [`monitor`]. What it
/// tells the client comes in lines marked with the run's tag, among what the
/// host's shell, and what it left running, print; see [`start::frame`]. It
/// reads one line at a time from the client, each a command, as it gets to
/// it.
///
/// Until it becomes the monitor, it has a heartbeat of its own, both ways:
/// it prints an alive line every beat, which a thread here reads, as it
/// reads all it says, whether anything waits for it or not, each line word
/// from the host for the client's monitor; and the client sends it a line
/// every beat, `:` when it has nothing else to send, which its watchdog
/// counts; see [`start::heartbeat`]. Once nothing came from it for the
/// silence, the client's monitor takes the host for lost, which ends what
/// reads it.
pub struct FirstSession {
    place: String,
    tag: String,
    /// What carries it: `ssh`, or `sh` on this machine.
    child: Option<Child>,
    /// Ended once it is taken for gone, or let go: what reads it, and
    /// writes it, stops.
    scope: Scope,
    /// What the client writes to it, shared with what sends the heartbeat:
    /// none once an upload went to its end.
    writer: SessionWriter,
    /// What it says, as the thread that reads it found it.
    told: crossbeam_channel::Receiver<Told>,
    /// The heartbeat goes on, both ways: until it becomes the monitor, or
    /// ends.
    beating: Arc<AtomicBool>,
    /// It was given a command that makes it the monitor: one that read the
    /// rest of its input, and so could read no command more.
    becoming: bool,
}

/// What the client writes to a first session, shared.
type SessionWriter = Arc<Mutex<Option<BufWriter<wire::Output>>>>;

/// What the thread that reads a first session found, and what came before
/// it that was no line of Ferry's.
enum Told {
    Line(start::Line, Vec<u8>),
    /// It ended.
    Ended(Vec<u8>),
    /// Reading it failed, as when it was taken for gone.
    Failed(std::io::Error, Vec<u8>),
}

impl FirstSession {
    /// The first session that `wire` is, at `place`, the client's monitor's
    /// `host`, its lines marked with `tag`, its heartbeat started.
    fn start(place: &str, tag: &str, mut wire: Wire, host: &Node) -> Self {
        let child = wire.take_carrier();
        let scope = wire.scope().clone();
        let (reader, writer) = wire.split();
        let timing = crate::monitor::Timing::wanted();
        let writer = Arc::new(Mutex::new(Some(BufWriter::new(writer))));
        let beating = Arc::new(AtomicBool::new(true));
        let (told_in, told) = crossbeam_channel::unbounded();
        {
            let (tag, host, beating) = (tag.to_owned(), host.clone(), Arc::clone(&beating));
            crate::threads::spawn("session", move || {
                read_session(reader, &tag, &host, &beating, &told_in)
            });
        }
        {
            let (writer, beating) = (Arc::clone(&writer), Arc::clone(&beating));
            let scope = scope.clone();
            crate::threads::spawn("heartbeat", move || {
                while scope.sleep(timing.beat) {
                    if !beating.load(Ordering::SeqCst) {
                        return;
                    }
                    let mut writer = writer.lock().expect("not poisoned");
                    let Some(writer) = writer.as_mut() else {
                        return;
                    };
                    if writer
                        .write_all(b":\n")
                        .and_then(|()| writer.flush())
                        .is_err()
                    {
                        return;
                    }
                }
            });
        }
        Self {
            place: place.to_owned(),
            tag: tag.to_owned(),
            child,
            scope,
            writer,
            told,
            beating,
            becoming: false,
        }
    }

    /// The tag its lines are marked with.
    pub fn tag(&self) -> &str {
        &self.tag
    }

    /// The place it runs at, as messages name it.
    pub fn place(&self) -> &str {
        &self.place
    }

    /// Notes that the command it was given makes it the monitor once done.
    pub fn becomes_monitor(&mut self) {
        self.becoming = true;
    }

    /// Whether it was given a command that makes it the monitor.
    pub fn becoming_monitor(&self) -> bool {
        self.becoming
    }

    /// It is the monitor now, and said where it is: its own heartbeat ends,
    /// as the monitor's link has one.
    pub fn became_monitor(&self) {
        self.beating.store(false, Ordering::SeqCst);
    }

    /// Reads the next part of what it tells the client, up to the line that
    /// ends it, which must count them all: what came before that is no line
    /// of Ferry's is said, once.
    pub fn read_part(&mut self) -> Result<Vec<start::Line>> {
        let mut part = start::Part::default();
        let mut skipped = Vec::new();
        let told = loop {
            match self.told.recv() {
                Ok(Told::Line(line, before)) => {
                    skipped.extend_from_slice(&before);
                    if let Some(lines) = part.take(line) {
                        break lines.map_err(anyhow::Error::from);
                    }
                }
                Ok(Told::Ended(before)) => {
                    skipped.extend_from_slice(&before);
                    let status = self.child.as_ref().map(Child::wait);
                    break match status {
                        Some(status) if status.code() == Some(255) => {
                            Err(anyhow::anyhow!("its SSH connection dropped"))
                        }
                        Some(status) => Err(anyhow::anyhow!("its session ended ({status})")),
                        None => Err(anyhow::anyhow!("its session ended")),
                    };
                }
                Ok(Told::Failed(error, before)) => {
                    skipped.extend_from_slice(&before);
                    break Err(anyhow::Error::from(error)
                        .context(format!("read what {} said", self.place)));
                }
                Err(_) => break Err(anyhow::anyhow!("its session ended")),
            }
        };
        say_skipped(&self.place, &skipped);
        told
    }

    /// Sends it `line`, a command for its shell to run as it gets to it.
    pub fn send(&mut self, line: &str) -> Result<()> {
        let mut writer = self.writer.lock().expect("not poisoned");
        let writer = writer
            .as_mut()
            .with_context(|| format!("{}: the session reads no more commands", self.place))?;
        writer
            .write_all(line.as_bytes())
            .and_then(|()| writer.write_all(b"\n"))
            .and_then(|()| writer.flush())
            .with_context(|| format!("tell {} what to do", self.place))
    }

    /// Sends it what `upload` writes, after which nothing more is sent: the
    /// command it runs reads it to its end. Nothing of the heartbeat goes in
    /// between.
    pub fn upload(&mut self, upload: impl FnOnce(&mut dyn Write) -> Result<()>) -> Result<()> {
        let mut writer = self.writer.lock().expect("not poisoned");
        let mut taken = writer
            .take()
            .with_context(|| format!("{}: the session reads no more commands", self.place))?;
        upload(&mut taken)?;
        taken.flush()?;
        Ok(())
    }
}

impl Drop for FirstSession {
    /// Cuts it, as on a failure, unless it ended: what reads it, and writes
    /// it, stops, and what carries it is ended, so that nothing of it
    /// outlives the client.
    fn drop(&mut self) {
        self.beating.store(false, Ordering::SeqCst);
        self.scope.end(wire::LET_GO);
        drop(self.writer.lock().expect("not poisoned").take());
        if let Some(child) = self.child.as_ref() {
            child.kill();
            child.wait();
        }
    }
}

/// Reads what a first session says, in a thread of its own, until it ends:
/// each line of Ferry's, and what came before it, handed on to `told`, but
/// alive lines, which, as anything that comes, are only heard from the
/// host.
fn read_session(
    mut reader: wire::Input,
    tag: &str,
    host: &Node,
    beating: &AtomicBool,
    told: &crossbeam_channel::Sender<Told>,
) {
    let mut scanner = start::Scanner::new(tag, start::MOST);
    let mut skipped = Vec::new();
    let mut buffer = vec![0; 8192];
    // Each line of Ferry's, with what came before it that is not one; what
    // ends the session last.
    let mut said = Vec::new();
    loop {
        let read = match reader.read(&mut buffer) {
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            read => read,
        };
        let mut came = |came: start::Came| match came {
            start::Came::Noise(noise) => skipped.extend_from_slice(&noise),
            start::Came::Line(line) => {
                if beating.load(Ordering::SeqCst) {
                    host.heard();
                }
                if line.kind != start::ALIVE {
                    said.push(Told::Line(line, std::mem::take(&mut skipped)));
                }
            }
            start::Came::Cut(_) => said.push(Told::Failed(start::cut(), Vec::new())),
        };
        let ended = match read {
            Ok(0) => {
                scanner.end(&mut came);
                Some(Told::Ended(Vec::new()))
            }
            Ok(read) => {
                scanner.take(&buffer[..read], &mut came);
                (skipped.len() > start::MOST).then(|| {
                    Told::Failed(
                        std::io::Error::other(format!(
                            "more than {} MiB came that was not Ferry's",
                            start::MOST >> 20
                        )),
                        Vec::new(),
                    )
                })
            }
            Err(error) => Some(Told::Failed(error, Vec::new())),
        };
        said.extend(ended);
        for told_one in said.drain(..) {
            // What ends it gets what came before it that is no line.
            let last = !matches!(told_one, Told::Line(..));
            let told_one = match told_one {
                Told::Ended(_) => Told::Ended(std::mem::take(&mut skipped)),
                Told::Failed(error, _) => Told::Failed(error, std::mem::take(&mut skipped)),
                line => line,
            };
            if last {
                beating.store(false, Ordering::SeqCst);
            }
            if told.send(told_one).is_err() || last {
                return;
            }
        }
    }
}

/// Where the client writes on the control connection's control pipe, once
/// the handshake is done, until it closes it; shared with its senders.
type ControlWriter = Arc<Mutex<Option<pipes::PipeWriter>>>;

/// What a pipe of the control connection is read from.
pub type ControlReader = BufReader<Box<dyn Read + Send>>;

/// The program at the far end of a control connection.
enum Program {
    /// A child process of the client's, on this machine.
    Child(Child),
    /// One the monitor on a host started, which says how it ended.
    /// `carrier` is what carries the connection: `ssh`, or a joining
    /// process.
    Launched {
        carrier: Option<Child>,
        launched: monitor::Launched,
    },
}

impl Program {
    /// Waits for it to end, and says how it did.
    fn wait(&mut self) -> Result<ExitStatus> {
        match self {
            Self::Child(child) => Ok(child.wait()),
            Self::Launched { carrier, launched } => launched.wait(carrier, None),
        }
    }

    /// As [`Program::wait`], of one whose connection ended: a monitor that
    /// does not say how it ended within the silence never will.
    fn ended_soon(&mut self) -> Result<ExitStatus> {
        match self {
            Self::Child(child) => Ok(child.wait()),
            Self::Launched { carrier, launched } => {
                launched.wait(carrier, Some(crate::monitor::Timing::wanted().silence))
            }
        }
    }
}

/// A control connection: a byte stream to one program at the far end. The
/// handshake goes on it as it is; after, it carries pipes: control, both
/// ways, and the program's reports. Whether the far end is there is the
/// monitors' to judge, by their heartbeat, not the connection's.
pub struct ControlConnection {
    /// Where the program runs, as a message names it.
    place: String,
    program: Program,
    /// The server, as the client's monitor has it.
    worker: Node,
    /// The connection as it is, until the handshake is done.
    wire: Option<Wire>,
    /// After: its pipes, until the program is done.
    pipes: Option<pipes::Connection>,
    /// What the program writes on control, and its reports, until a
    /// thread takes each to read.
    readers: Option<(ControlReader, ControlReader)>,
    writer: ControlWriter,
}

/// A pipe of what a server says on its control connection, as read: once
/// no more of either is, the client's monitor is told, as all of it is read.
struct Talk {
    reading: pipes::PipeReader,
    /// Tells the monitor once both pipes are dropped.
    _heard: Arc<HeardAll>,
}

/// The client's monitor, told once all a server said is read.
struct HeardAll(Node);

impl Drop for HeardAll {
    fn drop(&mut self) {
        self.0.heard_all();
    }
}

impl Read for Talk {
    fn read(&mut self, into: &mut [u8]) -> std::io::Result<usize> {
        self.reading.read(into)
    }
}

/// A way to send a server messages on its control connection while the
/// transfer goes on, such as a request for a snapshot.
#[derive(Clone)]
pub struct ControlSender(ControlWriter);

impl ControlSender {
    /// Sends `message`, unless the connection is closed, or not yet past its
    /// handshake.
    pub fn send<M: Message>(&self, message: &M) -> Result<()> {
        let writer = self.0.lock().expect("not poisoned");
        let Some(writer) = writer.as_ref() else {
            return Ok(());
        };
        writer.write_all(&protocol::encode(message)?)?;
        Ok(())
    }
}

impl ControlConnection {
    /// The control connection that `wire` is, to `program`, at `place`.
    fn new(place: &str, program: Program, wire: Wire, worker: &Node) -> Self {
        Self {
            place: place.to_owned(),
            program,
            worker: worker.clone(),
            wire: Some(wire),
            pipes: None,
            readers: None,
            writer: Arc::new(Mutex::new(None)),
        }
    }

    /// Says hello to the server this control connection runs, and waits to
    /// be welcomed; returns where the stream reaches it. A server that exits
    /// before it answers, such as one that could not be started, is reported
    /// with how it exited; what it printed is already on standard error.
    /// Welcomed, the connection carries its pipes, as the server's does once
    /// it has answered.
    pub fn handshake(&mut self, hello: Hello) -> Result<Welcome> {
        let wire = self
            .wire
            .as_mut()
            .context("the connection is past its handshake")?;
        let place = &self.place;
        let skipped = |before: &[u8]| say_skipped(place, before);
        let answered = handshake::client_handshake(wire, hello.clone(), skipped);
        // Whether the server was started at all is not known then.
        if answered.is_err()
            && let Program::Launched { launched, .. } = &self.program
        {
            launched.unanswered();
        }
        let welcome = match answered {
            Err(error) if error.is::<handshake::Closed>() => {
                return match self.program.ended_soon() {
                    Ok(status) => bail!("the server did not start ({status})"),
                    Err(error) => Err(error.context("the server did not start")),
                };
            }
            result => result?,
        };
        // What was read past the answer, if anything, goes first.
        let wire = self.wire.take().expect("the wire is there");
        let compress = hello.compress.then_some(hello.compress_level);
        let mut connection = pipes::Connection::open(
            vec![wire],
            &pipes::control_connection(false, pipes::REPORTS_WINDOW, compress),
        )
        .context("go on the server's control connection")?;
        // What it says from now on is read, both pipes to their ends, before
        // its end is taken for known, as why it failed, said as it ended.
        self.worker.listening();
        let heard = Arc::new(HeardAll(self.worker.clone()));
        let talk = |reading| -> ControlReader {
            BufReader::new(Box::new(Talk {
                reading,
                _heard: Arc::clone(&heard),
            }))
        };
        self.readers = Some((
            talk(connection.reader(pipes::CONTROL)),
            talk(connection.reader(pipes::REPORTS)),
        ));
        *self.writer.lock().expect("not poisoned") = Some(connection.writer(pipes::CONTROL));
        self.pipes = Some(connection);
        Ok(welcome)
    }

    /// What the program writes from now on, on control and its reports, for
    /// a thread each to read.
    pub fn take_readers(&mut self) -> Option<(ControlReader, ControlReader)> {
        self.readers.take()
    }

    /// A way to send the program messages from another thread.
    pub fn sender(&self) -> ControlSender {
        ControlSender(Arc::clone(&self.writer))
    }

    /// Closes the connection, and waits for the program to end, saying how
    /// it did: a server ends with its control connection.
    pub fn close(mut self) -> Result<()> {
        (self.closer())();
        if let Some(wire) = self.wire.as_mut() {
            wire.close_output();
        }
        // What the client said goes, then the connection is let go of, its
        // writing end closed: what carries it, as a joining process, may
        // wait for that before it ends.
        if let Some(pipes) = self.pipes.take() {
            let _ = pipes.finish();
            drop(pipes);
        }
        exited(self.program.wait()?)
    }

    /// What asks the server whether its streams came, from any thread, while
    /// the connection is there, which it does not hold open.
    pub fn asker(&self) -> impl Fn() + Send + Sync + 'static {
        let writer = Arc::downgrade(&self.writer);
        move || {
            if let Some(writer) = writer.upgrade() {
                let _ = ControlSender(writer).send(&protocol::Control::Streams);
            }
        }
    }

    /// What closes what the client writes on the connection, with its end,
    /// from any thread, once: told it is over, or to stop, the server ends.
    /// It holds nothing open: the connection dropped, as on a failure
    /// preparing, is gone without its end, and the server stops.
    pub fn closer(&self) -> impl Fn() + Send + Sync + 'static {
        let writer = Arc::downgrade(&self.writer);
        move || {
            if let Some(writer) = writer.upgrade()
                && let Some(writing) = writer.lock().expect("not poisoned").take()
            {
                writing.close();
            }
        }
    }
}

/// How a server ended: well, or not, as with an internal error, which it
/// said itself.
fn exited(status: ExitStatus) -> Result<()> {
    match status.code() {
        Some(0) => Ok(()),
        Some(code) if code == i32::from(crate::stop::INTERNAL) => Err(crate::stop::Internal.into()),
        _ => bail!("the server exited with {status}"),
    }
}

/// The bytes the stream over an SSH connection carried, and how long ago
/// anything came from the host, if anything has.
type Seen = (u64, Option<Duration>);

/// When anything last came from a host, on any of its connections, its
/// heartbeat among it: shared by what shows the host's SSH connection.
pub type Heard = Arc<Mutex<Option<std::time::Instant>>>;

/// What the dashboard shows of a host's SSH connection: how many bytes the
/// stream over it carried, as the server there last said, and how long
/// since anything came from the host, its heartbeat at least every beat.
/// Clones see the same.
#[derive(Clone)]
pub struct Traffic {
    host: String,
    bytes: Arc<Mutex<u64>>,
    heard: Heard,
}

impl Traffic {
    pub fn host(&self) -> &str {
        &self.host
    }

    /// Takes what the server's stream carried, over the SSH connection.
    pub fn carried(&self, carried: &crate::report::Carried) {
        *self.bytes.lock().expect("not poisoned") = carried.bytes;
    }

    /// The bytes carried so far, and how long ago anything came from the
    /// host, if anything has.
    pub fn connection(&self) -> Seen {
        let heard = *self.heard.lock().expect("not poisoned");
        (
            *self.bytes.lock().expect("not poisoned"),
            heard.map(|heard| heard.elapsed()),
        )
    }
}

#[cfg(test)]
#[allow(
    clippy::disallowed_methods,
    reason = "a test starts threads as it likes"
)]
mod tests {
    use super::*;

    /// Word from a host is told the client's monitor at most once a
    /// [`TELL_HEARD`]: the first at once, then none until that much later,
    /// whatever comes between, as a packet for every path listed.
    #[test]
    fn word_from_a_host_is_told_at_most_now_and_then() {
        let told = Mutex::new(None);
        let start = std::time::Instant::now();
        assert!(due_to_tell(&told, start));
        for millis in [0, 1, 50, 99] {
            let at = start + std::time::Duration::from_millis(millis);
            assert!(!due_to_tell(&told, at), "{millis} ms after");
        }
        assert!(due_to_tell(&told, start + TELL_HEARD));
        assert!(!due_to_tell(&told, start + TELL_HEARD));
        assert!(due_to_tell(&told, start + 3 * TELL_HEARD));
    }

    /// A node of no monitor.
    fn detached() -> Node {
        Node::detached().unwrap()
    }

    /// This machine, its transport under a node of no monitor.
    fn local() -> Transport {
        Transport::Local(detached())
    }

    /// A socket that answers every connection that comes straight with the
    /// start mark, then hands the test what came first on it, and the
    /// connection; and its path.
    fn serving() -> (
        tempfile::TempDir,
        String,
        crossbeam_channel::Receiver<(Vec<u8>, UnixStream)>,
    ) {
        let temp = tempfile::tempdir().unwrap();
        let socket = temp.path().join("socket");
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let (sender, connections) = crossbeam_channel::unbounded();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut first = vec![0u8; 1];
                stream.read_exact(&mut first).unwrap();
                start::write(&mut stream).unwrap();
                if sender.send((first, stream)).is_err() {
                    return;
                }
            }
        });
        (temp, socket.display().to_string(), connections)
    }

    /// What goes on a connection after its start goes both ways.
    fn carries(mut wire: Wire, far: &mut (impl Read + Write)) {
        wire.write_all(b"ping").unwrap();
        let mut ping = [0u8; 4];
        far.read_exact(&mut ping).unwrap();
        assert_eq!(&ping, b"ping");
        far.write_all(b"pong").unwrap();
        let mut pong = [0u8; 4];
        wire.read_exact(&mut pong).unwrap();
        assert_eq!(&pong, b"pong");
    }

    /// A connection to a socket comes straight, says that it does, and once
    /// answered, carries what it is given.
    #[test]
    fn a_connection_comes_straight_says_so_and_carries() {
        crate::test_support::within(
            "a connection comes straight says so and carries",
            crate::test_support::PATIENCE,
            move || {
                let (_temp, socket, connections) = serving();
                let wire = local()
                    .connect(&Reach::Socket(socket.clone()), &detached(), "a channel")
                    .unwrap();
                let (first, mut far) = connections.recv().unwrap();
                assert_eq!(first, [STRAIGHT]);
                carries(wire, &mut far);
            },
        );
    }

    #[test]
    fn a_connection_closed_at_once_is_said_to_have_ended_before_it_started() {
        crate::test_support::within(
            "a connection closed at once is said to have ended before it started",
            crate::test_support::PATIENCE,
            move || {
                // A socket that closes every channel as it comes, before its
                // first bytes can be written.
                let temp = tempfile::tempdir().unwrap();
                let socket = temp.path().join("socket");
                let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
                std::thread::spawn(move || {
                    for stream in listener.incoming() {
                        drop(stream);
                    }
                });
                let error = local()
                    .connect(
                        &Reach::Socket(socket.display().to_string()),
                        &detached(),
                        "a channel",
                    )
                    .err()
                    .unwrap()
                    .to_string();
                assert!(error.contains("ended before it started"), "{error}");
            },
        );
    }

    /// A connection joins through a shell: the joining process, after what
    /// a shell might print and the start mark, sends back what it is sent.
    #[test]
    fn a_connection_can_join_through_a_shell() {
        crate::test_support::within(
            "a connection can join through a shell",
            crate::test_support::PATIENCE,
            move || {
                let join = "echo noise; printf '\\000ferry: start\\000'; exec cat";
                let mut wire = local()
                    .connect(&Reach::Join(join.to_owned()), &detached(), "a channel")
                    .unwrap();
                wire.write_all(b"ping").unwrap();
                let mut ping = [0u8; 4];
                wire.read_exact(&mut ping).unwrap();
                assert_eq!(&ping, b"ping");
                wire.end();
            },
        );
    }

    /// A joining process that ends before its start mark is said to have,
    /// and is not left running.
    #[test]
    fn a_connection_whose_process_ends_first_is_said_to_have_ended() {
        crate::test_support::within(
            "a connection whose process ends first is said to have ended",
            crate::test_support::PATIENCE,
            move || {
                let error = local()
                    .connect(&Reach::Join("exit 1".to_owned()), &detached(), "a channel")
                    .err()
                    .unwrap()
                    .to_string();
                assert!(error.contains("ended before it started"), "{error}");
            },
        );
    }

    /// What a host's server says its stream carried goes on its SSH
    /// connection.
    #[test]
    fn what_the_stream_carried_goes_on_the_connection() {
        let traffic = Traffic {
            host: "host".to_owned(),
            bytes: Arc::new(Mutex::new(0)),
            heard: Arc::new(Mutex::new(None)),
        };
        assert_eq!(traffic.connection(), (0, None));
        traffic.carried(&crate::report::Carried {
            bytes: 116,
            heard: Some(200),
        });
        *traffic.heard.lock().unwrap() = Some(std::time::Instant::now());
        let (bytes, heard) = traffic.connection();
        assert_eq!(bytes, 116);
        assert!(heard.unwrap() < Duration::from_secs(5));
    }

    /// What a ready wire writes in parts comes out whole and in order, as
    /// it is written in as many writes as the far end's room takes: each
    /// taking some parts, and of one only some.
    #[test]
    fn a_wire_written_in_parts_carries_them_in_order() {
        use std::os::fd::OwnedFd;
        let (reader, _writer) = std::io::pipe().unwrap();
        let (other_reader, other_writer) = std::io::pipe().unwrap();
        let scope = Scope::new().unwrap();
        let wire = Wire::new(
            std::fs::File::from(OwnedFd::from(reader)),
            std::fs::File::from(OwnedFd::from(other_writer)),
            None,
            &scope,
        )
        .unwrap();
        let (_input, mut output, _carried) = wire.ready().unwrap();
        // Many short parts, some empty, and some longer than the pipe holds.
        let parts: Vec<Vec<u8>> = (0..2000u32)
            .map(|at| {
                let length = match at % 7 {
                    0 => 0,
                    3 => 100_000,
                    _ => (at as usize * 37) % 1500,
                };
                (0..length).map(|byte| (at as usize + byte) as u8).collect()
            })
            .collect();
        let whole: Vec<u8> = parts.concat();
        let reads = std::thread::spawn(move || {
            let mut came = Vec::new();
            std::io::Read::read_to_end(
                &mut std::fs::File::from(OwnedFd::from(other_reader)),
                &mut came,
            )
            .unwrap();
            came
        });
        let slices: Vec<&[u8]> = parts.iter().map(Vec::as_slice).collect();
        output.write_all(&slices).unwrap();
        assert!(output.shut());
        drop(output);
        let came = reads.join().unwrap();
        assert_eq!(came.len(), whole.len());
        assert!(came == whole, "what came is not what was written");
    }

    /// A read of a wire stops once the wire is let go, though its pipe's
    /// other end stays open, as a ControlMaster that stopped answering
    /// holds it; so does a write that waits for room.
    #[test]
    fn a_wire_let_go_stops_being_read_and_written() {
        crate::test_support::within(
            "a wire let go stops being read and written",
            crate::test_support::PATIENCE,
            move || {
                use std::os::fd::OwnedFd;
                let (reader, writer) = std::io::pipe().unwrap();
                let (other_reader, other_writer) = std::io::pipe().unwrap();
                let scope = Scope::new().unwrap();
                let wire = Wire::new(
                    std::fs::File::from(OwnedFd::from(reader)),
                    std::fs::File::from(OwnedFd::from(other_writer)),
                    None,
                    &scope,
                )
                .unwrap();
                let (mut input, mut output) = wire.split();
                let reads = std::thread::spawn(move || {
                    let mut byte = [0u8; 1];
                    input.read(&mut byte)
                });
                // Nothing reads the pipe: it fills, and the writer waits.
                let writes = std::thread::spawn(move || {
                    let chunk = vec![0u8; 1 << 16];
                    loop {
                        if let Err(error) = output.write_all(&chunk) {
                            return error;
                        }
                    }
                });
                std::thread::sleep(Duration::from_millis(300));
                let started = std::time::Instant::now();
                scope.end(wire::LET_GO);
                let read = reads.join().unwrap();
                assert_eq!(
                    read.unwrap_err().kind(),
                    std::io::ErrorKind::ConnectionAborted
                );
                let written = writes.join().unwrap();
                assert_eq!(written.kind(), std::io::ErrorKind::ConnectionAborted);
                assert!(started.elapsed() < Duration::from_secs(2));
                drop((writer, other_reader));
            },
        );
    }

    #[test]
    fn a_program_that_fails_says_so_when_closed() {
        crate::test_support::within(
            "a program that fails says so when closed",
            crate::test_support::PATIENCE,
            move || {
                let control = local().control("exit 3", &detached()).unwrap();
                let error = control.close().unwrap_err().to_string();
                assert!(error.contains('3'), "{error}");
            },
        );
    }

    /// What the server sends right after its answer to the hello, which the
    /// client's reader may read with the answer, comes first once the
    /// connection carries its pipes: no byte of it is lost.
    #[test]
    fn what_comes_right_after_the_answer_is_not_lost() {
        crate::test_support::within(
            "what comes right after the answer is not lost",
            crate::test_support::PATIENCE,
            move || {
                let temp = tempfile::tempdir().unwrap();
                let welcome = Welcome {
                    socket: b"/nowhere".to_vec(),
                    port: None,
                    root: crate::fsys::root_identity(temp.path().as_os_str(), false),
                };
                let mut sent =
                    start::framed(&protocol::encode(&protocol::Control::Welcome(welcome)).unwrap());
                sent.extend(pipes::frame(
                    pipes::CONTROL,
                    pipes::Kind::Bytes,
                    &protocol::encode(&crate::report::Report::Done).unwrap(),
                ));
                let file = temp.path().join("sent");
                std::fs::write(&file, &sent).unwrap();
                // All of it at once, before the hello is even read.
                let script = format!("cat '{}'; exec cat > /dev/null", file.display());
                let mut control = local().control(&script, &detached()).unwrap();
                let hello = Hello {
                    build: crate::build_info::identity(),
                    role: protocol::Role::Destination,
                    root: b"dest".to_vec(),
                    placed: false,
                    root_name: None,
                    dry_run: true,
                    modify_window: 0,
                    numeric_ids: false,
                    delete: false,
                    one_file_system: false,
                    rules: Vec::new(),
                    delete_excluded: false,
                    // As the frame above is sent.
                    compress: false,
                    compress_level: 1,
                    profile: false,
                    batch_entries: 0,
                    backlog_files: 0,
                    paced_bytes: 0,
                    data_credit: 0,
                    listers: 0,
                    cpus: 0,
                    place: 0,
                };
                control.handshake(hello).unwrap();
                let (mut reader, _reports) = control.take_readers().unwrap();
                assert!(matches!(
                    protocol::expect::<crate::report::Report>(&mut reader).unwrap(),
                    crate::report::Report::Done
                ));
                drop(control);
            },
        );
    }

    /// A Ctrl-C in the terminal may end an `ssh` before the monitor ends the
    /// scope: that is no master not up, nor a login refused, and runs no
    /// other. A signal of its own, the scope going on, is.
    #[test]
    fn an_ssh_a_ctrl_c_ended_says_nothing_of_the_master() {
        let ended = || {
            let mut command = Command::new("sh");
            // No SIGINT, which a test run in the background may ignore.
            command.args(["-c", "kill -KILL $$"]);
            command
        };
        let stopping = || {
            let scope = Scope::new().unwrap();
            let ending = scope.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(300));
                ending.end("stopped, as asked");
            });
            scope
        };
        let error = master_up(ended(), &stopping(), MASTER_WAIT).unwrap_err();
        assert!(error.to_string().contains("as asked"), "{error:#}");
        let Err(error) = hold(|| Ok(false), ended(), true, &stopping(), MASTER_WAIT) else {
            panic!("no master is up");
        };
        assert!(error.to_string().contains("as asked"), "{error:#}");
        let scope = Scope::new().unwrap();
        assert!(!master_up(ended(), &scope, MASTER_WAIT).unwrap());
    }

    #[test]
    fn a_master_already_up_starts_no_holder() {
        let temp = tempfile::tempdir().unwrap();
        let ran = temp.path().join("ran");
        let mut holder = Command::new("sh");
        holder.arg("-c").arg(format!("touch '{}'", ran.display()));
        let scope = Scope::new().unwrap();
        let held = hold(|| Ok(true), holder, true, &scope, MASTER_WAIT);
        assert!(held.unwrap().is_none());
        assert!(!ran.exists());
    }

    /// An `ssh -N` that is the master, still running once it is up, is held,
    /// and ended on exit until it is ended.
    #[test]
    fn a_holder_that_is_the_master_is_held_until_ended() {
        crate::test_support::within(
            "a holder that is the master is held until ended",
            crate::test_support::PATIENCE,
            move || {
                let mut holder = Command::new("sleep");
                holder.arg("30");
                // Not up before it starts; up once it has.
                let asked = std::sync::atomic::AtomicU32::new(0);
                let up = || Ok(asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst) > 0);
                let scope = Scope::new().unwrap();
                let holder = hold(up, holder, true, &scope, MASTER_WAIT)
                    .unwrap()
                    .expect("held");
                let id = holder.child.id();
                assert!(interrupt::ends_on_exit(id));
                holder.end();
                assert!(!interrupt::ends_on_exit(id));
            },
        );
    }

    /// An `ssh -N` gone once the master is up, as one that left the master
    /// in the background with `ControlPersist`, is not held: waited for, its
    /// ID may be another process's, so it is no longer one to end on exit.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_holder_gone_once_the_master_is_up_is_not_held() {
        crate::test_support::within(
            "a holder gone once the master is up is not held",
            crate::test_support::PATIENCE,
            move || {
                let temp = tempfile::tempdir().unwrap();
                let pid = temp.path().join("pid");
                let mut holder = Command::new("sh");
                holder
                    .arg("-c")
                    .arg(format!("echo $$ > '{}'", pid.display()));
                let id = || loop {
                    let read = std::fs::read_to_string(&pid).unwrap_or_default();
                    if let Ok(id) = read.trim().parse::<u32>() {
                        return id;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                };
                // Not up before it starts, nor as it is first looked at; then
                // up once it has ended, not yet waited for. So it is found
                // gone as the master answers, whichever look finds it so.
                let asked = std::sync::atomic::AtomicU32::new(0);
                let up = || match asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst) {
                    0 | 1 => Ok(false),
                    _ => {
                        ended(id());
                        Ok(true)
                    }
                };
                let scope = Scope::new().unwrap();
                let held = hold(up, holder, true, &scope, MASTER_WAIT);
                assert!(held.unwrap().is_none());
                assert!(!interrupt::ends_on_exit(id()));
            },
        );
    }

    /// Waits until the child `id` has ended, without waiting for it as
    /// `wait` does, which would take its status: it stays a zombie, and its
    /// ID its own. One already waited for has ended.
    #[cfg(target_os = "linux")]
    fn ended(id: u32) {
        // SAFETY: a zeroed `siginfo_t` is one to fill, and `waitid` fills
        // only it.
        unsafe {
            let mut info: libc::siginfo_t = std::mem::zeroed();
            libc::waitid(libc::P_PID, id, &mut info, libc::WEXITED | libc::WNOWAIT);
        }
    }
}
