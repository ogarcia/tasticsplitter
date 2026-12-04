//! Paces the packets clients send to the radio.
//!
//! The firmware throttles what comes in through its client API, per
//! connection (`PhoneAPI::handleToRadioPacket`): a text every 2 s, a
//! traceroute every 30 s, a position, waypoint, alert or telemetry packet
//! every 10 s. Every client shares the proxy's single connection, so two
//! of them talking at once would see the second one refused. The outbox
//! holds each packet until the radio will take it, and while the radio's
//! TX queue is full.

use std::collections::{HashMap, HashSet, VecDeque};

use crate::proto as pb;
use tokio::time::{Duration, Instant};

/// Extra spacing over the firmware's own limits: it timestamps a packet
/// when it reads it, which is not exactly when we wrote it.
const MARGIN: Duration = Duration::from_millis(250);
/// A packet still waiting after this long is given up on.
pub const MAX_WAIT: Duration = Duration::from_secs(45);
/// The radio tells us when its full TX queue frees up; if that word is
/// lost, try again after this long anyway.
const FULL_HOLD: Duration = Duration::from_secs(5);

/// The firmware's minimum interval between two packets of a port, if any.
fn min_interval(portnum: i32) -> Option<Duration> {
    use pb::PortNum as P;
    match P::try_from(portnum).ok()? {
        P::TextMessageApp => Some(Duration::from_secs(2)),
        P::TracerouteApp => Some(Duration::from_secs(30)),
        P::PositionApp | P::WaypointApp | P::AlertApp | P::TelemetryApp => {
            Some(Duration::from_secs(10))
        }
        _ => None,
    }
}

/// A packet waiting for its turn; its sender is in the core's `pending`.
#[derive(Debug)]
pub struct Outgoing {
    pub id: u32,
    pub portnum: i32,
    pub channel: u32,
    /// The encoded ToRadio.
    pub payload: Vec<u8>,
    pub queued_at: Instant,
}

#[derive(Default)]
pub struct Outbox {
    queue: VecDeque<Outgoing>,
    /// When the last packet of each throttled port went to the radio.
    last_sent: HashMap<i32, Instant>,
    /// Since when the radio's TX queue is full.
    full_since: Option<Instant>,
    /// The radio's TX queue as last reported: (free, maxlen).
    radio_queue: (u32, u32),
}

impl Outbox {
    pub fn push(&mut self, packet: Outgoing) {
        self.queue.push_back(packet);
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }

    /// Packets waiting for the radio to take them.
    pub fn len(&self) -> usize {
        self.queue.len()
    }

    /// Record the radio's TX queue from one of its QueueStatus.
    pub fn radio_queue_status(&mut self, free: u32, maxlen: u32, now: Instant) {
        self.radio_queue = (free, maxlen);
        if free == 0 {
            self.full_since.get_or_insert(now);
        } else {
            self.full_since = None;
        }
    }

    /// The radio's TX queue as last reported: (free, maxlen).
    pub fn radio_queue(&self) -> (u32, u32) {
        self.radio_queue
    }

    fn radio_full(&self, now: Instant) -> bool {
        self.full_since
            .is_some_and(|since| now.duration_since(since) < FULL_HOLD)
    }

    /// When a waiting packet of this port may go, if it must wait.
    fn eligible_at(&self, portnum: i32) -> Option<Instant> {
        let interval = min_interval(portnum)?;
        self.last_sent.get(&portnum).map(|t| *t + interval + MARGIN)
    }

    /// Take the packets that may go to the radio now, in order, and record
    /// them as sent. Packets of a port keep their order; a port that must
    /// wait doesn't hold up the others.
    pub fn ready(&mut self, now: Instant) -> Vec<Outgoing> {
        if self.radio_full(now) {
            return Vec::new();
        }
        let mut blocked = HashSet::new();
        let mut ready = Vec::new();
        let mut waiting = VecDeque::with_capacity(self.queue.len());
        for packet in std::mem::take(&mut self.queue) {
            let free = !blocked.contains(&packet.portnum)
                && self.eligible_at(packet.portnum).is_none_or(|at| at <= now);
            if free {
                if min_interval(packet.portnum).is_some() {
                    self.last_sent.insert(packet.portnum, now);
                }
                ready.push(packet);
            } else {
                blocked.insert(packet.portnum);
                waiting.push_back(packet);
            }
        }
        self.queue = waiting;
        ready
    }

    /// Take the packets that waited longer than `MAX_WAIT`.
    pub fn expired(&mut self, now: Instant) -> Vec<Outgoing> {
        let (expired, kept) = self
            .queue
            .drain(..)
            .partition(|p| now.duration_since(p.queued_at) >= MAX_WAIT);
        self.queue = kept;
        expired.into()
    }

    /// Take every waiting packet.
    pub fn drain(&mut self) -> Vec<Outgoing> {
        self.queue.drain(..).collect()
    }

    /// When something may change: a packet becomes due or expires, or a
    /// full radio queue is tried again.
    pub fn next_wakeup(&self) -> Option<Instant> {
        let mut next = self.full_since.map(|since| since + FULL_HOLD);
        for packet in &self.queue {
            let mut at = packet.queued_at + MAX_WAIT;
            if let Some(eligible) = self.eligible_at(packet.portnum) {
                at = at.min(eligible);
            }
            next = Some(next.map_or(at, |n| n.min(at)));
        }
        next
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEXT: i32 = pb::PortNum::TextMessageApp as i32;
    const POSITION: i32 = pb::PortNum::PositionApp as i32;
    const ADMIN: i32 = pb::PortNum::AdminApp as i32;

    fn packet(id: u32, portnum: i32, queued_at: Instant) -> Outgoing {
        Outgoing {
            id,
            portnum,
            channel: 0,
            payload: Vec::new(),
            queued_at,
        }
    }

    fn ids(packets: &[Outgoing]) -> Vec<u32> {
        packets.iter().map(|p| p.id).collect()
    }

    #[test]
    fn texts_are_spaced() {
        let t0 = Instant::now();
        let mut outbox = Outbox::default();
        outbox.push(packet(1, TEXT, t0));
        outbox.push(packet(2, TEXT, t0));
        outbox.push(packet(3, TEXT, t0));
        assert_eq!(ids(&outbox.ready(t0)), [1]);
        let due = outbox.next_wakeup().unwrap();
        assert_eq!(due, t0 + Duration::from_secs(2) + MARGIN);
        assert!(outbox.ready(due - Duration::from_millis(1)).is_empty());
        assert_eq!(ids(&outbox.ready(due)), [2]);
        assert_eq!(ids(&outbox.ready(due + Duration::from_secs(3))), [3]);
        assert!(outbox.is_empty());
    }

    #[test]
    fn a_waiting_port_does_not_hold_up_others() {
        let t0 = Instant::now();
        let mut outbox = Outbox::default();
        outbox.push(packet(1, TEXT, t0));
        outbox.push(packet(2, TEXT, t0));
        outbox.push(packet(3, POSITION, t0));
        outbox.push(packet(4, ADMIN, t0));
        assert_eq!(ids(&outbox.ready(t0)), [1, 3, 4]);
        // Admin is never throttled.
        outbox.push(packet(5, ADMIN, t0));
        assert_eq!(ids(&outbox.ready(t0)), [5]);
    }

    #[test]
    fn full_radio_queue_holds_everything() {
        let t0 = Instant::now();
        let mut outbox = Outbox::default();
        outbox.radio_queue_status(0, 16, t0);
        outbox.push(packet(1, ADMIN, t0));
        assert!(outbox.ready(t0).is_empty());
        assert_eq!(outbox.next_wakeup(), Some(t0 + FULL_HOLD));
        outbox.radio_queue_status(3, 16, t0 + Duration::from_secs(1));
        assert_eq!(ids(&outbox.ready(t0 + Duration::from_secs(1))), [1]);
        assert_eq!(outbox.radio_queue(), (3, 16));
    }

    #[test]
    fn full_radio_queue_is_retried_without_news() {
        let t0 = Instant::now();
        let mut outbox = Outbox::default();
        outbox.radio_queue_status(0, 16, t0);
        outbox.push(packet(1, ADMIN, t0));
        assert_eq!(ids(&outbox.ready(t0 + FULL_HOLD)), [1]);
    }

    #[test]
    fn long_waits_expire() {
        let t0 = Instant::now();
        let mut outbox = Outbox::default();
        outbox.push(packet(1, TEXT, t0));
        outbox.ready(t0);
        let late = t0 + Duration::from_secs(1);
        outbox.push(packet(2, TEXT, t0));
        outbox.push(packet(3, TEXT, late));
        assert!(
            outbox
                .expired(t0 + MAX_WAIT - Duration::from_millis(1))
                .is_empty()
        );
        assert_eq!(ids(&outbox.expired(t0 + MAX_WAIT)), [2]);
        assert_eq!(ids(&outbox.drain()), [3]);
    }
}
