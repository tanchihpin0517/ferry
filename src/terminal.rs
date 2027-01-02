//! The terminal's settings put back, such as its echo, once a login or a
//! password was asked for in it.

use std::os::fd::AsFd;

use rustix::termios::{self, OptionalActions, Termios};

/// Whether this process has the terminal, rather than run in the background
/// of the shell that does, as with `ferry … &`.
fn ours(terminal: impl AsFd) -> bool {
    termios::tcgetpgrp(terminal).is_ok_and(|group| group == rustix::process::getpgrp())
}

/// The settings of `terminal`, to put back: none while this process runs in
/// the background, as they are then the shell's own, which reads a line with
/// them.
pub fn settings(terminal: impl AsFd) -> Option<Termios> {
    ours(&terminal)
        .then(|| termios::tcgetattr(&terminal).ok())
        .flatten()
}

/// Puts back the `settings` of `terminal`. In the background, they are the
/// shell's to put back, and setting them would stop this process, and all in
/// its group, by SIGTTOU: it would neither say why it ends, nor end.
pub fn put_back(terminal: impl AsFd, settings: &Termios) {
    if ours(&terminal) {
        let _ = termios::tcsetattr(&terminal, OptionalActions::Now, settings);
    }
}
