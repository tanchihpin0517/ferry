//! The `ferry` command.

use std::ffi::OsString;
use std::io::{IsTerminal, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use clap::error::ErrorKind;
use clap::{ArgMatches, Args, CommandFactory, FromArgMatches, Parser, Subcommand};

use crate::build_info;
use crate::dashboard;
use crate::display::{self, Display};
use crate::filter::{self, Rule};
use crate::follow;
use crate::interrupt;
use crate::limits;
use crate::monitor;
use crate::peer;
use crate::prepare::{self, RemoteOptions};
use crate::profile;
use crate::progress;
use crate::protocol::{Hello, Role};
use crate::remote::Location;
use crate::report::Counts;
use crate::source;
use crate::stop;
use crate::testkit::{
    self, TestOptions,
    fixture::{self, Checks, Variant},
    generate,
};
use crate::transport;
use crate::update;

/// A fast replacement for rsync.
#[derive(Debug, Parser)]
#[command(name = "ferry", version)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

/// What `copy` and `sync` take.
#[derive(Debug, Args)]
struct TransferArgs {
    /// What to copy.
    #[arg(value_name = "SOURCE")]
    source: OsString,

    /// Where to copy it.
    #[arg(value_name = "DESTINATION")]
    destination: OsString,

    /// List what would be transferred, without copying anything.
    #[arg(short = 'n', long)]
    dry_run: bool,

    /// Keep watching SOURCE, and transfer again as it changes: a round at
    /// most every SECONDS, counted from the end of the round before, 0 at
    /// once; every SECONDS where its changes cannot be seen. Until Ctrl-C,
    /// or a round that fails.
    #[arg(long, value_name = "SECONDS")]
    watch: Option<u64>,

    /// With --dry-run, list each entry as `+ PATH` or, to delete, `- PATH`,
    /// its bytes as they are, ending in a NUL rather than a newline: for a
    /// script.
    #[arg(short = '0', long, requires = "dry_run")]
    null: bool,

    /// Count mtimes up to SECONDS apart as the same. 0, the default, compares
    /// whole seconds; -1 compares nanoseconds too.
    #[arg(
        long,
        value_name = "SECONDS",
        default_value_t = 0,
        allow_negative_numbers = true,
        value_parser = parse_modify_window
    )]
    modify_window: i64,

    /// Keep owners' numeric user and group IDs, instead of mapping them by
    /// name.
    #[arg(long)]
    numeric_ids: bool,

    /// Stay on the filesystem each root is on: go into no directory on
    /// another, a mount point, to copy what it holds, nor, for `sync`, to
    /// delete in it. The mount point itself is copied, as a directory.
    #[arg(short = 'x', long)]
    one_file_system: bool,

    /// Leave out what PATTERN matches, as rsync's --exclude: it is not
    /// copied, nor, by sync, deleted. Each --exclude, --include,
    /// --exclude-from and --include-from is a rule, or rules, tried in the
    /// order given; the first that matches an entry says. A pattern without
    /// a `/` matches a name at any depth; one that starts with `/`, from the
    /// transfer's root; one that ends with `/`, only a directory.
    #[arg(long, value_name = "PATTERN")]
    exclude: Vec<OsString>,

    /// Copy what PATTERN matches, though a rule after it leaves it out, as
    /// rsync's --include.
    #[arg(long, value_name = "PATTERN")]
    include: Vec<OsString>,

    /// Leave out what the patterns in FILE match, a line each, as rsync's
    /// --exclude-from: lines that start with `#` or `;` are comments, and
    /// `-` reads standard input.
    #[arg(long, value_name = "FILE")]
    exclude_from: Vec<OsString>,

    /// Copy what the patterns in FILE match, as --exclude-from reads them,
    /// as rsync's --include-from.
    #[arg(long, value_name = "FILE")]
    include_from: Vec<OsString>,

    /// With sync, delete from DESTINATION what the rules leave out too, as
    /// rsync's --delete-excluded. Refused with copy, which deletes nothing.
    #[arg(long)]
    delete_excluded: bool,

    /// fsync what is written, so that a power loss soon after loses nothing
    /// copied. Not built yet: given, it is refused.
    #[arg(long)]
    fsync: bool,

    /// Does nothing, as nothing is fsynced: taken so that a command line
    /// written for Ferry 0.16 or before, which synced unless given this,
    /// still runs.
    #[arg(long, hide = true)]
    no_fsync: bool,

    /// Do not compress what is sent. Saves CPU on a fast network.
    #[arg(long, conflicts_with = "compress_level")]
    no_compress: bool,

    /// Compress at this zstd level, from 1 to 19; 1 unless given. Given, it
    /// compresses where both sides are on this machine too, which otherwise
    /// send as it is.
    #[arg(
        long,
        value_name = "LEVEL",
        value_parser = clap::value_parser!(i32).range(1..=19)
    )]
    compress_level: Option<i32>,

    /// Run on at most N of each machine's cores, the client's and each
    /// host's, or on all of them. On Linux only; elsewhere every core is
    /// used.
    #[arg(long, value_name = "N|all", default_value = "8", value_parser = parse_cpus)]
    cpus: Cpus,

    /// List, and compare, N directories at once on each side, rather than
    /// one: where each listing is a round trip, as on NFS, a tree of many
    /// small directories is gone through faster. A dry run then lists in no
    /// fixed order. Not for a first copy from a spinning disk, whose small
    /// files are then read from places far apart.
    #[arg(
        long,
        value_name = "N",
        default_value_t = 1,
        value_parser = clap::value_parser!(u32).range(1..=64)
    )]
    listers: u32,

    /// Run this Ferry binary on the host, instead of the build Ferry installs.
    #[arg(long, value_name = "PATH")]
    remote_ferry: Option<String>,

    /// Agree without asking to install Ferry on a host.
    #[arg(short = 'y', long)]
    yes: bool,

    /// Sync into DESTINATION without asking, even when it is /, a home
    /// directory, or a directory that holds one, such as `host:` alone.
    /// --yes does not agree to this.
    #[arg(long)]
    allow_dangerous_destination: bool,

    /// Run Ferry on a host as root, through sudo, so that it can keep every
    /// owner. A password sudo needs is asked for once, or taken from
    /// FERRY_SUDO_PASSWORD.
    #[arg(long)]
    remote_sudo: bool,

    /// Have the stream to a host, and the control connection's channel, join
    /// its server by running Ferry there, through the shell on the host,
    /// rather than reach it through SSH: for a host whose sshd will not
    /// forward to a Unix socket.
    #[arg(long)]
    remote_join: bool,

    /// Show progress, and a summary at the end, even when standard error is
    /// not a terminal. On a terminal, they are shown anyway.
    #[arg(long)]
    progress: bool,

    /// Show the progress line instead of the dashboard, on a terminal.
    #[arg(long)]
    no_ui: bool,

    /// Also write where the threads of the client and of each server spent
    /// their time to FILE, as JSON, with each state's histogram.
    #[arg(long, value_name = "FILE")]
    profile_file: Option<PathBuf>,

    /// Before the summary, say where each side's threads spent their time:
    /// which side, and which stage, held the transfer back.
    #[arg(long, conflicts_with = "no_profile")]
    profile: bool,

    /// Cut the stream short before anything goes on it, as a dropped SSH
    /// connection would: the transfer fails, changing nothing. For `ferry
    /// test`.
    #[arg(long, hide = true)]
    cut_a_stream: bool,

    /// Stat, and compare, at most N names of a directory at a time, rather
    /// than 256: for tests of a directory in several batches, which then
    /// need few files.
    #[arg(long, hide = true, value_name = "N", default_value_t = 0)]
    batch_entries: u32,

    /// Have the Source's scan wait while more than N needed files wait to
    /// be sent, rather than 100,000: for tests of that wait, which then
    /// need few files.
    #[arg(long, hide = true, value_name = "N", default_value_t = 0)]
    backlog_files: u32,

    /// Give the manifest's pipe a window of N bytes, rather than 2 MiB: for
    /// tests in which the scan should not run far ahead, which then need few
    /// files.
    #[arg(long, hide = true, value_name = "N", default_value_t = 0)]
    paced_bytes: u32,

    /// Give the data's pipe a window of N bytes, and the Destination as much
    /// to hold of the files' bytes, rather than 64 MiB: for measuring what
    /// they do.
    #[arg(long, hide = true, value_name = "N", default_value_t = 0)]
    data_credit: u64,

    /// Do not time where the threads' time goes, on the client or the
    /// servers: for measuring what that costs.
    #[arg(long, hide = true, conflicts_with = "profile_file")]
    no_profile: bool,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Copy SOURCE into DESTINATION, keeping anything else DESTINATION has.
    ///
    /// A trailing slash means what it means to rsync: from `data` to `backup`,
    /// `data/x` becomes `backup/data/x`, as `data` is copied as itself; from
    /// `data/`, its contents, `backup/x`. A location is a local path or
    /// `[user@]host:path`.
    Copy(TransferArgs),

    /// Make DESTINATION the same as SOURCE, deleting anything else it has.
    ///
    /// As `copy`, and whatever DESTINATION has that SOURCE does not is deleted,
    /// a directory at a time, as the transfer goes: for `data`, in
    /// `backup/data`; for `data/`, in `backup` itself. What SOURCE has but
    /// could not read is left as it is in DESTINATION, never deleted.
    Sync(TransferArgs),

    /// Run the whole flow from SOURCE to DESTINATION on a tree it creates, then
    /// remove the tree.
    ///
    /// SOURCE and DESTINATION are directories, local or `[user@]host:path`.
    /// The test creates `ferry-test-*-source` and `ferry-test-*-destination`
    /// inside them, and removes only those.
    ///
    /// With --scale and --kind, it instead generates a tree of SIZE, of KIND,
    /// copies it, changes it, and syncs it, as a user would, with the
    /// dashboard on a terminal; after each transfer the destination must
    /// match the source.
    Test {
        /// The directory to create the source tree in.
        #[arg(value_name = "SOURCE")]
        source: OsString,

        /// The directory to create destination trees in.
        #[arg(value_name = "DESTINATION")]
        destination: OsString,

        /// Run this Ferry binary on hosts, instead of the build Ferry installs.
        #[arg(long, value_name = "PATH")]
        remote_ferry: Option<String>,

        /// Have the stream, and the control connections' channels, join the
        /// servers on hosts through the shell, in every transfer.
        #[arg(long)]
        remote_join: bool,

        /// Install Ferry on a host without asking.
        #[arg(short = 'y', long)]
        yes: bool,

        /// Transfer a generated tree of SIZE, such as 500M or 20G, instead of
        /// running the scenarios.
        #[arg(long, value_name = "SIZE", value_parser = parse_size, requires = "kind")]
        scale: Option<u64>,

        /// What the tree of --scale is shaped as: small files, large files,
        /// or both, as a project is.
        #[arg(long, value_enum, requires = "scale")]
        kind: Option<generate::Kind>,
    },

    /// Replace this binary with the latest release, or VERSION.
    ///
    /// The release for this machine is downloaded from GitHub, and checked
    /// against its SHA256SUMS. A dev build, built from source, cannot update
    /// itself.
    Update {
        /// Only say whether a newer release is out: exit 3 if one is, 0 if
        /// not, 1 if the check failed.
        #[arg(long, conflicts_with = "version")]
        check: bool,

        /// Update to this version instead, older or newer, such as 0.1.0.
        #[arg(long, value_name = "VERSION")]
        version: Option<String>,
    },

    /// Serve one side of a transfer: shake hands on standard input and
    /// output, the control connection, then run the peer over the stream to
    /// the other server, which joins it. The client runs this through its
    /// transport.
    #[command(hide = true)]
    Server {
        /// Instead, join the server waiting at this socket, handing it this
        /// process's standard input and output as a stream, or as its control
        /// connection's channel.
        #[arg(long)]
        join: Option<String>,

        /// The server is started through sudo, for --remote-sudo, and its
        /// streams join as the user who ran it; with --join, join such a
        /// server.
        #[arg(long)]
        sudo: bool,

        /// Listen for the stream on a port on loopback, rather than on a
        /// socket: for a host whose sshd forwards to no socket.
        #[arg(long)]
        port: bool,

        /// Standard error is the lifeline its monitor gave it: once the
        /// monitor's end closes, the monitor is gone, and the server stops.
        #[arg(long)]
        lifeline: bool,
    },

    /// The monitor on a host: what a host's first session becomes once
    /// Ferry is there, to start what the client asks for there. It says
    /// where it listens on standard output, in lines marked with `tag`.
    #[command(hide = true)]
    Monitor {
        #[arg(long)]
        tag: String,
    },

    /// For tests: carry standard input and output to a Unix socket, or to
    /// a port as `host:port`, as `ssh -W` does. A debug build's only.
    #[cfg(debug_assertions)]
    #[command(hide = true)]
    Relay { socket: String },

    /// Print this build's identity, which the handshake compares: a
    /// release's version, or a dev build's source hash. Installing on a host
    /// runs this, to check the binary runs there and is the build it is
    /// named as.
    #[command(hide = true)]
    BuildId,

    /// Create or remove a test tree. `ferry test` runs this on hosts.
    #[command(hide = true)]
    Fixture {
        /// Stop once standard input closes: for `ferry test` on a host, so
        /// that the action stops when the SSH connection running it does.
        #[arg(long)]
        until_stdin_closes: bool,

        #[command(subcommand)]
        action: FixtureAction,
    },
}

#[derive(Debug, Subcommand)]
enum FixtureAction {
    /// Generate a tree of KIND, of SIZE bytes in its files, at ROOT, which
    /// must not exist: a fixture that `change` changes.
    Generate {
        #[arg(long, value_enum)]
        kind: generate::Kind,
        #[arg(long, value_parser = parse_size)]
        size: u64,
        root: PathBuf,
    },
    /// Change a tree generated with --size, as a user would between syncs.
    Change { root: PathBuf },
    /// Print a digest of everything `verify` compares in the tree at ROOT.
    Digest { root: PathBuf },
    /// Create the tree at ROOT, which must not exist.
    Create {
        #[arg(long, value_enum, default_value_t = Variant::Base)]
        variant: Variant,
        root: PathBuf,
    },
    /// Create ROOT, which must not exist, with only the fixture's marker.
    Mark { root: PathBuf },
    /// Remove the tree at ROOT, which must be a fixture.
    Remove { root: PathBuf },
    /// Check that the tree at ROOT is VARIANT.
    Verify {
        #[arg(long, value_enum, default_value_t = Variant::Base)]
        variant: Variant,
        /// Compare only regular files and directories.
        #[arg(long)]
        files_and_directories_only: bool,
        /// Leave directories' mtimes out.
        #[arg(long)]
        ignore_directory_mtimes: bool,
        root: PathBuf,
    },
}

pub fn run() -> Result<ExitCode> {
    // While this is the only thread.
    crate::remote::take_password_from_environment();
    interrupt::install();
    // A panic is a bug in Ferry: said, by the role of the thread it came in,
    // the temporary files removed, and the process ended at once, whatever
    // other threads were doing. A server tells its client, which shows it;
    // one that cannot, and the client itself, say it on standard error.
    std::panic::set_hook(Box::new(|info| {
        // The first panic says so and ends the process; any other, at once
        // in another thread, waits for it.
        static PANICKED: AtomicBool = AtomicBool::new(false);
        if PANICKED.swap(true, Ordering::SeqCst) {
            loop {
                std::thread::park();
            }
        }
        // Its role, as profiled, or as the thread is named, every thread
        // Ferry starts being named so: the main thread's name is main.
        let thread = std::thread::current();
        let role = profile::current_role().or(thread.name()).unwrap_or("main");
        let payload = info.payload();
        let what = payload
            .downcast_ref::<&str>()
            .copied()
            .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
            .unwrap_or("a panic");
        let message = match info.location() {
            Some(at) => format!("internal error in {role}: {what}, at {at}"),
            None => format!("internal error in {role}: {what}"),
        };
        // Standard error may be gone, as with the monitor whose lifeline it
        // is: writing to it must not panic again.
        if !peer::tell_internal(&message) {
            let _ = writeln!(std::io::stderr(), "ferry: {message}");
        }
        interrupt::exit_now(stop::INTERNAL.into());
    }));
    limits::raise();
    // Its matches say in which order the rules were given, across options.
    let matches = Cli::command().get_matches();
    let cli = Cli::from_arg_matches(&matches).unwrap_or_else(|error| error.exit());
    let given = |name| matches.subcommand_matches(name);
    match &cli.command {
        Commands::Copy(arguments) => transfer(arguments, given("copy"), false),
        Commands::Sync(arguments) => transfer(arguments, given("sync"), true),
        Commands::Server {
            join,
            sudo,
            port,
            lifeline,
        } => Ok(serve(join.as_deref(), *sudo, *port, *lifeline)),
        #[cfg(debug_assertions)]
        Commands::Relay { socket } => {
            crate::transport::join::relay(socket)?;
            Ok(ExitCode::SUCCESS)
        }
        Commands::Monitor { tag } => Ok(match crate::monitor::host::run(tag) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                crate::status::say(format_args!("the monitor: {error:#}"));
                ExitCode::FAILURE
            }
        }),
        Commands::Update { check, version } => update::run(*check, version.as_deref()),
        Commands::BuildId => {
            println!("{}", build_info::identity());
            Ok(ExitCode::SUCCESS)
        }
        Commands::Test {
            source,
            destination,
            remote_ferry,
            remote_join,
            yes,
            scale,
            kind,
        } => {
            // The hosts the test reaches, as its fixtures run there, are
            // scopes of a monitor of its own; each transfer is a `ferry` of
            // its own, with its own.
            let client = monitor::client::Client::start(monitor::Timing::wanted())?;
            let options = TestOptions {
                remote: RemoteOptions {
                    remote_ferry: remote_ferry.as_deref(),
                    yes: *yes,
                    remote_join: *remote_join,
                    compression: crate::transport::Compression::default(),
                },
                under: client.root().clone(),
            };
            let (source, destination) = (Location::parse(source)?, Location::parse(destination)?);
            match (scale, kind) {
                (Some(bytes), Some(kind)) => {
                    testkit::run_at_scale(source, destination, *kind, *bytes, &options)
                }
                _ => testkit::run(source, destination, &options),
            }
        }
        Commands::Fixture {
            until_stdin_closes,
            action,
        } => {
            // Started by a host's monitor, its standard input and output are
            // its connection to the client, a wire: it ends as its input
            // does, as the client is gone, and what it prints goes on the
            // wire.
            let mut printed: Box<dyn Write> = if *until_stdin_closes {
                let scope = transport::scope::Scope::new()?;
                let (mut input, output) = transport::wire::Wire::standard(&scope)?.split();
                crate::threads::spawn("standard input", move || {
                    let _ = std::io::copy(&mut input, &mut std::io::sink());
                    interrupt::stop(128 + libc::SIGHUP);
                });
                Box::new(output)
            } else {
                Box::new(std::io::stdout())
            };
            match action {
                FixtureAction::Generate { kind, size, root } => {
                    writeln!(printed, "{}", generate::generate(root, *kind, *size)?)?
                }
                FixtureAction::Mark { root } => fixture::mark(root)?,
                FixtureAction::Change { root } => writeln!(printed, "{}", generate::change(root)?)?,
                FixtureAction::Digest { root } => writeln!(printed, "{}", fixture::digest(root)?)?,
                FixtureAction::Create { variant, root } => fixture::create(root, *variant)?,
                FixtureAction::Remove { root } => fixture::remove(root)?,
                FixtureAction::Verify {
                    variant,
                    files_and_directories_only,
                    ignore_directory_mtimes,
                    root,
                } => {
                    let checks = Checks {
                        files_and_directories_only: *files_and_directories_only,
                        ignore_directory_mtimes: *ignore_directory_mtimes,
                    };
                    fixture::verify(root, *variant, checks)?
                }
            }
            Ok(ExitCode::SUCCESS)
        }
    }
}

/// The server writes nothing but packets to its output, and reports a failure
/// to the client in a packet, so it prints nothing itself. A stream joining
/// it prints why it cannot, but where an end of it is gone.
fn serve(join: Option<&str>, sudo: bool, port: bool, lifeline: bool) -> ExitCode {
    let served = match join {
        Some(socket) => transport::join(socket, sudo).inspect_err(|error| {
            if !error.is::<transport::join::Gone>() {
                crate::status::say(format_args!("{error:#}"));
            }
        }),
        None => peer::serve(&build_info::identity(), sudo, port, lifeline),
    };
    match served {
        Ok(()) => ExitCode::SUCCESS,
        Err(_) => ExitCode::FAILURE,
    }
}

/// Copies, or with `delete`, syncs. The client starts a server for each side,
/// on this machine or on a host, and makes the stream between the two.
/// `matches` say in which order the rules were given.
fn transfer(cli: &TransferArgs, matches: Option<&ArgMatches>, delete: bool) -> Result<ExitCode> {
    if cli.fsync {
        refuse(
            delete,
            "--fsync is not built yet: Ferry does not fsync what it writes",
        );
    }
    if cli.watch.is_some() && cli.dry_run {
        refuse(
            delete,
            "--watch with --dry-run would list the same each round, as a dry run changes nothing",
        );
    }
    if cli.delete_excluded && !delete {
        refuse(
            delete,
            "--delete-excluded deletes from DESTINATION what the rules leave out, and copy \
             deletes nothing: use sync --delete-excluded",
        );
    }
    let rules = rules(cli, matches, delete)?;
    let source = Location::parse(&cli.source)?;
    let destination = Location::parse(&cli.destination)?;
    // Each connection is compressed as it reaches a host or not, unless
    // asked otherwise.
    let compression = crate::transport::Compression {
        off: cli.no_compress,
        level: cli.compress_level,
    };
    let remote_options = RemoteOptions {
        remote_ferry: cli.remote_ferry.as_deref(),
        yes: cli.yes,
        remote_join: cli.remote_join,
        compression,
    };
    if matches!(
        (&source, &destination),
        (Location::Local(_), Location::Local(_))
    ) {
        warn_of_remote_options(cli);
    }
    // A local source is checked first, before any host is reached.
    if let Location::Local(source) = &source {
        source::check_root(source.as_os_str())?;
    }
    // A local server has this process's limit.
    let open_files = limits::open_files();
    if open_files < limits::LOW
        && (matches!(source, Location::Local(_)) || matches!(destination, Location::Local(_)))
    {
        crate::status::say(format_args!(
            "warning: at most {open_files} files may be open at once here, which `ulimit -Hn` sets; Ferry works within it, but more slowly"
        ));
    }
    // Each server's control connection, as it reaches a host or not.
    let remote = |location: &Location| !matches!(location, Location::Local(_));
    let (source_remote, destination_remote) = (remote(&source), remote(&destination));
    let hello_for = |role, root, compress: Option<i32>| Hello {
        build: build_info::identity(),
        role,
        root,
        placed: false,
        root_name: None,
        dry_run: cli.dry_run,
        modify_window: cli.modify_window,
        numeric_ids: cli.numeric_ids,
        delete,
        apart: false,
        one_file_system: cli.one_file_system,
        rules: rules.clone(),
        delete_excluded: cli.delete_excluded,
        compress: compress.is_some(),
        compress_level: compress.unwrap_or(1),
        profile: !cli.no_profile,
        batch_entries: cli.batch_entries,
        backlog_files: cli.backlog_files,
        paced_bytes: cli.paced_bytes,
        data_credit: cli.data_credit,
        listers: cli.listers,
        cpus: cli
            .cpus
            .0
            .map_or(0, |cpus| u32::try_from(cpus).unwrap_or(u32::MAX)),
        place: std::process::id(),
    };
    let hello = |role, root| {
        let remote = match role {
            // The watcher watches SOURCE, where it is.
            Role::Source | Role::Watcher => source_remote,
            Role::Destination => destination_remote,
        };
        hello_for(role, root, compression.level(remote))
    };
    if cli.no_profile {
        profile::disable();
    }
    // The client's monitor: the top of what the client runs, each host,
    // server and process a scope of it; a Ctrl-C, SIGTERM or SIGHUP goes to
    // it from now on, which stops each side, and says how each ended. A
    // watch's goes in rounds.
    let timing = monitor::Timing::wanted();
    let client = match cli.watch {
        Some(_) => monitor::client::Client::watch(timing)?,
        None => monitor::client::Client::start(timing)?,
    };
    client.catch_signals();
    let request = prepare::Request {
        source,
        destination,
        remote: remote_options,
        remote_sudo: cli.remote_sudo,
        delete,
        dry_run: cli.dry_run,
        allow_dangerous_destination: cli.allow_dangerous_destination,
        cut_a_stream: cli.cut_a_stream,
    };
    let mut ready = match prepare::ready(request, client.root()) {
        Ok(ready) => ready,
        Err(error) => return Err(failed_preparing(&client, error)),
    };
    let Some(seconds) = cli.watch else {
        // A transfer is one round, over once the monitor is.
        let round = match prepare::round(&mut ready, &hello) {
            Ok(round) => round,
            Err(error) => return Err(failed_preparing(&client, error)),
        };
        // Each server keeps to its own, as its hello says, from all its
        // host's.
        crate::cpus::limit(cli.cpus.0, std::process::id());
        let prepare::Ready {
            places,
            shown_destination,
            ..
        } = ready;
        let counts = run_round(
            cli,
            delete,
            round,
            &shown_destination,
            &client,
            false,
            || {
                let over = client.wait();
                drop(places);
                transferred(over)
            },
        )?;
        return Ok(ExitCode::from(status(&counts)));
    };
    watch(cli, delete, seconds, &client, ready, &hello)
}

/// What the watch knows of SOURCE from the watcher, between its rounds.
#[derive(Default)]
struct Seen {
    /// Something changed since the round before started.
    changed: bool,
    /// What changes cannot be seen: each point is a round.
    unwatched: bool,
}

impl Seen {
    /// Takes what the watcher said, saying with `say` what is for the user.
    fn take(&mut self, said: follow::Watched, from: &str, seconds: u64, say: &dyn Fn(String)) {
        match said {
            follow::Watched::Watching => {}
            follow::Watched::Changed => self.changed = true,
            follow::Watched::Unwatched { path, why } => {
                if !self.unwatched {
                    self.unwatched = true;
                    let every = match seconds {
                        0 => "a round after each".to_owned(),
                        seconds => format!("a round every {seconds} s"),
                    };
                    say(format!(
                        "{} cannot be watched for changes, as {why}: {from} has {every}",
                        crate::printable::path(&path)
                    ));
                }
            }
            follow::Watched::Said(line) => say(line),
        }
    }

    /// Whether a point is a round.
    fn due(&self) -> bool {
        self.changed || self.unwatched
    }

    /// What the watch waits for, as the dashboard says it.
    fn waiting(&self, seconds: u64) -> String {
        let next = match seconds {
            0 => "the next round at once".to_owned(),
            seconds => format!("the next round within {seconds} s"),
        };
        if self.unwatched {
            format!("{next}, as changes cannot be seen")
        } else if self.changed {
            format!("a change came: {next}")
        } else {
            "for a change in SOURCE".to_owned()
        }
    }
}

/// The dashboard a watch keeps up for all its rounds, on a terminal.
struct Board {
    out: Display,
    tally: display::Tally,
    display: std::thread::JoinHandle<std::io::Result<Vec<String>>>,
    from: String,
    to: String,
    /// What each side's SSH connection carried, the same each round.
    traffic: [Option<crate::transport::Traffic>; 2],
    /// When the round shown started, and ended.
    started: std::cell::Cell<Instant>,
    ended: std::cell::Cell<Option<Instant>>,
    /// Where the time of the last round went, for `--profile`.
    profile: std::cell::RefCell<Vec<(String, profile::Profile)>>,
}

impl Board {
    /// Puts up the dashboard, where it belongs: on a terminal, unless
    /// `--no-ui`. What the monitor says goes on it.
    fn start(
        cli: &TransferArgs,
        ready: &prepare::Ready,
        client: &monitor::client::Client,
        delete: bool,
    ) -> Option<Self> {
        if cli.no_ui || !std::io::stderr().is_terminal() {
            return None;
        }
        let traffic = [&ready.source, &ready.destination]
            .map(|location| ready.places.of(location).transport.traffic());
        let from = crate::printable::path(cli.source.as_encoded_bytes());
        let to = ready.shown_destination.clone();
        let view = dashboard::View {
            from: from.clone(),
            to: to.clone(),
            traffic: traffic.iter().flatten().cloned().collect(),
            dry_run: false,
            null: cli.null,
            deleting: delete,
        };
        let (out, shows, tally) = display::channel();
        let display = crate::threads::spawn("display", move || {
            dashboard::show(shows, &view, Instant::now())
        });
        client.show_on(out.clone());
        Some(Self {
            out,
            tally,
            display,
            from,
            to,
            traffic,
            started: std::cell::Cell::new(Instant::now()),
            ended: std::cell::Cell::new(None),
            profile: std::cell::RefCell::new(Vec::new()),
        })
    }

    fn say(&self, line: String) {
        self.out.say(line);
    }

    /// Runs a round of the watch, its number `round`, on the dashboard, as
    /// [`run_round`] runs one on its own display.
    fn run(
        &self,
        cli: &TransferArgs,
        number: u64,
        round: prepare::Round,
        ended: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        let prepare::Round {
            mut source,
            mut destination,
            streams,
        } = round;
        // Each round's connections, as the dashboard has them.
        source.traffic = self.traffic[0].clone();
        destination.traffic = self.traffic[1].clone();
        self.started.set(Instant::now());
        self.ended.set(None);
        self.out.send(display::Item::Round(number));
        let profiles = Mutex::new(Vec::new());
        let queues = Mutex::new(Vec::new());
        follow::follow(source, destination, &self.out, &profiles, &queues);
        let transferred = ended();
        drop(streams);
        self.ended.set(Some(Instant::now()));
        let mut sides = profiles.into_inner().expect("not poisoned");
        if profile::enabled() {
            sides.insert(0, ("the client".to_owned(), profile::collect()));
        }
        if let Some(file) = &cli.profile_file {
            let queues = queues.into_inner().expect("not poisoned");
            let elapsed = self.started.get().elapsed();
            std::fs::write(file, profile::json(elapsed, &sides, &queues))
                .with_context(|| format!("write the profile to {}", file.display()))?;
        }
        *self.profile.borrow_mut() = sides;
        transferred
    }

    /// Takes the dashboard down, as the watch ends, as `result` says, and
    /// says what it kept, then where the last round's time went, if asked,
    /// and its summary.
    fn end(
        self,
        client: &monitor::client::Client,
        cli: &TransferArgs,
        delete: bool,
        result: &Result<ExitCode>,
    ) {
        client.show_here();
        drop(self.out);
        let (said, unshown) = display_ended(self.display.join());
        let counts = self.tally.counts();
        say_what_was_kept(&said, unshown.as_ref());
        say_where_the_time_went(cli, &self.profile.borrow());
        let elapsed = self
            .ended
            .get()
            .unwrap_or_else(Instant::now)
            .duration_since(self.started.get());
        let summary = progress::Summary {
            counts: &counts,
            elapsed,
            dry_run: false,
            deleting: delete,
            ended: ended_as(result),
            from: &self.from,
            to: &self.to,
        };
        write_summary(&summary);
        // A watch ends as it is stopped, as asked: what could not be read
        // or copied is said then, as at a transfer's end; not after a round
        // that failed, whose failure is said.
        if !matches!(ended_as(result), progress::Ended::Failed) {
            say_what_failed(cli, &counts);
        }
    }
}

/// A watch: the watcher started where SOURCE is, then a round, then one at
/// each point after, every `seconds` from the end of the round before, at
/// which something changed, or at each, where changes cannot be seen; until
/// one fails, or the watch is stopped. On a terminal, the dashboard is up
/// all the while.
fn watch(
    cli: &TransferArgs,
    delete: bool,
    seconds: u64,
    client: &monitor::client::Client,
    ready: prepare::Ready,
    hello: &impl Fn(Role, Vec<u8>) -> crate::protocol::Hello,
) -> Result<ExitCode> {
    let board = Board::start(cli, &ready, client, delete);
    let result = watching(cli, delete, seconds, client, ready, hello, board.as_ref());
    if let Some(board) = board {
        board.end(client, cli, delete, &result);
    }
    result
}

fn watching(
    cli: &TransferArgs,
    delete: bool,
    seconds: u64,
    client: &monitor::client::Client,
    mut ready: prepare::Ready,
    hello: &impl Fn(Role, Vec<u8>) -> crate::protocol::Hello,
    board: Option<&Board>,
) -> Result<ExitCode> {
    let from = crate::printable::path(cli.source.as_encoded_bytes());
    // What is for the user goes on the dashboard, where it is up.
    let say = |line: String| match board {
        Some(board) => board.say(line),
        None => crate::status::say(line),
    };
    // The watcher watches before the first round lists anything, so that
    // what changes from then on is seen.
    let watcher = match prepare::watcher(&ready, hello) {
        Ok(side) => follow::watcher(side),
        Err(error) => return Err(failed_preparing(client, error)),
    };
    let mut said = watcher.said().clone();
    let mut seen = Seen::default();
    // The monitor over ends the watch: why, said.
    let over = |over: Result<monitor::client::Over, crossbeam_channel::RecvError>| {
        let over = client.ended(over.unwrap_or_else(|_| monitor::client::gone()));
        transferred(over)
            .err()
            .unwrap_or_else(|| anyhow::anyhow!("the watch ended"))
    };
    // Its first word: it watches, or cannot.
    loop {
        crossbeam_channel::select! {
            recv(client.ending()) -> ended => return Err(over(ended)),
            recv(said) -> word => match word {
                Ok(follow::Watched::Watching) => {
                    let when = match seconds {
                        0 => "as soon as it changes".to_owned(),
                        seconds => format!("once it changes, at most every {seconds} s"),
                    };
                    say(format!("watching {from}: a round {when}"));
                    break;
                }
                Ok(word @ follow::Watched::Unwatched { .. }) => {
                    seen.take(word, &from, seconds, &say);
                    break;
                }
                Ok(word) => seen.take(word, &from, seconds, &say),
                // The watcher gone: its end ends the watch, as the monitor
                // says.
                Err(_) => said = crossbeam_channel::never(),
            },
        }
    }
    let mut number = 0;
    loop {
        // What changed before the round starts, it copies; what changes
        // from now on counts for the next.
        while let Ok(word) = said.try_recv() {
            seen.take(word, &from, seconds, &say);
        }
        seen.changed = false;
        let round = match prepare::round(&mut ready, hello) {
            Ok(round) => round,
            Err(error) => return Err(failed_preparing(client, error)),
        };
        number += 1;
        if number == 1 {
            // Each server keeps to its own, as its hello says, from all its
            // host's.
            crate::cpus::limit(cli.cpus.0, std::process::id());
        }
        // A round over goes on to the next; the monitor over ends the watch,
        // the round's failure, or its stop, said.
        let ended = || {
            crossbeam_channel::select! {
                recv(client.rounds()) -> _ => Ok(()),
                recv(client.ending()) -> over => {
                    transferred(client.ended(over.unwrap_or_else(|_| monitor::client::gone())))
                }
            }
        };
        match board {
            Some(board) => board.run(cli, number, round, ended)?,
            None => {
                run_round(
                    cli,
                    delete,
                    round,
                    &ready.shown_destination,
                    client,
                    true,
                    ended,
                )?;
            }
        }
        // The next round, at the first point due, each `seconds` after this
        // one ended; with 0, at once once it is.
        let every = Duration::from_secs(seconds);
        let mut point = Instant::now() + every;
        let mut shown = String::new();
        loop {
            while let Ok(word) = said.try_recv() {
                seen.take(word, &from, seconds, &say);
            }
            if seen.due() && Instant::now() >= point {
                break;
            }
            if let Some(board) = board
                && seen.waiting(seconds) != shown
            {
                shown = seen.waiting(seconds);
                board.out.send(display::Item::Waiting(shown.clone()));
            }
            let timer = if seconds == 0 && !seen.due() {
                crossbeam_channel::never()
            } else {
                crossbeam_channel::at(point)
            };
            crossbeam_channel::select! {
                recv(client.ending()) -> ended => {
                    drop(watcher);
                    drop(ready);
                    return Err(over(ended));
                }
                recv(said) -> word => match word {
                    Ok(word) => seen.take(word, &from, seconds, &say),
                    Err(_) => said = crossbeam_channel::never(),
                },
                recv(timer) -> _ => {
                    if !seen.due() {
                        point += every;
                    }
                }
            }
        }
    }
}

/// Preparing failed, as `error` says: the monitor ends the transfer, and
/// says why it failed, a server's internal error before all, as a
/// transfer's end does, or that it was stopped, as asked; or that a
/// stream's channel ended, which what was being prepared then failed for.
fn failed_preparing(client: &monitor::client::Client, error: anyhow::Error) -> anyhow::Error {
    client.fail(format!("{error:#}"));
    let over = client.wait();
    stopped(&over.reason)
        .or_else(|| internal(&over))
        .or_else(|| {
            let cause = match &over.reason {
                monitor::Reason::Failed(cause @ monitor::Cause::Unjoined { .. }) => cause,
                _ => return None,
            };
            let timing = monitor::Timing::wanted();
            let why = monitor::client::describe(cause, &over.names, timing);
            Some(anyhow::anyhow!("{why}"))
        })
        .unwrap_or(error)
}

/// Runs a round of a transfer, prepared: shows it as it goes, follows both
/// servers until `ended` says the round is over, as the monitor says, and
/// says what it came to, as a transfer's end does: the summary, then what
/// could not be read or copied, or why it failed. In a watch, `quiet`, a
/// round that changed nothing and had nothing to say says nothing.
/// Returns what it counted, or why it failed.
fn run_round(
    cli: &TransferArgs,
    delete: bool,
    round: prepare::Round,
    shown_destination: &str,
    client: &monitor::client::Client,
    quiet: bool,
    ended: impl FnOnce() -> Result<()>,
) -> Result<Counts> {
    let prepare::Round {
        source,
        destination,
        streams,
    } = round;
    let started = Instant::now();
    let show = progress::wanted(cli.progress);
    // A dry run's line says how far its comparison has got, which may list
    // nothing for a long time; its listing goes to standard output, the line
    // cleared before each part of it.
    let shown = match (show, cli.dry_run) {
        (false, _) => progress::Line::None,
        (true, false) => progress::Line::Transfer,
        (true, true) => progress::Line::DryRun,
    };
    // On a terminal, a run has the dashboard instead; a dry run's listing then
    // goes to standard output only where that is not the terminal.
    let dashboard = !cli.no_ui && std::io::stderr().is_terminal();
    let view = dashboard::View {
        from: crate::printable::path(cli.source.as_encoded_bytes()),
        to: shown_destination.to_owned(),
        traffic: [&source, &destination]
            .iter()
            .filter_map(|side| side.traffic.clone())
            .collect(),
        dry_run: cli.dry_run,
        null: cli.null,
        deleting: delete,
    };
    // A display that cannot keep up with a dry run's listing, as into a slow
    // pipe, holds the transfer back rather than filling memory.
    let (out, shows, tally) = display::channel();
    let profiles = Mutex::new(Vec::new());
    let queues = Mutex::new(Vec::new());
    let (transferred, shown) = std::thread::scope(|scope| {
        let display = crate::threads::spawn_scoped(scope, "display", || {
            if dashboard {
                dashboard::show(shows, &view, started)
            } else {
                progress::show(shows, shown, started, cli.null)
            }
        });
        // What the monitor says goes on the display while it shows.
        client.show_on(out.clone());
        follow::follow(source, destination, &out, &profiles, &queues);
        // The round is over once the monitor says it is: each server
        // ended, and every process it waits for.
        let transferred = ended();
        drop(streams);
        // The display ends once nothing can send it a report: the monitor
        // lets go of it too.
        client.show_here();
        drop(out);
        (transferred, display.join())
    });
    // What the transfer came to is said last: the summary, then what could
    // not be read or copied, or why it failed, as rsync's last lines do.
    let (said, unshown) = display_ended(shown);
    let counts = tally.counts();
    let mut sides = profiles.into_inner().expect("not poisoned");
    if profile::enabled() {
        sides.insert(0, ("the client".to_owned(), profile::collect()));
    }
    say_what_was_kept(&said, unshown.as_ref());
    say_where_the_time_went(cli, &sides);
    let unchanged = counts.files == 0
        && counts.deleted == 0
        && counts.failed == 0
        && counts.problems == 0
        && counts.vanished == 0;
    let say = !(quiet && unchanged && said.is_empty() && unshown.is_none() && transferred.is_ok());
    if show && say {
        let summary = progress::Summary {
            counts: &counts,
            elapsed: started.elapsed(),
            dry_run: cli.dry_run,
            deleting: delete,
            ended: ended_as(&transferred),
            from: &view.from,
            to: &view.to,
        };
        write_summary(&summary);
    }
    if let Some(file) = &cli.profile_file {
        let queues = queues.into_inner().expect("not poisoned");
        std::fs::write(file, profile::json(started.elapsed(), &sides, &queues))
            .with_context(|| format!("write the profile to {}", file.display()))?;
    }
    transferred?;
    say_what_failed(cli, &counts);
    Ok(counts)
}

/// What a display that ended came to: what it kept to say once the
/// terminal is back, and why it could not show, if it could not; its thread
/// may have panicked, which the panic said.
fn display_ended(
    joined: std::thread::Result<std::io::Result<Vec<String>>>,
) -> (Vec<String>, Option<std::io::Error>) {
    match joined {
        Ok(Ok(said)) => (said, None),
        Ok(Err(error)) => (Vec::new(), Some(error)),
        Err(_) => (
            Vec::new(),
            Some(std::io::Error::other("internal error in the display")),
        ),
    }
}

/// Says what the dashboard kept, now that the terminal is back, and why
/// the progress could not be shown, if it could not.
fn say_what_was_kept(said: &[String], unshown: Option<&std::io::Error>) {
    for line in said {
        crate::status::say(line);
    }
    if let Some(error) = unshown {
        crate::status::say(format_args!(
            "warning: could not show the progress: {error}"
        ));
    }
}

/// Where the time went, before the summary, when asked.
fn say_where_the_time_went(cli: &TransferArgs, sides: &[(String, profile::Profile)]) {
    if cli.profile && !sides.is_empty() {
        crate::status::write(format_args!(
            "ferry: where the time went\n{}",
            profile::render(sides)
        ));
    }
}

/// How a transfer, or a watch, ended, as its summary says.
fn ended_as<T>(result: &Result<T>) -> progress::Ended {
    match result {
        Ok(_) => progress::Ended::Done,
        Err(error) if error.is::<interrupt::Stopped>() => progress::Ended::Stopped,
        Err(_) => progress::Ended::Failed,
    }
}

/// Writes the summary: colored, and no wider than the terminal, where it
/// is one and says how wide it is.
fn write_summary(summary: &progress::Summary) {
    let terminal = std::io::stderr().is_terminal();
    let width = terminal
        .then(|| ratatui::crossterm::terminal::size().ok())
        .flatten()
        .map(|(columns, _)| usize::from(columns))
        .filter(|&columns| columns > 0);
    crate::status::write(progress::summary(
        summary,
        terminal && *dashboard::COLORED,
        width,
    ));
}

/// Says what could not be read or copied, as a transfer's last lines, and
/// a watch's.
fn say_what_failed(cli: &TransferArgs, counts: &Counts) {
    let source = crate::printable::path(cli.source.as_encoded_bytes());
    if counts.problems > 0 {
        crate::status::say(format_args!(
            "{} path{} in {source} could not be read",
            counts.problems,
            if counts.problems == 1 { "" } else { "s" },
        ));
    }
    // Gone as they were listed: not to copy, nor a failure.
    if counts.vanished > 0 {
        crate::status::say(format_args!(
            "warning: {} path{} in {source} vanished before {} could be read",
            counts.vanished,
            if counts.vanished == 1 { "" } else { "s" },
            if counts.vanished == 1 { "it" } else { "they" },
        ));
    }
    if counts.failed > 0 {
        crate::status::say(format_args!(
            "{} entr{} could not be copied",
            counts.failed,
            if counts.failed == 1 { "y" } else { "ies" },
        ));
    }
}

/// What the transfer came to, as the client's monitor says it ended: well,
/// each server ending so; or the first that failed, a server's internal
/// error before all; or stopped, as asked.
fn transferred(over: monitor::client::Over) -> Result<()> {
    use monitor::{Cause, Reason};
    if let Some(stopped) = stopped(&over.reason) {
        return Err(stopped);
    }
    if let Some(internal) = internal(&over) {
        return Err(internal);
    }
    let monitor::client::Over {
        reason,
        names,
        statuses,
    } = over;
    let name = |id: &monitor::ScopeId| names.get(id).cloned().unwrap_or_default();
    match reason {
        Reason::Done => {
            for (id, status) in &statuses {
                if !status.success() {
                    anyhow::bail!("{}: the server exited with {status}", name(id));
                }
            }
            Ok(())
        }
        Reason::Failed(Cause::Gone { worker }) => match statuses.get(&worker) {
            Some(status) => anyhow::bail!("{}: the server exited with {status}", name(&worker)),
            None => anyhow::bail!("{} ended before it was done", name(&worker)),
        },
        Reason::Failed(cause) => Err(anyhow::anyhow!(
            "{}",
            monitor::client::describe(&cause, &names, monitor::Timing::wanted())
        )),
        other => anyhow::bail!("the transfer ended so: {other:?}"),
    }
}

/// A server's internal error, which it said itself, as its exit status
/// says: why the rest failed, whatever came first.
fn internal(over: &monitor::client::Over) -> Option<anyhow::Error> {
    let internal = i32::from(stop::INTERNAL);
    let (id, _) = over
        .statuses
        .iter()
        .find(|(_, status)| status.code() == Some(internal))?;
    let name = over.names.get(id).cloned().unwrap_or_default();
    Some(anyhow::Error::from(stop::Internal).context(name))
}

/// Stopped, as asked, by a Ctrl-C, SIGTERM or SIGHUP: the process exits as
/// the signal would have it.
fn stopped(reason: &monitor::Reason) -> Option<anyhow::Error> {
    (*reason == monitor::Reason::Stopped).then(|| interrupt::Stopped.into())
}

/// What a transfer that ran to its end exits with, by what it counted, as
/// rsync's partial transfers do: [`SOME_FAILED`] if some entry could not be
/// copied or deleted, or some path in SOURCE could not be read,
/// [`SOME_VANISHED`] if only some paths in SOURCE vanished as they were
/// read, and 0 otherwise.
fn status(counts: &Counts) -> u8 {
    if counts.failed > 0 || counts.problems > 0 {
        SOME_FAILED
    } else if counts.vanished > 0 {
        SOME_VANISHED
    } else {
        0
    }
}

/// How the process exits, as what it ran came to, every exit status Ferry
/// gives decided here or in `status`: stopped by a signal, as the client's
/// monitor was asked to, as that signal would have it, having said why
/// already; or stopped, as asked, though by no signal seen, 130; a server's
/// internal error, which it said, the client's, 101; SOURCE that could not
/// be read, nothing done, rsync's partial transfer, 23; any other failure,
/// with 1. Saying why does not fail, as standard error may be gone, as a
/// server's lifeline is once its monitor is.
pub fn exit(result: Result<ExitCode>) -> ExitCode {
    if let Some(signal) = interrupt::settle() {
        return ExitCode::from(128 + signal as u8);
    }
    let error = match result {
        Ok(code) => return code,
        Err(error) => error,
    };
    if error.is::<interrupt::Stopped>() {
        crate::status::say(error);
        return ExitCode::from(130);
    }
    crate::status::say(format_args!("{error:#}"));
    if error.downcast_ref::<stop::Internal>().is_some() {
        ExitCode::from(stop::INTERNAL)
    } else if error.downcast_ref::<source::Unreadable>().is_some() {
        ExitCode::from(SOME_FAILED)
    } else {
        ExitCode::FAILURE
    }
}

/// Some entry could not be copied, or deleted, or some path in SOURCE could
/// not be read: rsync's partial transfer, which it exits with for a file it
/// could not open too.
pub const SOME_FAILED: u8 = 23;
/// Every entry was copied, but some paths in SOURCE vanished as they were
/// read: rsync's vanished source files.
pub const SOME_VANISHED: u8 = 24;

/// How many cores to run on: a number, or all of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Cpus(Option<usize>);

fn parse_cpus(text: &str) -> Result<Cpus, String> {
    if text == "all" {
        return Ok(Cpus(None));
    }
    match text.parse::<usize>() {
        Ok(cpus) if cpus > 0 => Ok(Cpus(Some(cpus))),
        _ => Err(format!("`{text}` is not a number of cores, nor `all`")),
    }
}

/// A modify window: 0 or more seconds, or -1, which compares nanoseconds;
/// no other negative number means anything.
fn parse_modify_window(text: &str) -> Result<i64, String> {
    let seconds: i64 = text
        .parse()
        .map_err(|_| format!("`{text}` is not a number of seconds"))?;
    if seconds < -1 {
        return Err(format!(
            "{seconds} is not a window: use -1 to compare nanoseconds"
        ));
    }
    Ok(seconds)
}

/// Warns of each option given for a host where both sides are on this
/// machine: it does nothing there, which a script may not expect.
/// Refuses an option that is taken but not built, as a wrong command line is,
/// rather than taking it and doing otherwise: says why, with the usage of
/// `copy`, or of `sync`, and exits with 2.
/// The rules the options give, in the order given across them, as rsync
/// takes them. A rule no path can match, or one not built, is refused; a
/// file of them that cannot be read fails the transfer before it starts.
fn rules(cli: &TransferArgs, matches: Option<&ArgMatches>, delete: bool) -> Result<Vec<Rule>> {
    let mut given = Vec::new();
    for (id, include, from_file, values) in [
        ("exclude", false, false, &cli.exclude),
        ("include", true, false, &cli.include),
        ("exclude_from", false, true, &cli.exclude_from),
        ("include_from", true, true, &cli.include_from),
    ] {
        let indices = matches
            .and_then(|matches| matches.indices_of(id))
            .into_iter()
            .flatten();
        given.extend(
            indices
                .zip(values)
                .map(|(index, value)| (index, include, from_file, value)),
        );
    }
    given.sort_by_key(|&(index, ..)| index);
    let mut rules = Vec::new();
    for (_, include, from_file, value) in given {
        let refused = |error: anyhow::Error| -> ! { refuse(delete, &format!("{error:#}")) };
        if !from_file {
            rules.push(
                Rule::given(value.as_encoded_bytes(), include).unwrap_or_else(|e| refused(e)),
            );
            continue;
        }
        let path = std::path::Path::new(value);
        let contents = match value.as_encoded_bytes() {
            b"-" => {
                let mut contents = Vec::new();
                std::io::Read::read_to_end(&mut std::io::stdin(), &mut contents).map(|_| contents)
            }
            _ => std::fs::read(path),
        }
        .with_context(|| format!("read the rules in {}", path.display()))?;
        let more = filter::from_file(&contents, include)
            .map_err(|error| error.context(format!("the rules in {}", path.display())))
            .unwrap_or_else(|e| refused(e));
        rules.extend(more);
    }
    Ok(rules)
}

fn refuse(delete: bool, why: &str) -> ! {
    let mut command = Cli::command();
    command.build();
    let name = if delete { "sync" } else { "copy" };
    command
        .find_subcommand_mut(name)
        .expect("a transfer's subcommand")
        .error(ErrorKind::ArgumentConflict, why)
        .exit()
}

fn warn_of_remote_options(cli: &TransferArgs) {
    let given = [
        ("--remote-sudo", cli.remote_sudo),
        ("--remote-join", cli.remote_join),
        ("--remote-ferry", cli.remote_ferry.is_some()),
    ];
    for (option, _) in given.iter().filter(|(_, given)| *given) {
        crate::status::say(format_args!(
            "warning: {option} does nothing when both sides are on this machine"
        ));
    }
}

/// A size in bytes, such as 500M or 20G: a whole number, and a binary unit
/// of K, M, G, or T, with or without a trailing iB or B.
fn parse_size(text: &str) -> Result<u64, String> {
    let wrong = || format!("`{text}` is not a size, such as 500M or 20G");
    let digits = text
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(text.len());
    let (number, unit) = text.split_at(digits);
    let number: u64 = number.parse().map_err(|_| wrong())?;
    let unit = unit.to_ascii_uppercase();
    let unit = unit
        .strip_suffix("IB")
        .or_else(|| unit.strip_suffix('B'))
        .unwrap_or(&unit);
    let shift = match unit {
        "" => 0,
        "K" => 10,
        "M" => 20,
        "G" => 30,
        "T" => 40,
        _ => return Err(wrong()),
    };
    let bytes = number
        .checked_mul(1 << shift)
        .ok_or_else(|| format!("`{text}` is too large"))?;
    if bytes == 0 {
        return Err("a size must be more than 0".to_owned());
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_are_in_binary_units() {
        assert_eq!(parse_size("512"), Ok(512));
        assert_eq!(parse_size("500M"), Ok(500 << 20));
        assert_eq!(parse_size("20G"), Ok(20 << 30));
        assert_eq!(parse_size("20GiB"), Ok(20 << 30));
        assert_eq!(parse_size("2tb"), Ok(2 << 40));
        assert_eq!(parse_size("4k"), Ok(4 << 10));
        for wrong in ["", "G", "1.5G", "20X", "0", "0G", "-1G", "99999999999T"] {
            assert!(parse_size(wrong).is_err(), "{wrong}");
        }
    }

    #[test]
    fn scale_needs_a_size_and_a_kind() {
        let scale = |arguments: &[&str]| {
            let mut all = vec!["ferry", "test", "a", "b"];
            all.extend_from_slice(arguments);
            match Cli::try_parse_from(all)?.command {
                Commands::Test { scale, kind, .. } => Ok::<_, clap::Error>((scale, kind)),
                other => panic!("{other:?}"),
            }
        };
        assert_eq!(scale(&[]).unwrap(), (None, None));
        assert_eq!(
            scale(&["--scale", "1G", "--kind", "mixed"]).unwrap(),
            (Some(1 << 30), Some(generate::Kind::Mixed))
        );
        assert!(scale(&["--scale", "1G"]).is_err());
        assert!(scale(&["--kind", "small"]).is_err());
        assert!(scale(&["--scale", "--kind", "small"]).is_err());
    }

    fn parse(arguments: &[&str]) -> Result<TransferArgs, clap::Error> {
        let mut all = vec!["ferry", "copy"];
        all.extend_from_slice(arguments);
        all.extend(["a", "b"]);
        match Cli::try_parse_from(all)?.command {
            Commands::Copy(arguments) => Ok(arguments),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn the_profile_goes_to_a_file_if_asked_and_is_off_only_unasked_for() {
        assert_eq!(parse(&[]).unwrap().profile_file, None);
        assert_eq!(
            parse(&["--profile-file", "p.json"]).unwrap().profile_file,
            Some(PathBuf::from("p.json"))
        );
        assert!(parse(&["--no-profile"]).unwrap().no_profile);
        assert!(parse(&["--no-profile", "--profile-file", "p.json"]).is_err());
        // Where the time went is said only when asked, and never unprofiled.
        assert!(!parse(&[]).unwrap().profile);
        assert!(parse(&["--profile"]).unwrap().profile);
        assert!(parse(&["--no-profile", "--profile"]).is_err());
    }

    /// A modify window is 0 or more seconds, or -1; nothing below.
    #[test]
    fn a_modify_window_is_a_window_or_minus_one() {
        assert_eq!(parse(&["--modify-window", "2"]).unwrap().modify_window, 2);
        assert_eq!(parse(&["--modify-window", "-1"]).unwrap().modify_window, -1);
        let error = parse(&["--modify-window", "-5"]).unwrap_err().to_string();
        assert!(error.contains("use -1 to compare nanoseconds"), "{error}");
    }

    /// `update --check` exits with 3 for a newer release, never with 2,
    /// which is a command line that is wrong; and its help says so.
    #[test]
    fn a_wrong_command_line_and_a_newer_release_exit_apart() {
        let wrong = Cli::try_parse_from(["ferry", "copy", "--bogus", "a", "b"]).unwrap_err();
        assert_eq!(wrong.exit_code(), 2);
        assert_eq!(crate::update::NEWER, 3);
        let help = Cli::try_parse_from(["ferry", "update", "--help"])
            .unwrap_err()
            .to_string();
        let says = format!("exit {} if one is", crate::update::NEWER);
        assert!(help.contains(&says), "{help}");
    }

    /// A transfer that ran to its end exits as rsync's partial transfers do:
    /// 23 for an entry that could not be copied, or a path in SOURCE that
    /// could not be read, whatever else; 24 for paths that vanished, alone.
    #[test]
    fn a_partial_transfer_exits_as_rsyncs_do() {
        let counted = |problems, vanished, failed| Counts {
            problems,
            vanished,
            failed,
            ..Counts::default()
        };
        assert_eq!(status(&counted(0, 0, 0)), 0);
        assert_eq!(status(&counted(0, 0, 1)), SOME_FAILED);
        assert_eq!(status(&counted(1, 1, 1)), SOME_FAILED);
        assert_eq!(status(&counted(1, 0, 0)), SOME_FAILED);
        assert_eq!(status(&counted(1, 1, 0)), SOME_FAILED);
        assert_eq!(status(&counted(0, 1, 0)), SOME_VANISHED);
    }
}
