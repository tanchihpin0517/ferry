//! Finishing directories, once nothing more is made in them, nor under
//! them: the finishers set each one's owner, permissions and mtime, as the
//! decider hands it to them, and only report what became of it.

use anyhow::Result;

use crate::dirs::DirCache;
use crate::interrupt::LetIn;
use crate::manifest::Entry;
use crate::report::ShownPath;

use super::State;
use super::apply::{Warned, set_attributes, setters_of};
use super::decider::depth;

/// How many directories are finished at once: as many as gained on the
/// filesystems measured, each in a directory of its own, as for deleting;
/// see [`crate::remove::DELETERS`].
pub(super) const FINISHERS: usize = 16;

/// Sets a directory's owner, permissions, and mtime, now that nothing more
/// is made in it nor under it. Each is tried, whatever came of those before
/// it; what this process may not set goes in `warned`, as `shown`.
pub(super) fn finish_directory(
    state: &State,
    dirs: &DirCache,
    path: &[u8],
    shown: &ShownPath,
    entry: &Entry,
    warned: &mut Warned,
) -> Result<()> {
    let directory = dirs.open(path)?;
    let stat = crate::fsys::fstat(&*directory)?;
    let current = (stat.uid, stat.gid);
    let set = set_attributes(
        state,
        shown,
        current,
        entry,
        setters_of(&*directory),
        warned,
    );
    // Its permissions were set, or were never to be: it is let in no more.
    let let_in = state.let_in.lock().expect("not poisoned").remove(path);
    if let Some(let_in) = let_in {
        let_in.disarm();
    }
    Ok(set?)
}

/// Gives each directory let into, and not finished, the permissions it had,
/// deepest first, so that each is still reached through its parent: the
/// transfer is over, and will set them no more.
pub(super) fn restore_let_in(state: &State) {
    let mut let_in: Vec<(Vec<u8>, LetIn)> =
        state.let_in.lock().expect("not poisoned").drain().collect();
    let_in.sort_by_key(|(path, _)| std::cmp::Reverse(depth(path)));
    // Each as it is dropped, in order.
    drop(let_in);
}
