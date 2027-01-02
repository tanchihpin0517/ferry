//! The monitor's core, on made-up events and times.

use std::time::{Duration, Instant};

use super::*;

/// The design's times, but for a silence of 30 s, said as such.
const TIMING: Timing = Timing::STANDARD;

fn secs(seconds: u64) -> Duration {
    Duration::from_secs(seconds)
}

/// A client with one host, linked, its server as a worker carried by one
/// `ssh`, and a server on this machine, both with their streams: the host, its worker, the carrier,
/// the local worker, and the local server's process.
struct Client {
    core: Core,
    host: ScopeId,
    remote: ScopeId,
    carrier: ScopeId,
    local: ScopeId,
    server: ScopeId,
    start: Instant,
}

fn client() -> Client {
    let start = Instant::now();
    let mut core = Core::client(TIMING);
    let host = core.open(ROOT, New::Host, start);
    core.phase(host, Phase::Linked, start);
    let remote = core.open(host, New::Worker, start);
    let carrier = core.open(
        remote,
        New::Process {
            pid: 10,
            role: Role::Carrier,
        },
        start,
    );
    let local = core.open(ROOT, New::Worker, start);
    let server = core.open(
        local,
        New::Process {
            pid: 11,
            role: Role::Worker,
        },
        start,
    );
    core.joined(remote);
    core.joined(local);
    assert!(core.take().is_empty());
    Client {
        core,
        host,
        remote,
        carrier,
        local,
        server,
        start,
    }
}

fn ends(actions: &[Action]) -> Vec<ScopeId> {
    actions
        .iter()
        .filter_map(|action| match action {
            Action::End(scope, _) => Some(*scope),
            _ => None,
        })
        .collect()
}

fn over(actions: &[Action]) -> Option<&Reason> {
    actions.iter().find_map(|action| match action {
        Action::Over(reason) => Some(reason),
        _ => None,
    })
}

#[test]
fn a_transfer_whose_workers_are_done_ends_its_hosts_after_them() {
    let Client {
        mut core,
        host,
        remote,
        carrier,
        local,
        server,
        start,
    } = client();
    let link = core.open(host, New::Plain, start);
    core.done(remote, start);
    assert_eq!(core.take(), [Action::Close(remote)]);
    core.done(local, start);
    assert_eq!(core.take(), [Action::Close(local)]);
    // The local server ends as its control connection closes: its worker's
    // end is known.
    core.exited(server, start);
    core.worker_ended(remote, start);
    // Its worker is over, but its carrier still runs: nothing ends yet but
    // the local worker.
    let actions = core.take();
    assert_eq!(core.ending(ROOT), Some(&Reason::Done));
    assert_eq!(ends(&actions), [server, local]);
    assert!(!core.ended(host));
    core.exited(carrier, start);
    let actions = core.take();
    // The link closes once what works on the host ended, then the host, and
    // the transfer is over.
    assert_eq!(ends(&actions), [carrier, remote, link, host, ROOT]);
    assert_eq!(over(&actions), Some(&Reason::Done));
}

/// A worker whose control connection is read ends only once all it said
/// is read: why it failed, said as it ended, is the cause, not its end.
#[test]
fn a_worker_s_last_word_counts_before_its_end() {
    let Client {
        mut core,
        local,
        server,
        start,
        ..
    } = client();
    core.listening(local);
    core.exited(server, start + secs(1));
    assert!(core.ending(ROOT).is_none());
    core.failed(local, "the disk is full".to_owned(), start + secs(1));
    core.heard_all(local, start + secs(1));
    assert_eq!(
        core.ending(ROOT),
        Some(&Reason::Failed(Cause::Failed {
            worker: local,
            message: "the disk is full".to_owned(),
        }))
    );
    // Without a word, its end is the cause, once all it said is read.
    let Client {
        mut core,
        local,
        server,
        start,
        ..
    } = client();
    core.listening(local);
    core.exited(server, start + secs(1));
    core.heard_all(local, start + secs(2));
    assert_eq!(
        core.ending(ROOT),
        Some(&Reason::Failed(Cause::Gone { worker: local }))
    );
}

/// Word heard late, as what a stream carried, which a server says a second
/// after, counts from when it came, and never moves what was heard back.
#[test]
fn word_heard_late_counts_from_when_it_came() {
    let Client {
        mut core,
        host,
        start,
        ..
    } = client();
    core.heard(host, start + secs(20));
    core.heard(host, start + secs(12));
    core.tick(start + secs(49));
    assert!(core.take().is_empty());
    assert_eq!(core.next(), Some(start + secs(50)));
}

#[test]
fn a_host_that_goes_silent_is_lost_and_its_carriers_killed_at_once() {
    let Client {
        mut core,
        host,
        remote,
        carrier,
        local,
        server,
        start,
    } = client();
    core.heard(host, start + secs(10));
    core.tick(start + secs(39));
    assert!(core.take().is_empty());
    assert_eq!(core.next(), Some(start + secs(40)));
    core.tick(start + secs(40));
    let actions = core.take();
    let lost = Reason::Lost(Lost::Silent(secs(30)));
    assert!(actions.contains(&Action::End(host, lost.clone())));
    assert!(actions.contains(&Action::Signal(carrier, Signal::Kill)));
    assert!(actions.contains(&Action::End(remote, lost)));
    assert_eq!(
        core.ending(ROOT),
        Some(&Reason::Failed(Cause::Lost {
            host,
            how: Lost::Silent(secs(30)),
        }))
    );
    // The local server can be seen: it is waited for, not stopped.
    assert!(!actions.contains(&Action::Signal(server, Signal::Term)));
    assert!(!actions.contains(&Action::Close(local)));
    assert!(over(&actions).is_none());
    // It ends as its stream breaks, having said it was done.
    core.done(local, start + secs(41));
    core.exited(server, start + secs(41));
    let actions = core.take();
    assert!(actions.contains(&Action::Close(local)));
    assert!(matches!(
        over(&actions),
        Some(Reason::Failed(Cause::Lost { .. }))
    ));
}

/// A host ending in order whose link is then lost is cut, its workers'
/// ends no longer waited for: nothing more will come of them.
#[test]
fn a_host_ending_whose_link_is_lost_is_not_waited_for_any_more() {
    let Client {
        mut core,
        host,
        carrier,
        local,
        server,
        start,
        ..
    } = client();
    core.fail(Cause::Said("refused".to_owned()), start);
    core.take();
    core.lose(host, Lost::Ended, start);
    let actions = core.take();
    assert!(actions.contains(&Action::Signal(carrier, Signal::Kill)));
    assert!(core.ended(host));
    // The cause stays the first.
    assert_eq!(
        core.ending(ROOT),
        Some(&Reason::Failed(Cause::Said("refused".to_owned())))
    );
    core.exited(server, start);
    assert!(core.ended(local));
    assert_eq!(
        over(&core.take()),
        Some(&Reason::Failed(Cause::Said("refused".to_owned())))
    );
}

/// A host whose transfer ends for a failure elsewhere is still lost once
/// it goes silent: what is waited for there is waited for over its
/// connection, which may drop too. The cause stays the first.
#[test]
fn a_host_ending_for_a_failure_elsewhere_is_still_lost_once_silent() {
    let Client {
        mut core,
        host,
        remote,
        carrier,
        local,
        start,
        ..
    } = client();
    core.open(host, New::Plain, start);
    core.failed(local, "it broke".to_owned(), start + secs(1));
    core.take();
    // What is heard meanwhile counts.
    core.heard(host, start + secs(10));
    core.tick(start + secs(39));
    assert!(!ends(&core.take()).contains(&host));
    core.tick(start + secs(40));
    let actions = core.take();
    let lost = Reason::Lost(Lost::Silent(secs(30)));
    assert!(actions.contains(&Action::End(host, lost.clone())));
    assert!(actions.contains(&Action::End(remote, lost)));
    assert!(actions.contains(&Action::Signal(carrier, Signal::Kill)));
    assert_eq!(
        core.ending(ROOT),
        Some(&Reason::Failed(Cause::Failed {
            worker: local,
            message: "it broke".to_owned(),
        }))
    );
}

/// Once a host's link closes in order, as all that worked there is done,
/// its silence takes nothing for lost: the host's monitor ends as the link
/// closes, and so does its heartbeat.
#[test]
fn a_host_whose_link_closes_in_order_is_not_lost_by_its_silence() {
    let Client {
        mut core,
        host,
        remote,
        carrier,
        local,
        server,
        start,
    } = client();
    let link = core.open(host, New::Plain, start);
    let session = core.open(
        link,
        New::Process {
            pid: 12,
            role: Role::Carrier,
        },
        start,
    );
    core.done(remote, start);
    core.done(local, start);
    core.exited(server, start);
    core.worker_ended(remote, start);
    core.exited(carrier, start);
    assert!(core.take().contains(&Action::Close(link)));
    core.tick(start + secs(60));
    assert!(!ends(&core.take()).contains(&host));
    core.exited(session, start + secs(61));
    assert_eq!(over(&core.take()), Some(&Reason::Done));
}

#[test]
fn a_host_waited_for_to_link_is_lost_late_however_much_is_heard() {
    let start = Instant::now();
    let mut core = Core::client(TIMING);
    let host = core.open(ROOT, New::Host, start);
    // Logging in has no limit of the monitor's.
    assert_eq!(core.next(), None);
    core.phase(host, Phase::Linking, start + secs(5));
    core.heard(host, start + secs(20));
    core.tick(start + secs(34));
    assert!(core.take().is_empty());
    core.tick(start + secs(35));
    assert!(
        core.take()
            .contains(&Action::End(host, Reason::Lost(Lost::Late(secs(30)))))
    );
}

#[test]
fn a_first_ctrl_c_stops_each_side_and_a_second_soon_after_forces() {
    let Client {
        mut core,
        host,
        remote,
        carrier,
        local,
        server,
        start,
    } = client();
    core.interrupt(start);
    let actions = core.take();
    assert!(actions.contains(&Action::SendStop(host)));
    assert!(actions.contains(&Action::Close(remote)));
    assert!(actions.contains(&Action::Close(local)));
    assert!(actions.contains(&Action::Signal(server, Signal::Term)));
    // What carries a connection ends as it closes.
    assert!(!actions.contains(&Action::Signal(carrier, Signal::Term)));
    assert!(actions.contains(&Action::Note(Note::Stopping { within: secs(3) })));
    assert_eq!(core.ending(ROOT), Some(&Reason::Stopped));
    // What is awaited is said after a moment.
    core.tick(start + Duration::from_millis(1500));
    assert_eq!(
        core.take(),
        [Action::Note(Note::Awaiting(vec![remote, local]))]
    );
    core.interrupt(start + Duration::from_millis(2900));
    let actions = core.take();
    assert!(actions.contains(&Action::Signal(carrier, Signal::Kill)));
    assert!(actions.contains(&Action::Signal(server, Signal::Kill)));
    assert!(actions.contains(&Action::End(ROOT, Reason::Forced)));
    assert_eq!(over(&actions), Some(&Reason::Forced));
}

#[test]
fn a_ctrl_c_after_the_window_says_again_rather_than_forcing() {
    let Client {
        mut core,
        remote,
        local,
        start,
        ..
    } = client();
    core.interrupt(start);
    core.take();
    core.interrupt(start + secs(4));
    assert_eq!(
        core.take(),
        [
            Action::Note(Note::Awaiting(vec![remote, local])),
            Action::Note(Note::Stopping { within: secs(3) }),
        ]
    );
    // The window starts again from the press counted as a first.
    core.interrupt(start + secs(6));
    assert_eq!(over(&core.take()), Some(&Reason::Forced));
}

#[test]
fn a_request_to_terminate_never_forces_but_opens_the_window() {
    let Client {
        mut core, start, ..
    } = client();
    core.terminate(start);
    core.terminate(start + secs(1));
    assert!(over(&core.take()).is_none());
    core.interrupt(start + secs(2));
    assert_eq!(over(&core.take()), Some(&Reason::Forced));
}

#[test]
fn a_host_not_linked_yet_is_cut_when_stopped() {
    let start = Instant::now();
    let mut core = Core::client(TIMING);
    let host = core.open(ROOT, New::Host, start);
    core.phase(host, Phase::Hearing, start);
    let session = core.open(
        host,
        New::Process {
            pid: 12,
            role: Role::Carrier,
        },
        start,
    );
    core.interrupt(start + secs(1));
    let actions = core.take();
    assert!(!actions.contains(&Action::SendStop(host)));
    assert!(actions.contains(&Action::Signal(session, Signal::Kill)));
    assert!(actions.contains(&Action::End(host, Reason::Lost(Lost::Cut))));
    // Nothing else is waited for: the transfer is over, stopped.
    assert_eq!(over(&actions), Some(&Reason::Stopped));
}

#[test]
fn a_failure_waits_for_the_rest_and_a_ctrl_c_then_stops_them_keeping_the_cause() {
    let Client {
        mut core,
        host,
        remote,
        local,
        server,
        start,
        ..
    } = client();
    core.failed(local, "it broke".to_owned(), start);
    let cause = Reason::Failed(Cause::Failed {
        worker: local,
        message: "it broke".to_owned(),
    });
    assert_eq!(core.ending(ROOT), Some(&cause));
    assert!(core.take().is_empty());
    core.tick(start + secs(1));
    assert_eq!(
        core.take(),
        [Action::Note(Note::Awaiting(vec![remote, local]))]
    );
    core.interrupt(start + secs(2));
    let actions = core.take();
    assert!(actions.contains(&Action::SendStop(host)));
    assert!(actions.contains(&Action::Close(remote)));
    assert!(actions.contains(&Action::Signal(server, Signal::Term)));
    assert_eq!(core.ending(ROOT), Some(&cause));
}

#[test]
fn a_worker_that_ends_without_saying_it_was_done_fails_the_transfer() {
    let Client {
        mut core,
        local,
        server,
        start,
        ..
    } = client();
    core.exited(server, start);
    assert_eq!(
        core.ending(ROOT),
        Some(&Reason::Failed(Cause::Gone { worker: local }))
    );
}

#[test]
fn the_first_failure_is_the_cause() {
    let Client {
        mut core,
        remote,
        local,
        start,
        ..
    } = client();
    core.failed(remote, "first".to_owned(), start);
    core.failed(local, "second".to_owned(), start);
    assert_eq!(
        core.ending(ROOT),
        Some(&Reason::Failed(Cause::Failed {
            worker: remote,
            message: "first".to_owned(),
        }))
    );
}

#[test]
fn a_scope_opened_under_one_ending_ends_at_once() {
    let Client {
        mut core,
        host,
        start,
        ..
    } = client();
    core.interrupt(start);
    core.take();
    let late = core.open(
        host,
        New::Process {
            pid: 13,
            role: Role::Worker,
        },
        start,
    );
    assert_eq!(core.ending(late), Some(&Reason::Stopped));
    assert_eq!(core.take(), [Action::Signal(late, Signal::Term)]);
}

/// As a failure ends the transfer, and a Ctrl-C then stops what is left of
/// it, what starts only after, as a server on this machine, is told to stop
/// too.
#[test]
fn what_is_opened_after_a_failure_and_a_ctrl_c_is_told_to_stop() {
    let Client {
        mut core,
        local,
        start,
        ..
    } = client();
    core.failed(local, "it broke".to_owned(), start);
    let role = Role::Worker;
    // Before the Ctrl-C, it is waited for, as the rest is.
    let waited = core.open(local, New::Process { pid: 13, role }, start);
    assert!(core.take().is_empty());
    core.interrupt(start + secs(1));
    assert!(core.take().contains(&Action::Signal(waited, Signal::Term)));
    let late = core.open(local, New::Process { pid: 14, role }, start + secs(1));
    assert_eq!(core.take(), [Action::Signal(late, Signal::Term)]);
}

/// A host cut as its first session was started, and not opened yet: what
/// carries that is killed as it is opened, as it would have been with it.
#[test]
fn what_carries_a_host_already_cut_is_killed_as_it_is_opened() {
    let start = Instant::now();
    let mut core = Core::client(TIMING);
    let host = core.open(ROOT, New::Host, start);
    let link = core.open(host, New::Plain, start);
    // Another side has yet to end, so that the transfer is not over.
    core.open(ROOT, New::Worker, start);
    core.interrupt(start);
    assert!(over(&core.take()).is_none());
    let role = Role::Carrier;
    let session = core.open(link, New::Process { pid: 13, role }, start);
    let killed = Action::Signal(session, Signal::Kill);
    assert!(core.take().contains(&killed));
    assert!(core.ended(session));
}

#[test]
fn pauses_are_said_not_timed_out() {
    let Client {
        mut core,
        host,
        server,
        start,
        ..
    } = client();
    core.paused(server);
    // Its host is heard from all the while.
    for minute in 1..=60 {
        core.heard(host, start + secs(minute * 20));
        core.tick(start + secs(minute * 20));
    }
    core.resumed(server);
    assert_eq!(
        core.take(),
        [
            Action::Note(Note::Paused(server)),
            Action::Note(Note::Resumed(server)),
        ]
    );
}

/// A host's monitor with two workers started.
fn host() -> (Core, ScopeId, ScopeId, ScopeId, Instant) {
    let start = Instant::now();
    let mut core = Core::host(TIMING, start);
    let listener = core.open(ROOT, New::Plain, start);
    let server = core.open(
        ROOT,
        New::Process {
            pid: 20,
            role: Role::Worker,
        },
        start,
    );
    let check = core.open(
        ROOT,
        New::Process {
            pid: 21,
            role: Role::Worker,
        },
        start,
    );
    (core, listener, server, check, start)
}

#[test]
fn a_host_monitor_not_followed_in_time_ends_what_it_started_within_the_grace() {
    let (mut core, listener, server, check, start) = host();
    assert_eq!(core.next(), Some(start + secs(30)));
    core.tick(start + secs(30));
    let actions = core.take();
    let lost = Reason::Lost(Lost::Late(secs(30)));
    assert!(actions.contains(&Action::End(ROOT, lost.clone())));
    assert!(actions.contains(&Action::End(listener, lost.clone())));
    assert!(actions.contains(&Action::Signal(server, Signal::Term)));
    assert!(actions.contains(&Action::Signal(check, Signal::Term)));
    core.exited(check, start + secs(31));
    core.take();
    assert_eq!(core.next(), Some(start + secs(60)));
    core.tick(start + secs(60));
    let actions = core.take();
    assert!(actions.contains(&Action::Signal(server, Signal::Kill)));
    assert!(actions.contains(&Action::Note(Note::Abandoned(vec![server]))));
    assert_eq!(over(&actions), Some(&lost));
}

#[test]
fn a_host_monitor_whose_workers_end_within_the_grace_ends_without_killing() {
    let (mut core, _, server, check, start) = host();
    core.phase(ROOT, Phase::Linked, start + secs(1));
    core.heard(ROOT, start + secs(5));
    core.lose(ROOT, Lost::Ended, start + secs(6));
    core.take();
    core.exited(server, start + secs(7));
    core.exited(check, start + secs(8));
    let actions = core.take();
    assert!(
        !actions
            .iter()
            .any(|action| matches!(action, Action::Signal(_, Signal::Kill)))
    );
    assert_eq!(over(&actions), Some(&Reason::Lost(Lost::Ended)));
}

#[test]
fn a_host_monitor_told_to_stop_waits_for_its_workers_and_keeps_its_link() {
    let (mut core, _, server, check, start) = host();
    core.phase(ROOT, Phase::Linked, start);
    core.stop(start + secs(1));
    let actions = core.take();
    assert!(actions.contains(&Action::Signal(server, Signal::Term)));
    assert!(actions.contains(&Action::Signal(check, Signal::Term)));
    core.tick(start + secs(2));
    assert_eq!(
        core.take(),
        [Action::Note(Note::Awaiting(vec![server, check]))]
    );
    core.exited(server, start + secs(3));
    core.exited(check, start + secs(3));
    assert!(over(&core.take()).is_none());
    assert_eq!(core.ending(ROOT), None);
    // Once the client closes the link, nothing is left to wait for.
    core.lose(ROOT, Lost::Ended, start + secs(4));
    assert_eq!(over(&core.take()), Some(&Reason::Lost(Lost::Ended)));
}

/// A stop, or the link lost, whenever it comes, misses nothing that is
/// started: before it is opened, it ends as it is, so that it is not
/// started; once it is, it is signalled; once it ended, it is not.
#[test]
fn a_host_monitor_ends_what_it_starts_whenever_it_is_told() {
    let new = New::Process {
        pid: 0,
        role: Role::Worker,
    };
    let lost = Reason::Lost(Lost::Ended);
    for (stop, reason) in [(true, Reason::Stopped), (false, lost)] {
        let (mut core, _, server, check, start) = host();
        core.phase(ROOT, Phase::Linked, start);
        let end = |core: &mut Core| match stop {
            true => core.stop(start),
            false => core.lose(ROOT, Lost::Ended, start),
        };
        core.exited(check, start);
        end(&mut core);
        let actions = core.take();
        assert!(actions.contains(&Action::Signal(server, Signal::Term)));
        assert!(!actions.contains(&Action::Signal(check, Signal::Term)));
        let late = core.open(ROOT, new, start);
        assert_eq!(core.ending(late), Some(&reason));
        core.exited(late, start);
        core.let_go(late);
        // Told again, it does nothing twice.
        core.take();
        end(&mut core);
        assert!(core.take().is_empty());
        // What is left is all that is waited for.
        core.exited(server, start);
        assert_eq!(over(&core.take()).is_some(), !stop);
    }
}

#[test]
fn the_beat_and_silence_are_shortened_together() {
    let timing = Timing {
        beat: secs(1),
        silence: secs(6),
        ..TIMING
    };
    let start = Instant::now();
    let mut core = Core::host(timing, start);
    core.phase(ROOT, Phase::Linked, start);
    core.tick(start + secs(6));
    assert_eq!(
        over(&core.take()),
        Some(&Reason::Lost(Lost::Silent(secs(6))))
    );
}

/// A watch with one host, linked: the core, the host, its link.
fn watch() -> (Core, ScopeId, ScopeId, Instant) {
    let start = Instant::now();
    let mut core = Core::watch(TIMING);
    let host = core.open(ROOT, New::Host, start);
    core.phase(host, Phase::Linked, start);
    let link = core.open(host, New::Plain, start);
    assert!(core.take().is_empty());
    (core, host, link, start)
}

/// A round of a watch: a worker on the host, carried by one `ssh`, and one
/// on this machine, with its process.
struct Round {
    remote: ScopeId,
    carrier: ScopeId,
    local: ScopeId,
    server: ScopeId,
}

fn round(core: &mut Core, host: ScopeId, now: Instant, pid: u32) -> Round {
    let remote = core.open(host, New::Worker, now);
    let carrier = core.open(
        remote,
        New::Process {
            pid,
            role: Role::Carrier,
        },
        now,
    );
    let local = core.open(ROOT, New::Worker, now);
    let server = core.open(
        local,
        New::Process {
            pid: pid + 1,
            role: Role::Worker,
        },
        now,
    );
    Round {
        remote,
        carrier,
        local,
        server,
    }
}

fn round_over(actions: &[Action]) -> Option<&Vec<ScopeId>> {
    actions.iter().find_map(|action| match action {
        Action::RoundOver(gone) => Some(gone),
        _ => None,
    })
}

#[test]
fn a_watch_s_round_is_over_once_all_in_it_ended_and_its_host_stays() {
    let (mut core, host, link, start) = watch();
    for pid in [10, 20] {
        let Round {
            remote,
            carrier,
            local,
            server,
        } = round(&mut core, host, start, pid);
        core.done(remote, start);
        core.done(local, start);
        core.exited(server, start);
        core.worker_ended(remote, start);
        // Its workers are done, but a carrier of its stream still runs.
        assert!(round_over(&core.take()).is_none());
        core.exited(carrier, start);
        let actions = core.take();
        // Each ends, done, what is under it first, and is let go.
        let mut ended = ends(&actions);
        ended.sort();
        let mut gone = vec![remote, carrier, local, server];
        gone.sort();
        assert_eq!(ended, gone);
        assert!(
            actions
                .iter()
                .filter(|action| matches!(action, Action::End(..)))
                .all(|action| matches!(action, Action::End(_, Reason::Done)))
        );
        assert_eq!(round_over(&actions), Some(&gone));
        // The transfer goes on, its host linked.
        assert!(over(&actions).is_none());
        assert_eq!(core.ending(ROOT), None);
        assert!(!core.ended(host));
        assert!(!actions.contains(&Action::Close(link)));
    }
    // Stopped between rounds, the host is told so, and its link closed, as
    // nothing runs there.
    core.interrupt(start);
    let actions = core.take();
    assert!(actions.contains(&Action::SendStop(host)));
    assert!(actions.contains(&Action::Close(link)));
    assert_eq!(over(&actions), Some(&Reason::Stopped));
}

#[test]
fn the_watcher_lasts_the_watch_and_counts_in_no_round() {
    let (mut core, host, link, start) = watch();
    let watcher = core.open(host, New::Lasting, start);
    let Round {
        remote,
        carrier,
        local,
        server,
    } = round(&mut core, host, start, 10);
    core.done(remote, start);
    core.done(local, start);
    core.exited(server, start);
    core.worker_ended(remote, start);
    core.exited(carrier, start);
    let actions = core.take();
    let mut gone = vec![remote, carrier, local, server];
    gone.sort();
    assert_eq!(round_over(&actions), Some(&gone));
    assert!(!ends(&actions).contains(&watcher));
    // Stopped, the watcher is told to stop as a worker is, and waited for.
    core.interrupt(start);
    let actions = core.take();
    assert!(actions.contains(&Action::Close(watcher)));
    assert!(!actions.contains(&Action::Close(link)));
    core.worker_ended(watcher, start);
    let actions = core.take();
    assert!(actions.contains(&Action::Close(link)));
    assert_eq!(over(&actions), Some(&Reason::Stopped));
}

#[test]
fn a_round_that_fails_ends_the_watch() {
    let (mut core, host, _, start) = watch();
    let Round { remote, local, .. } = round(&mut core, host, start, 10);
    core.done(local, start);
    core.failed(remote, "No space left on device".to_owned(), start);
    let actions = core.take();
    assert!(round_over(&actions).is_none());
    assert_eq!(
        core.ending(ROOT),
        Some(&Reason::Failed(Cause::Failed {
            worker: remote,
            message: "No space left on device".to_owned(),
        }))
    );
}

#[test]
fn a_host_monitor_lets_go_of_what_exited() {
    let (mut core, _, server, check, start) = host();
    core.phase(ROOT, Phase::Linked, start);
    core.exited(server, start);
    core.let_go(server);
    // One still running is kept.
    core.let_go(check);
    core.stop(start + secs(1));
    let actions = core.take();
    assert!(!actions.contains(&Action::Signal(server, Signal::Term)));
    assert!(actions.contains(&Action::Signal(check, Signal::Term)));
    core.tick(start + secs(2));
    assert_eq!(core.take(), [Action::Note(Note::Awaiting(vec![check]))]);
}

/// A server on a host, its streams not there yet, and a stream's channel to
/// it, with a server on this machine: the core, the server, the channel,
/// the local server, and when they started.
fn joining() -> (Core, ScopeId, ScopeId, ScopeId, Instant) {
    joining_in(false)
}

/// As [`joining`], in a `watch` or not.
fn joining_in(watch: bool) -> (Core, ScopeId, ScopeId, ScopeId, Instant) {
    let start = Instant::now();
    let mut core = if watch {
        Core::watch(TIMING)
    } else {
        Core::client(TIMING)
    };
    let host = core.open(ROOT, New::Host, start);
    core.phase(host, Phase::Linked, start);
    let local = core.open(ROOT, New::Worker, start);
    let remote = core.open(host, New::Worker, start);
    let channel = core.open(
        remote,
        New::Process {
            pid: 20,
            role: Role::Stream { session: false },
        },
        start,
    );
    assert!(core.take().is_empty());
    (core, remote, channel, local, start)
}

/// A stream's channel that ends before its server had its streams fails the
/// transfer, once that server, asked, says so, and each server still without
/// them, which would wait for them for ever, is told it is over; one that
/// ends after is its stream's end.
#[test]
fn a_streams_channel_that_ends_before_it_got_through_fails_the_transfer() {
    let (mut core, remote, channel, local, start) = joining();
    core.joined(local);
    core.exited(channel, start);
    assert_eq!(core.take(), [Action::Ask(remote)]);
    assert!(core.ending(ROOT).is_none());
    core.lacks(remote, start);
    let cause = Reason::Failed(Cause::Unjoined {
        channel,
        worker: remote,
        late: None,
        session: false,
    });
    assert_eq!(core.ending(ROOT), Some(&cause));
    let actions = core.take();
    assert!(actions.contains(&Action::Close(remote)));
    // The one that has its streams sees them end.
    assert!(!actions.contains(&Action::Close(local)));

    let (mut core, remote, channel, _, start) = joining();
    core.joined(remote);
    core.exited(channel, start);
    assert!(core.take().is_empty());
    assert!(core.ending(ROOT).is_none());
}

/// A stream's channel may be seen to end before anything its server said is
/// heard, as they come by different ways, and a small transfer is soon done:
/// however late that is, a transfer done is done.
#[test]
fn a_channel_seen_to_end_before_its_server_is_heard_fails_nothing() {
    // What is heard after, of the two servers, in the order each says it.
    for heard in [
        &[Said::Joined, Said::Started, Said::Done][..],
        // The other server's word alone, this one's later still.
        &[Said::PeerStarted, Said::Joined, Said::Started, Said::Done],
        &[Said::PeerStarted, Said::PeerDone, Said::Joined, Said::Done],
    ] {
        for watch in [false, true] {
            for carries in [false, true] {
                let (mut core, remote, stream, local, start) = joining_in(watch);
                let role = Role::Channel;
                let late = core.open(remote, New::Process { pid: 22, role }, start);
                // Seen to end before it was said to carry a stream, even.
                if carries {
                    core.exited(late, start);
                    core.carries(late, start);
                } else {
                    core.exited(late, start);
                }
                core.exited(stream, start);
                assert_eq!(core.take(), [Action::Ask(remote)]);
                // Far past any silence, but for the host's.
                let host = core.parent(remote).unwrap();
                let mut now = start;
                for _ in 0..10 {
                    now += secs(20);
                    core.heard(host, now);
                    core.tick(now);
                }
                for said in heard {
                    match said {
                        Said::Joined => core.joined(remote),
                        Said::Started | Said::PeerStarted => core.started(),
                        Said::Done => core.done(remote, now),
                        Said::PeerDone => core.done(local, now),
                    }
                    assert!(
                        !matches!(core.ending(ROOT), Some(Reason::Failed(_))),
                        "{heard:?}"
                    );
                }
                if !heard.contains(&Said::PeerDone) {
                    core.done(local, now);
                }
                core.worker_ended(local, now);
                core.worker_ended(remote, now);
                let actions = core.take();
                if watch {
                    let over = |action: &Action| matches!(action, Action::RoundOver(_));
                    assert!(actions.iter().any(over), "{heard:?}: {actions:?}");
                    assert!(core.ending(ROOT).is_none());
                } else {
                    assert_eq!(core.ending(ROOT), Some(&Reason::Done), "{heard:?}");
                }
            }
        }
    }
}

/// What a server says, in [`a_channel_seen_to_end_before_its_server_is_heard_fails_nothing`].
#[derive(Debug, PartialEq, Eq)]
enum Said {
    Joined,
    Started,
    Done,
    PeerStarted,
    PeerDone,
}

/// A failure said after the streams started is the cause, though a stream's
/// channel, which ends of it, was seen to end first: what was said before it
/// says that the channel got through. One said before is for the channel.
#[test]
fn a_channel_seen_to_end_first_is_the_cause_only_of_what_it_failed() {
    let failed = |worker| Cause::Failed {
        worker,
        message: "the disk is full".to_owned(),
    };
    let (mut core, _, channel, local, start) = joining();
    core.exited(channel, start);
    core.joined(local);
    core.started();
    core.failed(local, "the disk is full".to_owned(), start);
    assert_eq!(core.ending(ROOT), Some(&Reason::Failed(failed(local))));

    let (mut core, remote, channel, local, start) = joining();
    let unjoined = Cause::Unjoined {
        channel,
        worker: remote,
        late: None,
        session: false,
    };
    core.exited(channel, start);
    core.joined(local);
    core.failed(local, "the stream ended".to_owned(), start);
    assert_eq!(core.ending(ROOT), Some(&Reason::Failed(unjoined.clone())));

    // As what was being prepared is, whichever is seen first.
    for first in [false, true] {
        let (mut core, _, channel, _, start) = joining();
        if first {
            core.exited(channel, start);
        }
        core.said("broken pipe".to_owned(), start);
        core.exited(channel, start);
        assert_eq!(
            core.ending(ROOT),
            Some(&Reason::Failed(unjoined.clone())),
            "first: {first}"
        );
    }
    // But not where the client ended the channel itself, as it gave up.
    let (mut core, _, channel, _, start) = joining();
    core.exited_so(channel, true, start);
    core.said("the server is gone".to_owned(), start);
    let said = Cause::Said("the server is gone".to_owned());
    assert_eq!(core.ending(ROOT), Some(&Reason::Failed(said)));
}

/// A server that ends without a word, as its stream broke, is the cause no
/// more than one that says so, whichever is seen first; nor is a channel
/// that ended after the one that took it along.
#[test]
fn the_channel_that_ended_first_is_the_cause_of_what_ended_with_it() {
    for first in [false, true] {
        let (mut core, remote, channel, local, start) = joining();
        let unjoined = Cause::Unjoined {
            channel,
            worker: remote,
            late: None,
            session: false,
        };
        if first {
            core.exited(channel, start);
        }
        core.worker_ended(local, start);
        core.exited(channel, start);
        let cause = Some(&Reason::Failed(unjoined));
        assert_eq!(core.ending(ROOT), cause, "first: {first}");
    }

    let (mut core, remote, channel, _, start) = joining();
    let role = Role::Stream { session: false };
    let second = core.open(remote, New::Process { pid: 22, role }, start);
    core.exited(second, start);
    core.exited(channel, start + secs(1));
    core.lacks(remote, start + secs(1));
    let unjoined = Cause::Unjoined {
        channel: second,
        worker: remote,
        late: None,
        session: false,
    };
    assert_eq!(core.ending(ROOT), Some(&Reason::Failed(unjoined)));
}

/// The server at the stream's other end, which saw it end, may say so
/// first: the channel is the cause still, unless the monitor killed it, as
/// it does once the transfer fails for anything else.
#[test]
fn a_streams_channel_that_ended_is_the_cause_whatever_its_peer_said() {
    let (mut core, remote, channel, local, start) = joining();
    core.failed(local, "the stream ended".to_owned(), start);
    assert!(core.take().contains(&Action::Signal(channel, Signal::Kill)));
    core.exited_so(channel, false, start);
    assert_eq!(
        core.ending(ROOT),
        Some(&Reason::Failed(Cause::Unjoined {
            channel,
            worker: remote,
            late: None,
            session: false,
        }))
    );

    let (mut core, _, channel, local, start) = joining();
    core.failed(local, "the disk is full".to_owned(), start);
    core.exited_so(channel, true, start);
    assert_eq!(
        core.ending(ROOT),
        Some(&Reason::Failed(Cause::Failed {
            worker: local,
            message: "the disk is full".to_owned(),
        }))
    );
}

/// A stream's channel that does not get through within the silence, however
/// much is heard from its host, fails the transfer, once the server says it
/// does not have it, and is killed.
#[test]
fn a_streams_channel_that_never_gets_through_fails_the_transfer() {
    let (mut core, remote, channel, _, start) = joining();
    let host = core.parent(remote).unwrap();
    core.heard(host, start + secs(20));
    assert_eq!(core.next(), Some(start + secs(30)));
    core.tick(start + secs(29));
    assert!(core.ending(ROOT).is_none());
    core.tick(start + secs(30));
    assert_eq!(core.take(), [Action::Ask(remote)]);
    assert!(core.ending(ROOT).is_none());
    // Asked once.
    core.tick(start + secs(31));
    assert!(core.take().is_empty());
    core.lacks(remote, start + secs(31));
    assert_eq!(
        core.ending(ROOT),
        Some(&Reason::Failed(Cause::Unjoined {
            channel,
            worker: remote,
            late: Some(secs(30)),
            session: false,
        }))
    );
    let actions = core.take();
    assert!(actions.contains(&Action::Close(remote)));
    assert!(actions.contains(&Action::Signal(channel, Signal::Kill)));
}

/// Once either server says the streams started, each has them: what the
/// other says so itself may wait behind the data it sends, past any silence.
#[test]
fn streams_that_started_are_there_for_both_servers() {
    let (mut core, _, channel, _, start) = joining();
    core.started();
    assert_eq!(core.next(), Some(start + secs(30)));
    core.heard(
        core.parent(core.parent(channel).unwrap()).unwrap(),
        start + secs(29),
    );
    core.tick(start + secs(31));
    assert!(core.ending(ROOT).is_none());
    core.exited(channel, start + secs(31));
    assert!(core.ending(ROOT).is_none());
}

/// A channel that did not get through yet is killed as the user stops the
/// transfer, as it may wait for a password; one that did ends as what it
/// carries does.
#[test]
fn a_channel_not_through_is_killed_as_the_transfer_stops() {
    for through in [false, true] {
        let (mut core, remote, _, _, start) = joining();
        let channel = core.open(
            remote,
            New::Process {
                pid: 21,
                role: Role::Channel,
            },
            start,
        );
        if through {
            core.through(channel);
        }
        core.interrupt(start);
        assert_eq!(
            core.take().contains(&Action::Signal(channel, Signal::Kill)),
            !through
        );
    }
}

/// A stream's session that the client waited for as a channel, which one
/// refused fails nothing for, as the transfer goes on with fewer, fails it
/// once it carries the stream, until the server says it has it.
#[test]
fn a_channel_that_carries_a_stream_is_the_streams_from_then_on() {
    for (carries, has, before) in [
        (false, false, false),
        (true, false, false),
        (true, true, false),
        // It ended as others were waited for still.
        (true, false, true),
    ] {
        let (mut core, remote, stream, _, start) = joining();
        core.through(stream);
        let channel = core.open(
            remote,
            New::Process {
                pid: 21,
                role: Role::Channel,
            },
            start,
        );
        if before {
            core.exited(channel, start);
            assert!(core.ending(ROOT).is_none());
        }
        if carries {
            core.carries(channel, start);
        }
        if has {
            core.started();
        }
        core.exited(channel, start);
        assert_eq!(core.take().contains(&Action::Ask(remote)), carries && !has);
        if carries && !has {
            core.lacks(remote, start);
        }
        let cause = Reason::Failed(Cause::Unjoined {
            channel,
            worker: remote,
            late: None,
            session: true,
        });
        assert_eq!(
            core.ending(ROOT),
            (carries && !has).then_some(&cause),
            "carries: {carries}, has: {has}"
        );
    }
}
