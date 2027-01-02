//! Each channel to a host that does not open, or never gets through: the
//! link to its monitor, a server's control connection, and each stream.
//! Whichever it is, the transfer fails, saying why, and a Ctrl-C stops it
//! meanwhile. Through a fake `ssh` that runs the command here, and gives
//! `-W` a channel to what it names, as `tests/remote.rs`'s do, and counts
//! the channels it opens.
#![allow(
    clippy::disallowed_methods,
    reason = "a test starts threads as it likes"
)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use rustix::process::{Pid, Signal, kill_process};

/// How long a transfer may take to end, where nothing in it waits for a
/// silence: far less than [`LONG`].
const PATIENCE: Duration = Duration::from_secs(30);

/// A silence no test waits for, in seconds.
const LONG: u64 = 90;

/// A silence a test waits for, in seconds: what is not to wait for it, as
/// all that is up beside, must come within it on a slow machine too.
const SHORT: u64 = 10;

/// How many streams each transfer here has.
const STREAMS: usize = 2;

/// How a channel reaches what it is for: forwarded by SSH, or run as a
/// joining process, with `--remote-join`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Way {
    Forward,
    Join,
}

/// Which sides are on a host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Sides {
    Push,
    Pull,
    Between,
}

impl Sides {
    /// How many channels a transfer opens: the link to each host's monitor,
    /// then the control connection of each server there, then the streams,
    /// one after another, each a channel to each host.
    fn channels(self) -> usize {
        (2 + STREAMS) * if self == Self::Between { 2 } else { 1 }
    }

    /// How many of those are links, which come first.
    fn links(self) -> usize {
        if self == Self::Between { 2 } else { 1 }
    }

    /// What a failure names the `n`th channel by: a stream's, with the
    /// server it reaches, but between hosts, where the two `ssh`s of a
    /// stream take their numbers in any order. One that joins through the
    /// shell is a session.
    fn channel(self, way: Way, n: usize) -> String {
        if n <= 2 * self.links() {
            return "a channel".to_owned();
        }
        let server = match self {
            Self::Push => "the Destination on ",
            Self::Pull => "the Source on ",
            Self::Between => "the ",
        };
        let what = match way {
            Way::Forward => "channel",
            Way::Join => "session",
        };
        format!("the stream's {what} to {server}")
    }

    /// Whether the transfer does without the `n`th channel, should it alone
    /// not open: one of its streams, where each is a session, which `sshd`
    /// may refuse, and one server is on this machine; see `start_channels`.
    fn does_without(self, way: Way, n: usize) -> bool {
        way == Way::Join && self != Self::Between && n > 2 * self.links()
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

/// A fake `ssh`, its master always up. The channels it opens are numbered
/// from 1, as `channel.N` in `temp`. Those `FAKE_BAD` names, between
/// spaces, or, once the file `bad` is there, every one from then on, do not
/// open: with `FAKE_HOW=fail`, `ssh` says so, and ends, as it does where
/// `sshd` refuses one; with `stick`, it waits for ever, as one that logs in
/// again and asks for a password would; and with `lose`, or `lose-late`, it
/// gets through, and ends, at once or a second later, before what the client
/// writes on it reaches the host, as a connection cut then would.
///
/// The shell itself makes `channel.N`, which fails where it is there: of two
/// at once, `mkdir` tells both that they made it, where it is uutils', up to
/// 0.8, as on Ubuntu 26.04.
fn fake_ssh(temp: &Path) -> PathBuf {
    let path = temp.join("fake-ssh");
    // `--join`, as the script of a joining process is written: see
    // `remote::shell::sh_command`.
    let octal = |bytes: &[u8]| -> String { bytes.iter().map(|b| format!("\\{b:03o}")).collect() };
    let join = octal(b"--join");
    let mut mark = Vec::new();
    ferry::transport::start::write(&mut mark).unwrap();
    program(
        &path,
        &format!(
            "#!/bin/sh\n\
             w=\nkind=session\n\
             while [ \"$1\" != -- ]; do\n\
             case \"$1\" in -W) w=$2; kind=channel; shift ;; -O|-G|-N) kind=other ;; esac\n\
             shift\ndone\nshift 2\n\
             if [ \"$kind\" = session ]; then case \"$1\" in *'{join}'*) kind=channel ;; esac; fi\n\
             if [ \"$kind\" = channel ]; then\n\
             n=1\nuntil (set -C; : > \"{temp}/channel.$n\") 2>/dev/null; do\n\
             [ -e \"{temp}/channel.$n\" ] || exit 255; n=$((n + 1)); done\n\
             bad=\ncase \"$FAKE_BAD\" in *\" $n \"*) bad=1 ;; esac\n\
             if [ -e \"{temp}/bad\" ]; then bad=1; fi\n\
             if [ -n \"$bad\" ]; then\n\
             if [ \"$FAKE_HOW\" = stick ]; then echo $$ >> \"{temp}/stuck\"; exec sleep 1000; fi\n\
             case \"$FAKE_HOW\" in lose*) printf '{mark}'; \
             [ \"$FAKE_HOW\" = lose ] || sleep 1; exit 255 ;; esac\n\
             echo \"channel $n: open failed: as a test asked\" >&2\nexit 255\n\
             fi\nfi\n\
             if [ -n \"$w\" ]; then exec {ferry} relay \"$w\"; fi\n\
             exec sh -c \"$1\"\n",
            temp = temp.display(),
            ferry = env!("CARGO_BIN_EXE_ferry"),
            mark = octal(&mark),
        ),
    );
    path
}

/// A `ferry` under way, what it says going to `said`, in a directory of its
/// own.
struct Ferry {
    temp: tempfile::TempDir,
    child: Child,
    what: String,
}

impl Ferry {
    /// Starts a copy, or, with `watch`, a watch, over the fake `ssh`, its
    /// channels `bad` not opening, as `how` says.
    fn start(way: Way, sides: Sides, bad: &[usize], how: &str, silence: u64, watch: bool) -> Self {
        Self::start_with(way, sides, bad, how, silence, watch, &[])
    }

    /// As [`Ferry::start`], what each server says heard late, by 5 s, as by a
    /// client held up.
    fn start_hard_of_hearing(way: Way, sides: Sides, bad: &[usize], watch: bool) -> Self {
        let late = [("FERRY_TEST_STALL", "follow")];
        Self::start_with(way, sides, bad, "fail", LONG, watch, &late)
    }

    /// As [`Ferry::start`], with `environment` set; given `FAKE_SUDO`, with
    /// `--remote-sudo`, through a `sudo` that runs what it is given.
    fn start_with(
        way: Way,
        sides: Sides,
        bad: &[usize],
        how: &str,
        silence: u64,
        watch: bool,
        environment: &[(&str, &str)],
    ) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path();
        fs::create_dir(path.join("home")).unwrap();
        fs::create_dir(path.join("source")).unwrap();
        fs::write(path.join("source/file"), "content").unwrap();
        let (from, to) = (path.join("source/"), path.join("destination"));
        let (from, to) = (from.display(), to.display());
        let (from, to) = match sides {
            Sides::Push => (from.to_string(), format!("host:{to}")),
            Sides::Pull => (format!("host:{from}"), to.to_string()),
            Sides::Between => (format!("host:{from}"), format!("other:{to}")),
        };
        let sudo = environment.iter().any(|(name, _)| *name == "FAKE_SUDO");
        fs::create_dir(path.join("bin")).unwrap();
        if sudo {
            program(
                &path.join("bin/sudo"),
                "#!/bin/sh\nwhile [ \"$1\" != -- ]; do shift; done\nshift\nexec \"$@\"\n",
            );
        }
        let mut found = vec![path.join("bin")];
        found.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
        let mut command = Command::new(env!("CARGO_BIN_EXE_ferry"));
        command
            .env("PATH", std::env::join_paths(found).unwrap())
            .args(["copy", "--no-ui", "--remote-ferry"])
            .arg(env!("CARGO_BIN_EXE_ferry"))
            .args((way == Way::Join).then_some("--remote-join"))
            .args(sudo.then_some("--remote-sudo"))
            .args(watch.then_some(["--watch", "0"]).into_iter().flatten())
            .args([&from, &to])
            .env("FERRY_SSH", fake_ssh(path))
            .env("FERRY_HOME", path.join("home"))
            .env("FERRY_TEST_STREAMS", STREAMS.to_string())
            .env("FERRY_TEST_SILENCE", silence.to_string())
            .env(
                "FAKE_BAD",
                bad.iter()
                    .fold(" ".to_owned(), |bad, n| format!("{bad}{n} ")),
            )
            .env("FAKE_HOW", how)
            .envs(environment.iter().copied())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(fs::File::create(path.join("said")).unwrap());
        let child = command.spawn().unwrap();
        Self {
            temp,
            child,
            what: format!("{sides:?} by {way:?}, channels {bad:?} {how}"),
        }
    }

    fn path(&self) -> &Path {
        self.temp.path()
    }

    /// What it said so far.
    fn said(&self) -> String {
        fs::read_to_string(self.path().join("said")).unwrap_or_default()
    }

    /// Waits until `done` holds, or fails the test.
    #[track_caller]
    fn until(&mut self, what: &str, limit: Duration, mut done: impl FnMut(&mut Self) -> bool) {
        let started = Instant::now();
        while !done(self) {
            if started.elapsed() > limit {
                let said = self.said();
                self.give_up();
                panic!(
                    "{}: {what}: not within {limit:?}; it said:\n{said}",
                    self.what
                );
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Waits for it to end.
    #[track_caller]
    fn ended(&mut self, limit: Duration) -> ExitStatus {
        let mut ended = None;
        self.until("it ends", limit, |ferry| {
            ended = ferry.child.try_wait().unwrap();
            ended.is_some()
        });
        ended.unwrap()
    }

    /// Ends what a test that fails leaves: twice, as a Ctrl-C forces it.
    fn give_up(&mut self) {
        let pid = Pid::from_raw(self.child.id() as i32).unwrap();
        for _ in 0..2 {
            let _ = kill_process(pid, Signal::INT);
            std::thread::sleep(Duration::from_millis(200));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        self.end_stuck();
    }

    /// The `ssh`s stuck that still run, which are ended.
    fn end_stuck(&self) -> Vec<String> {
        let stuck = fs::read_to_string(self.path().join("stuck")).unwrap_or_default();
        stuck
            .lines()
            .filter(|pid| {
                let pid = Pid::from_raw(pid.parse().unwrap()).unwrap();
                kill_process(pid, Signal::KILL).is_ok()
            })
            .map(str::to_owned)
            .collect()
    }

    /// Whether the file it copies is there, holding `content`.
    fn copied(&self, content: &str) -> bool {
        fs::read(self.path().join("destination/file")).is_ok_and(|read| read == content.as_bytes())
    }

    /// How many channels it opened.
    fn channels(&self) -> usize {
        (1..)
            .take_while(|n| self.path().join(format!("channel.{n}")).exists())
            .count()
    }
}

/// Runs `check` on each of `cases`, two at once for each processor there is:
/// each is a transfer, of ten processes or more, which has only so long to
/// end, and all of them at once, on a machine of few processors, take one
/// another's time.
fn each<T: Sync>(cases: &[T], check: impl Fn(&T) + Sync) {
    let processors = std::thread::available_parallelism().map_or(1, usize::from);
    let next = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for _ in 0..cases.len().min(2 * processors) {
            scope.spawn(|| {
                while let Some(case) =
                    cases.get(next.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
                {
                    check(case);
                }
            });
        }
    });
}

const WAYS: [Way; 2] = [Way::Forward, Way::Join];
const SIDES: [Sides; 3] = [Sides::Push, Sides::Pull, Sides::Between];

/// Each way, each pair of sides, and each channel there is, but a link SSH
/// forwards, which the monitor's port takes the place of.
fn every_channel() -> Vec<(Way, Sides, usize)> {
    let mut cases = Vec::new();
    for way in WAYS {
        for sides in SIDES {
            let first = if way == Way::Forward {
                sides.links()
            } else {
                0
            } + 1;
            cases.extend((first..=sides.channels()).map(|n| (way, sides, n)));
        }
    }
    cases
}

/// As many channels open as the tests below take for all there are.
#[test]
fn a_transfer_opens_the_channels_counted_here() {
    let cases: Vec<_> = WAYS
        .iter()
        .flat_map(|way| SIDES.map(|sides| (*way, sides)))
        .collect();
    each(&cases, |&(way, sides)| {
        let mut ferry = Ferry::start(way, sides, &[], "fail", LONG, false);
        assert!(ferry.ended(PATIENCE).success(), "{}", ferry.said());
        assert_eq!(ferry.channels(), sides.channels(), "{}", ferry.what);
    });
}

/// A transfer whose streams were there is done well, however late the
/// client hears so: it sees the channels that carried them end first, as
/// each comes by a way of its own. So is each round of a watch, which goes
/// on.
#[test]
fn a_transfer_whose_servers_are_heard_late_is_done() {
    let cases: Vec<_> = WAYS
        .iter()
        .flat_map(|way| SIDES.map(|sides| (*way, sides)))
        .flat_map(|(way, sides)| [(way, sides, None, false), (way, sides, None, true)])
        // With a stream refused that it does without, too.
        .chain(
            every_channel()
                .into_iter()
                .filter(|&(way, sides, n)| sides.does_without(way, n))
                .map(|(way, sides, n)| (way, sides, Some(n), false)),
        )
        .collect();
    each(&cases, |&(way, sides, bad, watch)| {
        let mut ferry = Ferry::start_hard_of_hearing(way, sides, bad.as_slice(), watch);
        let mut status = None;
        if watch {
            // Each of another size: one may come within a second of the last.
            for content in ["content", "content again", "content at last"] {
                fs::write(ferry.path().join("source/file"), content).unwrap();
                ferry.until(content, PATIENCE, |ferry| {
                    status = ferry.child.try_wait().unwrap();
                    status.is_some() || ferry.copied(content)
                });
            }
            if status.is_none() {
                let pid = Pid::from_raw(ferry.child.id() as i32).unwrap();
                kill_process(pid, Signal::INT).unwrap();
            }
        }
        let status = status.unwrap_or_else(|| ferry.ended(PATIENCE));
        let (what, said) = (&ferry.what, ferry.said());
        let code = if watch { 130 } else { 0 };
        assert_eq!(status.code(), Some(code), "{what}, watch {watch}: {said}");
        let last = if watch { "content at last" } else { "content" };
        assert!(ferry.copied(last), "{what}: {said}");
    });
}

/// What a transfer that went on with one stream of its two said, and that it
/// copied all there is.
#[track_caller]
fn went_on_with_one(ferry: &Ferry, status: ExitStatus) {
    let said = ferry.said();
    assert!(status.success(), "{}: {said}", ferry.what);
    assert!(said.contains("goes on with 1"), "{}: {said}", ferry.what);
    assert!(ferry.copied("content"), "{}", ferry.what);
}

/// Whichever channel does not open, the transfer fails at once, and says
/// which: no server is waited for that waits for a stream never to come;
/// but for a stream it can do without, without which it goes on.
#[test]
fn a_channel_that_does_not_open_fails_the_transfer() {
    each(&every_channel(), |&(way, sides, n)| {
        let mut ferry = Ferry::start(way, sides, &[n], "fail", LONG, false);
        let status = ferry.ended(PATIENCE);
        if sides.does_without(way, n) {
            return went_on_with_one(&ferry, status);
        }
        let said = ferry.said();
        assert_eq!(status.code(), Some(1), "{}: {said}", ferry.what);
        let last = said.lines().last().unwrap_or_default();
        let why = sides.channel(way, n);
        assert!(last.contains(&why), "{}: {said}", ferry.what);
        if why.contains("session") {
            assert!(last.contains("MaxSessions"), "{}: {said}", ferry.what);
        }
    });
}

/// Nor is that missed where the client hears the servers late, as the word
/// that the streams did not come.
#[test]
fn a_stream_that_does_not_open_fails_a_transfer_that_hears_late() {
    let cases: Vec<_> = every_channel()
        .into_iter()
        .filter(|&(way, sides, n)| n == sides.channels() && !sides.does_without(way, n))
        .collect();
    each(&cases, |&(way, sides, n)| {
        let mut ferry = Ferry::start_hard_of_hearing(way, sides, &[n], false);
        let status = ferry.ended(PATIENCE);
        let said = ferry.said();
        assert_eq!(status.code(), Some(1), "{}: {said}", ferry.what);
        let why = sides.channel(way, n);
        assert!(said.contains(&why), "{}: {said}", ferry.what);
    });
}

/// With no stream at all, whose sessions are refused, or never start, the
/// transfer fails, and says so.
#[test]
fn a_transfer_with_no_stream_left_fails() {
    let cases = [Sides::Push, Sides::Pull]
        .into_iter()
        .flat_map(|sides| {
            [
                (sides, "fail", "MaxSessions"),
                (sides, "stick", "within 10 s"),
            ]
        })
        .collect::<Vec<_>>();
    each(&cases, |&(sides, how, why)| {
        let silence = if how == "fail" { LONG } else { SHORT };
        let mut ferry = Ferry::start(Way::Join, sides, &[3, 4], how, silence, false);
        let status = ferry.ended(PATIENCE);
        let said = ferry.said();
        assert_eq!(status.code(), Some(1), "{}: {said}", ferry.what);
        let last = said.lines().last().unwrap_or_default();
        assert!(last.contains("no session"), "{}: {said}", ferry.what);
        assert!(last.contains(why), "{}: {said}", ferry.what);
        assert_eq!(ferry.end_stuck(), [""; 0], "{}: {said}", ferry.what);
    });
}

/// Nor is anything waited for where neither host's stream opens.
#[test]
fn a_stream_that_opens_to_neither_host_fails_the_transfer() {
    each(&WAYS, |&way| {
        let mut ferry = Ferry::start(way, Sides::Between, &[5, 6], "fail", LONG, false);
        let status = ferry.ended(PATIENCE);
        assert_eq!(status.code(), Some(1), "{}: {}", ferry.what, ferry.said());
    });
}

/// A server's control connection lost once it got through, before the
/// monitor there was asked on it to start the server, fails the transfer at
/// once: the monitor, asked, says that it did not start it, where the client
/// waited for it to say how it ended, for the silence, or for ever.
#[test]
fn a_connection_lost_before_its_server_is_asked_for_fails_the_transfer() {
    let mut cases = Vec::new();
    for how in ["lose", "lose-late"] {
        for way in WAYS {
            for sides in SIDES {
                let links = sides.links();
                cases.extend((links + 1..=2 * links).map(|n| (how, way, sides, n)));
            }
        }
    }
    each(&cases, |&(how, way, sides, n)| {
        let mut ferry = Ferry::start(way, sides, &[n], how, LONG, false);
        let status = ferry.ended(PATIENCE);
        let said = ferry.said();
        assert_eq!(status.code(), Some(1), "{}: {said}", ferry.what);
    });
}

/// So does the connection `sudo` is checked on, with `--remote-sudo`, lost
/// so.
#[test]
fn a_connection_lost_before_sudo_is_checked_fails_the_transfer() {
    each(&["lose", "lose-late"], |&how| {
        let sudo = [("FAKE_SUDO", "1")];
        let mut ferry = Ferry::start_with(Way::Forward, Sides::Push, &[2], how, LONG, false, &sudo);
        let status = ferry.ended(PATIENCE);
        let said = ferry.said();
        assert_eq!(status.code(), Some(1), "{}: {said}", ferry.what);
        let last = said.lines().last().unwrap_or_default();
        // Lost before the asking was written, or after.
        let why = ["sudo", "ask the monitor on host to start"];
        assert!(
            why.iter().any(|why| last.contains(why)),
            "{}: {said}",
            ferry.what
        );
    });
}

/// A channel that neither opens nor fails, as an `ssh` that waits for a
/// password, is given up on after the silence, and ended.
#[test]
fn a_channel_that_never_gets_through_is_given_up_on() {
    each(&every_channel(), |&(way, sides, n)| {
        let mut ferry = Ferry::start(way, sides, &[n], "stick", SHORT, false);
        let status = ferry.ended(PATIENCE);
        let said = ferry.said();
        assert_eq!(ferry.end_stuck(), [""; 0], "{}: {said}", ferry.what);
        if sides.does_without(way, n) {
            return went_on_with_one(&ferry, status);
        }
        assert_eq!(status.code(), Some(1), "{}: {said}", ferry.what);
        let last = said.lines().last().unwrap_or_default();
        assert!(last.contains("within 10 s"), "{}: {said}", ferry.what);
        if n > sides.links() {
            let why = sides.channel(way, n);
            assert!(last.contains(&why), "{}: {said}", ferry.what);
        }
    });
}

/// One Ctrl-C stops a transfer while a channel does not get through,
/// whichever it is, without waiting for the silence.
#[test]
fn a_ctrl_c_stops_a_transfer_whose_channel_does_not_get_through() {
    each(&every_channel(), |&(way, sides, n)| {
        let mut ferry = Ferry::start(way, sides, &[n], "stick", LONG, false);
        ferry.until("the channel sticks", PATIENCE, |ferry| {
            ferry.path().join("stuck").exists()
        });
        // What is opened after it may be under way still.
        std::thread::sleep(Duration::from_millis(300));
        let pid = Pid::from_raw(ferry.child.id() as i32).unwrap();
        kill_process(pid, Signal::INT).unwrap();
        let status = ferry.ended(PATIENCE);
        let said = ferry.said();
        assert_eq!(status.code(), Some(130), "{}: {said}", ferry.what);
        assert_eq!(ferry.end_stuck(), [""; 0], "{}: {said}", ferry.what);
    });
}

/// A watch whose next round cannot open its channels ends, and says why,
/// rather than stand there copying nothing.
#[test]
fn a_watch_whose_round_cannot_open_a_channel_ends() {
    let cases = [
        (Way::Forward, "fail", LONG),
        (Way::Join, "fail", LONG),
        (Way::Join, "stick", SHORT),
    ];
    each(&cases, |&(way, how, silence)| {
        let mut ferry = Ferry::start(way, Sides::Push, &[], how, silence, true);
        ferry.until("the first round", PATIENCE, |ferry| ferry.copied("content"));
        fs::write(ferry.path().join("bad"), "").unwrap();
        fs::write(ferry.path().join("source/file"), "changed, and longer").unwrap();
        let status = ferry.ended(PATIENCE);
        let said = ferry.said();
        assert_eq!(status.code(), Some(1), "{}: {said}", ferry.what);
        assert!(said.contains("channel"), "{}: {said}", ferry.what);
        assert_eq!(ferry.end_stuck(), [""; 0], "{}: {said}", ferry.what);
    });
}
