//! What a host has: its machine ID, platform, and Ferry builds; and what the
//! roots of the sides there are.
//!
//! The probe is the start of the host's first session, its only one: a POSIX
//! shell script, because it runs before the host may have any Ferry at all.
//! It says one `key=value` line per fact, each marked with the run's tag, to
//! set it apart from what the host's shell prints; see
//! [`start::frame`](crate::transport::start::frame). Then the session waits
//! for the client's commands, a line each, as it gets to them: to install
//! Ferry, and to become Ferry's monitor. When the build asked about is
//! installed, the probe also marks it used and removes old builds; see
//! [`super::install::keep_recent`]. Each host is probed once, however many
//! sides are there; on this machine, the roots are looked at directly.

use anyhow::{Context, Result, bail};

use super::place::{Place, Places};
use crate::remote::Location;
use crate::status;
use crate::transport::{FirstSession, Transport, start};

#[derive(Debug, PartialEq, Eq)]
pub struct Probe {
    /// Tells apart the nodes of a cluster that share one home directory.
    pub machine_id: String,
    pub os: String,
    pub arch: String,
    /// Ferry's directory for this machine on the host.
    pub host_dir: String,
    /// The home directory there, as `~` is to its shell: `$HOME`.
    pub home: String,
    /// Whether the build that was asked about is installed.
    pub installed: bool,
    /// Whether any build is installed.
    pub any_build: bool,
    pub cargo: bool,
    /// What the host downloads with, if anything: `curl`, or `wget`.
    pub fetch: Option<String>,
    /// Whether the host can check a SHA-256: it has `sha256sum`, or
    /// `shasum`.
    pub sum: bool,
    /// What each root asked about is, in the order asked.
    pub roots: Vec<RootKind>,
}

impl Probe {
    /// Whether the host can download a release itself, and check it.
    pub fn downloads(&self) -> bool {
        self.fetch.is_some() && self.sum
    }
}

impl Probe {
    /// Refuses a host Ferry's directory there would not be this machine's
    /// alone on: checked before anything is installed there. A host that
    /// runs the binary `--remote-ferry` names needs none of it.
    pub fn checked(&self) -> Result<()> {
        if self.machine_id.is_empty() {
            bail!(
                "the host has no machine ID (/etc/machine-id), so Ferry cannot tell it apart from other machines sharing its home directory"
            );
        }
        if !self.machine_id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            bail!(
                "the host's machine ID is not hexadecimal: {}",
                self.machine_id
            );
        }
        if !self.host_dir.starts_with('/') {
            bail!(
                "Ferry's directory on the host is not absolute: {}",
                self.host_dir
            );
        }
        Ok(())
    }
}

/// What a location's root is, as its path names it: one ending with `/`
/// is what a symlink there leads to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RootKind {
    Directory,
    /// A symlink to a directory: a directory as the user named it, for a
    /// DESTINATION; for a SOURCE that names an entry, the symlink itself.
    LinkToDirectory,
    Other,
    Missing,
}

/// The kind of the lines the probe says what it found in.
const LINE: &str = "probe";

/// What becomes Ferry's monitor as soon as the probe is done, without the
/// client's word, which would take a round trip more.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Becomes<'a> {
    /// Nothing: the session waits for the client's commands.
    Nothing,
    /// The build asked about, where it is installed.
    Installed,
    /// The program at this path there, as `--remote-ferry` names it.
    Program(&'a str),
}

impl Becomes<'_> {
    /// Whether the session becomes the monitor, as the probe found the
    /// build `installed` or not.
    fn now(self, installed: bool) -> bool {
        match self {
            Self::Nothing => false,
            Self::Installed => installed,
            Self::Program(_) => true,
        }
    }

    /// The shell that does it, after the probe's last line.
    fn shell(self) -> String {
        match self {
            Self::Nothing => String::new(),
            Self::Installed => "if [ -n \"$installed\" ]; then ferry_become \
                 \"$dir/bin/$build/ferry\" monitor --tag \"$tag\"; fi\n"
                .to_owned(),
            Self::Program(program) => format!(
                "ferry_become {} monitor --tag \"$tag\"\n",
                crate::remote::shell::quote(program)
            ),
        }
    }
}

/// The first session's script: the probe, which also says what the root at
/// each of `roots` is, its lines marked with `tag`, then becomes Ferry's
/// monitor, as `becomes` says, or runs each command the client sends, a line
/// each, until the client sends no more. `dir_name` and `build` must be plain
/// words, which Ferry's directory names and build identities are.
pub fn script(
    dir_name: &str,
    build: &str,
    roots: &[Vec<u8>],
    tag: &str,
    becomes: Becomes,
) -> String {
    for word in [dir_name, build] {
        assert!(
            word.bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"._-+".contains(&byte)),
            "not a plain word: {word}"
        );
    }
    let timing = crate::monitor::Timing::wanted();
    let (beat, silence) = (
        timing.beat.as_secs().max(1),
        timing.silence.as_secs().max(1),
    );
    let mut script = format!(
        r#"{framing}{heartbeat}id=""
for f in /etc/machine-id /var/lib/dbus/machine-id; do
    if [ -r "$f" ]; then id=$(tr -d '[:space:]' < "$f"); break; fi
done
if [ -z "$id" ] && command -v ioreg >/dev/null 2>&1; then
    id=$(ioreg -rd1 -c IOPlatformExpertDevice | awk -F'"' '/IOPlatformUUID/ {{ print $4 }}' | tr -d '-' | tr 'A-F' 'a-f')
fi
base=${{FERRY_HOME:-$HOME/{dir_name}}}
dir="$base/hosts/$id"
say {LINE} "machine_id=$id"
say {LINE} "os=$(uname -s)"
say {LINE} "arch=$(uname -m)"
say {LINE} "host_dir=$dir"
say {LINE} "home=$HOME"
build={build}
installed=
if [ -x "$dir/bin/$build/ferry" ]; then
    installed=yes
    say {LINE} installed=yes
    {{
{keep_recent}    }} >/dev/null 2>&1
else
    say {LINE} installed=no
fi
if [ -n "$(ls -A "$dir/bin" 2>/dev/null)" ]; then say {LINE} any_build=yes; else say {LINE} any_build=no; fi
if command -v cargo >/dev/null 2>&1 || [ -x "$HOME/.cargo/bin/cargo" ]; then say {LINE} cargo=yes; else say {LINE} cargo=no; fi
if command -v curl >/dev/null 2>&1; then say {LINE} fetch=curl; elif command -v wget >/dev/null 2>&1; then say {LINE} fetch=wget; else say {LINE} fetch=; fi
if command -v sha256sum >/dev/null 2>&1 || command -v shasum >/dev/null 2>&1; then say {LINE} sum=yes; else say {LINE} sum=no; fi
"#,
        framing = start::framing(tag),
        heartbeat = start::heartbeat(beat, silence),
        keep_recent = super::install::keep_recent(),
    );
    for root in roots {
        // The home directory itself, as its shell reads `~`.
        let assigned = if root == crate::remote::HOME {
            "p=$HOME".to_owned()
        } else {
            crate::remote::shell::assign("p", root)
        };
        script.push_str(&format!(
            "{assigned}; q=$p; while [ \"$q\" != \"${{q%/}}\" ]; do q=${{q%/}}; done; \
             if [ -d \"$p\" ] && [ -h \"$p\" ]; then say {LINE} root=link-to-directory; \
             elif [ -d \"$p\" ]; then say {LINE} root=directory; \
             elif [ -e \"$q\" ] || [ -h \"$q\" ]; then say {LINE} root=other; else say {LINE} root=missing; fi\n",
        ));
    }
    script.push_str("finish\n");
    script.push_str(&becomes.shell());
    script.push_str(
        "while IFS= read -r line; do \
         if [ -n \"$ferry_activity\" ]; then printf . >> \"$ferry_activity\"; fi; \
         eval \"$line\"; done\nferry_end\n",
    );
    script
}

pub fn parse(output: &str) -> Result<Probe> {
    let value = |key: &str| -> Result<String> {
        output
            .lines()
            .find_map(|line| line.strip_prefix(key)?.strip_prefix('='))
            .map(str::to_owned)
            .with_context(|| format!("the probe did not report {key}"))
    };
    let flag = |key: &str| -> Result<bool> {
        match value(key)?.as_str() {
            "yes" => Ok(true),
            "no" => Ok(false),
            other => bail!("the probe reported {key}={other}"),
        }
    };
    let roots = output
        .lines()
        .filter_map(|line| line.strip_prefix("root="))
        .map(|kind| match kind {
            "directory" => Ok(RootKind::Directory),
            "link-to-directory" => Ok(RootKind::LinkToDirectory),
            "other" => Ok(RootKind::Other),
            "missing" => Ok(RootKind::Missing),
            other => bail!("the probe reported root={other}"),
        })
        .collect::<Result<_>>()?;
    Ok(Probe {
        machine_id: value("machine_id")?,
        os: value("os")?,
        arch: value("arch")?,
        host_dir: value("host_dir")?,
        home: value("home")?,
        installed: flag("installed")?,
        any_build: flag("any_build")?,
        cargo: flag("cargo")?,
        fetch: Some(value("fetch")?).filter(|fetch| !fetch.is_empty()),
        sum: flag("sum")?,
        roots,
    })
}

/// Opens the first session on the host `transport` reaches, and probes it,
/// asking what each of `roots` is; returns what it found, and the session,
/// waiting for the client's commands, or the monitor already, as `becomes`
/// says. Only the probe's own lines are read,
/// never what the host's shell printed around them, as a startup file might
/// print `arch=…`.
pub fn run(
    transport: &Transport,
    dir_name: &str,
    build: &str,
    roots: &[Vec<u8>],
    becomes: Becomes,
) -> Result<(Probe, FirstSession)> {
    let place = transport.place();
    let tag = start::new_tag()?;
    let script = script(dir_name, build, roots, &tag, becomes);
    let mut session = transport.first_session(&script, &tag)?;
    let lines = session
        .read_part()
        .with_context(|| format!("probe {place}"))?;
    let probe = parse(&said(&lines)).with_context(|| format!("probe {place}"))?;
    if probe.roots.len() != roots.len() {
        bail!("probe {place}: it did not say what every root is");
    }
    if becomes.now(probe.installed) {
        session.becomes_monitor();
    }
    Ok((probe, session))
}

/// What the probe's lines say, a `key=value` a line.
fn said(lines: &[start::Line]) -> String {
    lines
        .iter()
        .filter(|line| line.kind == LINE)
        .map(|line| format!("{}\n", String::from_utf8_lossy(&line.content)))
        .collect()
}

/// Probes `place`, if it is a host, keeping what it found, and says what
/// each of `locations`' roots there is; then it becomes the monitor as
/// `becomes` says.
pub fn probe(
    place: &mut Place,
    locations: &[&Location],
    becomes: Becomes,
) -> Result<Vec<RootKind>> {
    if matches!(*place.transport, Transport::Local(_)) {
        return Ok(locations
            .iter()
            .map(|location| local_kind(location))
            .collect());
    }
    let roots: Vec<Vec<u8>> = locations
        .iter()
        .map(|location| match location {
            Location::Remote { path, .. } => super::remote_path(path.clone()),
            Location::Local(_) => unreachable!("a local root is not on a host"),
        })
        .collect();
    let (probe, session) = {
        let _shown = status::show(format!("checking Ferry on {}", place.transport.place()));
        run(
            &place.transport,
            crate::home::dir_name(),
            &crate::build_info::identity(),
            &roots,
            becomes,
        )?
    };
    let kinds = probe.roots.clone();
    place.probe = Some(probe);
    *place.session.get_mut().expect("not poisoned") = Some(session);
    Ok(kinds)
}

/// Probes every place once, and says what the root of each of `locations`,
/// a side each, is. The only host a transfer has becomes Ferry's monitor
/// there at once, if it has this build, or `remote_ferry` names one: the
/// client follows it within its silence, as it waits for nothing in between.
/// Of two, one may wait meanwhile for the user to agree to an install on the
/// other, or for that, which may take minutes.
pub fn roots(
    places: &mut Places,
    locations: &[&Location],
    remote_ferry: Option<&str>,
) -> Result<Vec<RootKind>> {
    let hosts = places
        .iter_mut()
        .filter(|place| matches!(*place.transport, Transport::Ssh(_)))
        .count();
    let becomes = match remote_ferry {
        _ if hosts > 1 => Becomes::Nothing,
        Some(program) => Becomes::Program(program),
        None => Becomes::Installed,
    };
    let mut kinds = vec![RootKind::Missing; locations.len()];
    for place in places.iter_mut() {
        let here: Vec<usize> = (0..locations.len())
            .filter(|&index| super::place::PlaceKey::of(locations[index]) == place.key)
            .collect();
        let found = probe(
            place,
            &here
                .iter()
                .map(|&index| locations[index])
                .collect::<Vec<_>>(),
            becomes,
        )?;
        for (index, kind) in here.into_iter().zip(found) {
            kinds[index] = kind;
        }
    }
    Ok(kinds)
}

/// What a root on this machine is.
fn local_kind(location: &Location) -> RootKind {
    let Location::Local(path) = location else {
        unreachable!("a root on this machine is local");
    };
    // A path ending with `/` goes through a symlink there, as the probe's
    // test does.
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_symlink() => match std::fs::metadata(path) {
            Ok(target) if target.is_dir() => RootKind::LinkToDirectory,
            // A symlink to nothing is there, as something else.
            _ => RootKind::Other,
        },
        Ok(metadata) if metadata.is_dir() => RootKind::Directory,
        Ok(_) => RootKind::Other,
        // What is there, but no directory, its path ending with `/`.
        Err(_) if std::fs::symlink_metadata(without_trailing_slashes(path)).is_ok() => {
            RootKind::Other
        }
        Err(_) => RootKind::Missing,
    }
}

/// A path without the slashes it ends with, but `/` itself.
fn without_trailing_slashes(path: &std::path::Path) -> &std::path::Path {
    use std::os::unix::ffi::OsStrExt;
    let bytes = path.as_os_str().as_bytes();
    let end = bytes
        .iter()
        .rposition(|&byte| byte != b'/')
        .map_or(1, |last| last + 1);
    std::path::Path::new(std::ffi::OsStr::from_bytes(&bytes[..end.min(bytes.len())]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use std::process::Command;

    /// Runs the first session's script here, as a host's login shell would,
    /// after `before`, with nothing on its input, and returns what the probe
    /// says, and what came around its lines.
    fn probed(roots: &[Vec<u8>], home: &Path, before: &str) -> (Probe, Vec<u8>) {
        let tag = "0123456789abcdef";
        let output = Command::new("sh")
            .arg("-c")
            .arg(format!(
                "{before}\n{}\necho os=bogus",
                crate::remote::shell::sh_command(&script(
                    ".ferry-test",
                    "dev-0",
                    roots,
                    tag,
                    Becomes::Installed
                ))
            ))
            .env("HOME", home)
            .env_remove("FERRY_HOME")
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap();
        assert!(output.status.success());
        let mut reader = output.stdout.as_slice();
        let mut skipped = Vec::new();
        let lines = start::read_part(&mut reader, tag, &mut skipped)
            .unwrap()
            .unwrap();
        skipped.extend_from_slice(reader);
        (parse(&said(&lines)).unwrap(), skipped)
    }

    /// The probe says what a root is, run here, through the login shell's
    /// `sh -c`, on every kind, and on names any bytes make.
    #[test]
    fn a_host_says_what_a_root_is() {
        use std::os::unix::ffi::OsStrExt;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        std::fs::create_dir(root.join("directory")).unwrap();
        std::fs::write(root.join("file"), "x").unwrap();
        std::os::unix::fs::symlink("directory", root.join("to-directory")).unwrap();
        std::os::unix::fs::symlink("nowhere", root.join("dangling")).unwrap();
        let odd = "it's é\n".as_bytes();
        std::fs::create_dir(root.join(std::ffi::OsStr::from_bytes(odd))).unwrap();
        // Not UTF-8, where the filesystem takes it: a Mac's does not.
        let latin = b"caf\xe9";
        let latin_made = std::fs::create_dir(root.join(std::ffi::OsStr::from_bytes(latin))).is_ok();
        let kind = |name: &[u8]| {
            let mut path = root.as_os_str().as_bytes().to_vec();
            path.push(b'/');
            path.extend_from_slice(name);
            probed(&[path], root, "").0.roots
        };
        let local = |name: &[u8]| {
            let mut path = root.as_os_str().as_bytes().to_vec();
            path.push(b'/');
            path.extend_from_slice(name);
            local_kind(&Location::Local(std::ffi::OsStr::from_bytes(&path).into()))
        };
        let expected = [
            (&b"directory"[..], RootKind::Directory),
            (b"directory/", RootKind::Directory),
            (b"to-directory", RootKind::LinkToDirectory),
            // A trailing slash goes through the symlink.
            (b"to-directory/", RootKind::Directory),
            (b"file", RootKind::Other),
            // There, but no directory.
            (b"file/", RootKind::Other),
            (b"file//", RootKind::Other),
            (b"missing/", RootKind::Missing),
            (b"dangling", RootKind::Other),
            (b"missing", RootKind::Missing),
            (odd, RootKind::Directory),
        ];
        for (name, expected) in expected {
            assert_eq!(kind(name), [expected], "{name:?}");
            // This machine's roots are looked at directly, the same.
            assert_eq!(local(name), expected, "{name:?}");
        }
        if latin_made {
            assert_eq!(kind(latin), [RootKind::Directory]);
        }
    }

    /// `~` alone is the home directory, as the shell there reads it: what it
    /// is, and where, the probe says; `./~` is a name.
    #[test]
    fn a_tilde_alone_is_the_home_directory() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("me");
        std::fs::create_dir(&home).unwrap();
        let (probe, _) = probed(&[b"~".to_vec(), b"./~".to_vec()], &home, "cd /");
        assert_eq!(probe.home, home.to_str().unwrap());
        assert_eq!(probe.roots, [RootKind::Directory, RootKind::Missing]);
    }

    #[test]
    fn parses_a_probe() {
        let probe = parse(
            "machine_id=0123abcd\nos=Linux\narch=x86_64\nhost_dir=/home/me/.ferry/hosts/0123abcd\n\
             home=/home/me\ninstalled=no\nany_build=yes\ncargo=yes\nfetch=curl\nsum=yes\n",
        )
        .unwrap();
        assert_eq!(probe.machine_id, "0123abcd");
        assert_eq!(probe.os, "Linux");
        assert_eq!(probe.host_dir, "/home/me/.ferry/hosts/0123abcd");
        assert!(!probe.installed && probe.any_build && probe.cargo);
        assert_eq!(probe.fetch.as_deref(), Some("curl"));
        assert!(probe.downloads());
        assert!(probe.roots.is_empty());
        probe.checked().unwrap();
    }

    #[test]
    fn a_host_without_a_machine_id_is_refused() {
        let probe = parse("machine_id=\nos=Linux\narch=x86_64\nhost_dir=/h/hosts/\nhome=/h\ninstalled=no\nany_build=no\ncargo=no\nfetch=\nsum=no\n")
            .unwrap();
        let error = probe.checked().unwrap_err();
        assert!(error.to_string().contains("machine ID"));
    }

    /// The script runs on this machine as it would on a host, and ends once
    /// nothing more comes on its input.
    #[test]
    fn the_script_runs_here() {
        let home = tempfile::tempdir().unwrap();
        let (probe, _) = probed(&[], home.path(), "");
        match probe.checked() {
            Ok(()) => {
                assert!(
                    probe
                        .host_dir
                        .starts_with(&format!("{}/.ferry-test/hosts/", home.path().display()))
                );
                assert!(!probe.installed && !probe.any_build);
            }
            // A container without a machine ID: the script still reports it.
            Err(error) => assert!(error.to_string().contains("machine ID"), "{error}"),
        }
    }

    /// What a startup file prints before the probe, or after, is not read
    /// as what the probe found.
    #[test]
    fn what_the_shell_prints_is_not_the_probe() {
        let home = tempfile::tempdir().unwrap();
        let (probe, skipped) = probed(&[], home.path(), "echo arch=bogus; echo machine_id=0123");
        assert_eq!(skipped, b"arch=bogus\nmachine_id=0123\nos=bogus\n");
        let uname = |flag| {
            let output = Command::new("uname").arg(flag).output().unwrap();
            String::from_utf8(output.stdout).unwrap().trim().to_owned()
        };
        assert_eq!(probe.arch, uname("-m"));
        assert_eq!(probe.os, uname("-s"));
        assert_ne!(probe.machine_id, "0123");
    }
}
