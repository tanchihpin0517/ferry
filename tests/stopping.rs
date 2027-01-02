//! A Ctrl-C, or SIGTERM, while Ferry prepares a transfer: as it reads your
//! SSH configuration, asks whether a ControlMaster is up, logs in, quietly
//! or asking in the terminal, and asks for `sudo`'s password. The first
//! stops it, nothing is asked again, and the terminal's echo is back. Each
//! Ferry here runs in a terminal of its own, a pseudo-terminal, over a fake
//! `ssh`, as in `tests/remote.rs`; some in the background of a shell there,
//! as with `ferry … &`.
#![allow(
    clippy::disallowed_methods,
    reason = "a test starts threads as it likes"
)]

use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::fd::FromRawFd;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, ExitStatus};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rustix::process::{Pid, Signal, kill_process};
use rustix::termios::{LocalModes, tcgetattr};

/// How long what should happen soon may take.
const PATIENCE: Duration = Duration::from_secs(15);

/// A fake `ssh`, which runs what it is given here. `FAKE_STUCK` names what
/// hangs: `-G`, `-O`, `-N`, `unconfigured`, the `-G` that reads no
/// configuration, to see whether the ciphers are `ssh`'s own, `path`, the
/// `-G` that says where a master's socket is, or `ask`, which has a quiet
/// login refused, and the one that may ask turn the echo off, ask, and wait.
/// Each that hangs writes its process ID to `stuck`. With `refused`, both
/// logins are, and nothing is asked.
const SSH: &str = r#"#!/bin/sh
what=session; quiet=; unconfigured=; path=
for word in "$@"; do
    case "$word" in
        -G|-O|-N) what=$word ;;
        BatchMode=yes) quiet=1 ;;
        none) unconfigured=1 ;;
        ControlPath=*) path=1 ;;
        --) break ;;
    esac
done
stick() { echo $$ >> "$FAKE_DIR/stuck"; exec sleep 1000; }
if [ "$what" = "$FAKE_STUCK" ]; then stick; fi
case "$what" in
    -G)
        if [ "$FAKE_STUCK" = unconfigured ] && [ -n "$unconfigured" ]; then stick; fi
        if [ "$FAKE_STUCK" = path ]; then
            if [ -n "$path" ]; then stick; fi
            echo 'proxyjump jump'
        fi
        echo 'ciphers chacha20-poly1305@openssh.com,aes128-gcm@openssh.com'
        exit 0 ;;
    -O) case "$FAKE_STUCK" in -N|ask|refused) exit 1 ;; *) exit 0 ;; esac ;;
    -N)
        if [ -n "$quiet" ] || [ "$FAKE_STUCK" = refused ]; then
            echo "Permission denied" >&2
            exit 255
        fi
        stty -echo < /dev/tty
        printf 'login code: ' > /dev/tty
        stick ;;
esac
while [ "$1" != -- ]; do
    case "$1" in -W) w=$2; shift ;; esac
    shift
done
shift 2
if [ -n "$w" ]; then exec "$FAKE_FERRY" relay "$w"; fi
exec sh -c "$1"
"#;

/// A fake `sudo`, which always needs a password. With `FAKE_STUCK=sudo`, it
/// hangs once it read one, as it checks it.
const SUDO: &str = r#"#!/bin/sh
case " $* " in *' -n '*) echo "a password is required" >&2; exit 1 ;; esac
IFS= read -r password || exit 1
if [ "$FAKE_STUCK" = sudo ]; then echo $$ >> "$FAKE_DIR/stuck"; exec sleep 1000; fi
echo "sudo: Authentication failed" >&2
exit 1
"#;

/// A `ferry` in a terminal of its own.
struct Ferry {
    temp: tempfile::TempDir,
    child: Child,
    terminal: File,
    shown: Arc<Mutex<Vec<u8>>>,
    what: String,
}

/// Opens a pseudo-terminal: the end a terminal emulator has, and the one
/// programs do.
fn terminal() -> (File, File) {
    // SAFETY: each is a system call on a descriptor just opened, whose
    // result is checked; `ptsname` is called by one thread at a time.
    unsafe {
        static ONE: Mutex<()> = Mutex::new(());
        let _one = ONE.lock().unwrap();
        let ours = libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY);
        assert!(ours >= 0);
        libc::fcntl(ours, libc::F_SETFD, libc::FD_CLOEXEC);
        assert_eq!(libc::grantpt(ours), 0);
        assert_eq!(libc::unlockpt(ours), 0);
        let name = std::ffi::CStr::from_ptr(libc::ptsname(ours));
        let theirs = libc::open(
            name.as_ptr(),
            libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC,
        );
        assert!(theirs >= 0);
        (File::from_raw_fd(ours), File::from_raw_fd(theirs))
    }
}

/// Writes a program, by a process of its own: open for writing in this one,
/// it would be so a moment too in each that another test starts meanwhile,
/// and could not be run, `Text file busy`.
fn program(path: &Path, text: &str) {
    let written = Command::new("sh")
        .args(["-c", r#"printf %s "$1" > "$0" && chmod 755 "$0""#])
        .args([path.as_os_str(), text.as_ref()])
        .status();
    assert!(written.unwrap().success());
}

impl Ferry {
    /// Starts a push to a host, `stuck` hanging on it, with `options`.
    fn start(stuck: &str, options: &[&str]) -> Self {
        Self::start_with(stuck, options, &[])
    }

    /// As [`Ferry::start`], with `environment` set.
    fn start_with(stuck: &str, options: &[&str], environment: &[(&str, &str)]) -> Self {
        Self::start_in(false, stuck, options, environment)
    }

    /// As [`Ferry::start`], in the background of a shell, which has the
    /// terminal: `child` is the shell, which ends as Ferry does, and waits
    /// for one stopped for ever.
    fn start_in_background(stuck: &str, options: &[&str], environment: &[(&str, &str)]) -> Self {
        Self::start_in(true, stuck, options, environment)
    }

    fn start_in(
        background: bool,
        stuck: &str,
        options: &[&str],
        environment: &[(&str, &str)],
    ) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path();
        for directory in ["home", "source", "bin"] {
            fs::create_dir(path.join(directory)).unwrap();
        }
        fs::write(path.join("source/file"), "content").unwrap();
        program(&path.join("ssh"), SSH);
        program(&path.join("bin/sudo"), SUDO);
        let (terminal, theirs) = terminal();
        let ferry = env!("CARGO_BIN_EXE_ferry");
        let mut command = Command::new(if background { "sh" } else { ferry });
        if background {
            // With `-m`, as an interactive shell: a job has a process group
            // of its own. `wait` may return for one only stopped.
            let script = r#"set -m
"$@" &
ferry=$!
echo $ferry > "$FAKE_DIR/ferry"
while wait $ferry; status=$?; kill -0 $ferry 2>/dev/null; do sleep 0.1; done
exit $status"#;
            command.args(["-c", script, "sh", ferry]);
        }
        command
            .args(["copy", "--no-ui", "--remote-ferry"])
            .arg(env!("CARGO_BIN_EXE_ferry"))
            .args(options)
            .arg(path.join("source/"))
            .arg(format!("host:{}", path.join("destination").display()))
            .env("FERRY_SSH", path.join("ssh"))
            .env("FERRY_HOME", path.join("home"))
            .env_remove("FERRY_SUDO_PASSWORD")
            .env("FAKE_FERRY", env!("CARGO_BIN_EXE_ferry"))
            .env("FAKE_STUCK", stuck)
            .env("FAKE_DIR", path)
            .envs(environment.iter().copied())
            .env(
                "PATH",
                format!(
                    "{}:{}",
                    path.join("bin").display(),
                    std::env::var("PATH").unwrap()
                ),
            )
            .stdin(theirs.try_clone().unwrap())
            .stdout(theirs.try_clone().unwrap())
            .stderr(theirs.try_clone().unwrap());
        // SAFETY: only system calls run between fork and exec.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = command.spawn().unwrap();
        let shown = Arc::new(Mutex::new(Vec::new()));
        {
            let (mut terminal, shown) = (terminal.try_clone().unwrap(), Arc::clone(&shown));
            std::thread::spawn(move || {
                // Kept open here, so that its settings are there to read
                // once the last program ended.
                let _theirs = theirs;
                let mut part = [0; 4096];
                while let Ok(read @ 1..) = terminal.read(&mut part) {
                    shown.lock().unwrap().extend_from_slice(&part[..read]);
                }
            });
        }
        Self {
            temp,
            child,
            terminal,
            shown,
            what: format!("{stuck} {options:?}, background {background}"),
        }
    }

    /// Ferry's own process, which a shell may have started.
    fn ferry(&self) -> Pid {
        fs::read_to_string(self.temp.path().join("ferry"))
            .ok()
            .and_then(|pid| Pid::from_raw(pid.trim().parse().ok()?))
            .unwrap_or(Pid::from_child(&self.child))
    }

    fn shown(&self) -> String {
        String::from_utf8_lossy(&self.shown.lock().unwrap()).into_owned()
    }

    fn echoes(&self) -> bool {
        tcgetattr(&self.terminal)
            .unwrap()
            .local_modes
            .contains(LocalModes::ECHO)
    }

    /// What hangs, still running.
    fn stuck(&self) -> Vec<Pid> {
        fs::read_to_string(self.temp.path().join("stuck"))
            .unwrap_or_default()
            .lines()
            .map(|pid| Pid::from_raw(pid.parse().unwrap()).unwrap())
            .filter(|pid| rustix::process::test_kill_process(*pid).is_ok())
            .collect()
    }

    #[track_caller]
    fn until(&mut self, what: &str, limit: Duration, mut done: impl FnMut(&mut Self) -> bool) {
        let started = Instant::now();
        while !done(self) {
            if started.elapsed() > limit {
                let shown = self.shown();
                let _ = kill_process(self.ferry(), Signal::KILL);
                let _ = self.child.kill();
                let _ = self.child.wait();
                for pid in self.stuck() {
                    let _ = kill_process(pid, Signal::KILL);
                }
                panic!("{}: {what}: not within {limit:?}:\n{shown}", self.what);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[track_caller]
    fn until_shown(&mut self, text: &str) {
        self.until(text, PATIENCE, |ferry| ferry.shown().contains(text));
    }

    #[track_caller]
    fn ended(&mut self, limit: Duration) -> ExitStatus {
        let mut ended = None;
        self.until("it ends", limit, |ferry| {
            ended = ferry.child.try_wait().unwrap();
            ended.is_some()
        });
        ended.unwrap()
    }

    /// Types `text` in the terminal.
    fn types(&mut self, text: &str) {
        self.terminal.write_all(text.as_bytes()).unwrap();
    }

    /// Stops it, by a Ctrl-C typed, or SIGTERM: it ends of that one, as it
    /// says, nothing it started is left, and the terminal echoes.
    #[track_caller]
    fn stops(&mut self, by: By) {
        match by {
            By::CtrlC => self.types("\x03"),
            By::Terminate => {
                kill_process(self.ferry(), Signal::TERM).unwrap();
            }
        }
        let status = self.ended(Duration::from_secs(6));
        let (what, shown) = (format!("{} {by:?}", self.what), self.shown());
        assert_eq!(status.code(), Some(by.status()), "{what}:\n{shown}");
        assert!(self.echoes(), "{what}: no echo:\n{shown}");
        self.until("nothing is left", PATIENCE, |ferry| {
            ferry.stuck().is_empty()
        });
    }
}

#[derive(Debug, Clone, Copy)]
enum By {
    CtrlC,
    Terminate,
}

impl By {
    fn status(self) -> i32 {
        match self {
            Self::CtrlC => 130,
            Self::Terminate => 143,
        }
    }
}

const BOTH: [By; 2] = [By::CtrlC, By::Terminate];

/// Runs `check` by each way to stop it, each in a thread of its own.
fn each(check: impl Fn(By) + Sync) {
    std::thread::scope(|scope| {
        for by in BOTH {
            let check = &check;
            scope.spawn(move || check(by));
        }
    });
}

/// Ferry stops of the first while an `ssh` with no terminal to ask in does
/// not end, and runs no other.
#[track_caller]
fn stops_while_stuck(stuck: &'static str) {
    each(|by| {
        let mut ferry = Ferry::start(stuck, &[]);
        ferry.until("it hangs", PATIENCE, |ferry| !ferry.stuck().is_empty());
        ferry.stops(by);
        let ran = fs::read_to_string(ferry.temp.path().join("stuck")).unwrap();
        assert_eq!(ran.lines().count(), 1, "{}", ferry.what);
        assert!(!ferry.shown().contains("login code"), "{}", ferry.shown());
    });
}

#[test]
fn it_stops_while_the_ssh_configuration_is_read() {
    stops_while_stuck("-G");
}

/// Each `ssh -G` but the first too: the one that says whether the ciphers
/// are `ssh`'s own, where this processor has AES instructions, without which
/// it is not asked, and the one that says where a master's socket is.
#[test]
fn it_stops_while_ssh_says_more_of_the_configuration() {
    stops_while_stuck("unconfigured");
    stops_while_stuck("path");
}

/// Whether the ciphers are `ssh`'s own is done without, once `ssh` does not
/// say so within the silence: they stay as they are.
#[test]
fn a_transfer_goes_on_without_knowing_the_ciphers() {
    let mut ferry = Ferry::start_with("unconfigured", &[], &[("FERRY_TEST_SILENCE", "8")]);
    let status = ferry.ended(PATIENCE * 2);
    assert!(status.success(), "{}", ferry.shown());
    assert!(ferry.stuck().is_empty());
    assert!(ferry.temp.path().join("destination/file").exists());
}

#[test]
fn it_stops_while_a_master_is_asked_whether_it_is_up() {
    stops_while_stuck("-O");
}

/// A master that hangs is not logged in past: an `ssh` that asks in the
/// terminal would wait for it as well, for as long as the one typing takes.
#[test]
fn a_master_that_hangs_has_nothing_asked_in_the_terminal() {
    let mut ferry = Ferry::start_with("-O", &[], &[("FERRY_TEST_MASTER_WAIT", "1")]);
    let status = ferry.ended(PATIENCE);
    let shown = ferry.shown();
    assert_eq!(status.code(), Some(1), "{shown}");
    assert!(shown.contains("did not answer"), "{shown}");
    assert!(!shown.contains("login code"), "{shown}");
    assert!(ferry.stuck().is_empty() && ferry.echoes());
}

#[test]
fn it_stops_while_it_logs_in_quietly() {
    // Quiet or not, the first `ssh -N` hangs: none may follow.
    stops_while_stuck("-N");
}

/// The `ssh` that asks is ended, which leaves the echo off here, as one
/// killed would.
#[test]
fn it_stops_while_a_login_asks_in_the_terminal() {
    each(|by| {
        let mut ferry = Ferry::start("ask", &[]);
        ferry.until_shown("login code: ");
        ferry.until("it hangs", PATIENCE, |ferry| !ferry.stuck().is_empty());
        assert!(!ferry.echoes());
        ferry.stops(by);
        assert_eq!(ferry.shown().matches("login code").count(), 1);
    });
}

#[test]
fn it_stops_while_sudos_password_is_asked_for() {
    each(|by| {
        let mut ferry = Ferry::start("", &["--remote-sudo"]);
        ferry.until_shown("[sudo] password for host: ");
        ferry.until("the echo is off", PATIENCE, |ferry| !ferry.echoes());
        ferry.stops(by);
        assert_eq!(ferry.shown().matches("[sudo]").count(), 1);
    });
}

/// Asked for once more, as the first was wrong.
#[test]
fn it_stops_while_sudos_password_is_asked_for_again() {
    each(|by| {
        let mut ferry = Ferry::start("", &["--remote-sudo"]);
        ferry.until_shown("[sudo] password for host: ");
        ferry.until("the echo is off", PATIENCE, |ferry| !ferry.echoes());
        ferry.types("wrong\n");
        ferry.until("it asks again", PATIENCE, |ferry| {
            ferry.shown().matches("[sudo]").count() == 2 && !ferry.echoes()
        });
        ferry.stops(by);
        let shown = ferry.shown();
        assert_eq!(shown.matches("[sudo]").count(), 2, "{shown}");
        assert!(!shown.contains("wrong"), "{shown}");
    });
}

/// Stopped while the password is checked, it asks for no other.
#[test]
fn it_stops_while_sudos_password_is_checked() {
    each(|by| {
        let mut ferry = Ferry::start("sudo", &["--remote-sudo"]);
        ferry.until_shown("[sudo] password for host: ");
        ferry.until("the echo is off", PATIENCE, |ferry| !ferry.echoes());
        ferry.types("any\n");
        ferry.until("it hangs", PATIENCE, |ferry| !ferry.stuck().is_empty());
        ferry.stops(by);
        assert_eq!(ferry.shown().matches("[sudo]").count(), 1);
    });
}

/// In the background of a shell, which has the terminal, a login that fails
/// ends Ferry, which says why: putting the terminal's settings back would
/// stop it instead, by SIGTTOU, until it is brought back.
#[test]
fn a_login_refused_in_the_background_ends_it() {
    let mut ferry = Ferry::start_in_background("refused", &[], &[]);
    let status = ferry.ended(PATIENCE);
    let shown = ferry.shown();
    assert_eq!(status.code(), Some(1), "{shown}");
    assert!(shown.contains("Permission denied"), "{shown}");
}

/// A transfer that needs nothing typed is done there as anywhere.
#[test]
fn a_transfer_in_the_background_is_done() {
    let mut ferry = Ferry::start_in_background("", &[], &[]);
    let status = ferry.ended(PATIENCE);
    assert!(status.success(), "{}", ferry.shown());
    assert!(ferry.temp.path().join("destination/file").exists());
}

/// SIGTERM ends one under way there.
#[test]
fn it_stops_in_the_background() {
    let late = [("FERRY_TEST_STALL", "follow")];
    let mut ferry = Ferry::start_in_background("", &[], &late);
    ferry.until("it copies", PATIENCE, |ferry| {
        ferry.temp.path().join("destination/file").exists()
    });
    ferry.stops(By::Terminate);
}
