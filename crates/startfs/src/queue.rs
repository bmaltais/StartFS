//! The bounded queues between the daemon and its peers.

use startfs_core::net::NodeId;
use startfs_core::protocol::Message;
use startfs_core::sync::{WINDOW_BATCHES, WINDOW_BYTES};
use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The most metadata messages, and bytes of them, held from one peer.
pub const INBOX_PEER_MESSAGES: usize = 8192;
pub const INBOX_PEER_BYTES: usize = 8 << 20;
/// The same for the messages that travel on streams of their own (chunk traffic).
pub const INBOX_PEER_BULK_MESSAGES: usize = 256;
pub const INBOX_PEER_BULK_BYTES: usize = 16 << 20;
/// The most held from all peers together. A lane with nothing in it still takes one message
/// past these, so no peer is kept out by what the others sent.
pub const INBOX_MESSAGES: usize = 16384;
pub const INBOX_BYTES: usize = 64 << 20;
/// The most metadata messages, and bytes of them, queued for one peer. What would go past
/// is dropped, and whatever sent it sends or asks again; dropped log entries and state are
/// counted as lost, which is what tells the syncer to.
pub const OUTBOX_MESSAGES: usize = 16384;
pub const OUTBOX_BYTES: usize = 16 << 20;
/// The same for chunk messages queued or on their way to one peer.
pub const OUTBOX_BULK_MESSAGES: usize = 4096;
pub const OUTBOX_BULK_BYTES: usize = 64 << 20;
/// A metadata message up to this long is not dropped for the bytes queued, only for the
/// count: acknowledgements, which let the peer move on, are this small.
pub const OUTBOX_SMALL: usize = 256;
// The syncer's window of unconfirmed entries must neither fill a peer's inbox lane nor
// overflow the queue to it.
const _: () = assert!(2 * WINDOW_BYTES <= INBOX_PEER_BYTES && WINDOW_BYTES < OUTBOX_BYTES);
const _: () = assert!(2 * WINDOW_BATCHES < INBOX_PEER_MESSAGES);
/// A lane with streams half read and nothing the daemon can take admits one more once
/// nothing has arrived for it this long: the half-read ones may be waiting for flow-control
/// credit that the held-back ones hold, and then nothing else would ever move.
const STALL_ADMIT: Duration = Duration::from_secs(1);

/// One peer's metadata (`false`) or bulk (`true`) messages. Each lane is first in, first out.
type Key = (NodeId, bool);

/// A message, the number of the connection it came over, and when it arrived (or the one it
/// replaced in line did).
type Waiting = (Instant, u64, Vec<u8>);

struct Lane {
    queue: VecDeque<Waiting>,
    /// Messages and bytes admitted and not yet taken: queued, or still being read.
    held: usize,
    held_bytes: usize,
    /// When a message was last admitted or a part of one last arrived.
    moved_at: Instant,
}

impl Lane {
    fn new() -> Self {
        Self {
            queue: VecDeque::new(),
            held: 0,
            held_bytes: 0,
            moved_at: Instant::now(),
        }
    }
}

#[derive(Default)]
struct State {
    lanes: BTreeMap<Key, Lane>,
    /// The lane last taken from; the next one is served after it.
    last: Option<Key>,
    held: usize,
    held_bytes: usize,
    queued: u64,
    queued_bytes: u64,
}

/// What has arrived and waits for the daemon, bounded in count and bytes. A reader asks for
/// room before it reads a message, and one that finds none leaves the stream unread, so QUIC
/// flow control slows the sender.
#[derive(Default)]
pub(crate) struct Inbox {
    state: Mutex<State>,
}

/// Room held for one message; given back if the message never arrives.
pub(crate) struct Slot {
    inbox: Arc<Inbox>,
    key: Key,
    len: usize,
    filled: bool,
}

impl Inbox {
    /// Room for a message of `len` bytes starting with `head` in `key`'s lane, if there is
    /// any. One that supersedes a queued message always has room: it takes that one's place.
    pub(crate) fn try_admit(self: &Arc<Self>, key: Key, head: &[u8], len: usize) -> Option<Slot> {
        let mut s = self.state.lock().unwrap();
        let (held, held_bytes) = (s.held, s.held_bytes);
        let lane = s.lanes.entry(key).or_insert_with(Lane::new);
        let (messages, bytes) = if key.1 {
            (INBOX_PEER_BULK_MESSAGES, INBOX_PEER_BULK_BYTES)
        } else {
            (INBOX_PEER_MESSAGES, INBOX_PEER_BYTES)
        };
        let within = lane.held < messages
            && lane.held_bytes + len <= bytes
            && held < INBOX_MESSAGES
            && held_bytes + len <= INBOX_BYTES;
        let unblock =
            lane.queue.is_empty() && (lane.held == 0 || lane.moved_at.elapsed() >= STALL_ADMIT);
        let replaces = Message::superseded_kind(head)
            .is_some_and(|kind| position(&lane.queue, kind).is_some());
        if !within && !unblock && !replaces {
            return None;
        }
        lane.held += 1;
        lane.held_bytes += len;
        lane.moved_at = Instant::now();
        s.held += 1;
        s.held_bytes += len;
        drop(s);
        Some(self.slot(key, len))
    }

    /// Room for a message that is taken whatever the inbox holds.
    pub(crate) fn admit(self: &Arc<Self>, key: Key, len: usize) -> Slot {
        let mut s = self.state.lock().unwrap();
        let lane = s.lanes.entry(key).or_insert_with(Lane::new);
        lane.held += 1;
        lane.held_bytes += len;
        s.held += 1;
        s.held_bytes += len;
        drop(s);
        self.slot(key, len)
    }

    fn slot(self: &Arc<Self>, key: Key, len: usize) -> Slot {
        Slot {
            inbox: self.clone(),
            key,
            len,
            filled: false,
        }
    }

    /// The next message and its connection's number, one lane after another.
    pub(crate) fn pop(&self) -> Option<(NodeId, u64, Vec<u8>)> {
        let mut s = self.state.lock().unwrap();
        let ready = |(_, lane): &(&Key, &Lane)| !lane.queue.is_empty();
        let after = s.last.and_then(|last| {
            s.lanes
                .range((std::ops::Bound::Excluded(last), std::ops::Bound::Unbounded))
                .find(ready)
        });
        let key = *after.or_else(|| s.lanes.iter().find(ready))?.0;
        let lane = s.lanes.get_mut(&key).expect("found above");
        let (_, connection, body) = lane.queue.pop_front().expect("found ready");
        lane.held -= 1;
        lane.held_bytes -= body.len();
        s.held -= 1;
        s.held_bytes -= body.len();
        s.queued -= 1;
        s.queued_bytes -= body.len() as u64;
        s.last = Some(key);
        Some((key.0, connection, body))
    }

    /// How long the message that has waited longest has been waiting.
    pub(crate) fn oldest_waiting(&self) -> Option<Duration> {
        let s = self.state.lock().unwrap();
        s.lanes
            .values()
            .filter_map(|lane| lane.queue.front())
            .map(|(arrived, ..)| arrived.elapsed())
            .max()
    }

    /// Messages and bytes waiting to be taken.
    pub(crate) fn queued(&self) -> (u64, u64) {
        let s = self.state.lock().unwrap();
        (s.queued, s.queued_bytes)
    }
}

/// Where the message of a superseded `kind` waits in `queue`.
fn position(queue: &VecDeque<Waiting>, kind: u8) -> Option<usize> {
    queue
        .iter()
        .position(|(.., m)| Message::superseded_kind(m) == Some(kind))
}

impl Slot {
    /// A part of the message arrived, so its lane is not stalled.
    pub(crate) fn moved(&self) {
        let mut s = self.inbox.state.lock().unwrap();
        s.lanes.get_mut(&self.key).expect("admitted").moved_at = Instant::now();
    }

    /// Queue the message this room was held for, which came over `connection`; `body` is as
    /// long as was asked for.
    pub(crate) fn fill(mut self, connection: u64, body: Vec<u8>) {
        debug_assert_eq!(body.len(), self.len);
        let mut s = self.inbox.state.lock().unwrap();
        self.filled = true;
        let s = &mut *s;
        let lane = s.lanes.get_mut(&self.key).expect("admitted");
        let old = Message::superseded_kind(&body).and_then(|k| position(&lane.queue, k));
        s.queued += 1;
        s.queued_bytes += body.len() as u64;
        let Some(at) = old else {
            lane.queue.push_back((Instant::now(), connection, body));
            return;
        };
        // The newest takes the older one's place in line, so gossip repeated faster than the
        // daemon takes it still gets its turn.
        lane.queue[at].1 = connection;
        let old = std::mem::replace(&mut lane.queue[at].2, body).len();
        lane.held -= 1;
        lane.held_bytes -= old;
        s.held -= 1;
        s.held_bytes -= old;
        s.queued -= 1;
        s.queued_bytes -= old as u64;
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        if self.filled {
            return;
        }
        let mut s = self.inbox.state.lock().unwrap();
        let lane = s.lanes.get_mut(&self.key).expect("admitted");
        lane.held -= 1;
        lane.held_bytes -= self.len;
        s.held -= 1;
        s.held_bytes -= self.len;
    }
}
