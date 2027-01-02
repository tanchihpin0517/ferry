//! `ferry copy --dry-run` end to end: the Source walks, the Destination
//! compares, and the client prints what would be transferred.

use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// Runs `ferry copy` with `args`.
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

fn stdout(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).unwrap()
}

fn stderr(output: &Output) -> String {
    String::from_utf8(output.stderr.clone()).unwrap()
}

fn tree(root: &Path) {
    fs::create_dir_all(root.join("dir/empty")).unwrap();
    fs::write(root.join("dir/file"), "content").unwrap();
    fs::write(root.join("top"), "top").unwrap();
    symlink("dir/file", root.join("link")).unwrap();
}

fn same_mtime(from: &Path, to: &Path) {
    let modified = fs::metadata(from).unwrap().modified().unwrap();
    fs::File::options()
        .write(true)
        .open(to)
        .unwrap()
        .set_modified(modified)
        .unwrap();
}

#[test]
fn lists_everything_for_a_missing_destination() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("source");
    tree(&source);
    let output = ferry(&[
        Path::new("--dry-run"),
        &contents(&source),
        &temp.path().join("destination"),
    ]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(
        stdout(&output),
        ".\ndir/\nlink\ntop\ndir/empty/\ndir/file\n"
    );
}

#[test]
fn lists_only_what_differs() {
    let temp = tempfile::tempdir().unwrap();
    let (source, destination) = (temp.path().join("source"), temp.path().join("destination"));
    tree(&source);
    tree(&destination);
    same_mtime(&source.join("dir/file"), &destination.join("dir/file"));
    same_mtime(&source.join("top"), &destination.join("top"));

    let output = ferry(&[Path::new("--dry-run"), &contents(&source), &destination]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(stdout(&output), "");

    fs::write(destination.join("top"), "changed").unwrap();
    fs::remove_dir(destination.join("dir/empty")).unwrap();
    let output = ferry(&[Path::new("--dry-run"), &contents(&source), &destination]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(stdout(&output), "top\ndir/empty/\n");
}

#[test]
fn a_single_file() {
    let temp = tempfile::tempdir().unwrap();
    let file = temp.path().join("file");
    fs::write(&file, "content").unwrap();
    let output = ferry(&[Path::new("--dry-run"), &file, &temp.path().join("copy")]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(stdout(&output), "file\n");
}

#[test]
fn a_missing_source_fails() {
    let temp = tempfile::tempdir().unwrap();
    let output = ferry(&[
        Path::new("--dry-run"),
        &temp.path().join("missing"),
        &temp.path().join("destination"),
    ]);
    assert_eq!(output.status.code(), Some(23));
    assert!(
        stderr(&output).contains("missing does not exist"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn mtimes_compare_in_whole_seconds_unless_asked() {
    use std::time::{Duration, SystemTime};
    let temp = tempfile::tempdir().unwrap();
    let (source, destination) = (temp.path().join("source"), temp.path().join("destination"));
    for root in [&contents(&source), &destination] {
        fs::create_dir(root).unwrap();
        fs::write(root.join("file"), "content").unwrap();
    }
    let base = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
    for (root, millis) in [(&source, 500), (&destination, 250)] {
        fs::File::options()
            .write(true)
            .open(root.join("file"))
            .unwrap()
            .set_modified(base + Duration::from_millis(millis))
            .unwrap();
    }

    let output = ferry(&[Path::new("--dry-run"), &contents(&source), &destination]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(stdout(&output), "");

    let output = ferry(&[
        Path::new("--dry-run"),
        Path::new("--modify-window=-1"),
        &contents(&source),
        &destination,
    ]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(stdout(&output), "file\n");
}

/// The paths listed start from the transfer's root, as rsync's dry run
/// lists them: without a trailing slash, SOURCE's name and `/` first, as
/// what is copied is itself; with one, its contents, from inside it.
#[test]
fn the_listing_starts_where_a_trailing_slash_says() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("source");
    tree(&source);
    let destination = temp.path().join("destination");
    let plain = ferry(&[Path::new("--dry-run"), &source, &destination]);
    let slashed = ferry(&[Path::new("--dry-run"), &contents(&source), &destination]);
    assert!(plain.status.success() && slashed.status.success());
    let inside = stdout(&slashed);
    assert_eq!(inside, ".\ndir/\nlink\ntop\ndir/empty/\ndir/file\n");
    let from_name: String = inside
        .lines()
        .map(|line| match line {
            "." => "source/\n".to_owned(),
            line => format!("source/{line}\n"),
        })
        .collect();
    assert_eq!(stdout(&plain), from_name);
}

/// A listing read slowly, as by a pager, holds the run back rather than
/// piling up: the run waits, and the listing comes whole, in order.
#[test]
fn a_listing_read_slowly_comes_whole() {
    use std::io::Read;
    use std::process::Stdio;
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("source");
    for directory in 0..400 {
        let directory = source.join(format!("d{directory:03}"));
        fs::create_dir_all(&directory).unwrap();
        for file in 0..50 {
            fs::write(directory.join(format!("f{file:02}")), "").unwrap();
        }
    }
    let mut child = Command::new(env!("CARGO_BIN_EXE_ferry"))
        .args(["copy", "--dry-run", "--no-ui"])
        .arg(contents(&source))
        .arg(temp.path().join("destination"))
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    // Nothing read for a while: the pipe fills, then what feeds it waits.
    std::thread::sleep(std::time::Duration::from_secs(1));
    let mut listing = String::new();
    child
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut listing)
        .unwrap();
    assert!(child.wait().unwrap().success());
    let lines: Vec<&str> = listing.lines().collect();
    // The root, each directory, and each file in it.
    assert_eq!(lines.len(), 1 + 400 * 51, "{:?}", &lines[..3]);
    assert_eq!(lines[1], "d000/");
    assert_eq!(lines.last(), Some(&"d399/f49"));
}

/// A Destination directory that cannot be read fails its entries alone: the
/// rest is listed, the directory is told once, and the run ends with 1, not
/// with the Destination failing.
#[test]
fn a_destination_directory_that_cannot_be_read_fails_alone() {
    use std::os::unix::fs::PermissionsExt;
    if rustix::process::geteuid().is_root() {
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let (source, destination) = (temp.path().join("source"), temp.path().join("destination"));
    fs::create_dir_all(source.join("locked")).unwrap();
    fs::write(source.join("locked/f"), "a").unwrap();
    fs::write(source.join("zz"), "b").unwrap();
    fs::create_dir_all(destination.join("locked")).unwrap();
    fs::set_permissions(
        destination.join("locked"),
        fs::Permissions::from_mode(0o000),
    )
    .unwrap();
    let output = ferry(&[Path::new("--dry-run"), &contents(&source), &destination]);
    fs::set_permissions(
        destination.join("locked"),
        fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    assert_eq!(output.status.code(), Some(23), "{}", stderr(&output));
    assert!(
        stdout(&output).lines().any(|line| line == "zz"),
        "{}",
        stdout(&output)
    );
    assert!(
        stderr(&output).contains("cannot compare in locked/"),
        "{}",
        stderr(&output)
    );
    assert!(!stderr(&output).contains("failed:"), "{}", stderr(&output));
}

/// A listing that cannot be written, as to a full disk, takes the display
/// down, but not what is said after it: a Destination directory that cannot
/// be read, compared once the listing has failed, is still said, as is why
/// the progress could not be shown.
#[test]
fn what_is_said_once_the_display_failed_is_still_said() {
    use std::os::unix::fs::PermissionsExt;
    // A full disk, as /dev/full is, which macOS has none of: there,
    // standard output fails no other way that is not the reader gone, which
    // ends the run quietly, as a closed one, which Rust takes for written.
    if rustix::process::geteuid().is_root() || !Path::new("/dev/full").exists() {
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let (source, destination) = (temp.path().join("source"), temp.path().join("destination"));
    // More of the listing than standard output holds before it writes.
    fs::create_dir_all(source.join("zz")).unwrap();
    fs::write(source.join("zz/f"), "a").unwrap();
    for i in 0..4_000 {
        fs::write(source.join(format!("f{i:05}")), "x").unwrap();
    }
    fs::create_dir_all(destination.join("zz")).unwrap();
    fs::set_permissions(destination.join("zz"), fs::Permissions::from_mode(0o000)).unwrap();
    let full = fs::OpenOptions::new()
        .write(true)
        .open("/dev/full")
        .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_ferry"))
        .args(["copy", "--dry-run"])
        .arg(contents(&source))
        .arg(&destination)
        .stdout(full)
        .output()
        .unwrap();
    fs::set_permissions(destination.join("zz"), fs::Permissions::from_mode(0o755)).unwrap();
    let said = stderr(&output);
    assert!(said.contains("could not show the progress"), "{said}");
    assert!(said.contains("cannot compare in zz/"), "{said}");
    assert_eq!(output.status.code(), Some(23), "{said}");
}

/// A reader that stops early, as `head` does, ends the listing quietly:
/// nothing said of the pipe, and the run exits with 0.
#[test]
fn a_listing_cut_short_by_its_reader_ends_quietly() {
    use std::io::{BufRead, BufReader};
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("source");
    fs::create_dir(&source).unwrap();
    for i in 0..20_000 {
        fs::write(source.join(format!("f{i:05}")), "x").unwrap();
    }
    let mut child = Command::new(env!("CARGO_BIN_EXE_ferry"))
        .args(["copy", "--dry-run", "--no-ui"])
        .arg(contents(&source))
        .arg(temp.path().join("destination"))
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut first = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut first)
        .unwrap();
    // The reader goes, as `head -1` does.
    assert!(!first.is_empty());
    let output = child.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!stderr.contains("Broken pipe"), "{stderr}");
    assert_eq!(output.status.code(), Some(0), "{stderr}");
}

/// A dry run's listing of the contents of `source` into a new destination,
/// as bytes.
fn listing(source: &Path, extra: &[&str]) -> Vec<u8> {
    let destination = source.with_file_name("destination");
    let output = Command::new(env!("CARGO_BIN_EXE_ferry"))
        .args(["copy", "--dry-run", "--no-ui"])
        .args(extra)
        .arg(contents(source))
        .arg(&destination)
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", stderr(&output));
    output.stdout
}

/// A name with a newline, or one that starts as a deletion's line does,
/// cannot forge a line of the listing; bytes a terminal acts on are escaped.
#[test]
fn a_name_cannot_forge_a_line() {
    use std::os::unix::ffi::OsStrExt;
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("source");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("a\ndeleting important"), "x").unwrap();
    fs::write(source.join("deleting other"), "x").unwrap();
    fs::write(
        source.join(std::ffi::OsStr::from_bytes(b"x\x1b[31mred")),
        "x",
    )
    .unwrap();
    let listed = String::from_utf8(listing(&source, &[])).unwrap();
    let lines: Vec<&str> = listed.lines().collect();
    assert_eq!(
        lines,
        [
            ".",
            "a\\#012deleting important",
            "\\#144eleting other",
            "x\\#033[31mred"
        ],
        "{listed}"
    );
}

/// `-0` lists each entry's bytes as they are, after `+ `, ending in a NUL.
#[test]
fn a_null_separated_listing_is_exact() {
    use std::os::unix::ffi::OsStrExt;
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("source");
    fs::create_dir(&source).unwrap();
    // Not UTF-8, where the filesystem takes it: a Mac's does not, and then a
    // newline and an ESC still show the bytes are as they are.
    let name: &[u8] =
        if fs::write(source.join(std::ffi::OsStr::from_bytes(b"caf\xe9\nx")), "x").is_ok() {
            b"caf\xe9\nx"
        } else {
            fs::write(source.join("caf\u{e9}\n\u{1b}x"), "x").unwrap();
            "caf\u{e9}\n\u{1b}x".as_bytes()
        };
    let listed = listing(&source, &["-0"]);
    let mut wanted = b"+ .\0+ ".to_vec();
    wanted.extend_from_slice(name);
    wanted.push(0);
    assert_eq!(listed, wanted);
}

/// Every path under `root`, sorted, a directory's with a `/` after it.
fn paths(root: &Path) -> Vec<String> {
    let mut found = Vec::new();
    let mut waiting = vec![root.to_path_buf()];
    while let Some(directory) = waiting.pop() {
        for entry in fs::read_dir(&directory).unwrap() {
            let path = entry.unwrap().path();
            let directory = path.symlink_metadata().unwrap().is_dir();
            let name = path.strip_prefix(root).unwrap().display();
            found.push(format!("{name}{}", if directory { "/" } else { "" }));
            if directory {
                waiting.push(path);
            }
        }
    }
    found.sort();
    found
}

/// Where a run keeps, or fails, what is in an entry's way, or extra, a dry
/// run says so with the same words, exits with the same status, and lists
/// what the run then deletes, and no more, having changed nothing.
#[test]
fn a_dry_run_fails_and_keeps_what_a_run_does() {
    struct Case {
        what: &'static str,
        args: &'static [&'static str],
        source: &'static [&'static str],
        destination: &'static [&'static str],
        /// The listing, and the exit status.
        listed: &'static str,
        status: i32,
    }
    let cases = [
        Case {
            what: "copy, a full directory in a file's way",
            args: &["copy"],
            source: &["x", "zz"],
            destination: &["x/a"],
            listed: "zz\n",
            status: 23,
        },
        Case {
            what: "copy, an empty directory in a file's way",
            args: &["copy"],
            source: &["x"],
            destination: &["x/"],
            listed: "x\n",
            status: 0,
        },
        Case {
            what: "copy, a full directory where SOURCE, a file, goes",
            args: &["copy", "file"],
            source: &["x"],
            destination: &["x/a"],
            listed: "",
            status: 23,
        },
        Case {
            what: "sync, a directory in a file's way",
            args: &["sync"],
            source: &["x"],
            destination: &["x/a", "x/b/c"],
            listed: "deleting x/\nx\n",
            status: 0,
        },
        Case {
            what: "sync, one the rules keep in a file's way",
            args: &["sync", "--exclude=*.o"],
            source: &["x", "zz"],
            destination: &["x/keep.o", "x/gone", "x/b/c"],
            listed: "deleting x/b/\ndeleting x/gone\nzz\n",
            status: 23,
        },
        Case {
            what: "sync, extras the rules keep, and one they do not",
            args: &["sync", "--exclude=*.o"],
            source: &["zz"],
            destination: &["old/a/keep.o", "old/a/gone", "old/b/c", "old-er/d", "zz"],
            listed: "deleting old/a/gone\ndeleting old/b/\ndeleting old-er/\n",
            status: 0,
        },
        Case {
            what: "sync, an extra too deep to delete",
            args: &["sync"],
            source: &["zz"],
            destination: &["old/1/2/3/4/5/f", "old/1/b", "old/c/d"],
            listed: "deleting old/1/b\ndeleting old/c/\nzz\n",
            status: 23,
        },
    ];
    let said = |output: &Output| {
        let mut lines: Vec<String> = stderr(output)
            .lines()
            .filter(|line| line.contains("cannot ") || line.contains("warning: "))
            .map(str::to_owned)
            .collect();
        lines.sort();
        lines
    };
    for case in cases {
        let temp = tempfile::tempdir().unwrap();
        let (source, destination) = (temp.path().join("source"), temp.path().join("destination"));
        for (root, tree) in [(&source, case.source), (&destination, case.destination)] {
            fs::create_dir(root).unwrap();
            for path in tree {
                let path = root.join(path);
                if path.to_str().unwrap().ends_with('/') {
                    fs::create_dir_all(path).unwrap();
                } else {
                    fs::create_dir_all(path.parent().unwrap()).unwrap();
                    fs::write(&path, "x").unwrap();
                }
            }
        }
        let same = |path: &str| case.source.contains(&path) && case.destination.contains(&path);
        if same("zz") {
            same_mtime(&source.join("zz"), &destination.join("zz"));
        }
        // The listing is of the entries: the root's own line is left out.
        let (command, file) = (case.args[0], case.args.get(1) == Some(&"file"));
        let from = if file {
            source.join("x")
        } else {
            contents(&source)
        };
        let run = |dry: &[&str]| {
            Command::new(env!("CARGO_BIN_EXE_ferry"))
                .arg(command)
                .arg("--no-ui")
                .args(case.args[1..].iter().filter(|arg| **arg != "file"))
                .args(dry)
                .args([&from, &destination])
                .env("FERRY_TEST_REMOVE_DEPTH", "4")
                .output()
                .unwrap()
        };
        let before = paths(&destination);
        let dry = run(&["--dry-run"]);
        let listing: String = stdout(&dry)
            .lines()
            .filter(|line| *line != ".")
            .map(|line| format!("{line}\n"))
            .collect();
        let what = format!("{}:\n{listing}{}", case.what, stderr(&dry));
        assert_eq!(listing, case.listed, "{what}");
        assert_eq!(dry.status.code(), Some(case.status), "{what}");
        assert_eq!(paths(&destination), before, "{what}");

        let real = run(&[]);
        assert_eq!(real.status.code(), Some(case.status), "{what}");
        assert_eq!(said(&real), said(&dry), "{what}");
        let after = paths(&destination);
        let deleted: Vec<&str> = listing
            .lines()
            .filter_map(|line| line.strip_prefix("deleting "))
            .collect();
        let listed = |path: &str| {
            deleted
                .iter()
                .any(|of| path == *of || of.ends_with('/') && path.starts_with(of))
        };
        for path in &before {
            let kept = after.contains(path);
            let replaced =
                path.ends_with('/') && after.contains(&path.trim_end_matches('/').into());
            assert!(kept != (listed(path) || replaced), "{path}: {what}");
        }
    }
}

/// What a run would delete of a directory in a file's way, where something
/// in it stays, is listed however much it is: here, more than 64 MiB of
/// paths, for a file that is not among the last of its directory's.
#[cfg(target_os = "linux")]
#[test]
fn a_large_directory_in_a_files_way_is_listed_whole() {
    use std::os::fd::AsFd;
    const FILES: usize = 20_000;
    let temp = tempfile::tempdir().unwrap();
    let (source, destination) = (temp.path().join("source"), temp.path().join("destination"));
    fs::create_dir(&source).unwrap();
    fs::write(source.join("a"), "x").unwrap();
    for index in 0..10 {
        fs::write(source.join(format!("z{index}")), "x").unwrap();
    }
    // Long paths, rather than many files.
    let deep = vec!["d".repeat(250); 14].join("/");
    fs::create_dir_all(destination.join("a").join(&deep)).unwrap();
    fs::write(destination.join("a/note.keep"), "x").unwrap();
    fs::write(destination.join("a").join(&deep).join("note.keep"), "x").unwrap();
    let directory = fs::File::open(destination.join("a").join(&deep)).unwrap();
    for index in 0..FILES {
        rustix::fs::openat(
            directory.as_fd(),
            format!("{index:05}"),
            rustix::fs::OFlags::CREATE | rustix::fs::OFlags::WRONLY,
            rustix::fs::Mode::from_raw_mode(0o600),
        )
        .unwrap();
    }
    let dry = Command::new(env!("CARGO_BIN_EXE_ferry"))
        .args([
            "sync",
            "-n",
            "--no-ui",
            "--exclude=*.keep",
            "--batch-entries=2",
        ])
        .args([&contents(&source), &destination])
        .output()
        .unwrap();
    assert_eq!(dry.status.code(), Some(23), "{}", stderr(&dry));
    let listing = stdout(&dry);
    let mut deleted = listing
        .lines()
        .filter_map(|line| line.strip_prefix("deleting "));
    for index in 0..FILES {
        let wanted = format!("a/{deep}/{index:05}");
        assert_eq!(deleted.next(), Some(&wanted[..]), "{index}");
    }
    assert_eq!(deleted.next(), None);
    assert!(listing.ends_with("z8\nz9\n"));
}

/// A dry run that cannot keep on disk what it finds a run would delete
/// stops, naming `TMPDIR`, whether that is of an extra directory or of one
/// in a file's way; the run, which keeps nothing so, needs no such files.
#[test]
fn a_dry_run_that_cannot_keep_what_it_finds_stops() {
    let missing = "/nonexistent/ferry";
    for (in_the_way, status) in [(false, 0), (true, 23)] {
        let temp = tempfile::tempdir().unwrap();
        let (source, destination) = (temp.path().join("source"), temp.path().join("destination"));
        fs::create_dir(&source).unwrap();
        fs::write(source.join(if in_the_way { "old" } else { "new" }), "x").unwrap();
        fs::create_dir_all(destination.join("old")).unwrap();
        fs::write(destination.join("old/note.keep"), "x").unwrap();
        for index in 0..100 {
            fs::write(destination.join(format!("old/{index:050}")), "x").unwrap();
        }
        let run = |dry: &[&str]| {
            Command::new(env!("CARGO_BIN_EXE_ferry"))
                .args(["sync", "--no-ui", "--exclude=*.keep"])
                .args(dry)
                .args([&contents(&source), &destination])
                .env("FERRY_TEST_NAMES_HELD", "2000")
                .env("TMPDIR", missing)
                .output()
                .unwrap()
        };
        let dry = run(&["--dry-run"]);
        assert_eq!(dry.status.code(), Some(1), "{}", stderr(&dry));
        assert!(stderr(&dry).contains("TMPDIR"), "{}", stderr(&dry));
        assert!(destination.join(format!("old/{:050}", 0)).exists());
        let real = run(&[]);
        assert_eq!(real.status.code(), Some(status), "{}", stderr(&real));
        assert_eq!(paths(&destination.join("old")), ["note.keep"]);
    }
}
