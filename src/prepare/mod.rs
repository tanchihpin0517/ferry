//! Preparing a transfer: everything between reading the arguments and the
//! first file, in the order of the
//! [pipeline](../../docs/design/pipeline.md#phase-1-prepare)'s first phase.
//! Each step has a module: reaching each place, once ([`place`]); what each
//! root is ([`probe`]); what to ask ([`ask`]); the build to run on a host
//! ([`install`]); starting the servers and joining their paths ([`start`]);
//! and what the two roots allow ([`plan`]). See
//! [Prepare](../../docs/design/pipeline.md#phase-1-prepare).

mod ask;
mod install;
mod place;
mod plan;
mod probe;
mod start;

use anyhow::Result;

pub use install::RemoteOptions;
pub use place::{Place, PlaceKey, Places};

use crate::follow;
use crate::monitor::client::Node;
use crate::protocol::{Hello, Role};
use crate::remote::Location;
use crate::transport::streams::{self, Streams};

/// What a transfer asks of preparing, from the command line.
pub struct Request<'a> {
    pub source: Location,
    pub destination: Location,
    pub remote: RemoteOptions<'a>,
    pub remote_sudo: bool,
    /// `sync`, rather than `copy`.
    pub delete: bool,
    pub dry_run: bool,
    pub allow_dangerous_destination: bool,
    /// Cut the stream short as it opens, which fails the transfer: for
    /// `ferry test`.
    pub cut_a_stream: bool,
}

/// What is prepared once, however many rounds a watch has: each place
/// reached, each host probed, DESTINATION placed, this build ready on each
/// host, each host's monitor followed, and its sudo ready.
pub struct Ready<'a> {
    /// Each place, kept until the client's monitor says the transfer is
    /// over: the link to a host's monitor is the client's monitor's to
    /// close, once all on the host is done.
    pub places: Places,
    pub source: Location,
    /// The Destination's root, placed in DESTINATION.
    pub destination: Location,
    /// Where the transfer goes, as the user would write it: into a
    /// directory, for a SOURCE that names an entry copied into one.
    pub shown_destination: String,
    /// The Destination's root is an entry placed in DESTINATION.
    placed: bool,
    /// The name of the entry SOURCE names, that each side's paths start
    /// with, from the transfer's root.
    root_name: Option<Vec<u8>>,
    remote: RemoteOptions<'a>,
    delete: bool,
    dry_run: bool,
    /// A Destination `sync` would empty by mistake goes on without asking:
    /// as asked, or as agreed to in a round before.
    allow_dangerous_destination: bool,
    cut_a_stream: bool,
    /// The most streams a round has: as many as a transfer may, or, where
    /// each takes a session on a host, as many as `sshd` let through.
    most_streams: u8,
    /// It was said, or need not be, that whether one root holds the other
    /// cannot be told: once, not in each round of a watch.
    said_untold: bool,
    under: Node,
}

/// A round of a transfer: both servers started, and the stream between them
/// made.
pub struct Round {
    pub source: follow::Side,
    pub destination: follow::Side,
    pub streams: Streams,
}

/// Prepares what a transfer prepares once, each place, server and process a
/// scope of the client's monitor under `under`.
pub fn ready<'a>(request: Request<'a>, under: &Node) -> Result<Ready<'a>> {
    let Request {
        source,
        destination,
        remote,
        remote_sudo,
        delete,
        dry_run,
        allow_dangerous_destination,
        cut_a_stream,
    } = request;
    // Each side's place is opened first: for a host, that is logging in,
    // and the first thing that reaches it.
    let mut places = Places::open(&[&source, &destination], under)?;
    // Each host is probed, once, which says what each root there is: `sync`
    // is between directories, and `copy` puts a file into a directory.
    let kinds = probe::roots(&mut places, &[&source, &destination], remote.remote_ferry)?;
    // The home directory on a host, written `host:~`, is its path there from
    // now on, a path like any other.
    let source = at_home(source, &places)?;
    let destination = at_home(destination, &places)?;
    let (destination, placed) =
        ask::place_destination(delete, &source, kinds[0], destination, kinds[1])?;
    let shown_destination = shown(&destination);
    // The Destination's root, placed in DESTINATION, is an entry there; each
    // side's paths, from the transfer's root, start with the name of the
    // entry SOURCE names.
    let root_name = ask::root_name(&source);
    // Every host that needs this build is asked about, then installed, before
    // any server starts: a server that has started waits for the others.
    install::ready(&mut places, &remote)?;
    // Each host's first session becomes Ferry's monitor there, which starts
    // its servers, as no session of their own need run a shell for them.
    for place in places.iter_mut() {
        start::monitor(place, &remote)?;
    }
    // Each host's sudo, made ready once a host.
    for place in places.iter_mut() {
        start::sudo(remote_sudo, place)?;
    }
    let most_streams = streams::most(
        &places.of(&source).transport,
        &places.of(&destination).transport,
        remote.remote_join,
    )?;
    Ok(Ready {
        places,
        source,
        destination,
        shown_destination,
        placed,
        root_name,
        remote,
        delete,
        dry_run,
        allow_dangerous_destination,
        cut_a_stream,
        most_streams,
        said_untold: false,
        under: under.clone(),
    })
}

/// Starts the watcher, where SOURCE is, on what is `ready`, saying hello
/// to it with `hello`: it lasts the whole watch, a worker of none of its
/// rounds.
pub fn watcher(ready: &Ready, hello: &impl Fn(Role, Vec<u8>) -> Hello) -> Result<follow::Side> {
    let hello = |role, root| Hello {
        root_name: ready.root_name.clone(),
        ..hello(role, root)
    };
    let started = start::start(
        ready.places.of(&ready.source),
        &ready.source,
        Role::Watcher,
        &hello,
    )?;
    Ok(started.watching())
}

/// Prepares a round of a transfer, on what is `ready`, saying hello to each
/// server with `hello`: both servers started, their roots checked against
/// each other, and the stream between them made. A Destination `sync`
/// would empty by mistake is asked about in the first round alone.
pub fn round(ready: &mut Ready, hello: &impl Fn(Role, Vec<u8>) -> Hello) -> Result<Round> {
    let Ready {
        places,
        source,
        destination,
        shown_destination,
        placed,
        root_name,
        remote,
        delete,
        dry_run,
        allow_dangerous_destination,
        cut_a_stream,
        most_streams,
        said_untold,
        under,
    } = ready;
    let hello = |role, root| Hello {
        placed: *placed && role == Role::Destination,
        root_name: root_name.clone(),
        // Two places may be one machine, which the servers' kernels say.
        apart: PlaceKey::of(source) != PlaceKey::of(destination) || crate::inject::apart(),
        ..hello(role, root)
    };
    let hello = &hello;
    let source_started = start::start(places.of(source), source, Role::Source, hello)?;
    let destination_started = start::start(
        places.of(destination),
        destination,
        Role::Destination,
        hello,
    )?;
    let shown_source = shown(source);
    let (source_guard, destination_guard) = plan::agree(
        (
            &source_started.root,
            &plan::Named {
                shown: &shown_source,
                location: source,
            },
        ),
        (
            &destination_started.root,
            &plan::Named {
                shown: shown_destination,
                location: destination,
            },
        ),
        *delete,
        *dry_run,
        *allow_dangerous_destination,
        under.stopping(),
    )?;
    // Agreed to once, a Destination is not asked about again.
    *allow_dangerous_destination = true;
    if *delete
        && !std::mem::replace(said_untold, true)
        && plan::untold(&source_started.root, &destination_started.root)
    {
        crate::status::say(format_args!(
            "warning: {shown_source} and {shown_destination} are both on NFS, and whether one \
             holds the other cannot be told here: if {shown_destination} holds {shown_source}, \
             sync deletes it"
        ));
    }
    // How many streams the transfer has, by the round trip to the farthest
    // host, as its link to Ferry's monitor there times it; a test may say.
    let count = crate::inject::streams().unwrap_or_else(|| {
        let round_trip = [&*source, &*destination]
            .into_iter()
            .filter_map(|location| places.of(location).monitor.as_ref())
            .filter_map(|monitor| monitor.round_trip())
            .max();
        streams::count_for(round_trip).min(*most_streams)
    });
    let source = start::going(source_started, remote)?;
    let destination = start::going(destination_started, remote)?;
    // Those that join a server on a host through the shell there start
    // first, as `sshd` may not let through as many; then there are as many
    // as it did.
    let started = streams::start_channels(&source.server(), &destination.server(), count)?;
    let count = match &started {
        Some(started) => {
            if started.count() < count {
                *most_streams = started.count();
            }
            started.count()
        }
        None => count,
    };
    source.proceed(source_guard, count)?;
    destination.proceed(destination_guard, count)?;
    let streams = streams::open(
        &source.server(),
        &destination.server(),
        *cut_a_stream,
        count,
        started,
        remote.compression,
    )?;
    Ok(Round {
        source: source.side,
        destination: destination.side,
        streams,
    })
}

/// Makes a host ready as a transfer does, for `ferry test`, which runs its
/// fixtures there: probed, this build installed there if need be, and its
/// first session become the monitor, which it follows. Nothing on this
/// machine.
pub fn ready_host(place: &mut Place, remote: &RemoteOptions) -> Result<()> {
    if matches!(*place.transport, crate::transport::Transport::Local(_)) {
        return Ok(());
    }
    probe::probe(place, &[], probe::Becomes::Nothing)?;
    let program = match install::needed(place, remote)? {
        install::Needed::There(program) => program,
        install::Needed::Install(planned) => {
            install::ask(place, &planned, remote.yes)?;
            install::install(place, planned)?
        }
    };
    place.program = Some(program);
    start::monitor(place, remote)
}

/// A location as the user would write it, made safe to print.
pub fn shown(location: &Location) -> String {
    match location {
        Location::Local(path) => crate::printable::path(path.as_os_str().as_encoded_bytes()),
        Location::Remote { host, path } => {
            format!("{host}:{}", crate::printable::path(path))
        }
    }
}

/// A path on a host; an empty one is the home directory.
/// `location`, if it is the home directory on a host, written `host:~`, as
/// the path the probe found the home directory at there, `$HOME`: the
/// directory itself, without a trailing slash.
fn at_home(location: Location, places: &Places) -> Result<Location> {
    let Location::Remote { host, path } = &location else {
        return Ok(location);
    };
    if path != crate::remote::HOME {
        return Ok(location);
    }
    let home = places
        .of(&location)
        .probe
        .as_ref()
        .map(|probe| probe.home.clone())
        .unwrap_or_default();
    if !home.starts_with('/') {
        anyhow::bail!(
            "{host}:~ names no directory: its home directory there is {home:?}, not a path from /"
        );
    }
    let end = home.trim_end_matches('/').len().max(1);
    Ok(Location::Remote {
        host: host.clone(),
        path: home.as_bytes()[..end].to_vec(),
    })
}

fn remote_path(path: Vec<u8>) -> Vec<u8> {
    if path.is_empty() { b".".to_vec() } else { path }
}
