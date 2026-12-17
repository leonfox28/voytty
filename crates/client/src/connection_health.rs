//! Bound the lifetime of a silent authenticated transport independently of
//! QUIC's path timers. An idle terminal and a long command can both be healthy.
use futures_util::FutureExt;
use iroh::endpoint::{Connection, ConnectionStats, VarInt, WeakConnectionHandle};
use std::time::Duration;
use tokio::time::Instant;

const SAMPLE: Duration = Duration::from_secs(1);
const SUSPEND_GAP: Duration = Duration::from_secs(5);
const QUIET: Duration = Duration::from_secs(15);
const SECOND_PROBE: Duration = Duration::from_secs(7);
const FINAL_GRACE: Duration = Duration::from_secs(8);
// Normal connections reserve unreliable datagrams for transport probes.
// QUIC itself acknowledges these. No service dispatch or reply is required.
const PROBE: &[u8] = b"VT1";

pub(crate) fn acknowledgements(stats: &ConnectionStats) -> u64 {
    stats.frame_rx.acks.saturating_add(stats.frame_rx.path_acks)
}

#[derive(Clone, Copy, Default)]
struct Progress {
    acks: u64,
    received: u64,
    sent_probes: u64,
}

impl Progress {
    fn read(connection: &Connection) -> Self {
        Self::from_stats(&connection.stats())
    }

    fn from_stats(stats: &ConnectionStats) -> Self {
        Self {
            acks: acknowledgements(stats),
            received: stats.udp_rx.datagrams,
            sent_probes: stats.frame_tx.datagram,
        }
    }
}

enum Phase {
    Observing,
    FirstProbe,
    SecondProbe,
}

#[derive(Debug, PartialEq, Eq)]
enum Action {
    Wait,
    Probe,
    Retire,
}

struct Health {
    baseline: Progress,
    sampled: Instant,
    deadline: Instant,
    phase: Phase,
}

impl Health {
    fn new(now: Instant, baseline: Progress) -> Self {
        Self {
            baseline,
            sampled: now,
            deadline: now + QUIET,
            phase: Phase::Observing,
        }
    }

    fn check(&mut self, now: Instant, progress: Progress) -> Action {
        // A suspended process cannot infer an outage from missed timer ticks.
        // Give both probes their own response window even after a late wake.
        if progress.acks != self.baseline.acks || now > self.sampled + SUSPEND_GAP {
            *self = Self::new(now, progress);
            return Action::Wait;
        }
        self.sampled = now;
        if now < self.deadline {
            return Action::Wait;
        }
        match self.phase {
            Phase::Observing => {
                self.baseline.sent_probes = progress.sent_probes;
                self.phase = Phase::FirstProbe;
                self.deadline = now + SECOND_PROBE;
                Action::Probe
            }
            Phase::FirstProbe => {
                self.phase = Phase::SecondProbe;
                self.deadline = now + FINAL_GRACE;
                Action::Probe
            }
            Phase::SecondProbe => {
                // Receiving keep-alives does not prove that our uplink works.
                // But without DATAGRAM support or a working send queue, lack
                // of ACKs alone is inconclusive. Only total silence suffices.
                if progress.received == self.baseline.received
                    || progress
                        .sent_probes
                        .saturating_sub(self.baseline.sent_probes)
                        >= 2
                {
                    Action::Retire
                } else {
                    *self = Self::new(now, progress);
                    Action::Wait
                }
            }
        }
    }
}

/// Wait for this exact normal connection to close, retiring it if it stays
/// unresponsive. Never hold the last strong handle across an await. A watcher
/// has no access to a replacement connection, pairing, or application streams.
pub async fn watch(weak: WeakConnectionHandle) {
    let Some(initial) = weak.upgrade().as_ref().map(Progress::read) else {
        return;
    };
    let mut health = Health::new(Instant::now(), initial);
    let closed = weak.closed();
    tokio::pin!(closed);
    loop {
        tokio::select! {
            biased;
            _ = &mut closed => return,
            () = tokio::time::sleep_until((health.sampled + SAMPLE).min(health.deadline)) => {}
        }
        let Some(connection) = weak.upgrade() else {
            return;
        };
        // Bound the work even if a peer sends unsolicited datagrams. Older
        // peers can ignore probes because receipt is acknowledged by QUIC.
        let stats = connection.stats();
        if stats.frame_rx.datagram != 0 {
            let mut discard = [Default::default(), Default::default()];
            let _ = connection.read_many_datagrams(&mut discard).now_or_never();
        }
        let progress = Progress::from_stats(&stats);
        match health.check(Instant::now(), progress) {
            Action::Wait => {}
            Action::Probe => {
                // A queued probe may never leave the sender. Only frame_tx
                // counts as transmission when making the final decision.
                let _ = connection.send_datagram(PROBE.into());
            }
            Action::Retire => {
                let latest = Progress::read(&connection);
                if health.check(Instant::now(), latest) == Action::Retire {
                    connection.close(VarInt::from_u32(0), b"peer unresponsive");
                    return;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tick(health: &mut Health, at: Instant, progress: Progress, expected: Action) {
        while health.sampled + SAMPLE < at {
            assert_eq!(
                health.check(health.sampled + SAMPLE, progress),
                Action::Wait
            );
        }
        assert_eq!(health.check(at, progress), expected);
    }

    fn before_second_probe(start: Instant) -> Health {
        let mut health = Health::new(start, Progress::default());
        tick(
            &mut health,
            start + Duration::from_secs(15),
            Progress::default(),
            Action::Probe,
        );
        health
    }

    #[test]
    fn only_bidirectional_progress_cancels_a_proven_one_way_failure() {
        let start = Instant::now();
        for (received, sent_probes, decision) in [
            (0, 0, Action::Retire), // No route on which to send.
            (6, 0, Action::Wait),   // DATAGRAM unavailable.
            (6, 1, Action::Wait),   // One probe still queued.
            (6, 2, Action::Retire), // Peer pings still arrive on a broken uplink.
        ] {
            let mut health = before_second_probe(start);
            let progress = Progress {
                acks: 0,
                received,
                sent_probes,
            };
            tick(
                &mut health,
                start + Duration::from_secs(22),
                Progress {
                    sent_probes: sent_probes.min(1),
                    ..progress
                },
                Action::Probe,
            );
            tick(
                &mut health,
                start + Duration::from_secs(30),
                progress,
                decision,
            );
        }
    }

    #[test]
    fn late_ack_and_resume_from_sleep_each_get_a_fresh_observation_window() {
        let start = Instant::now();
        for (seconds, acks) in [(30, 1), (120, 0)] {
            let mut health = before_second_probe(start);
            tick(
                &mut health,
                start + Duration::from_secs(22),
                Progress::default(),
                Action::Probe,
            );
            tick(
                &mut health,
                start + Duration::from_secs(29),
                Progress::default(),
                Action::Wait,
            );
            let now = start + Duration::from_secs(seconds);
            let progress = Progress {
                acks,
                received: acks,
                sent_probes: 2,
            };
            assert_eq!(health.check(now, progress), Action::Wait);
            tick(&mut health, now + SAMPLE, progress, Action::Wait);
            tick(&mut health, now + SAMPLE * 2, progress, Action::Wait);
            tick(&mut health, now + QUIET, progress, Action::Probe);
        }
    }

    #[test]
    fn idle_terminal_with_quic_acknowledgements_never_needs_probes() {
        let start = Instant::now();
        let mut health = Health::new(start, Progress::default());
        let mut stats = ConnectionStats::default();
        for n in 1..=300 {
            if n % 2 == 0 {
                stats.frame_rx.path_acks += 1;
            } else {
                stats.frame_rx.acks += 1;
            }
            let progress = Progress {
                acks: acknowledgements(&stats),
                ..Progress::default()
            };
            tick(&mut health, start + SAMPLE * n, progress, Action::Wait);
        }
    }
}
