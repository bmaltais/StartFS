//! Log exchange with peers over a [`Transport`].
//!
//! Each node tells its peers what it holds (`Hello`) and pushes whatever a
//! peer lacks (`Entries`). Hellos repeat every [`HELLO_INTERVAL`], so after a
//! partition heals or a node restarts the peers catch each other up without
//! any leader or quorum.
//!
//! A peer is sent no more than it takes. Entries go a batch a round, and no more
//! than [`WINDOW_BYTES`] or [`WINDOW_BATCHES`] of them are outstanding to it until
//! its hellos cover them. A state chunk has no answer of
//! its own (only the last one moves the peer's frontier), so the next is sent
//! once the transport holds less than a chunk for the peer. A peer that says it
//! is behind is sent neither.
//!
//! A peer that needs state needs it from one member, and nothing says who else is
//! sending: the members take turns by id, each waiting [`Syncer::set_state_turn`]
//! per member before it that could serve, and stop once the peer's hellos cover
//! what they are sending. A sender drops its transfer once it knows of a loss and starts
//! over after the peer's next hello, but it can learn too late, and one on release 1.18.5
//! carries on. A chunk does not say what came before it, so the receiver judges by the
//! connection ([`Transport::recv_on_connection`]): the transfer whose chunk is the first
//! taken from a peer, or the first over a new connection to it, may be missing some, from
//! its start for all the receiver knows, unless its opening ([`StateChunk::opening`])
//! follows on that connection. Its last chunk is refused, once: the sender then sends the
//! state again, and over the same connection that is taken.

use crate::clock::Clock;
use crate::fs::{CatchUp, LocalFs};
use crate::members::MemberId;
use crate::net::{NodeId, Transport};
use crate::oplog::{Entry, Frontier, StateChunk, StatePin, covers};
use crate::ops::{Ino, Nanos};
use crate::protocol::Message;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::Arc;
use std::time::Duration;

pub const HELLO_INTERVAL: Duration = Duration::from_secs(5);
const BATCH: usize = 256;
/// The most encoded bytes of entries unconfirmed by one peer; a batch longer than this goes
/// alone. Half of what the peer's transport holds from us before it stops reading, which
/// leaves room for the rest of the metadata, and far past what a round trip carries.
pub const WINDOW_BYTES: usize = 4 << 20;
/// The most batches of entries unconfirmed by one peer. Writes that trickle in make small
/// batches, which the byte bound alone would let past the peer's bound on messages.
pub const WINDOW_BATCHES: usize = 256;
/// Default bound on the encoded size of one state chunk.
pub const STATE_CHUNK_BYTES: usize = 1 << 20;
/// How long a peer may make no progress on what was sent to it before it is sent again, for
/// losses the transport does not report. A hello says what the peer held when it was sent, so
/// it lags what is in flight: what it lacks is sent again only after the transport reports a
/// loss ([`Transport::losses`]) or after this long. Resending on every hello sent the
/// in-flight entries again each time, and on a slow link the copies queued up faster than
/// they drained, until the daemon ran out of memory.
pub const STALL: Duration = Duration::from_secs(60);

/// A state transfer under way to a peer.
struct Transfer {
    pin: StatePin,
    /// The last object sent; the next chunk starts after it.
    after: Option<Ino>,
}

/// What has been taken of the state a peer is sending.
struct Intake {
    /// The connection the last chunk came over.
    connection: u64,
    /// The pin of a transfer that may be missing a chunk here.
    doubted: Option<StatePin>,
}

/// Entries sent to a peer and not yet confirmed.
struct Batch {
    /// What the peer holds once it has them.
    end: Frontier,
    /// Their length on the wire.
    bytes: usize,
}

#[derive(Default)]
struct Peer {
    /// The member behind the endpoint when the peer was set.
    member: Option<MemberId>,
    /// What the peer is believed to hold, once it has said so.
    known: Option<Frontier>,
    /// What the peer itself last said it holds (never a guess).
    confirmed: Option<Frontier>,
    /// When `confirmed` arrived.
    confirmed_at: Option<Nanos>,
    /// When the peer last said what it holds, if we have since applied
    /// everything up to that (its own word, not a second-hand one).
    synced: Option<Nanos>,
    last_hello: Option<Nanos>,
    /// The batches of entries sent and not yet confirmed, within [`WINDOW_BYTES`] and
    /// [`WINDOW_BATCHES`].
    unanswered: Vec<Batch>,
    /// The length of a batch that did not fit beside those, so it is not read again until
    /// it does.
    held_back: usize,
    /// Since when the peer has been sent what it had not confirmed, and has not moved on
    /// since; `None` when nothing it lacks is outstanding.
    waiting_since: Option<Nanos>,
    /// The transport's loss count for the peer when last looked at.
    losses: u64,
    /// Something sent to the peer may not have arrived: its next hello says where to
    /// start again.
    lost: bool,
    /// The state transfer being sent to the peer, if one is under way.
    transfer: Option<Transfer>,
    /// Since when the peer has needed state from us.
    needs_state_since: Option<Nanos>,
    /// The state the peer has been sending us, if any.
    intake: Option<Intake>,
}

pub struct Syncer {
    fs: Arc<LocalFs>,
    transport: Arc<dyn Transport>,
    clock: Arc<dyn Clock>,
    peers: BTreeMap<NodeId, Peer>,
    chunk_bytes: usize,
    state_turn: Duration,
    /// Peers whose entries were applied lazily and are owed a hello once they are durable.
    owed: BTreeSet<NodeId>,
}

impl Syncer {
    pub fn new(fs: Arc<LocalFs>, transport: Arc<dyn Transport>, clock: Arc<dyn Clock>) -> Self {
        Self {
            fs,
            transport,
            clock,
            peers: BTreeMap::new(),
            chunk_bytes: STATE_CHUNK_BYTES,
            state_turn: Duration::ZERO,
            owed: BTreeSet::new(),
        }
    }

    /// Bound the encoded size of the state chunks sent from now on.
    pub fn set_chunk_bytes(&mut self, bytes: usize) {
        self.chunk_bytes = bytes;
    }

    /// How long to leave a state transfer to each member whose turn comes before ours.
    pub fn set_state_turn(&mut self, turn: Duration) {
        self.state_turn = turn;
    }

    /// Exchange logs with exactly these peers.
    ///
    /// Each peer is an endpoint and the member now behind it. A new member behind an endpoint
    /// (a machine rebuilt and joined again) starts from nothing: what the old one was believed
    /// to hold, its own entries above all, says nothing about the blank one.
    pub fn set_peers(&mut self, peers: &[(NodeId, MemberId)]) {
        self.peers
            .retain(|id, _| peers.iter().any(|(p, _)| p == id));
        for (endpoint, member) in peers {
            let peer = self.peers.entry(*endpoint).or_default();
            if peer.member.is_some_and(|old| old != *member) {
                *peer = Peer::default();
            }
            peer.member = Some(*member);
        }
    }

    fn send(&self, to: NodeId, msg: &Message) {
        self.transport.send(to, msg.encode());
    }

    /// Tell `to` what we hold durably, so it sends what we lack.
    fn reply_frontier(&self, to: NodeId) {
        self.send(to, &Message::Hello(self.fs.durable_frontier()));
    }

    /// Answer the peers whose entries waited for the durable commit that just happened.
    /// Returns whether any was waiting: each may now have room to send more.
    pub fn answer_applied(&mut self) -> bool {
        let owed = std::mem::take(&mut self.owed);
        let any = !owed.is_empty();
        for to in owed {
            if self.peers.contains_key(&to) {
                self.reply_frontier(to);
            }
        }
        any
    }

    /// Join a chunk of `from`'s state that came over `connection`; whether this moved us
    /// forward.
    fn take_chunk(&mut self, from: NodeId, connection: u64, chunk: &StateChunk) -> bool {
        let peer = self.peers.get_mut(&from).expect("known peer");
        if peer
            .intake
            .as_ref()
            .is_some_and(|i| i.connection != connection)
        {
            peer.intake = None;
        }
        // With nothing taken over this connection yet, chunks before this one may be lost.
        let intake = peer.intake.get_or_insert_with(|| Intake {
            connection,
            doubted: Some(chunk.pin.clone()),
        });
        // A transfer opened over this connection has all that follows on it.
        if chunk.opens() {
            intake.doubted = None;
        }
        let whole = intake.doubted.as_ref() != Some(&chunk.pin);
        if chunk.last && !whole {
            intake.doubted = None;
        }
        self.fs.apply_state_chunk(chunk, whole).unwrap_or_else(|e| {
            eprintln!("startfs: cannot apply state from node {}: {e}", from.0);
            if !chunk.last {
                intake.doubted = Some(chunk.pin.clone());
            }
            false
        })
    }

    /// Handle a log-exchange message from `from` that came over `connection`
    /// ([`Transport::recv_on_connection`]); ignored unless `from` is a peer.
    pub fn handle(&mut self, from: NodeId, connection: u64, msg: Message) {
        if !self.peers.contains_key(&from) {
            return;
        }
        match msg {
            Message::Hello(f) => {
                let now = self.clock.now();
                let peer = self.peers.get_mut(&from).expect("known peer");
                let first = peer.known.is_none();
                let before = peer.confirmed.as_ref();
                let went_back = before.is_some_and(|b| b.iter().any(|(o, s)| f.get(o) < Some(s)));
                // Progress on what was sent; the peer's own writes say nothing about it.
                let moved_on = peer.known.as_ref().is_some_and(|k| {
                    k.iter().any(|(o, sent)| {
                        let had = before.and_then(|b| b.get(o)).copied().unwrap_or(0);
                        *sent > had && f.get(o).copied().unwrap_or(0) > had
                    })
                });
                let caught_up = peer.known.as_ref().is_some_and(|k| covers(&f, k));
                if caught_up {
                    peer.waiting_since = None;
                } else if moved_on {
                    peer.waiting_since = Some(now);
                }
                // A state transfer moves the peer's frontier only with its last chunk.
                let stalled = peer.transfer.is_none()
                    && peer
                        .waiting_since
                        .is_some_and(|t| now.saturating_sub(t) >= STALL.as_nanos() as u64);
                // Somebody else may have caught the peer up while we were sending.
                if went_back
                    || peer.lost
                    || peer
                        .transfer
                        .as_ref()
                        .is_some_and(|t| covers(&f, &t.pin.frontier))
                {
                    peer.transfer = None;
                }
                peer.unanswered.retain(|b| !covers(&f, &b.end));
                if first || went_back || stalled || peer.lost {
                    peer.unanswered.clear();
                    peer.held_back = 0;
                    // Start again from what the peer holds by its own word.
                    peer.known = Some(f.clone());
                    peer.waiting_since = None;
                    peer.lost = false;
                } else if let Some(known) = peer.known.as_mut() {
                    for (o, s) in &f {
                        let k = known.entry(*o).or_default();
                        *k = (*k).max(*s);
                    }
                }
                peer.confirmed = Some(f);
                peer.confirmed_at = Some(now);
                self.note_synced(from);
                if first {
                    // The peer may not have heard from us yet: say what we hold.
                    self.reply_frontier(from);
                }
            }
            Message::StateChunk(chunk) => {
                let moved = self.take_chunk(from, connection, &chunk);
                // Only the last chunk moves our frontier; until then there is
                // nothing new to tell the peer.
                if chunk.last {
                    self.note_synced(from);
                    if moved {
                        // The others may be sending us the same: they stop on hearing this.
                        for id in self.peers.keys() {
                            self.reply_frontier(*id);
                        }
                    } else {
                        self.reply_frontier(from);
                    }
                }
            }
            Message::Entries(entries) => self.handle_entries(vec![(from, entries)]),
            _ => {}
        }
    }

    /// Apply the entries several peers sent, in one durable commit: each peer passes on
    /// what it receives, so a tick often holds batches from all of them.
    pub fn handle_entries(&mut self, batches: Vec<(NodeId, Vec<Entry>)>) {
        let mut all = Vec::new();
        let mut senders = Vec::new();
        for (from, entries) in batches {
            let Some(peer) = self.peers.get_mut(&from) else {
                continue;
            };
            // The peer holds what it sends. Its hellos lag a busy writer, so
            // without this it would be sent its own entries back.
            if let Some(known) = peer.known.as_mut() {
                for e in &entries {
                    let k = known.entry(e.origin).or_default();
                    *k = (*k).max(e.seq + 1);
                }
            }
            all.extend(entries);
            senders.push(from);
        }
        if senders.is_empty() {
            return;
        }
        // An entry applies only after its origin's previous one: in per-origin order, a
        // later batch can fill what an earlier one started past.
        all.sort_by_key(|e| (e.origin, e.seq));
        if let Err(e) = self.fs.apply_remote(&all) {
            let from: Vec<u32> = senders.iter().map(|n| n.0).collect();
            eprintln!("startfs: cannot apply entries from nodes {from:?}: {e}");
        }
        // Entries applied lazily are answered once durable (`answer_applied`).
        let waiting = self.fs.has_unsynced_applied();
        for from in senders {
            self.note_synced(from);
            if waiting {
                self.owed.insert(from);
            } else {
                self.reply_frontier(from);
            }
        }
    }

    /// Record whether we now hold everything `peer` last said it holds.
    fn note_synced(&mut self, peer: NodeId) {
        let Ok(ours) = self.fs.frontier() else {
            return;
        };
        let Some(p) = self.peers.get_mut(&peer) else {
            return;
        };
        p.synced = match (&p.confirmed, p.confirmed_at) {
            (Some(theirs), Some(at))
                if theirs
                    .iter()
                    .all(|(o, seq)| ours.get(o).is_some_and(|s| s >= seq)) =>
            {
                Some(at)
            }
            _ => None,
        };
    }

    /// What `peer` itself last said it holds.
    pub fn confirmed(&self, peer: NodeId) -> Option<&Frontier> {
        self.peers.get(&peer).and_then(|p| p.confirmed.as_ref())
    }

    /// For each peer, when it last reported its own frontier while we held
    /// everything up to it; `None` if we have not caught up with it since.
    pub fn synced_with(&self) -> BTreeMap<NodeId, Option<Nanos>> {
        self.peers.iter().map(|(id, p)| (*id, p.synced)).collect()
    }

    /// What every peer not in `except` is known to hold, per origin: the log
    /// below it can be dropped. `None` while any such peer has not said what
    /// it holds, or when every peer is excepted (this node is cut off).
    pub fn held_by_all(&self, except: &[NodeId]) -> Option<Frontier> {
        let mut all: Option<Frontier> = None;
        for (_, p) in self.peers.iter().filter(|(id, _)| !except.contains(id)) {
            let known = p.confirmed.as_ref()?;
            all = Some(match all {
                None => known.clone(),
                Some(mut so_far) => {
                    so_far.retain(|o, seq| {
                        *seq = (*seq).min(known.get(o).copied().unwrap_or(0));
                        *seq > 0
                    });
                    so_far
                }
            });
        }
        match (all, self.peers.is_empty()) {
            (Some(f), _) => Some(f),
            (None, true) => self.fs.frontier().ok(),
            (None, false) => None,
        }
    }

    /// Whether every peer, lost ones included, has itself said it holds exactly
    /// what we hold: nobody has anything that is yet to reach anybody.
    pub fn converged(&self) -> bool {
        let Ok(ours) = self.fs.frontier() else {
            return false;
        };
        let same = |a: &Frontier, b: &Frontier| {
            a.keys()
                .chain(b.keys())
                .all(|o| a.get(o).unwrap_or(&0) == b.get(o).unwrap_or(&0))
        };
        self.peers
            .values()
            .all(|p| p.confirmed.as_ref().is_some_and(|k| same(k, &ours)))
    }

    /// Whether every peer not in `except` is known to hold all of our log.
    pub fn peers_have_our_log(&self, except: &[NodeId]) -> bool {
        let Ok(ours) = self.fs.frontier() else {
            return false;
        };
        self.peers
            .iter()
            .filter(|(id, _)| !except.contains(id))
            .all(|(_, p)| {
                p.known.as_ref().is_some_and(|k| {
                    ours.iter()
                        .all(|(o, seq)| k.get(o).is_some_and(|s| s >= seq))
                })
            })
    }

    /// Send the next chunk of the state transfer to `id`, if one is under
    /// way. Returns whether a chunk went out. After the last chunk we assume
    /// the peer holds the pinned frontier; if its next `Hello` says otherwise,
    /// the transfer starts over.
    fn send_state_chunk(&mut self, id: NodeId) -> bool {
        let Some(t) = self.peers.get_mut(&id).and_then(|p| p.transfer.take()) else {
            return false;
        };
        let Ok(chunk) = self.fs.state_chunk(&t.pin, t.after, self.chunk_bytes) else {
            return false;
        };
        let now = self.clock.now();
        let p = self.peers.get_mut(&id).expect("known peer");
        p.waiting_since.get_or_insert(now);
        if chunk.last {
            p.known = Some(t.pin.frontier.clone());
        } else {
            let after = chunk.objects.last().map(|(ino, _)| *ino);
            p.transfer = Some(Transfer { after, ..t });
        }
        self.send(id, &Message::StateChunk(chunk));
        true
    }

    /// Whether the turn has come to send `to` our state: every member with a lower id that
    /// is up and holds what we compacted away goes first, for a turn each.
    fn state_turn_has_come(
        &mut self,
        to: NodeId,
        below: &Frontier,
        down: &HashSet<NodeId>,
    ) -> bool {
        let now = self.clock.now();
        let p = self.peers.get_mut(&to).expect("known peer");
        let since = *p.needs_state_since.get_or_insert(now);
        let me = self.fs.node();
        let before = self
            .peers
            .iter()
            .filter(|(id, q)| {
                **id != to
                    && !down.contains(id)
                    && q.member.is_some_and(|m| m < me)
                    && q.confirmed.as_ref().is_some_and(|f| covers(f, below))
            })
            .count() as u32;
        let wait = self.state_turn.saturating_mul(before);
        now.saturating_sub(since) >= wait.as_nanos() as u64
    }

    /// Send what is due. The members in `behind` are sent hellos and nothing else; those
    /// whose endpoints are in `down` take no turn at state transfers.
    /// Returns whether anything happened.
    pub fn poll(&mut self, behind: &HashSet<MemberId>, down: &HashSet<NodeId>) -> bool {
        let mut busy = false;
        let now = self.clock.now();
        let ids: Vec<NodeId> = self.peers.keys().copied().collect();
        for id in ids {
            let losses = self.transport.losses(id);
            let p = self.peers.get_mut(&id).expect("known peer");
            if losses != p.losses {
                p.losses = losses;
                p.lost = true;
                // A chunk may be gone, and the peer cannot tell: no later one may reach it
                // as part of the same transfer.
                p.transfer = None;
            }
            let due = self.peers[&id]
                .last_hello
                .is_none_or(|t| now.saturating_sub(t) >= HELLO_INTERVAL.as_nanos() as u64);
            if due {
                self.send(id, &Message::Hello(self.fs.durable_frontier()));
                let p = self.peers.get_mut(&id).expect("known peer");
                p.last_hello = Some(now);
                busy = true;
            }
            let peer = &self.peers[&id];
            if peer.member.is_some_and(|m| behind.contains(&m)) {
                continue;
            }
            if peer.transfer.is_some() {
                if self.transport.queued(id) < self.chunk_bytes as u64 {
                    busy |= self.send_state_chunk(id);
                }
                continue;
            }
            let outstanding: usize = peer.unanswered.iter().map(|b| b.bytes).sum();
            let fits = |bytes| outstanding == 0 || outstanding + bytes <= WINDOW_BYTES;
            if peer.unanswered.len() >= WINDOW_BATCHES || !fits(peer.held_back) {
                continue;
            }
            let Some(known) = peer.known.clone() else {
                continue;
            };
            let lost = peer.lost;
            let entries = match self.fs.catch_up(&known, BATCH) {
                Ok(CatchUp::Entries(entries)) => entries,
                // What the peer misses was compacted away: send our state instead.
                Ok(CatchUp::Compacted { below }) => {
                    // After a loss, the peer's hello says where to start.
                    if lost || !self.state_turn_has_come(id, &below, down) {
                        continue;
                    }
                    let Ok(pin) = self.fs.state_start() else {
                        continue;
                    };
                    self.send(id, &Message::StateChunk(StateChunk::opening(pin.clone())));
                    let p = self.peers.get_mut(&id).expect("known peer");
                    p.transfer = Some(Transfer { pin, after: None });
                    self.send_state_chunk(id);
                    busy = true;
                    continue;
                }
                Err(_) => continue,
            };
            self.peers
                .get_mut(&id)
                .expect("known peer")
                .needs_state_since = None;
            if entries.is_empty() {
                continue;
            }
            let end: Frontier = entries.iter().map(|e| (e.origin, e.seq + 1)).collect();
            let msg = Message::Entries(entries).encode();
            let fit = fits(msg.len());
            let p = self.peers.get_mut(&id).expect("known peer");
            p.held_back = if fit { 0 } else { msg.len() };
            if !fit {
                continue;
            }
            p.waiting_since.get_or_insert(now);
            let known = p.known.as_mut().expect("checked above");
            known.extend(&end);
            p.unanswered.push(Batch {
                end,
                bytes: msg.len(),
            });
            self.transport.send(id, msg);
            busy = true;
        }
        busy
    }
}
