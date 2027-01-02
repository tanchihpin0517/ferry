//! Running commands on a host with the system's `ssh`.
//!
//! Using `ssh` itself, rather than an SSH library, keeps `~/.ssh/config`,
//! `ProxyJump`, agents, Kerberos, hardware keys, OTP, and `known_hosts`
//! working as they do for the user. A password or OTP prompt goes to the
//! terminal, because `ssh` reads it from there rather than from its input.

use std::fs::{self, DirBuilder};
use std::io::{self, Read as _};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use rustix::event::PollFlags;

use super::child::Child;
use super::scope::{Scope, Waited};
use crate::home;
use crate::monitor::Timing;
use crate::profile::State;
use crate::remote::shell;

/// The longest Unix socket path macOS accepts, which is shorter than Linux's.
const MAX_SOCKET_PATH: usize = 103;
/// What a control socket path adds to its directory: `/`, the 40 hex digits
/// of `%C`, and the 17 characters OpenSSH appends while it binds a new
/// master.
const CONTROL_SOCKET_SUFFIX: usize = 1 + 40 + 17;

/// The SSH connection to a host, through a ControlMaster: yours, or one of
/// Ferry's own.
pub struct Ssh {
    host: String,
    options: Vec<String>,
    /// More options, for each `ssh` that goes through the master; see
    /// [`THROUGH_MASTER`].
    through_master: Vec<String>,
}

/// What your own SSH configuration sets for a host, as `ssh -G` reads it.
#[derive(Debug, Clone, Default)]
pub struct Configured {
    /// A ControlMaster: then Ferry shares it, rather than starting its own.
    pub yours: bool,
    /// A `ConnectTimeout` of your own, which Ferry keeps.
    pub connect_timeout: bool,
    /// A `ProxyJump`, or a `CanonicalizeHostname`: a `ProxyCommand` takes
    /// the place of the first, and stops the second, either of which may
    /// change what `%C` and the like in `ControlPath` stand for.
    pub renamed_by_proxy: bool,
    /// The ciphers to give a master of Ferry's own, in order, where yours
    /// are as they come with `ssh`; see [`fast_cipher_first`].
    pub ciphers: Option<String>,
}

/// Options for every `ssh` Ferry runs, whatever the configuration says:
/// Ferry's sessions run their own command, and need no forwarding, which a
/// `RemoteCommand` would refuse, and a forward would bind again for each of
/// Ferry's masters, and hold for as long as they last. And Ferry compresses
/// what it sends itself, on many cores: `ssh` would again, on one.
const SESSION_OPTIONS: [&str; 5] = [
    "RemoteCommand=none",
    "ClearAllForwardings=yes",
    "PermitLocalCommand=no",
    "ForwardX11=no",
    "Compression=no",
];

/// Options for every `ssh` that goes through the master, so that it never
/// logs in by itself, which would be a second connection to the host, maybe
/// to another machine, and may ask for a password: `ssh` connects itself
/// where the master is gone, or refuses it a session, as `sshd` does past
/// its `MaxSessions`, and where the configuration says `ControlMaster yes`.
/// It is no master, has no way to prove who it is, and asks nothing. With
/// [`NO_CONNECTION`], it does not even connect.
const THROUGH_MASTER: [&str; 3] = [
    "ControlMaster=no",
    "PreferredAuthentications=none",
    "BatchMode=yes",
];

/// The cipher that goes first on a master of Ferry's own: all a transfer
/// sends goes through one core at each end, where it is about twice as fast
/// as OpenSSH's first, chacha20-poly1305, given a processor with AES
/// instructions.
const FAST_CIPHER: &str = "aes128-gcm@openssh.com";

/// The option that has an `ssh` connect to nothing: what it would connect
/// through ends at once.
const NO_CONNECTION: &str = "ProxyCommand=false";

impl Ssh {
    /// The SSH connection to `host`: it shares your own ControlMaster, if
    /// you have one, and has one of Ferry's own otherwise. A login gives up
    /// after 10 s, unless your configuration says otherwise. What it asks
    /// `ssh` meanwhile ends as `scope` does.
    pub fn new(host: &str, configured: Configured, scope: &Scope) -> Result<Self> {
        let mut options: Vec<String> = SESSION_OPTIONS
            .iter()
            .flat_map(|option| ["-o".to_owned(), (*option).to_owned()])
            .collect();
        if !configured.connect_timeout {
            options.extend(["-o".to_owned(), "ConnectTimeout=10".to_owned()]);
        }
        if !configured.yours {
            options.extend(control_options()?);
            if let Some(ciphers) = configured.ciphers {
                options.extend(["-o".to_owned(), format!("Ciphers={ciphers}")]);
            }
        }
        let mut through: Vec<String> = THROUGH_MASTER.map(str::to_owned).into();
        if !configured.renamed_by_proxy {
            through.push(NO_CONNECTION.to_owned());
        } else if let Some(path) = control_path(host, &options, scope)? {
            // The master's socket, as the `ssh` that starts it names it.
            through.push(format!("ControlPath=\"{path}\""));
            through.push(NO_CONNECTION.to_owned());
        }
        Ok(Self {
            host: host.to_owned(),
            options,
            through_master: through
                .into_iter()
                .flat_map(|option| ["-o".to_owned(), option])
                .collect(),
        })
    }

    pub fn host(&self) -> &str {
        &self.host
    }

    /// The path of the master's socket, as `ssh` names it, which two names
    /// of a host may share; none where it cannot be read. It is asked of
    /// `ssh`, which ends as `scope` does.
    pub fn control_path(&self, scope: &Scope) -> Result<Option<String>> {
        control_path(&self.host, &self.options, scope)
    }

    /// A command that runs `script` with `sh` on the host. `FERRY_SSH`, if
    /// set, names the program to run instead of `ssh`, with options of its
    /// own, as rsync's `RSYNC_RSH` does; it is given `ssh`'s arguments after
    /// them. It goes through the master, logged in already, or fails, and so
    /// reads nothing from the terminal: it is in a process group of its own, so
    /// that a Ctrl-C reaches the client alone, which stops what it carries
    /// in order.
    pub fn script(&self, script: &str) -> Command {
        use std::os::unix::process::CommandExt;
        let mut command = self.through_master(&["-T"]);
        command.arg(shell::sh_command(script)).process_group(0);
        command
    }

    /// A command whose input and output are a channel to the Unix socket at
    /// `socket` on the host, which SSH forwards to without a shell: in a
    /// process group of its own, as [`Ssh::script`]'s.
    pub fn forward(&self, socket: &str) -> Command {
        use std::os::unix::process::CommandExt;
        let mut command = self.through_master(&["-W", socket]);
        command.process_group(0);
        command
    }

    /// A command that logs in and holds the connection open, running nothing:
    /// with a ControlMaster, it starts the master.
    pub fn hold(&self) -> Command {
        self.ssh(&["-N"])
    }

    /// A command that succeeds once the ControlMaster is up.
    pub fn check(&self) -> Command {
        self.through_master(&["-O", "check"])
    }

    /// The same as `hold`, but never asking: it fails where a login would
    /// need someone to type it.
    pub fn hold_quietly(&self) -> Command {
        self.ssh(&["-o", "BatchMode=yes", "-N"])
    }

    fn ssh(&self, arguments: &[&str]) -> Command {
        self.ssh_with(&[], arguments)
    }

    /// An `ssh` that reaches the host through the master, or not at all.
    fn through_master(&self, arguments: &[&str]) -> Command {
        self.ssh_with(&self.through_master, arguments)
    }

    /// An `ssh` with `first` before the options every one has: `ssh` keeps
    /// the first it is given of each.
    fn ssh_with(&self, first: &[String], arguments: &[&str]) -> Command {
        let mut command = program();
        crate::interrupt::unblock_in_child(&mut command)
            .args(first)
            .args(&self.options)
            .args(arguments)
            .arg("--")
            .arg(&self.host);
        command
    }
}

/// `ssh`, or the command `FERRY_SSH` names instead, as rsync's `RSYNC_RSH`:
/// a program and its options, split as a shell would at spaces, but for
/// those in quotes. It is given `ssh`'s arguments after them.
fn program() -> Command {
    let words = std::env::var("FERRY_SSH")
        .ok()
        .and_then(|value| words(&value))
        .filter(|words| !words.is_empty())
        .unwrap_or_else(|| vec!["ssh".to_owned()]);
    let mut command = Command::new(&words[0]);
    command.args(&words[1..]);
    crate::limits::restore_in_child(&mut command);
    command
}

/// The program run instead of `ssh`, as an error says it could not be run.
pub fn program_name() -> String {
    match std::env::var("FERRY_SSH") {
        Ok(value) if !value.trim().is_empty() => format!("{value} (FERRY_SSH)"),
        _ => "ssh".to_owned(),
    }
}

/// `value` split into words at spaces and tabs, as a shell splits a command,
/// a word in single or double quotes kept whole, without them; `None` if a
/// quote is not closed. Nothing else is special: no escapes, no variables.
fn words(value: &str) -> Option<Vec<String>> {
    let mut words = Vec::new();
    let mut word: Option<String> = None;
    let mut quote: Option<char> = None;
    for character in value.chars() {
        match (quote, character) {
            (Some(open), _) if character == open => quote = None,
            (Some(_), _) => word.get_or_insert_default().push(character),
            (None, '\'' | '"') => {
                quote = Some(character);
                word.get_or_insert_default();
            }
            (None, ' ' | '\t') => words.extend(word.take()),
            (None, _) => word.get_or_insert_default().push(character),
        }
    }
    if quote.is_some() {
        return None;
    }
    words.extend(word);
    Some(words)
}

/// What your own SSH configuration sets for `host`, as `ssh -G` reads it;
/// nothing, where it cannot be read. It may take long, as a `Match exec` of
/// yours runs a command: once `scope` ends, it is ended, and this fails.
pub fn configured(host: &str, scope: &Scope) -> Result<Configured> {
    let Some(read) = Read::with(&[], host, scope, None)? else {
        return Ok(Configured::default());
    };
    let set = |name: &str| {
        read.option(name)
            .is_some_and(|value| !["false", "no", "none"].contains(&value))
    };
    let yours = set("controlmaster") && set("controlpath");
    let first = (!yours && aes_is_fast())
        .then(|| fast_cipher_first(read.option("ciphers")?))
        .flatten();
    let ciphers = match first {
        None => None,
        Some(first) => {
            // With no configuration at all, yours or the system's. It runs
            // nothing of yours, and is quick, or is done without.
            let silence = Timing::wanted().silence;
            let without = Read::with(&["-F", "none"], host, scope, Some(silence))?;
            without
                .is_some_and(|without| without.option("ciphers") == read.option("ciphers"))
                .then_some(first)
        }
    };
    Ok(Configured {
        yours,
        ciphers,
        connect_timeout: set("connecttimeout"),
        renamed_by_proxy: set("proxyjump") || set("canonicalizehostname"),
    })
}

/// The options that apply to a host, as `ssh -G` reads them, a line each.
struct Read(String);

impl Read {
    /// The options an `ssh` given `arguments` has for `host`; none where
    /// they cannot be read, or not `within` that long, if given. Once `scope`
    /// ends, it is ended, and this fails.
    fn with(
        arguments: &[&str],
        host: &str,
        scope: &Scope,
        within: Option<Duration>,
    ) -> Result<Option<Self>> {
        let due = within.map(|within| Instant::now() + within);
        let mut command = program();
        crate::interrupt::unblock_in_child(&mut command)
            .args(arguments)
            .args(["-G", "--", host])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let Ok(mut child) = Child::spawn(&mut command, None) else {
            return Ok(None);
        };
        let mut output = child.stdout.take().expect("piped");
        let mut said = Vec::new();
        let read = loop {
            match scope.wait(&output, PollFlags::IN, due, State::Work) {
                Ok(Waited::Ready) => {}
                Ok(Waited::TimedOut) => break Err(io::ErrorKind::TimedOut.into()),
                Err(error) => break Err(error),
            }
            let mut part = [0; 8192];
            match output.read(&mut part) {
                Ok(0) => break Ok(()),
                Ok(read) => said.extend_from_slice(&part[..read]),
                Err(error) => break Err(error),
            }
        };
        if read.is_err() {
            child.kill();
        }
        let status = child.wait();
        scope.check()?;
        if read.is_err() || !status.success() {
            return Ok(None);
        }
        Ok(Some(Self(String::from_utf8_lossy(&said).into_owned())))
    }

    /// The value of the option `name`, in lower case, if it has one.
    fn option(&self, name: &str) -> Option<&str> {
        self.0.lines().find_map(|line| {
            let (key, value) = line.split_once(' ')?;
            (key == name).then(|| value.trim())
        })
    }
}

/// The path of the control socket of an `ssh` to `host` given `options`, as
/// `ssh -G` says it, every `%` in it filled in; none from an `ssh` whose
/// `-G` leaves one as it is.
fn control_path(host: &str, options: &[String], scope: &Scope) -> Result<Option<String>> {
    let options: Vec<&str> = options.iter().map(String::as_str).collect();
    let read = Read::with(&options, host, scope, None)?;
    Ok(read.and_then(|read| {
        read.option("controlpath")
            .filter(|path| *path != "none" && !path.contains(['%', '"']))
            .map(str::to_owned)
    }))
}

/// `ciphers`, as `ssh -G` lists them, with [`FAST_CIPHER`] first, the rest
/// after it in their order, so that a host that has not got it, or will not
/// have it, still agrees on one of them; none where this `ssh` has not got
/// it, or where it is first already.
fn fast_cipher_first(ciphers: &str) -> Option<String> {
    let all: Vec<&str> = ciphers.split(',').collect();
    if all.first() == Some(&FAST_CIPHER) || !all.contains(&FAST_CIPHER) {
        return None;
    }
    let rest = all.into_iter().filter(|cipher| *cipher != FAST_CIPHER);
    Some(
        std::iter::once(FAST_CIPHER)
            .chain(rest)
            .collect::<Vec<_>>()
            .join(","),
    )
}

/// Whether this machine's processor has the instructions AES-GCM is fast
/// with, without which it is slower than chacha20-poly1305.
fn aes_is_fast() -> bool {
    #[cfg(target_arch = "x86_64")]
    return std::arch::is_x86_feature_detected!("aes")
        && std::arch::is_x86_feature_detected!("pclmulqdq");
    #[cfg(target_arch = "aarch64")]
    return std::arch::is_aarch64_feature_detected!("aes")
        && std::arch::is_aarch64_feature_detected!("pmull");
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    return false;
}

/// Options for a ControlMaster of Ferry's own: the first `ssh` becomes the
/// master and logs in, and later ones reuse it, so a password or OTP is typed
/// once. The master outlives the
/// command by ten minutes. It ends once the host has not answered for about a
/// minute, and every session on it with it, so that nothing done before the
/// transfer watches the connection, such as an upload, waits on a connection
/// that is gone until TCP gives up, for hours.
fn control_options() -> Result<Vec<String>> {
    let runtime = home::runtime_dir()?;
    let sockets = runtime.join("ssh");
    private_directory(&sockets)?;
    let sockets = sockets
        .to_str()
        .context("the socket directory is not UTF-8")?;
    if sockets.len() + CONTROL_SOCKET_SUFFIX > MAX_SOCKET_PATH {
        bail!(
            "SSH control sockets in {sockets} would exceed the {MAX_SOCKET_PATH}-byte limit on socket paths"
        );
    }
    Ok([
        "ControlMaster=auto",
        &format!("ControlPath={sockets}/%C"),
        "ControlPersist=600",
        "ServerAliveInterval=15",
        "ServerAliveCountMax=4",
    ]
    .into_iter()
    .flat_map(|option| ["-o".to_owned(), option.to_owned()])
    .collect())
}

/// Creates `path` if needed, and refuses it unless this user owns it and no
/// one else may open it: a control socket grants a logged-in connection.
pub(crate) fn private_directory(path: &Path) -> Result<()> {
    match DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error).with_context(|| format!("create {}", path.display())),
    }
    let metadata =
        fs::symlink_metadata(path).with_context(|| format!("inspect {}", path.display()))?;
    if !metadata.is_dir()
        || metadata.uid() != rustix::process::getuid().as_raw()
        || metadata.permissions().mode() & 0o077 != 0
    {
        bail!(
            "{} must be a directory owned by you with mode 0700",
            path.display()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The SSH connection to a host whose configuration sets `configured`.
    fn to_host(configured: Configured) -> Ssh {
        Ssh::new("h", configured, &Scope::new().unwrap()).unwrap()
    }

    /// Ferry's own master gives up on a host that stopped answering; yours
    /// is left as you set it.
    #[test]
    fn only_ferrys_own_master_gives_up_on_a_silent_host() {
        let has = |ssh: &Ssh, option: &str| ssh.options.iter().any(|given| given == option);
        let own = to_host(Configured::default());
        assert!(has(&own, "ServerAliveInterval=15"));
        assert!(has(&own, "ServerAliveCountMax=4"));
        let yours = to_host(Configured {
            yours: true,
            ..Configured::default()
        });
        assert!(
            !yours
                .options
                .iter()
                .any(|given| given.starts_with("ServerAlive"))
        );
    }

    /// Every `ssh` Ferry runs, with your master or its own, neither runs your
    /// `RemoteCommand` nor sets up your forwards, and says so before the
    /// host, where `ssh` reads its options.
    #[test]
    fn no_session_runs_a_remote_command_or_forwards() {
        for yours in [true, false] {
            let configured = Configured {
                yours,
                ..Configured::default()
            };
            let ssh = to_host(configured);
            for command in [
                ssh.script("true"),
                ssh.forward("/s"),
                ssh.hold(),
                ssh.check(),
            ] {
                let arguments: Vec<String> = command
                    .get_args()
                    .map(|argument| argument.to_string_lossy().into_owned())
                    .collect();
                let end = arguments
                    .iter()
                    .position(|argument| argument == "--")
                    .unwrap();
                for option in ["RemoteCommand=none", "ClearAllForwardings=yes"] {
                    let at = arguments.iter().position(|argument| argument == option);
                    assert!(at.is_some_and(|at| at < end), "{option} in {arguments:?}");
                }
            }
        }
    }

    /// The fast cipher goes before the rest, which stay, and only on a master
    /// of Ferry's own.
    #[test]
    fn the_fast_cipher_goes_first_and_the_rest_stay() {
        assert_eq!(
            fast_cipher_first("chacha20-poly1305@openssh.com,aes128-ctr,aes128-gcm@openssh.com")
                .as_deref(),
            Some("aes128-gcm@openssh.com,chacha20-poly1305@openssh.com,aes128-ctr")
        );
        assert_eq!(fast_cipher_first("aes128-gcm@openssh.com,aes128-ctr"), None);
        assert_eq!(
            fast_cipher_first("chacha20-poly1305@openssh.com,aes128-ctr"),
            None
        );
        for (yours, given) in [(false, true), (true, false)] {
            let configured = Configured {
                yours,
                ciphers: Some("a,b".to_owned()),
                ..Configured::default()
            };
            let ssh = to_host(configured);
            let has = ssh.options.iter().any(|option| option == "Ciphers=a,b");
            assert_eq!(has, given, "yours: {yours}");
        }
    }

    /// Your own `ConnectTimeout` is kept; without one, a login gives up
    /// after 10 s.
    #[test]
    fn your_connect_timeout_is_kept() {
        let has = |ssh: &Ssh| ssh.options.iter().any(|given| given == "ConnectTimeout=10");
        assert!(has(&to_host(Configured::default())));
        let configured = Configured {
            connect_timeout: true,
            ..Configured::default()
        };
        assert!(!has(&to_host(configured)));
    }

    /// With the options Ferry gives, `ssh` itself reads no `RemoteCommand`,
    /// no forward and no compression from a configuration that sets them;
    /// where there is an `ssh` to ask.
    #[test]
    fn ssh_itself_takes_the_options_over_the_configuration() {
        let temp = tempfile::tempdir().unwrap();
        let config = temp.path().join("config");
        fs::write(
            &config,
            "Host *\n  RemoteCommand tmux new -A\n  LocalForward 127.0.0.1:65001 127.0.0.1:22\n  \
             Compression yes\n",
        )
        .unwrap();
        let mut arguments = vec!["-F".to_owned(), config.to_string_lossy().into_owned()];
        for option in SESSION_OPTIONS {
            arguments.extend(["-o".to_owned(), option.to_owned()]);
        }
        arguments.extend(["-G".to_owned(), "nohost.invalid".to_owned()]);
        let Ok(output) = Command::new("ssh").args(&arguments).output() else {
            return;
        };
        if !output.status.success() {
            return;
        }
        let read = String::from_utf8_lossy(&output.stdout).to_lowercase();
        assert!(
            !read.lines().any(|line| line.starts_with("remotecommand ")),
            "{read}"
        );
        for option in ["clearallforwardings yes", "compression no"] {
            assert!(read.lines().any(|line| line == option), "{read}");
        }
    }

    /// `FERRY_SSH` is split into words as a shell would, quotes keeping a
    /// word whole; an unclosed quote is no command at all.
    #[test]
    fn a_command_is_split_into_words() {
        assert_eq!(words("ssh -p 2222").unwrap(), ["ssh", "-p", "2222"]);
        assert_eq!(
            words("  '/my tools/ssh'\t-i \"a key\" ").unwrap(),
            ["/my tools/ssh", "-i", "a key"]
        );
        assert_eq!(words("ssh -o ''").unwrap(), ["ssh", "-o", ""]);
        assert!(words("").unwrap().is_empty());
        assert!(words("ssh 'open").is_none());
    }
}
