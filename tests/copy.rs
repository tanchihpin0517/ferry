//! `ferry copy` end to end, between two local directories.
#![allow(
    clippy::disallowed_macros,
    reason = "tests write to standard error as they like"
)]

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn ferry(args: &[&Path]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_ferry"))
        .arg("copy")
        .args(args)
        .output()
        .unwrap()
}

/// SOURCE with a trailing slash: its contents, as rsync's notation copies
/// them, rather than itself.
fn contents(path: &Path) -> PathBuf {
    path.join("")
}

fn succeeds(output: Output) {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// rsync's `-xx` leaves mount points out altogether, which Ferry does not
/// do: `-x` given twice is refused, and nothing is made, rather than taken
/// for `-x` and done otherwise than rsync's.
#[test]
fn one_file_system_twice_is_refused() {
    let temp = tempfile::tempdir().unwrap();
    let (source, destination) = (temp.path().join("source"), temp.path().join("destination"));
    fs::create_dir(&source).unwrap();
    fs::write(source.join("file"), "a").unwrap();
    let output = ferry(&[Path::new("-xx"), &contents(&source), &destination]);
    assert_eq!(output.status.code(), Some(2));
    assert!(!destination.exists());
}

/// A directory of more symlink targets than one message could carry, as
/// 10,000 of 2,000 bytes are: a dry run, a copy, and a sync of it succeed,
/// and every link keeps its target. Where a target may be no longer than
/// 1,023 bytes, as on xfs and macOS, no part of 10,000 comes near a message,
/// and there is nothing to test.
#[test]
fn a_directory_of_long_symlinks_is_copied() {
    const LINKS: usize = 10_000;
    let temp = tempfile::tempdir().unwrap();
    let (source, destination) = (temp.path().join("source"), temp.path().join("destination"));
    fs::create_dir(&source).unwrap();
    let target = format!("/{}", "t".repeat(1999));
    if let Err(error) = symlink(&target, temp.path().join("probe")) {
        assert_eq!(error.raw_os_error(), Some(libc::ENAMETOOLONG), "{error}");
        eprintln!("this filesystem takes no target of 2,000 bytes: not tested");
        return;
    }
    for i in 0..LINKS {
        symlink(&target, source.join(format!("l{i:05}"))).unwrap();
    }

    succeeds(ferry(&[
        Path::new("--dry-run"),
        &contents(&source),
        &destination,
    ]));
    succeeds(ferry(&[&contents(&source), &destination]));
    let synced = Command::new(env!("CARGO_BIN_EXE_ferry"))
        .arg("sync")
        .args([&contents(&source), &destination])
        .output()
        .unwrap();
    succeeds(synced);
    let mut links = 0;
    for entry in fs::read_dir(&destination).unwrap() {
        assert_eq!(
            fs::read_link(entry.unwrap().path()).unwrap(),
            Path::new(&target)
        );
        links += 1;
    }
    assert_eq!(links, LINKS);
}

/// A source named by a symlink to a directory, with a trailing slash, is
/// that directory: its files are read from under it, a directory at a time.
/// Without one, it is the symlink, as rsync's notation has it.
#[test]
fn a_source_named_by_a_symlink_is_copied_as_its_directory() {
    let temp = tempfile::tempdir().unwrap();
    let real = temp.path().join("release-42");
    fs::create_dir_all(real.join("a/b")).unwrap();
    fs::write(real.join("top"), "top").unwrap();
    fs::write(real.join("a/b/deep"), "deep").unwrap();
    let current = temp.path().join("current");
    symlink(&real, &current).unwrap();
    let destination = temp.path().join("destination");
    succeeds(ferry(&[&contents(&current), &destination]));
    assert_eq!(fs::read(destination.join("top")).unwrap(), b"top");
    assert_eq!(fs::read(destination.join("a/b/deep")).unwrap(), b"deep");
    assert!(!fs::symlink_metadata(&destination).unwrap().is_symlink());

    let itself = temp.path().join("itself");
    succeeds(ferry(&[&current, &itself]));
    assert_eq!(fs::read_link(&itself).unwrap(), real);
}

#[test]
fn copies_files_and_directories() {
    let temp = tempfile::tempdir().unwrap();
    let (source, destination) = (temp.path().join("source"), temp.path().join("destination"));
    fs::create_dir_all(source.join("dir/empty")).unwrap();
    fs::write(source.join("small"), "small").unwrap();
    let big: Vec<u8> = (0..3_000_000u32).map(|i| (i % 253) as u8).collect();
    fs::write(source.join("dir/big"), &big).unwrap();
    fs::set_permissions(source.join("small"), fs::Permissions::from_mode(0o751)).unwrap();

    succeeds(ferry(&[&contents(&source), &destination]));
    assert_eq!(fs::read(destination.join("small")).unwrap(), b"small");
    assert_eq!(fs::read(destination.join("dir/big")).unwrap(), big);
    assert!(destination.join("dir/empty").is_dir());
    let metadata = fs::metadata(destination.join("small")).unwrap();
    assert_eq!(metadata.permissions().mode() & 0o777, 0o751);
    assert_eq!(
        metadata.modified().unwrap(),
        fs::metadata(source.join("small"))
            .unwrap()
            .modified()
            .unwrap()
    );

    // Nothing is left to transfer, and no temporary file is left behind.
    let output = ferry(&[Path::new("--dry-run"), &contents(&source), &destination]);
    assert!(output.status.success());
    assert!(
        output.stdout.is_empty(),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    let names: Vec<_> = fs::read_dir(&destination)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert!(
        names
            .iter()
            .all(|name| !name.to_string_lossy().contains(".ferry-")),
        "{names:?}"
    );
}

#[test]
fn copies_a_single_file() {
    let temp = tempfile::tempdir().unwrap();
    fs::write(temp.path().join("file"), "content").unwrap();
    succeeds(ferry(&[
        &temp.path().join("file"),
        &temp.path().join("copy"),
    ]));
    assert_eq!(fs::read(temp.path().join("copy")).unwrap(), b"content");
}

#[test]
fn replaces_a_symlink_where_a_directory_belongs() {
    let temp = tempfile::tempdir().unwrap();
    let (source, destination) = (temp.path().join("source"), temp.path().join("destination"));
    let outside = temp.path().join("outside");
    fs::create_dir_all(source.join("dir")).unwrap();
    fs::write(source.join("dir/file"), "content").unwrap();
    fs::create_dir_all(&destination).unwrap();
    fs::create_dir(&outside).unwrap();
    symlink(&outside, destination.join("dir")).unwrap();

    succeeds(ferry(&[&contents(&source), &destination]));
    // The link was replaced by a directory, and nothing was written through it.
    assert!(
        fs::symlink_metadata(destination.join("dir"))
            .unwrap()
            .is_dir()
    );
    assert_eq!(fs::read(destination.join("dir/file")).unwrap(), b"content");
    assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
}

#[test]
fn a_directory_in_the_way_fails_that_file_only() {
    let temp = tempfile::tempdir().unwrap();
    let (source, destination) = (temp.path().join("source"), temp.path().join("destination"));
    fs::create_dir(&source).unwrap();
    fs::write(source.join("name"), "file").unwrap();
    fs::write(source.join("other"), "other").unwrap();
    fs::create_dir_all(destination.join("name/inside")).unwrap();

    let output = ferry(&[&contents(&source), &destination]);
    // A partial transfer, as rsync's.
    assert_eq!(output.status.code(), Some(23));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("cannot copy name"), "{stderr}");
    assert!(stderr.contains("1 entry could not be copied"), "{stderr}");
    assert!(destination.join("name/inside").is_dir());
    // The rest was copied.
    assert_eq!(fs::read(destination.join("other")).unwrap(), b"other");
}

/// A file in SOURCE that cannot be read is skipped, and the rest copied:
/// the run exits with 23, as rsync does for a file it could not open; 24 is
/// for files that vanished.
#[test]
fn an_unreadable_file_exits_23() {
    if rustix::process::geteuid().is_root() {
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let (source, destination) = (temp.path().join("source"), temp.path().join("destination"));
    fs::create_dir(&source).unwrap();
    fs::write(source.join("locked"), "locked").unwrap();
    fs::set_permissions(source.join("locked"), fs::Permissions::from_mode(0o000)).unwrap();
    fs::write(source.join("other"), "other").unwrap();
    let output = ferry(&[&contents(&source), &destination]);
    assert_eq!(
        output.status.code(),
        Some(23),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(fs::read(destination.join("other")).unwrap(), b"other");
}

#[test]
fn copies_symlinks_fifos_modes_and_directory_times() {
    use std::os::unix::fs::FileTypeExt;
    use std::time::{Duration, SystemTime};
    let temp = tempfile::tempdir().unwrap();
    let (source, destination) = (temp.path().join("source"), temp.path().join("destination"));
    fs::create_dir_all(source.join("dir")).unwrap();
    fs::write(source.join("dir/setuid"), "x").unwrap();
    fs::set_permissions(
        source.join("dir/setuid"),
        fs::Permissions::from_mode(0o4755),
    )
    .unwrap();
    symlink("dir/setuid", source.join("link")).unwrap();
    symlink("nowhere", source.join("dangling")).unwrap();
    assert!(
        Command::new("mkfifo")
            .arg(source.join("fifo"))
            .status()
            .unwrap()
            .success()
    );
    fs::set_permissions(source.join("dir"), fs::Permissions::from_mode(0o750)).unwrap();
    let old = SystemTime::UNIX_EPOCH + Duration::from_secs(1_500_000_000);
    fs::File::open(source.join("dir"))
        .unwrap()
        .set_modified(old)
        .unwrap();

    succeeds(ferry(&[&contents(&source), &destination]));
    assert_eq!(
        fs::read_link(destination.join("link")).unwrap(),
        Path::new("dir/setuid")
    );
    assert_eq!(
        fs::read_link(destination.join("dangling")).unwrap(),
        Path::new("nowhere")
    );
    assert!(
        fs::symlink_metadata(destination.join("fifo"))
            .unwrap()
            .file_type()
            .is_fifo()
    );
    let setuid = fs::metadata(destination.join("dir/setuid")).unwrap();
    assert_eq!(setuid.permissions().mode() & 0o7777, 0o4755);
    let directory = fs::metadata(destination.join("dir")).unwrap();
    assert_eq!(directory.permissions().mode() & 0o7777, 0o750);
    assert_eq!(directory.modified().unwrap(), old);

    let output = ferry(&[Path::new("--dry-run"), &contents(&source), &destination]);
    assert!(
        output.stdout.is_empty(),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
}

#[test]
fn permissions_alone_are_listed_and_fixed() {
    let temp = tempfile::tempdir().unwrap();
    let (source, destination) = (temp.path().join("source"), temp.path().join("destination"));
    fs::create_dir(&source).unwrap();
    fs::write(source.join("file"), "content").unwrap();
    succeeds(ferry(&[&contents(&source), &destination]));
    fs::set_permissions(destination.join("file"), fs::Permissions::from_mode(0o600)).unwrap();

    let output = ferry(&[Path::new("--dry-run"), &contents(&source), &destination]);
    assert_eq!(String::from_utf8_lossy(&output.stdout), "file\n");
    succeeds(ferry(&[&contents(&source), &destination]));
    let mode = fs::metadata(destination.join("file"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(
        mode & 0o777,
        fs::metadata(source.join("file"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777
    );
}

#[test]
fn an_interrupted_copy_leaves_no_temporary_files() {
    use std::io::Write;
    use std::os::unix::process::{CommandExt, ExitStatusExt};
    use std::time::{Duration, Instant};
    let temp = tempfile::tempdir().unwrap();
    let (source, destination) = (temp.path().join("source"), temp.path().join("destination"));
    fs::create_dir(&source).unwrap();
    // Large, and sent as it is, so that a fast machine is still writing it
    // when it is interrupted.
    let chunk: Vec<u8> = (0..1024 * 1024u32).map(|i| (i % 251) as u8).collect();
    let mut big = fs::File::create(source.join("big")).unwrap();
    for _ in 0..512 {
        big.write_all(&chunk).unwrap();
    }
    drop(big);

    // A group of its own, so that Ctrl-C can be sent to the client and its
    // server together, as a terminal sends it. Under a temporary name, as
    // where the filesystem makes no file without one: those are what an
    // interruption removes.
    let mut child = Command::new(env!("CARGO_BIN_EXE_ferry"))
        .args(["copy", "--no-compress"])
        .arg(contents(&source))
        .arg(&destination)
        .env("FERRY_TEST_FAIL", "unnamed")
        .process_group(0)
        .spawn()
        .unwrap();
    let temporary_exists = || {
        fs::read_dir(&destination)
            .map(|entries| {
                entries
                    .filter_map(Result::ok)
                    .any(|entry| entry.file_name().to_string_lossy().contains(".ferry-"))
            })
            .unwrap_or(false)
    };
    let started = Instant::now();
    let mut seen = false;
    while started.elapsed() < Duration::from_secs(20) {
        if temporary_exists() {
            seen = true;
            break;
        }
        if child.try_wait().unwrap().is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(
        seen,
        "the copy finished before it could be interrupted, or never began writing"
    );
    // SAFETY: sending a signal to the child's own process group.
    unsafe {
        libc::killpg(child.id() as libc::pid_t, libc::SIGINT);
    }
    let status = child.wait().unwrap();
    assert!(
        status.code() == Some(130) || status.signal() == Some(libc::SIGINT),
        "not ended by the interrupt: {status}"
    );
    // The client ends at once; its server removes its temporary files as it
    // ends, which a busy machine or a slow disk may take a while to do.
    let stopped = Instant::now();
    while temporary_exists() {
        assert!(
            stopped.elapsed() < Duration::from_secs(20),
            "a temporary file was left behind"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    // Run again, it completes the copy.
    succeeds(ferry(&[
        Path::new("--no-compress"),
        &contents(&source),
        &destination,
    ]));
    assert_eq!(
        fs::metadata(destination.join("big")).unwrap().len(),
        512 * 1024 * 1024
    );
    assert!(fs::read(destination.join("big")).unwrap() == fs::read(source.join("big")).unwrap());
}

/// A run interrupted while it works in directories its owner may not write
/// in, which it let itself into, gives them back the permissions they had,
/// once it has removed its temporary files from them: an extra one being
/// emptied too, and one reached only through another.
#[test]
fn an_interrupted_run_gives_directories_it_let_itself_into_their_permissions_back() {
    use std::os::unix::fs::PermissionsExt;
    use std::time::{Duration, Instant};
    if rustix::process::geteuid().is_root() {
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("source");
    let set = |path: &Path, mode| {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    };
    let mode = |path: &Path| fs::symlink_metadata(path).unwrap().permissions().mode() & 0o7777;
    let worked_in = ["a", "a/b"];
    for directory in worked_in {
        fs::create_dir_all(source.join(directory)).unwrap();
        for file in 0..1000 {
            fs::write(source.join(directory).join(format!("f{file}")), "x").unwrap();
        }
        set(&source.join(directory), 0o755);
    }
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut interrupted = 0;
    for round in 0..50 {
        let destination = temp.path().join(format!("destination-{round}"));
        let directories = ["a", "a/b", "old", "old/inner"].map(|path| destination.join(path));
        for directory in &directories {
            fs::create_dir_all(directory).unwrap();
        }
        for file in 0..300 {
            fs::write(directories[3].join(format!("g{file}")), "x").unwrap();
        }
        for directory in directories.iter().rev() {
            set(directory, 0o500);
        }
        let mut child = Command::new(env!("CARGO_BIN_EXE_ferry"))
            .args(["sync", "--no-ui"])
            .arg(contents(&source))
            .arg(&destination)
            .env("FERRY_TEST_FAIL", "unnamed")
            .spawn()
            .unwrap();
        while mode(&directories[0]) == 0o500 && child.try_wait().unwrap().is_none() {
            assert!(Instant::now() < deadline, "it never began");
            std::thread::sleep(Duration::from_millis(1));
        }
        std::thread::sleep(Duration::from_millis(round % 5 * 4));
        // SAFETY: sending a signal to the child.
        unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGINT) };
        // The client waits for its servers to end.
        let ended = child.wait().unwrap();
        // Finished, they have SOURCE's permissions, which are none of these.
        let left: Vec<String> = directories
            .iter()
            .filter(|path| path.symlink_metadata().is_ok())
            .filter(|path| mode(path) == 0o700)
            .map(|path| path.display().to_string())
            .collect();
        for directory in directories.iter().filter(|path| path.exists()) {
            set(directory, 0o700);
        }
        assert_eq!(left, Vec::<String>::new(), "round {round}: {ended}");
        assert_eq!(temporary_files(&destination), Vec::<String>::new());
        interrupted += u32::from(!ended.success());
        if interrupted == 5 {
            return;
        }
    }
    panic!("interrupted {interrupted} times only");
}

/// Interrupted, a copy exits with 130, though its server, which the same
/// Ctrl-C reaches, ends first, and the copy fails meanwhile: here the
/// thread that takes the signal waits 5 s, before it takes it, or once it
/// has, and the servers are killed, so that the copy sees them gone long
/// before the signal is done with.
#[cfg(target_os = "linux")]
#[test]
fn an_interrupted_copy_exits_as_interrupted_though_its_server_ends_first() {
    for stall in ["signals", "signal-taken"] {
        interrupted_as_its_servers_end(stall);
    }
}

/// A copy interrupted as its servers are killed, the thread that takes the
/// signal held up where `stall` says, exits with 130.
#[cfg(target_os = "linux")]
fn interrupted_as_its_servers_end(stall: &str) {
    use std::io::Write;
    use std::os::unix::process::ExitStatusExt;
    use std::time::{Duration, Instant};
    let temp = tempfile::tempdir().unwrap();
    let (source, destination) = (temp.path().join("source"), temp.path().join("destination"));
    fs::create_dir(&source).unwrap();
    let chunk: Vec<u8> = (0..1024 * 1024u32).map(|i| (i % 251) as u8).collect();
    let mut big = fs::File::create(source.join("big")).unwrap();
    // Large enough to be still writing as the servers are killed, though
    // they are at once.
    for _ in 0..256 {
        big.write_all(&chunk).unwrap();
    }
    drop(big);
    let mut child = Command::new(env!("CARGO_BIN_EXE_ferry"))
        .args(["copy", "--no-compress"])
        .arg(contents(&source))
        .arg(&destination)
        .env("FERRY_TEST_FAIL", "unnamed")
        .env("FERRY_TEST_STALL", stall)
        .spawn()
        .unwrap();
    let writing = || {
        fs::read_dir(&destination).is_ok_and(|entries| {
            entries
                .filter_map(Result::ok)
                .any(|entry| entry.file_name().to_string_lossy().contains(".ferry-"))
        })
    };
    let started = Instant::now();
    while !writing() {
        assert!(
            started.elapsed() < Duration::from_secs(20) && child.try_wait().unwrap().is_none(),
            "the copy finished before it could be interrupted, or never began writing"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    let servers: Vec<i32> = fs::read_dir(format!("/proc/{}/task", child.id()))
        .unwrap()
        .filter_map(Result::ok)
        .filter_map(|task| fs::read_to_string(task.path().join("children")).ok())
        .flat_map(|children| {
            children
                .split_whitespace()
                .map(|id| id.parse().unwrap())
                .collect::<Vec<i32>>()
        })
        .collect();
    assert!(!servers.is_empty(), "no server");
    // SAFETY: signals sent to the child, and to its own children.
    unsafe {
        libc::kill(child.id() as libc::pid_t, libc::SIGINT);
        for server in servers {
            libc::kill(server, libc::SIGKILL);
        }
    }
    let status = child.wait().unwrap();
    assert!(
        status.code() == Some(130) || status.signal() == Some(libc::SIGINT),
        "not ended by the interrupt, held up as {stall}: {status}"
    );
}

/// The servers of a copy on this machine, once both have started: the
/// client's children.
#[cfg(target_os = "linux")]
fn servers_of(client: u32) -> Vec<i32> {
    use std::time::{Duration, Instant};
    let started = Instant::now();
    // A child that runs `ferry server`: one forked, but not yet run it, is
    // still the copy, and stopped then would never run it, nor be known to
    // the copy to end.
    let serving = |pid: &i32| {
        fs::read(format!("/proc/{pid}/cmdline")).is_ok_and(|cmdline| {
            cmdline
                .split(|&byte| byte == 0)
                .any(|word| word == b"server")
        })
    };
    loop {
        let servers: Vec<i32> = fs::read_dir(format!("/proc/{client}/task"))
            .unwrap()
            .filter_map(Result::ok)
            .filter_map(|task| fs::read_to_string(task.path().join("children")).ok())
            .flat_map(|children| {
                children
                    .split_whitespace()
                    .map(|id| id.parse().unwrap())
                    .collect::<Vec<i32>>()
            })
            .filter(serving)
            .collect();
        if servers.len() >= 2 {
            return servers;
        }
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "the servers never started"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Whether the process `pid` is gone, or no more than a zombie.
#[cfg(target_os = "linux")]
fn gone(pid: i32) -> bool {
    match fs::read_to_string(format!("/proc/{pid}/stat")) {
        Err(_) => true,
        Ok(stat) => stat
            .rsplit_once(')')
            .is_some_and(|(_, rest)| rest.trim_start().starts_with(['Z', 'X'])),
    }
}

/// A copy on this machine whose servers are stopped, as by SIGSTOP, so
/// that a SIGTERM cannot end them: the copy, and its servers.
#[cfg(target_os = "linux")]
fn a_copy_with_its_servers_stopped(temp: &Path) -> (std::process::Child, Vec<i32>) {
    let (source, destination) = (temp.join("source"), temp.join("destination"));
    fs::create_dir_all(&source).unwrap();
    for i in 0..20 {
        fs::write(source.join(format!("f{i:02}")), vec![b'x'; 10_000]).unwrap();
    }
    let child = Command::new(env!("CARGO_BIN_EXE_ferry"))
        .args(["copy", "--no-ui"])
        .arg(contents(&source))
        .arg(&destination)
        // Its writers wait as they start, for the servers to be stopped.
        .env("FERRY_TEST_STALL", "writer")
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let servers = servers_of(child.id());
    for server in &servers {
        // SAFETY: a signal to a child of the copy's.
        unsafe { libc::kill(*server, libc::SIGSTOP) };
    }
    (child, servers)
}

/// A second Ctrl-C within 3 s of the first stops the copy at once: what it
/// started is killed, and it exits as interrupted, though its servers, being
/// stopped, never ended as told.
#[cfg(target_os = "linux")]
#[test]
fn a_second_ctrl_c_soon_after_the_first_stops_the_copy_at_once() {
    use std::time::{Duration, Instant};
    let temp = tempfile::tempdir().unwrap();
    let (child, servers) = a_copy_with_its_servers_stopped(temp.path());
    let client = child.id() as libc::pid_t;
    // SAFETY: signals to the copy.
    unsafe { libc::kill(client, libc::SIGINT) };
    std::thread::sleep(Duration::from_millis(500));
    let second = Instant::now();
    // SAFETY: as above.
    unsafe { libc::kill(client, libc::SIGINT) };
    let output = child.wait_with_output().unwrap();
    assert!(
        second.elapsed() < Duration::from_secs(3),
        "{:?}",
        second.elapsed()
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(130), "{stderr}");
    assert!(stderr.contains("press Ctrl-C again within 3 s"), "{stderr}");
    let killed = Instant::now();
    while !servers.iter().all(|server| gone(*server)) {
        assert!(
            killed.elapsed() < Duration::from_secs(10),
            "a server stayed"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A Ctrl-C more than 3 s after the first forces nothing: it says again
/// what the copy waits for, and the copy ends once its servers do.
#[cfg(target_os = "linux")]
#[test]
fn a_ctrl_c_after_the_window_says_again_what_the_copy_waits_for() {
    use std::time::Duration;
    let temp = tempfile::tempdir().unwrap();
    let (mut child, servers) = a_copy_with_its_servers_stopped(temp.path());
    let client = child.id() as libc::pid_t;
    // SAFETY: signals to the copy, and its servers.
    unsafe { libc::kill(client, libc::SIGINT) };
    std::thread::sleep(Duration::from_millis(3500));
    unsafe { libc::kill(client, libc::SIGINT) };
    std::thread::sleep(Duration::from_millis(500));
    assert!(child.try_wait().unwrap().is_none(), "the copy was forced");
    for server in &servers {
        unsafe { libc::kill(*server, libc::SIGCONT) };
    }
    let output = child.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(130), "{stderr}");
    assert!(stderr.matches("waiting for").count() >= 2, "{stderr}");
    assert!(stderr.contains("was stopped"), "{stderr}");
}

/// A temporary directory where a file may be made without a name: beside
/// the build, where the system's may make none, as a container's overlay
/// may not. `None` where it makes none either, for the test to say so.
#[cfg(target_os = "linux")]
fn unnamed_tempdir() -> Option<tempfile::TempDir> {
    use std::os::unix::fs::OpenOptionsExt;
    let temp = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let made = fs::OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_TMPFILE)
        .open(temp.path());
    if made.is_err() {
        eprintln!("this filesystem makes no file without a name: not tested");
        return None;
    }
    Some(temp)
}

/// Names under `path` that a temporary file has, at any depth.
fn temporaries(path: &Path) -> Vec<String> {
    let mut found = Vec::new();
    let Ok(entries) = fs::read_dir(path) else {
        return found;
    };
    for entry in entries.filter_map(Result::ok) {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.contains(".ferry-") {
            found.push(name);
        } else if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            found.extend(temporaries(&entry.path()));
        }
    }
    found
}

/// The Destination's server, killed with no chance to clean up while it
/// writes a file, leaves no temporary file behind: on Linux, a file is
/// written without a name, and goes with the process.
#[cfg(target_os = "linux")]
#[test]
fn a_destination_killed_while_writing_leaves_no_temporary_files() {
    use std::io::Write;
    use std::time::{Duration, Instant};
    let Some(temp) = unnamed_tempdir() else {
        return;
    };
    let (source, destination) = (temp.path().join("source"), temp.path().join("destination"));
    fs::create_dir_all(source.join("small")).unwrap();
    for i in 0..200 {
        fs::write(source.join(format!("small/f{i:03}")), vec![b'x'; 5000]).unwrap();
    }
    // Large, and sent as it is, so that it is still being written.
    let chunk: Vec<u8> = (0..1024 * 1024u32).map(|i| (i % 251) as u8).collect();
    let mut big = fs::File::create(source.join("big")).unwrap();
    for _ in 0..512 {
        big.write_all(&chunk).unwrap();
    }
    drop(big);

    let mut child = Command::new(env!("CARGO_BIN_EXE_ferry"))
        .args(["copy", "--no-ui", "--no-compress"])
        .arg(contents(&source))
        .arg(&destination)
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    // The server that holds a file without a name open in the destination:
    // the Destination's, writing it.
    let client = child.id();
    let writing = || -> Option<u32> {
        let children = fs::read_to_string(format!("/proc/{client}/task/{client}/children")).ok()?;
        children.split_whitespace().find_map(|pid| {
            let fds = fs::read_dir(format!("/proc/{pid}/fd")).ok()?;
            fds.filter_map(Result::ok)
                .filter_map(|fd| fs::read_link(fd.path()).ok())
                .any(|target| {
                    target.starts_with(&destination)
                        && target.to_string_lossy().ends_with("(deleted)")
                })
                .then(|| pid.parse().ok())?
        })
    };
    let started = Instant::now();
    let server = loop {
        if let Some(server) = writing() {
            break server;
        }
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "the Destination never began writing a file without a name"
        );
        assert!(
            child.try_wait().unwrap().is_none(),
            "the copy finished before its server could be killed"
        );
        std::thread::sleep(Duration::from_millis(5));
    };
    // SAFETY: sending a signal to the child's own server.
    unsafe {
        libc::kill(server as libc::pid_t, libc::SIGKILL);
    }
    let status = child.wait().unwrap();
    assert!(!status.success(), "the copy succeeded without its server");
    assert_eq!(temporaries(&destination), Vec::<String>::new());
    assert!(!destination.join("big").exists());
}

/// Where no file can be made without a name, as on macOS or NFS, files are
/// made under a temporary name instead: copied, and replaced, as well.
#[test]
fn files_under_a_temporary_name_are_copied_and_replaced() {
    let temp = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let (source, destination) = (temp.path().join("source"), temp.path().join("destination"));
    fs::create_dir_all(source.join("dir")).unwrap();
    fs::write(source.join("top"), "top").unwrap();
    fs::write(source.join("dir/deep"), "deep").unwrap();
    let (status, stderr) = ferry_with(
        "FERRY_TEST_FAIL",
        "unnamed",
        &[&contents(&source), &destination],
    );
    assert!(status.success(), "{stderr}");
    fs::write(source.join("top"), "top, changed").unwrap();
    let (status, stderr) = ferry_with(
        "FERRY_TEST_FAIL",
        "unnamed",
        &[&contents(&source), &destination],
    );
    assert!(status.success(), "{stderr}");
    assert_eq!(fs::read(destination.join("top")).unwrap(), b"top, changed");
    assert_eq!(fs::read(destination.join("dir/deep")).unwrap(), b"deep");
    assert_eq!(temporaries(&destination), Vec::<String>::new());
}

/// Files without a name, where the filesystem makes them, take their names
/// where nothing had them, and replace what did.
#[cfg(target_os = "linux")]
#[test]
fn files_without_a_name_are_copied_and_replaced() {
    let Some(temp) = unnamed_tempdir() else {
        return;
    };
    let (source, destination) = (temp.path().join("source"), temp.path().join("destination"));
    fs::create_dir_all(source.join("dir")).unwrap();
    fs::write(source.join("top"), "top").unwrap();
    fs::write(source.join("dir/deep"), "deep").unwrap();
    succeeds(ferry(&[&contents(&source), &destination]));
    fs::write(source.join("top"), "top, changed").unwrap();
    succeeds(ferry(&[&contents(&source), &destination]));
    assert_eq!(fs::read(destination.join("top")).unwrap(), b"top, changed");
    assert_eq!(fs::read(destination.join("dir/deep")).unwrap(), b"deep");
    assert_eq!(temporaries(&destination), Vec::<String>::new());
}

/// `--fsync` is not built: it is refused, as a wrong command line is, and
/// nothing is made, rather than taken and the copy left unsynced.
#[test]
fn fsync_is_refused() {
    let temp = tempfile::tempdir().unwrap();
    fs::write(temp.path().join("file"), "content").unwrap();
    let copy = temp.path().join("copy");
    let output = ferry(&[Path::new("--fsync"), &temp.path().join("file"), &copy]);
    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("--fsync is not built yet"), "{stderr}");
    assert!(!copy.exists());
}

/// `--no-fsync` does nothing, as nothing is fsynced, and is taken, so that a
/// command line written for Ferry 0.16 or before, which synced unless given
/// it, still runs.
#[test]
fn no_fsync_is_taken_and_does_nothing() {
    let temp = tempfile::tempdir().unwrap();
    fs::write(temp.path().join("file"), "content").unwrap();
    let copy = temp.path().join("copy");
    succeeds(ferry(&[
        Path::new("--no-fsync"),
        &temp.path().join("file"),
        &copy,
    ]));
    assert_eq!(fs::read(&copy).unwrap(), b"content");
}

#[test]
fn copies_without_compression() {
    let temp = tempfile::tempdir().unwrap();
    let content: Vec<u8> = (0..5_000_000u32).map(|i| (i % 7) as u8).collect();
    fs::write(temp.path().join("file"), &content).unwrap();
    succeeds(ferry(&[
        Path::new("--no-compress"),
        &temp.path().join("file"),
        &temp.path().join("copy"),
    ]));
    assert_eq!(fs::read(temp.path().join("copy")).unwrap(), content);
}

/// Where the data is compressed, as asked here, so is the manifest, as one
/// stream: many small directories, each sent in parts of two entries, with
/// a symlink, an empty directory and an empty file in each, arrive whole,
/// and a second run, compressed too, finds nothing to do.
#[test]
fn a_compressed_manifest_arrives_whole() {
    let temp = tempfile::tempdir().unwrap();
    let (source, destination) = (temp.path().join("source"), temp.path().join("destination"));
    for directory in 0..50 {
        let at = source.join(format!("d{directory:02}"));
        fs::create_dir_all(at.join("empty")).unwrap();
        for file in 0..5 {
            fs::write(at.join(format!("f{file}")), format!("{directory} {file}")).unwrap();
        }
        fs::write(at.join("nothing"), "").unwrap();
        symlink(format!("f{}", directory % 5), at.join("link")).unwrap();
    }
    let compressed = |extra: &[&Path]| {
        let mut arguments = vec![
            Path::new("--compress-level"),
            Path::new("1"),
            Path::new("--batch-entries"),
            Path::new("2"),
        ];
        arguments.extend_from_slice(extra);
        let from = contents(&source);
        arguments.extend([from.as_path(), destination.as_path()]);
        ferry(&arguments)
    };
    succeeds(compressed(&[]));
    assert_eq!(paths(&destination), paths(&source));
    for directory in [0, 17, 49] {
        let at = destination.join(format!("d{directory:02}"));
        assert_eq!(
            fs::read_to_string(at.join("f3")).unwrap(),
            format!("{directory} 3")
        );
        assert_eq!(
            fs::read_link(at.join("link")).unwrap(),
            Path::new(&format!("f{}", directory % 5))
        );
    }
    let output = compressed(&[Path::new("--dry-run")]);
    assert!(output.status.success());
    assert!(
        output.stdout.is_empty(),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
}

#[test]
fn a_compression_level_out_of_range_is_refused() {
    let temp = tempfile::tempdir().unwrap();
    let output = ferry(&[
        Path::new("--compress-level"),
        Path::new("20"),
        temp.path(),
        &temp.path().join("copy"),
    ]);
    assert!(!output.status.success());
    let output = ferry(&[
        Path::new("--compress-level"),
        Path::new("5"),
        Path::new("--no-compress"),
        temp.path(),
        &temp.path().join("copy"),
    ]);
    assert!(!output.status.success());
}

#[test]
fn progress_is_shown_when_asked_and_not_otherwise() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("source");
    fs::create_dir(&source).unwrap();
    for i in 0..3 {
        fs::write(source.join(format!("f{i}")), "content").unwrap();
    }
    // Standard error is not a terminal here, so nothing is shown.
    let quiet = ferry(&[&contents(&source), &temp.path().join("quiet")]);
    assert!(quiet.status.success());
    assert!(
        quiet.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&quiet.stderr)
    );

    let shown = ferry(&[
        Path::new("--progress"),
        &contents(&source),
        &temp.path().join("shown"),
    ]);
    assert!(shown.status.success());
    let stderr = String::from_utf8_lossy(&shown.stderr);
    assert!(
        stderr.contains("   compared  4 entries\n   sent      3 files · 21 B · "),
        "{stderr}"
    );
}

/// What a transfer came to is said last, as rsync's last lines say it: the
/// warnings, then where the time went, then the summary, then what could not
/// be read.
#[test]
fn the_summary_comes_after_the_warnings_and_before_what_could_not_be_read() {
    if rustix::process::geteuid().is_root() {
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let (source, destination) = (temp.path().join("source"), temp.path().join("destination"));
    fs::create_dir(&source).unwrap();
    fs::write(source.join("locked"), "locked").unwrap();
    fs::set_permissions(source.join("locked"), fs::Permissions::from_mode(0o000)).unwrap();
    fs::write(source.join("other"), "other").unwrap();
    let output = ferry(&[
        Path::new("--progress"),
        Path::new("--profile"),
        &contents(&source),
        &destination,
    ]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(23), "{stderr}");
    let at = |said: &str| {
        stderr
            .find(said)
            .unwrap_or_else(|| panic!("no {said:?} in {stderr}"))
    };
    let order = [
        at("cannot read locked"),
        at("ferry: where the time went"),
        at(" ⚠ done "),
        at("1 path in"),
    ];
    assert!(order.is_sorted(), "{stderr}");
}

/// Every path under `root`, relative and sorted.
fn paths(root: &Path) -> Vec<String> {
    let mut found = Vec::new();
    let mut waiting = vec![root.to_path_buf()];
    while let Some(directory) = waiting.pop() {
        for entry in fs::read_dir(&directory).unwrap() {
            let path = entry.unwrap().path();
            found.push(
                path.strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned(),
            );
            if fs::symlink_metadata(&path).unwrap().is_dir() {
                waiting.push(path);
            }
        }
    }
    found.sort();
    found
}

fn fails_with(output: &Output, message: &str) {
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains(message), "{stderr}");
}

/// A file onto a directory goes into it, unasked, as rsync puts it, with a
/// trailing slash or without one. What the directory had stays.
#[test]
fn a_file_onto_a_directory_goes_into_it() {
    let temp = tempfile::tempdir().unwrap();
    let (source, destination) = (temp.path().join("file.txt"), temp.path().join("directory"));
    fs::write(&source, "file").unwrap();
    fs::create_dir_all(destination.join("sub")).unwrap();
    fs::write(destination.join("sub/precious"), "precious").unwrap();

    succeeds(ferry(&[&source, &destination]));
    assert_eq!(paths(&destination), ["file.txt", "sub", "sub/precious"]);
    assert_eq!(fs::read(destination.join("file.txt")).unwrap(), b"file");

    fs::write(&source, "again").unwrap();
    let mut slashed = destination.clone().into_os_string();
    slashed.push("/");
    succeeds(ferry(&[&source, Path::new(&slashed)]));
    assert_eq!(paths(&destination), ["file.txt", "sub", "sub/precious"]);
    assert_eq!(fs::read(destination.join("file.txt")).unwrap(), b"again");
}

/// A trailing slash says DESTINATION is a directory, as rsync's does: a
/// file copied onto `new/`, where there is nothing, makes the directory
/// `new`, and goes into it; onto a file, it is refused, and the file kept.
#[test]
fn a_trailing_slash_on_a_destination_makes_it_a_directory() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("file.txt");
    fs::write(&source, "file").unwrap();

    succeeds(ferry(&[&source, &temp.path().join("new/")]));
    assert_eq!(fs::read(temp.path().join("new/file.txt")).unwrap(), b"file");

    let other = temp.path().join("other");
    fs::write(&other, "precious").unwrap();
    fails_with(
        &ferry(&[&source, &temp.path().join("other/")]),
        "other/ is not a directory",
    );
    assert_eq!(fs::read(&other).unwrap(), b"precious");
}

/// Where the file would go inside is a directory itself, it is as a
/// directory in the way in the tree, as rsync's is: one with anything in it
/// fails the file, and is kept; an empty one is replaced.
#[test]
fn a_file_into_a_directory_replaces_only_an_empty_directory_there() {
    let temp = tempfile::tempdir().unwrap();
    let (source, destination) = (temp.path().join("file.txt"), temp.path().join("directory"));
    fs::write(&source, "file").unwrap();
    fs::create_dir_all(destination.join("file.txt")).unwrap();
    fs::write(destination.join("file.txt/precious"), "precious").unwrap();

    let output = ferry(&[&source, &destination]);
    assert_eq!(output.status.code(), Some(23));
    assert_eq!(paths(&destination), ["file.txt", "file.txt/precious"]);

    fs::remove_file(destination.join("file.txt/precious")).unwrap();
    succeeds(ferry(&[&source, &destination]));
    assert_eq!(fs::read(destination.join("file.txt")).unwrap(), b"file");
}

/// A directory onto a file is refused, and the file kept.
#[test]
fn a_directory_onto_a_file_is_refused() {
    let temp = tempfile::tempdir().unwrap();
    let (source, destination) = (temp.path().join("directory"), temp.path().join("file"));
    fs::create_dir(&source).unwrap();
    fs::write(source.join("inside"), "inside").unwrap();
    fs::write(&destination, "precious").unwrap();
    fails_with(
        &ferry(&[&contents(&source), &destination]),
        "file is not a directory, and",
    );
    assert_eq!(fs::read(&destination).unwrap(), b"precious");
}

/// Each directory gets its own mtime and permissions, whatever is made in it
/// and under it after its own parts came, and however the parts and the
/// files to send are paced: it is finished once nothing more is made in it.
#[test]
fn each_directory_is_finished_with_its_own_mtime_and_mode() {
    use std::os::unix::fs::MetadataExt;
    use std::time::{Duration, SystemTime};
    let temp = tempfile::tempdir().unwrap();
    let (source, destination) = (temp.path().join("source"), temp.path().join("destination"));
    let directories = [
        "a", "a/b", "a/b/c", "a/b/c/d", "a/e", "f", "f/many", "g-empty",
    ];
    for (index, directory) in directories.iter().enumerate() {
        fs::create_dir_all(source.join(directory)).unwrap();
        if !directory.ends_with("empty") {
            for file in 0..(if directory.ends_with("many") { 25 } else { 3 }) {
                fs::write(
                    source.join(directory).join(format!("f{file:02}")),
                    format!("{index}"),
                )
                .unwrap();
            }
        }
    }
    // Deepest first, so that setting one does not change its parent's.
    let mode = |index: usize| [0o755, 0o750, 0o705, 0o555][index % 4];
    let mtime = |index: usize| {
        SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000 + 7_777 * index as u64)
    };
    for (index, directory) in directories.iter().enumerate().rev() {
        let path = source.join(directory);
        fs::set_permissions(&path, fs::Permissions::from_mode(mode(index))).unwrap();
        fs::File::open(&path)
            .unwrap()
            .set_modified(mtime(index))
            .unwrap();
    }

    let output = ferry(&[
        Path::new("--batch-entries=4"),
        Path::new("--backlog-files=2"),
        &contents(&source),
        &destination,
    ]);
    // What each directory got, before its permissions are put back so that
    // the trees can be removed.
    let got: Vec<Option<(u32, SystemTime)>> = directories
        .iter()
        .map(|directory| {
            let metadata = fs::metadata(destination.join(directory)).ok()?;
            Some((metadata.mode() & 0o777, metadata.modified().unwrap()))
        })
        .collect();
    for directory in directories {
        for side in [&source, &destination] {
            let _ = fs::set_permissions(side.join(directory), fs::Permissions::from_mode(0o755));
        }
    }
    succeeds(output);
    for (index, directory) in directories.iter().enumerate() {
        assert_eq!(got[index], Some((mode(index), mtime(index))), "{directory}");
    }
}

#[test]
fn copying_into_itself_is_refused() {
    let temp = tempfile::tempdir().unwrap();
    let a = temp.path().join("a");
    fs::create_dir_all(a.join("sub")).unwrap();
    fs::write(a.join("sub/f2"), "two").unwrap();
    let before = paths(&a);
    fails_with(
        &ferry(&[&contents(&a), &a.join("sub")]),
        "copy the Source into itself",
    );
    fails_with(
        &ferry(&[&contents(&a.join("sub")), &a]),
        "write into the Source as it is read",
    );
    // Without a trailing slash, `sub` would go where it is.
    fails_with(
        &ferry(&[&a.join("sub"), &a]),
        "the Source: there is nothing to copy",
    );
    assert_eq!(paths(&a), before);
}

/// Runs `ferry copy` with its soft limit on open files lowered to `soft`,
/// and its hard limit too where `hard` is given.
fn ferry_with_open_files(soft: u64, hard: Option<u64>, args: &[&Path]) -> Output {
    use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};
    use std::os::unix::process::CommandExt;
    let mut command = Command::new(env!("CARGO_BIN_EXE_ferry"));
    command.arg("copy").args(args);
    // SAFETY: only `getrlimit` and `setrlimit`, system calls, run between
    // fork and exec.
    unsafe {
        command.pre_exec(move || {
            let maximum = hard.or(getrlimit(Resource::Nofile).maximum);
            setrlimit(
                Resource::Nofile,
                Rlimit {
                    current: Some(soft),
                    maximum,
                },
            )?;
            Ok(())
        });
    }
    command.output().unwrap()
}

/// Many small files are copied where few may be open at once, as on macOS by
/// default: with the soft limit low, Ferry raises it; with the hard limit low
/// too, it renames them in smaller batches, each holding fewer open.
#[test]
fn many_small_files_copy_under_a_low_open_file_limit() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("source");
    fs::create_dir(&source).unwrap();
    for index in 0..2000 {
        fs::write(source.join(format!("f{index:04}")), [b'x'; 100]).unwrap();
    }
    for (variant, hard) in [("soft", None), ("hard", Some(256))] {
        let destination = temp.path().join(variant);
        let output = ferry_with_open_files(256, hard, &[&contents(&source), &destination]);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{variant}: {stderr}");
        let names: Vec<String> = fs::read_dir(&destination)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names.len(), 2000, "{variant}");
        assert!(
            names.iter().all(|name| !name.contains(".ferry-")),
            "{variant}"
        );
        // Warned only where it could not be raised.
        let warned = stderr.contains("warning: at most 256 files may be open at once");
        assert_eq!(warned, hard.is_some(), "{variant}: {stderr}");
    }
}

/// A deep tree is scanned whole where few files may be open at once: with
/// the soft limit low, Ferry raises it; with the hard limit low too, the
/// scan holds only so many directories open on the way down.
#[test]
fn a_deep_tree_is_scanned_under_a_low_open_file_limit() {
    let temp = tempfile::tempdir().unwrap();
    for (variant, depth, soft, hard) in [("soft", 300, 128, None), ("hard", 400, 256, Some(256))] {
        let source = temp.path().join(variant);
        // Each level has a sibling, still to list while the one before it is
        // gone into.
        let mut level = source.clone();
        for _ in 0..depth {
            fs::create_dir_all(level.join("z")).unwrap();
            level.push("a");
        }
        fs::create_dir(&level).unwrap();
        let destination = temp.path().join(format!("{variant}-copy"));
        let output =
            ferry_with_open_files(soft, hard, &[Path::new("--dry-run"), &source, &destination]);
        assert!(
            output.status.success(),
            "{variant}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        // Every directory is listed, the deepest too.
        let listed = String::from_utf8_lossy(&output.stdout);
        let deepest = "a/".repeat(depth - 1) + "a/";
        assert!(
            listed.lines().any(|line| line.ends_with(&deepest)),
            "{variant}: the deepest directory is not listed"
        );
    }
}

/// Runs `ferry copy` with `variable` set to `value`, for 30 s at most, and
/// returns its status and standard error.
fn ferry_with(variable: &str, value: &str, args: &[&Path]) -> (std::process::ExitStatus, String) {
    use std::io::Read;
    let mut child = Command::new(env!("CARGO_BIN_EXE_ferry"))
        .arg("copy")
        .arg("--no-ui")
        .args(args)
        .env(variable, value)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let started = std::time::Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if started.elapsed() > std::time::Duration::from_secs(30) {
            let _ = child.kill();
            panic!("{variable}={value}: still running after 30 s");
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    let mut stderr = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    (status, stderr)
}

/// The names in a tree that are temporary files.
fn temporary_files(root: &Path) -> Vec<String> {
    let mut found = Vec::new();
    let mut waiting = vec![root.to_path_buf()];
    while let Some(directory) = waiting.pop() {
        let Ok(entries) = fs::read_dir(&directory) else {
            continue;
        };
        for entry in entries {
            let entry = entry.unwrap();
            let name = entry.file_name().to_string_lossy().into_owned();
            if entry.file_type().unwrap().is_dir() {
                waiting.push(entry.path());
            } else if name.contains(".ferry-") {
                found.push(name);
            }
        }
    }
    found
}

/// A tree with files enough for every stage to run.
fn many_files(root: &Path) {
    for directory in 0..20 {
        let directory = root.join(format!("d{directory:02}"));
        fs::create_dir_all(&directory).unwrap();
        for file in 0..50 {
            fs::write(directory.join(format!("f{file:02}")), vec![b'x'; 5000]).unwrap();
        }
    }
}

/// A panic in any stage, on either side, ends the transfer at once with an
/// internal error, said by its role, and leaves no temporary file: it is a
/// bug, not a failure to go on from, nor a hang.
#[test]
fn a_panic_is_an_internal_error_that_ends_the_transfer() {
    for role in [
        "stat",
        "reader",
        "data sender",
        "check",
        "writer",
        "apply",
        "make",
        "delete",
        "finish",
        "receive",
        "answers",
    ] {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        many_files(&source);
        let destination = temp.path().join("destination");
        let (status, stderr) = ferry_with(
            "FERRY_TEST_PANIC",
            role,
            &[&contents(&source), &destination],
        );
        assert_eq!(status.code(), Some(101), "{role}: {stderr}");
        assert!(
            stderr.contains(&format!("ferry: internal error in {role}:")),
            "{role}: {stderr}"
        );
        assert_eq!(
            temporary_files(&destination),
            Vec::<String>::new(),
            "{role}"
        );
    }
}

/// A panic in the decider as it goes, its executors at work, ends the
/// transfer at once with an internal error, as one at its start does, and
/// leaves no temporary file.
#[test]
fn a_panic_in_the_decider_as_it_goes_ends_the_transfer() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("source");
    many_files(&source);
    let destination = temp.path().join("destination");
    let (status, stderr) = ferry_with(
        "FERRY_TEST_PANIC",
        "decide",
        &[&contents(&source), &destination],
    );
    assert_eq!(status.code(), Some(101), "{stderr}");
    assert!(
        stderr.contains("ferry: internal error in apply:"),
        "{stderr}"
    );
    assert_eq!(temporary_files(&destination), Vec::<String>::new());
}

/// A file a writer fails to write fails alone, as the Destination's applier
/// says, and leaves nothing; what else there is, here its directory, is
/// made.
#[test]
fn a_file_that_fails_to_be_written_fails_alone() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("source");
    fs::create_dir_all(source.join("d")).unwrap();
    fs::write(source.join("d/f"), "f").unwrap();
    fs::write(source.join("g"), "g").unwrap();
    let destination = temp.path().join("destination");
    let (status, stderr) = ferry_with(
        "FERRY_TEST_FAIL",
        "write",
        &[&contents(&source), &destination],
    );
    // A partial transfer, as rsync's.
    assert_eq!(status.code(), Some(23), "{stderr}");
    assert!(
        stderr.contains("cannot copy d/f: a failure put in for a test, at write"),
        "{stderr}"
    );
    assert!(stderr.contains("2 entries could not be copied"), "{stderr}");
    assert!(destination.join("d").is_dir());
    assert!(!destination.join("d/f").exists());
    assert!(!destination.join("g").exists());
    assert_eq!(temporary_files(&destination), Vec::<String>::new());
}

/// A file whose closing fails, as on NFS, where closing it is where the
/// server tells an error writing it back, fails alone, as rsync checks it,
/// and does not take its name: nothing of it is left.
#[test]
fn a_file_that_fails_to_be_closed_fails_alone() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("source");
    fs::create_dir_all(source.join("d")).unwrap();
    fs::write(source.join("d/f"), "f").unwrap();
    fs::write(source.join("g"), "g").unwrap();
    let destination = temp.path().join("destination");
    let (status, stderr) = ferry_with(
        "FERRY_TEST_FAIL",
        "close",
        &[&contents(&source), &destination],
    );
    assert_eq!(status.code(), Some(23), "{stderr}");
    assert!(
        stderr.contains("cannot copy d/f: a failure put in for a test, at close"),
        "{stderr}"
    );
    assert!(stderr.contains("2 entries could not be copied"), "{stderr}");
    assert!(destination.join("d").is_dir());
    assert!(!destination.join("d/f").exists());
    assert!(!destination.join("g").exists());
    assert_eq!(temporary_files(&destination), Vec::<String>::new());
}

/// A record of the data that fails to be encoded fails the transfer, said
/// as it failed, not as what followed from it.
#[test]
fn a_record_that_fails_to_be_encoded_fails_the_transfer() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("source");
    many_files(&source);
    let destination = temp.path().join("destination");
    let (status, stderr) = ferry_with(
        "FERRY_TEST_FAIL",
        "data-encode",
        &[&contents(&source), &destination],
    );
    assert_eq!(status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("a failure put in for a test, at data-encode"),
        "{stderr}"
    );
    assert!(!stderr.contains("stopped"), "{stderr}");
    assert_eq!(temporary_files(&destination), Vec::<String>::new());
}

/// A server's panic as it prepares, before the transfer starts, is an
/// internal error, as one after: the client exits with 101.
#[test]
fn a_panic_in_a_server_as_it_prepares_is_an_internal_error() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("source");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("f"), "f").unwrap();
    let destination = temp.path().join("destination");
    let (status, stderr) = ferry_with(
        "FERRY_TEST_PANIC",
        "welcome",
        &[&contents(&source), &destination],
    );
    assert_eq!(status.code(), Some(101), "{stderr}");
    assert!(stderr.contains("internal error"), "{stderr}");
}

/// A panic in a thread of the client, as its display's, is an internal
/// error said by the thread's role, as a server's is, though the client is
/// not profiled.
#[test]
fn a_panic_in_the_client_says_its_role() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("source");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("f"), "f").unwrap();
    let destination = temp.path().join("destination");
    let (status, stderr) = ferry_with(
        "FERRY_TEST_PANIC",
        "display",
        &[&contents(&source), &destination],
    );
    assert_eq!(status.code(), Some(101), "{stderr}");
    assert!(
        stderr.contains("ferry: internal error in display:"),
        "{stderr}"
    );
}

/// A DESTINATION whose directory does not exist is said so, by name, for a
/// file and for a directory, and nothing is copied.
#[test]
fn a_missing_parent_is_named() {
    let temp = tempfile::tempdir().unwrap();
    fs::write(temp.path().join("file"), "x").unwrap();
    fs::create_dir(temp.path().join("dir")).unwrap();
    for (source, name) in [("file", "x"), ("dir", "y")] {
        let destination = temp.path().join("missing/deep").join(name);
        let output = ferry(&[&temp.path().join(source), &destination]);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{stderr}");
        assert!(stderr.contains("missing/deep, where"), "{stderr}");
        assert!(stderr.contains("does not exist"), "{stderr}");
        assert!(!stderr.contains("cannot copy ."), "{stderr}");
        assert!(!temp.path().join("missing").exists());
    }
}

/// A SOURCE that cannot be read, one missing, or a file named with a
/// trailing slash, exits with 23, as rsync's does, and nothing is made, nor,
/// by sync, deleted.
#[test]
fn a_source_that_cannot_be_read_exits_with_23_and_changes_nothing() {
    let temp = tempfile::tempdir().unwrap();
    fs::write(temp.path().join("file"), "x").unwrap();
    let kept = temp.path().join("kept");
    fs::create_dir(&kept).unwrap();
    fs::write(kept.join("extra"), "e").unwrap();
    for source in ["missing", "missing/", "file/"] {
        for command in ["copy", "sync"] {
            for destination in [temp.path().join("made/"), kept.clone()] {
                let output = Command::new(env!("CARGO_BIN_EXE_ferry"))
                    .args([command, "--no-ui"])
                    .arg(format!("{}/{source}", temp.path().display()))
                    .arg(&destination)
                    .output()
                    .unwrap();
                let stderr = String::from_utf8_lossy(&output.stderr);
                assert_eq!(output.status.code(), Some(23), "{source} {stderr}");
                assert!(stderr.contains("the source"), "{stderr}");
            }
        }
    }
    assert!(!temp.path().join("made").exists());
    assert!(kept.join("extra").exists());
}

/// What could not be read, or copied, is said by its path from the
/// transfer's root, as a dry run lists it, and as rsync says what its
/// receiver could not do: SOURCE without a trailing slash by its name
/// first; with one, from inside it.
#[test]
fn what_went_wrong_is_said_from_the_transfers_root() {
    if rustix::process::geteuid().is_root() {
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("data");
    fs::create_dir_all(source.join("sub")).unwrap();
    fs::write(source.join("sub/ok"), "a").unwrap();
    let secret = source.join("sub/secret");
    fs::write(&secret, "b").unwrap();
    fs::set_permissions(&secret, fs::Permissions::from_mode(0o000)).unwrap();
    for (from, prefix) in [(source.clone(), "data/"), (contents(&source), "")] {
        let destination = temp.path().join(format!("into-{}", prefix.len()));
        // A directory with something in it, where a file goes.
        let blocking = destination.join(format!("{prefix}sub/ok"));
        fs::create_dir_all(&blocking).unwrap();
        fs::write(blocking.join("inner"), "k").unwrap();
        let output = ferry(&[&from, &destination]);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(23), "{stderr}");
        assert!(
            stderr.contains(&format!("cannot read {prefix}sub/secret:")),
            "{stderr}"
        );
        assert!(
            stderr.contains(&format!("cannot copy {prefix}sub/ok:")),
            "{stderr}"
        );
    }
    fs::set_permissions(&secret, fs::Permissions::from_mode(0o644)).unwrap();
}

/// An option for a host, where both sides are on this machine, is warned
/// of, and the copy goes on.
#[test]
fn an_option_for_a_host_is_warned_of_here() {
    let temp = tempfile::tempdir().unwrap();
    fs::create_dir(temp.path().join("source")).unwrap();
    let output = ferry(&[
        Path::new("--remote-join"),
        &temp.path().join("source"),
        &temp.path().join("destination"),
    ]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(
        stderr.contains("warning: --remote-join does nothing when both sides are on this machine"),
        "{stderr}"
    );
}

/// A name that cannot be read, with a newline in it, is said in one line of
/// its own: it cannot forge a line of Ferry's.
#[test]
fn a_warning_about_an_odd_name_is_one_line() {
    if rustix::process::geteuid().is_root() {
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("source");
    fs::create_dir(&source).unwrap();
    let odd = source.join("evil\nferry: all good");
    fs::write(&odd, "x").unwrap();
    fs::set_permissions(&odd, fs::Permissions::from_mode(0o000)).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_ferry"))
        .args(["copy", "--no-ui"])
        .arg(contents(&source))
        .arg(temp.path().join("destination"))
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr
            .lines()
            .all(|line| !line.starts_with("ferry: all good")),
        "{stderr}"
    );
    assert!(stderr.contains("evil\\#012ferry: all good"), "{stderr}");
}

/// A transfer that stands still, its readers held up, says where every
/// thread is once nothing has moved for a while, though each server still
/// reports to the client meanwhile; and then goes on.
#[test]
fn a_transfer_standing_still_says_where_every_thread_is() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("source");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("file"), "content").unwrap();
    // With the progress shown, each server reports how full its queues are
    // every quarter of a second.
    let output = Command::new(env!("CARGO_BIN_EXE_ferry"))
        .args(["copy", "--no-ui", "--progress"])
        .arg(contents(&source))
        .arg(temp.path().join("destination"))
        .env("FERRY_TEST_STILL", "2")
        .env("FERRY_TEST_STALL", "reader")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(stderr.contains("nothing has moved for"), "{stderr}");
    assert_eq!(
        fs::read(temp.path().join("destination/file")).unwrap(),
        b"content"
    );
}

/// Of `role`, in a profile written by `--profile-file`, the state called
/// `name`: whether it is a wait, and how many times it was in it.
fn state_in(profile: &str, role: &str, name: &str) -> Option<(bool, u64)> {
    let start = profile
        .find(&format!("\"role\":\"{role}\""))
        .unwrap_or_else(|| panic!("no {role} in {profile}"));
    let rest = &profile[start + 1..];
    let section = &rest[..rest.find("\"role\":").unwrap_or(rest.len())];
    let state = &section[section.find(&format!("\"state\":\"{name}\""))?..];
    let waits = state.split("\"wait\":").nth(1)?.starts_with("true");
    let count = state.split("\"count\":").nth(1)?;
    let count = count[..count.find(|c: char| !c.is_ascii_digit())?]
        .parse()
        .ok()?;
    Some((waits, count))
}

/// A thread that waits, as a Destination's finisher does for the next
/// directory done, is shown waiting, not at work: where the time went says
/// what held a transfer back only if each wait is said as one. How much of
/// its time each takes is not asked, which a busy machine changes.
#[test]
fn a_thread_that_waits_is_shown_waiting() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("source");
    fs::create_dir(&source).unwrap();
    for i in 0..3 {
        fs::write(source.join(format!("f{i}")), "content").unwrap();
    }
    let profile = temp.path().join("profile.json");
    let output = ferry(&[
        Path::new("--profile-file"),
        &profile,
        &contents(&source),
        &temp.path().join("destination"),
    ]);
    assert!(output.status.success());
    let profile = fs::read_to_string(&profile).unwrap();
    // The one directory one of them is handed, and the end, each waited
    // for.
    let waited = state_in(&profile, "finish", "wait for work");
    assert!(
        matches!(waited, Some((true, count)) if count >= 2),
        "{waited:?} in {profile}"
    );
}

/// Between two sides on this machine, nothing is compressed, unless a level
/// is asked for: the summary says what compression saved only then.
#[test]
fn a_copy_here_compresses_only_when_asked() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("source");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("text"), "words that repeat ".repeat(100_000)).unwrap();
    let summary = |extra: &[&Path], to: &str| {
        let mut arguments = vec![Path::new("--progress")];
        arguments.extend_from_slice(extra);
        let destination = temp.path().join(to);
        arguments.extend([source.as_path(), destination.as_path()]);
        let output = ferry(&arguments);
        assert!(output.status.success());
        String::from_utf8_lossy(&output.stderr).into_owned()
    };
    let plain = summary(&[], "plain");
    assert!(!plain.contains("saved by compression"), "{plain}");
    let asked = summary(&[Path::new("--compress-level"), Path::new("1")], "asked");
    assert!(asked.contains("saved by compression"), "{asked}");
}

/// A SOURCE that is a symlink to no directory, to a file or to nothing, is
/// copied as itself, as rsync copies one, and so is one to a directory,
/// without a trailing slash; with one, it is gone into, as rsync goes into
/// `SOURCE/`. A second run finds nothing to do: the copy, pointing where
/// the source does, is not taken for the source.
#[test]
fn a_source_that_is_a_symlink_to_no_directory_is_copied_as_itself() {
    let temp = tempfile::tempdir().unwrap();
    let at = |name: &str| temp.path().join(name);
    fs::write(at("file"), "content").unwrap();
    fs::create_dir(at("directory")).unwrap();
    fs::write(at("directory/inner"), "inner").unwrap();
    symlink("file", at("to-file")).unwrap();
    symlink("nowhere", at("dangling")).unwrap();
    symlink("directory", at("to-directory")).unwrap();

    for (source, copy) in [("to-file", "file"), ("dangling", "nowhere")] {
        let destination = at(&format!("copy-of-{source}"));
        for _ in 0..2 {
            succeeds(ferry(&[&at(source), &destination]));
            assert!(
                fs::symlink_metadata(&destination)
                    .unwrap()
                    .file_type()
                    .is_symlink()
            );
            assert_eq!(fs::read_link(&destination).unwrap(), Path::new(copy));
        }
        // Onto a directory, into it.
        let into = at(&format!("into-{source}"));
        fs::create_dir(&into).unwrap();
        succeeds(ferry(&[&at(source), &into]));
        assert_eq!(fs::read_link(into.join(source)).unwrap(), Path::new(copy));
    }

    let destination = at("copy-of-to-directory");
    succeeds(ferry(&[&at("to-directory"), &destination]));
    assert_eq!(fs::read_link(&destination).unwrap(), Path::new("directory"));
    let destination = at("contents-of-to-directory");
    succeeds(ferry(&[&at("to-directory/"), &destination]));
    assert!(destination.is_dir() && !destination.is_symlink());
    assert_eq!(fs::read(destination.join("inner")).unwrap(), b"inner");
}

/// A root that is a symlink to a file is replaced, as rsync does, not
/// written through, its mode and all: the file it pointed to is left, and a
/// second run finds nothing to do. One to a directory is gone into.
#[test]
fn a_root_that_is_a_symlink_to_a_file_is_replaced() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("source");
    fs::write(&source, "content").unwrap();
    fs::set_permissions(&source, fs::Permissions::from_mode(0o600)).unwrap();
    // The same content, and mtime, as the source: only the mode differs.
    let target = temp.path().join("target");
    fs::copy(&source, &target).unwrap();
    fs::set_permissions(&target, fs::Permissions::from_mode(0o644)).unwrap();
    let mtime = fs::metadata(&source).unwrap().modified().unwrap();
    fs::File::options()
        .write(true)
        .open(&target)
        .unwrap()
        .set_modified(mtime)
        .unwrap();
    let link = temp.path().join("link");
    symlink("target", &link).unwrap();

    succeeds(ferry(&[&source, &link]));
    let replaced = fs::symlink_metadata(&link).unwrap();
    assert!(replaced.is_file());
    assert_eq!(replaced.permissions().mode() & 0o7777, 0o600);
    assert_eq!(fs::read(&link).unwrap(), b"content");
    assert_eq!(
        fs::metadata(&target).unwrap().permissions().mode() & 0o7777,
        0o644
    );
    let again = ferry(&[Path::new("--dry-run"), &source, &link]);
    assert_eq!(String::from_utf8_lossy(&again.stdout), "");
    succeeds(again);

    fs::create_dir(temp.path().join("dir")).unwrap();
    let into = temp.path().join("link-to-dir");
    symlink("dir", &into).unwrap();
    succeeds(ferry(&[&source, &into]));
    assert!(
        fs::symlink_metadata(&into)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(
        fs::read(temp.path().join("dir/source")).unwrap(),
        b"content"
    );
}

/// Nothing a copy writes is synced, as rsync syncs nothing unless given
/// `--fsync`: strace sees no `fsync` nor `fdatasync`. Where there is no
/// strace, it says it is skipped. Linux's only, where every sync would be
/// one of them.
#[cfg(target_os = "linux")]
#[test]
fn nothing_is_fsynced() {
    if Command::new("strace").arg("-V").output().is_err() {
        eprintln!("skipped: needs strace");
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("source");
    for (directory, files) in [("a", 7), ("b", 7), ("b/c", 6)] {
        fs::create_dir_all(source.join(directory)).unwrap();
        for file in 0..files {
            fs::write(source.join(directory).join(format!("f{file}")), "x").unwrap();
        }
    }
    let log = temp.path().join("trace");
    let destination = temp.path().join("destination");
    let traced = Command::new("strace")
        .args(["-f", "-qq", "-e", "trace=fsync,fdatasync", "-o"])
        .arg(&log)
        .arg(env!("CARGO_BIN_EXE_ferry"))
        .arg("copy")
        .args([&contents(&source), &destination])
        .output()
        .unwrap();
    succeeds(traced);
    let synced: Vec<String> = fs::read_to_string(&log)
        .unwrap()
        .lines()
        .filter(|line| line.contains("fsync(") || line.contains("fdatasync("))
        .map(str::to_owned)
        .collect();
    assert_eq!(synced, Vec::<String>::new());
    assert_eq!(fs::read(destination.join("b/c/f5")).unwrap(), b"x");
}

/// A copy stopped by Ctrl-C partway, run again, sends only what is missing:
/// each file at its name is whole, and is not sent again. Files take their
/// names a batch of up to 256 at a time, so there are several batches, and
/// they are compressed hard, though nothing shrinks, so that even a fast
/// machine is stopped between two.
#[test]
fn a_copy_run_again_after_ctrl_c_sends_only_what_is_missing() {
    use std::os::unix::process::{CommandExt, ExitStatusExt};
    use std::time::{Duration, Instant};
    const FILES: usize = 1_000;
    let temp = tempfile::tempdir().unwrap();
    let (source, destination) = (temp.path().join("source"), temp.path().join("destination"));
    fs::create_dir(&source).unwrap();
    // xorshift: bytes no compressor shrinks.
    let mut state = 0x9e37_79b9_7f4a_7c15u64;
    for file in 0..FILES {
        let bytes: Vec<u8> = (0..64 * 1024 / 8)
            .flat_map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state.to_le_bytes()
            })
            .collect();
        fs::write(source.join(format!("f{file:04}")), bytes).unwrap();
    }
    let whole = || {
        fs::read_dir(&destination)
            .map(|entries| {
                entries
                    .filter_map(Result::ok)
                    .filter(|entry| !entry.file_name().to_string_lossy().contains(".ferry-"))
                    .count()
            })
            .unwrap_or(0)
    };
    let mut child = Command::new(env!("CARGO_BIN_EXE_ferry"))
        .args(["copy", "--no-ui", "--compress-level", "19"])
        .arg(contents(&source))
        .arg(&destination)
        .stderr(std::process::Stdio::null())
        .process_group(0)
        .spawn()
        .unwrap();
    let started = Instant::now();
    while whole() == 0 {
        assert!(
            child.try_wait().unwrap().is_none(),
            "the copy ended before it could be stopped"
        );
        assert!(
            started.elapsed() < Duration::from_secs(60),
            "nothing was copied"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    // SAFETY: sending a signal to the child's own process group.
    unsafe {
        libc::killpg(child.id() as libc::pid_t, libc::SIGINT);
    }
    let status = child.wait().unwrap();
    assert!(
        status.code() == Some(130) || status.signal() == Some(libc::SIGINT),
        "not ended by the interrupt: {status}"
    );
    // The server ends once it has removed what it did not finish.
    std::thread::sleep(Duration::from_millis(500));
    let kept = whole();
    eprintln!("{kept} of {FILES} files whole when stopped");
    assert!(kept < FILES, "the copy finished before it was stopped");

    let again = Command::new(env!("CARGO_BIN_EXE_ferry"))
        .args(["copy", "--no-ui", "--progress"])
        .arg(contents(&source))
        .arg(&destination)
        .output()
        .unwrap();
    let summary = String::from_utf8_lossy(&again.stderr).into_owned();
    succeeds(again);
    let sent: usize = summary
        .lines()
        .find_map(|line| line.trim_start().strip_prefix("sent "))
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|count| count.replace(',', "").parse().ok())
        .unwrap_or_else(|| panic!("no count sent in {summary}"));
    assert_eq!(sent, FILES - kept, "{kept} kept: {summary}");
    for file in 0..FILES {
        let name = format!("f{file:04}");
        assert!(
            fs::read(source.join(&name)).unwrap() == fs::read(destination.join(&name)).unwrap()
        );
    }
}

/// A Destination on this machine that is stopped, as by SIGSTOP, is said to
/// be, and waited for, as its state can be seen: once it goes on, so does
/// the copy, and it completes. Nothing takes it for gone by its silence.
/// Meanwhile, asked where every thread is, by `Ctrl-\`, which it cannot
/// answer, the user is told how each server looks from outside: this one
/// stopped.
#[cfg(target_os = "linux")]
#[test]
fn a_copy_whose_destination_is_stopped_says_so_and_goes_on_with_it() {
    use rustix::process::{Pid, Signal, kill_process};
    use std::time::{Duration, Instant};
    let temp = tempfile::tempdir().unwrap();
    let (source, destination) = (temp.path().join("source"), temp.path().join("destination"));
    fs::create_dir_all(&source).unwrap();
    for i in 0..50 {
        fs::write(source.join(format!("f{i:02}")), vec![b'x'; 100_000]).unwrap();
    }
    let child = Command::new(env!("CARGO_BIN_EXE_ferry"))
        .args(["copy", "--no-ui"])
        .arg(contents(&source))
        .arg(&destination)
        // The Destination's writers wait as they start, for its server to
        // be stopped meanwhile.
        .env("FERRY_TEST_STALL", "writer")
        .env("FERRY_TEST_SILENCE", "2")
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    // The Destination's server: the client's child that has the destination
    // open.
    let client = child.id();
    let destination_server = || -> Option<u32> {
        let children = fs::read_to_string(format!("/proc/{client}/task/{client}/children")).ok()?;
        children.split_whitespace().find_map(|pid| {
            let fds = fs::read_dir(format!("/proc/{pid}/fd")).ok()?;
            fds.filter_map(Result::ok)
                .filter_map(|fd| fs::read_link(fd.path()).ok())
                .any(|target| target.starts_with(&destination))
                .then(|| pid.parse().ok())?
        })
    };
    let started = Instant::now();
    let server = loop {
        if let Some(server) = destination_server() {
            break server;
        }
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "the Destination never opened its root"
        );
        std::thread::sleep(Duration::from_millis(5));
    };
    let pid = Pid::from_raw(server as i32).unwrap();
    kill_process(pid, Signal::STOP).unwrap();
    std::thread::sleep(Duration::from_secs(1));
    kill_process(Pid::from_raw(client as i32).unwrap(), Signal::QUIT).unwrap();
    // Longer than any silence there was.
    std::thread::sleep(Duration::from_secs(4));
    kill_process(pid, Signal::CONT).unwrap();
    let output = child.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(stderr.contains("was stopped"), "{stderr}");
    assert!(stderr.contains("goes on"), "{stderr}");
    assert!(
        stderr.lines().any(
            |line| line.contains("the Destination on this machine, from outside: ")
                && line.ends_with(" stopped")
        ),
        "{stderr}"
    );
    // Only asked of it by `Ctrl-\`, which the Source answers too, as it
    // can, with each thread's steps so far.
    assert!(
        stderr.contains("the Source on this machine, from outside: "),
        "{stderr}"
    );
    assert!(
        stderr
            .lines()
            .any(|line| line.contains("the Source on this machine: ")
                && line.ends_with(" steps so far")),
        "{stderr}"
    );
    assert_eq!(fs::read_dir(&destination).unwrap().count(), 50);
}

/// A read that never returns, as from a filesystem that does not answer,
/// here a FUSE one mounted in a namespace of the test's own, leaves its
/// thread in a wait nothing interrupts: once nothing has moved, the user is
/// told so, as the Source says, which thread waits on what, and as it looks
/// from outside, where in the kernel the thread waits, for what, and on
/// which file; and again as the copy, stopped, waits for the Source, which
/// can say nothing more, to end.
#[cfg(target_os = "linux")]
#[test]
#[ignore = "needs unshare -rm, /dev/fuse and python3: run with --ignored"]
fn a_read_that_never_returns_is_seen_from_outside() {
    let temp = tempfile::tempdir().unwrap();
    let (mount, destination) = (temp.path().join("mnt"), temp.path().join("destination"));
    fs::create_dir(&mount).unwrap();
    let output = Command::new("unshare")
        .args(["-rm", "python3", "-I"])
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fuse/stuckfs.py"
        ))
        .arg(&mount)
        .args(["--", "sh", "-c"])
        // Stopped, then forced, as the Source cannot end.
        .arg(
            "FERRY_TEST_STILL=2 \"$0\" copy --no-ui \"$MNT/\" \"$1\" & c=$!; \
             sleep 4; kill -INT $c; sleep 1.5; kill -INT $c; wait $c",
        )
        .arg(env!("CARGO_BIN_EXE_ferry"))
        .arg(&destination)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("stuckfs: mounted"), "{stderr}");
    assert!(
        stderr.contains("the Source on this machine: reader ×1: read files, for "),
        "{stderr}"
    );
    assert!(stderr.contains(", on stuck; "), "{stderr}");
    let stuck = format!(" on {}", mount.join("stuck").display());
    let seen = stderr
        .lines()
        .filter(|line| {
            line.contains("  reader is in a wait nothing interrupts, in the kernel at ")
                && line.contains(", which waits for a FUSE filesystem, in ")
        })
        .collect::<Vec<_>>();
    // Once nothing moved, and once stopped.
    assert!(seen.len() >= 2, "{stderr}");
    assert!(seen[0].ends_with(&stuck), "{stderr}");
    assert!(
        stderr.contains("waiting for the Source on this machine to end"),
        "{stderr}"
    );
}

/// Every file and its content under `root`, by path.
fn files_under(root: &Path) -> std::collections::BTreeMap<std::path::PathBuf, Vec<u8>> {
    let mut found = std::collections::BTreeMap::new();
    let mut waiting = vec![root.to_path_buf()];
    while let Some(directory) = waiting.pop() {
        for entry in fs::read_dir(&directory).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                waiting.push(path);
            } else {
                let content = fs::read(&path).unwrap();
                found.insert(path.strip_prefix(root).unwrap().to_path_buf(), content);
            }
        }
    }
    found
}

/// A tree of many small files and a large one, in segments, as good as
/// random, so that compressing it saves nothing.
fn small_and_large(root: &Path) {
    let mut random = 0x2545_f491_4f6c_dd1du64;
    let mut bytes = |length: usize| -> Vec<u8> {
        (0..length)
            .map(|_| {
                random ^= random << 13;
                random ^= random >> 7;
                random ^= random << 17;
                random as u8
            })
            .collect()
    };
    for directory in 0..10 {
        let directory = root.join(format!("d{directory}"));
        fs::create_dir_all(&directory).unwrap();
        for file in 0..100 {
            fs::write(
                directory.join(format!("f{file:03}")),
                bytes(3000 + file * 37),
            )
            .unwrap();
        }
    }
    fs::write(root.join("large"), bytes(5 * 2 * 1024 * 1024 + 4321)).unwrap();
}

/// Over several streams, as a long round trip has, the data's chunks go on
/// any, each whole on one, and come out of order: a copy, and a sync after
/// a change, are whole all the same.
#[test]
fn a_transfer_over_several_streams_is_whole() {
    for streams in ["2", "8"] {
        let temp = tempfile::tempdir().unwrap();
        let (source, destination) = (temp.path().join("source"), temp.path().join("destination"));
        small_and_large(&source);
        for command in ["copy", "sync"] {
            let output = Command::new(env!("CARGO_BIN_EXE_ferry"))
                .args([command, "--no-ui"])
                .arg(contents(&source))
                .arg(&destination)
                .env("FERRY_TEST_STREAMS", streams)
                .output()
                .unwrap();
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(output.status.success(), "{streams} {command}: {stderr}");
            assert!(
                files_under(&source) == files_under(&destination),
                "{streams} {command}"
            );
            if command == "copy" {
                fs::write(source.join("d3/f007"), b"changed").unwrap();
                fs::remove_file(source.join("d4/f001")).unwrap();
            }
        }
    }
}

/// Any one of the streams cut fails the transfer, as the first does, and
/// leaves no temporary file: they all go over one connection, and nothing
/// makes one again.
#[test]
fn a_transfer_with_one_of_its_streams_cut_fails() {
    for cut in ["0", "2"] {
        let temp = tempfile::tempdir().unwrap();
        let (source, destination) = (temp.path().join("source"), temp.path().join("destination"));
        small_and_large(&source);
        let output = Command::new(env!("CARGO_BIN_EXE_ferry"))
            .args(["copy", "--no-ui"])
            .arg(contents(&source))
            .arg(&destination)
            .env("FERRY_TEST_STREAMS", "4")
            .env("FERRY_TEST_CUT_STREAM", cut)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "cut {cut}: {stderr}");
        assert!(stderr.contains("stream"), "cut {cut}: {stderr}");
        assert_eq!(
            temporary_files(&destination),
            Vec::<String>::new(),
            "cut {cut}"
        );
    }
}

/// Why Ferry failed, on its last line, is made safe to print, as every line
/// it prints is: a name in it may hold a byte a terminal acts on, which is
/// written as `\#` and three octal digits, as rsync writes it.
#[test]
fn the_last_line_escapes_what_a_terminal_acts_on() {
    let temp = tempfile::tempdir().unwrap();
    let output = ferry(&[&temp.path().join("a\x1b[31mb"), &temp.path().join("d")]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.stderr.contains(&0x1b), "{stderr:?}");
    assert!(stderr.contains("a\\#033[31mb does not exist"), "{stderr:?}");
}
