//! Starting the two servers: each host's first session becomes Ferry's
//! monitor there; with `--remote-sudo`, a host's sudo is made ready; each
//! server is started, by the monitor on a host, and shakes hands, then
//! waits, having changed nothing, until it is told to go on; and once it is,
//! the stream between the two can be made.

use std::sync::Arc;

use anyhow::{Context, Result};

use super::install::RemoteOptions;
use super::place::Place;
use crate::follow;
use crate::monitor::New;
use crate::monitor::client::Node;
use crate::protocol::{Control, Guard, Hello, Proceed, Role, RootIdentity, SudoAsks, Welcome};
use crate::remote::{self, Location, Sudo};
use crate::transport::monitor::Monitor;
use crate::transport::streams::Server;
use crate::transport::{ControlConnection, Transport};

/// Has a host's first session become Ferry's monitor there, running its
/// program, once it is ready; nothing on this machine, where the client
/// starts its servers itself. With `--remote-join`, what reaches the
/// monitor joins it through the shell on the host.
pub fn monitor(place: &mut Place, options: &RemoteOptions) -> Result<()> {
    let Some(session) = place.session.get_mut().expect("not poisoned").take() else {
        return Ok(());
    };
    let program = place
        .program
        .clone()
        .context("the program is ready before the monitor")?;
    let join = |socket: &str| {
        options
            .remote_join
            .then(|| remote::script(&program, &["server", "--join", socket]))
    };
    let _shown = crate::status::show(format!(
        "starting Ferry's monitor on {}",
        place.transport.place()
    ));
    place.monitor = Some(Monitor::start(
        Arc::clone(&place.transport),
        session,
        &program,
        join,
        options.compression.level(true),
    )?);
    Ok(())
}

/// With `--remote-sudo`, makes ready the sudo a host's servers run through:
/// once for each host. None on this machine.
pub fn sudo(asked: bool, place: &mut Place) -> Result<()> {
    if !asked || matches!(*place.transport, Transport::Local(_)) {
        return Ok(());
    }
    let monitor = place
        .monitor
        .as_ref()
        .context("the monitor is followed before sudo")?;
    place.sudo = Some(Sudo::prepare(
        monitor,
        place.transport.place(),
        place.transport.node().stopping(),
    )?);
    Ok(())
}

/// A side's server, started, that has said what its root is and waits to
/// be told to go on.
pub struct Started {
    name: String,
    transport: Arc<Transport>,
    /// The server, as the client's monitor has it.
    worker: Node,
    control: ControlConnection,
    welcome: Welcome,
    /// What its root is, as it found it.
    pub root: RootIdentity,
    program: String,
    sudo: bool,
}

/// Starts the server for one side at its place, whose program is ready, and
/// shakes hands with it over its control connection. With the place's sudo,
/// the server runs through it. The server then waits, having changed
/// nothing, until it is told to go on. It is a worker of the client's
/// monitor, under its host, or the transfer.
pub fn start(
    at: &Place,
    location: &Location,
    role: Role,
    hello: &impl Fn(Role, Vec<u8>) -> Hello,
) -> Result<Started> {
    let transport = Arc::clone(&at.transport);
    let sudo = at.sudo.as_ref();
    let place = transport.place().to_owned();
    let peer = match role {
        Role::Source => "the Source",
        Role::Destination => "the Destination",
        Role::Watcher => "the watcher",
    };
    let _shown = crate::status::show(format!("starting {peer} on {place}"));
    let name = format!("{peer} on {place}");
    // The watcher lasts the whole watch, in none of its rounds.
    let new = match role {
        Role::Watcher => New::Lasting,
        Role::Source | Role::Destination => New::Worker,
    };
    let worker = transport.node().open(new, &name)?;
    let root = match location {
        Location::Local(path) => path.clone().into_os_string().into_encoded_bytes(),
        Location::Remote { path, .. } => super::remote_path(path.clone()),
    };
    let program = at
        .program
        .clone()
        .expect("installed before any server starts");
    // Only the server runs through sudo; what joins it does so as the login
    // user.
    let control = match &at.monitor {
        Some(monitor) => {
            let asks = sudo.map(|sudo| {
                if sudo.asks_password() {
                    SudoAsks::Password
                } else {
                    SudoAsks::Nothing
                }
            });
            let first = sudo.map(Sudo::first).unwrap_or_default();
            monitor
                .server(asks, &first, &worker)
                .with_context(|| place.clone())
        }
        None => transport.control(
            &remote::script(&program, &["server", "--lifeline"]),
            &worker,
        ),
    };
    // Nothing else would say that one which could not be asked for, or
    // started, is not there to wait for.
    let mut control = control.inspect_err(|_| worker.not_started())?;
    let mut welcome = control
        .handshake(hello(role, root))
        .with_context(|| place.clone())?;
    // Told it is over, or to stop, as its control connection closes.
    worker.on_close(control.closer());
    Ok(Started {
        name,
        transport,
        worker,
        control,
        root: std::mem::take(&mut welcome.root),
        welcome,
        program,
        sudo: sudo.is_some(),
    })
}

impl Started {
    /// The watcher, started: it watches from now on, and is told nothing
    /// more, its control connection all it has.
    pub fn watching(self) -> follow::Side {
        follow::Side {
            name: self.name,
            control: self.control,
            traffic: self.transport.traffic(),
            transport: self.transport,
            worker: self.worker,
        }
    }
}

/// A server whose root is agreed to: the stream to it is yet to be made.
pub struct Going {
    pub side: follow::Side,
    welcome: Welcome,
    /// What a channel runs to join it, where they join through the shell.
    join: Option<String>,
}

impl Going {
    /// How the stream reaches it.
    pub fn server(&self) -> Server {
        Server {
            transport: Arc::clone(&self.side.transport),
            welcome: self.welcome.clone(),
            join: self.join.clone(),
            worker: self.side.worker.clone(),
        }
    }

    /// Tells it to go on, kept by `guard`, its `streams` to come, or on
    /// their way.
    pub fn proceed(&self, guard: Guard, streams: u8) -> Result<()> {
        self.side
            .control
            .sender()
            .send(&Control::Proceed(Proceed { guard, streams }))
            .with_context(|| format!("tell {} to go on", self.side.name))?;
        // Only now: what it reads first is to go on.
        self.side.worker.on_ask(self.side.control.asker());
        Ok(())
    }
}

/// A started server as the stream reaches it.
pub fn going(started: Started, options: &RemoteOptions) -> Result<Going> {
    let Started {
        name,
        transport,
        worker,
        control,
        welcome,
        program,
        sudo,
        ..
    } = started;
    let socket = std::str::from_utf8(&welcome.socket)
        .with_context(|| format!("the socket of {name} is not UTF-8"))?;
    let mut join = vec!["server", "--join", socket];
    if sudo {
        join.push("--sudo");
    }
    let join = remote::script(&program, &join);
    let join = (options.remote_join && matches!(*transport, Transport::Ssh(_))).then_some(join);
    Ok(Going {
        side: follow::Side {
            name,
            control,
            traffic: transport.traffic(),
            transport,
            worker,
        },
        welcome,
        join,
    })
}
