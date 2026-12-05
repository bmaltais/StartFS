use startfs_core::clock::Clock;
use startfs_core::net::{Inbox, NodeId, Transport};
use startfs_core::ops::Nanos;
use startfs_core::protocol::{Message, NOTICE_BYTE, PROTOCOL_VERSION};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

struct InFlight {
    deliver_at: Nanos,
    from: NodeId,
    to: NodeId,
    /// The connection it is on its way over.
    connection: u64,
    msg: Vec<u8>,
}

#[derive(Default)]
struct State {
    in_flight: Vec<InFlight>,
    /// Nodes in different groups cannot talk. Unlisted nodes are in group 0.
    groups: HashMap<NodeId, u32>,
    /// Directed links that silently drop everything.
    dropped: HashSet<(NodeId, NodeId)>,
    delays: HashMap<(NodeId, NodeId), Duration>,
    down: HashSet<NodeId>,
    /// `host:port` addresses nodes listen on.
    addrs: HashMap<String, NodeId>,
    /// Why `(from, to)` cannot connect, as the transport would report it.
    errors: HashMap<(NodeId, NodeId), String>,
    /// The upgrade notice each node has given its transport to hand to a refused peer.
    notices: HashMap<NodeId, Vec<u8>>,
    /// Every message that was sent over a working link, oldest first.
    traffic: Vec<(NodeId, NodeId, Vec<u8>)>,
    /// Real time a node spends on each message it sends and each it takes: a slow machine.
    send_cost: HashMap<NodeId, Duration>,
    recv_cost: HashMap<NodeId, Duration>,
    /// How many times a node told its transport where a member listens.
    address_lookups: u64,
    /// Messages dropped on each directed link.
    losses: HashMap<(NodeId, NodeId), u64>,
    /// The number of the connection in use on each directed link: whatever loses a
    /// message ends it.
    connections: HashMap<(NodeId, NodeId), u64>,
    /// Nodes whose state transfers go out without their opening.
    no_openings: HashSet<NodeId>,
}

impl State {
    /// A message from `from` to `to` was dropped, which the sender's transport counts.
    fn lose(&mut self, from: NodeId, to: NodeId) {
        *self.losses.entry((from, to)).or_default() += 1;
        *self.connections.entry((from, to)).or_default() += 1;
    }

    fn reachable(&self, from: NodeId, to: NodeId) -> bool {
        !self.down.contains(&from)
            && !self.down.contains(&to)
            && !self.dropped.contains(&(from, to))
            && self.groups.get(&from).copied().unwrap_or(0)
                == self.groups.get(&to).copied().unwrap_or(0)
    }
}

/// Simulated network with partitions, delay and loss, driven by the cluster clock.
#[derive(Clone)]
pub struct SimNetwork {
    clock: Arc<dyn Clock>,
    state: Arc<Mutex<State>>,
}

impl SimNetwork {
    pub fn new(clock: Arc<dyn Clock>) -> Self {
        Self {
            clock,
            state: Default::default(),
        }
    }

    pub fn transport(&self, node: NodeId) -> SimTransport {
        self.transport_speaking(node, Arc::new(AtomicU8::new(PROTOCOL_VERSION)))
    }

    /// A transport that speaks the protocol version `wire` holds, as a node on another
    /// release does: what it sends carries that version, and it takes a message for its
    /// own only when it carries it. The daemon on top still speaks [`PROTOCOL_VERSION`].
    pub(crate) fn transport_speaking(&self, node: NodeId, wire: Arc<AtomicU8>) -> SimTransport {
        SimTransport {
            node,
            net: self.clone(),
            wire,
        }
    }

    /// The upgrade notice `node` has given its transport, if any (ADR 0006).
    pub fn notice_of(&self, node: NodeId) -> Option<Vec<u8>> {
        self.state.lock().unwrap().notices.get(&node).cloned()
    }

    /// Split the network: each listed group can only talk within itself;
    /// nodes not listed form their own implicit group.
    pub fn partition(&self, groups: &[&[NodeId]]) {
        let mut s = self.state.lock().unwrap();
        s.groups.clear();
        for (i, g) in groups.iter().enumerate() {
            for n in *g {
                s.groups.insert(*n, i as u32 + 1);
            }
        }
    }

    /// Remove all partitions, drops and delays.
    pub fn heal(&self) {
        let mut s = self.state.lock().unwrap();
        s.groups.clear();
        s.dropped.clear();
        s.delays.clear();
    }

    /// Drop (or stop dropping) all traffic in both directions between two nodes.
    pub fn set_drop(&self, a: NodeId, b: NodeId, drop: bool) {
        let mut s = self.state.lock().unwrap();
        for link in [(a, b), (b, a)] {
            if drop {
                s.dropped.insert(link);
            } else {
                s.dropped.remove(&link);
            }
        }
    }

    /// The connection from `from` to `to` dies with what is on its way, and `from` is not
    /// told: what it sends next arrives over a new one. A real sender learns of this only when
    /// it next has something to send, and one on release 1.18.5 carries on regardless.
    pub fn break_link(&self, from: NodeId, to: NodeId) {
        let mut s = self.state.lock().unwrap();
        s.in_flight.retain(|m| m.from != from || m.to != to);
        *s.connections.entry((from, to)).or_default() += 1;
    }

    /// `node` opens no state transfer with a chunk of nothing, as release 1.18.5 does not.
    pub fn send_no_openings(&self, node: NodeId) {
        self.state.lock().unwrap().no_openings.insert(node);
    }

    /// Make `from` report `why` as the reason it cannot reach `to` (`None` clears it).
    pub fn set_error(&self, from: NodeId, to: NodeId, why: Option<&str>) {
        let mut s = self.state.lock().unwrap();
        match why {
            Some(why) => s.errors.insert((from, to), why.into()),
            None => s.errors.remove(&(from, to)),
        };
    }

    /// Delay all traffic in both directions between two nodes.
    pub fn set_delay(&self, a: NodeId, b: NodeId, delay: Duration) {
        let mut s = self.state.lock().unwrap();
        s.delays.insert((a, b), delay);
        s.delays.insert((b, a), delay);
    }

    /// Delay the traffic from `from` to `to`, and none the other way.
    pub fn set_delay_to(&self, from: NodeId, to: NodeId, delay: Duration) {
        self.state.lock().unwrap().delays.insert((from, to), delay);
    }

    /// Make `node` spend `cost` of real time on each message it takes, as a slow machine
    /// does handling it.
    pub fn set_recv_cost(&self, node: NodeId, cost: Duration) {
        self.state.lock().unwrap().recv_cost.insert(node, cost);
    }

    /// The same for each message `node` sends.
    pub fn set_send_cost(&self, node: NodeId, cost: Duration) {
        self.state.lock().unwrap().send_cost.insert(node, cost);
    }

    /// Every message sent so far over a working link, as `(from, to, bytes)`,
    /// oldest first.
    pub fn traffic(&self) -> Vec<(NodeId, NodeId, Vec<u8>)> {
        self.state.lock().unwrap().traffic.clone()
    }

    /// Make `node` reachable at a `host:port` address, as join tokens name it.
    /// How many times the nodes told their transports where a member listens; on the real
    /// network each one is a name lookup.
    pub fn address_lookups(&self) -> u64 {
        self.state.lock().unwrap().address_lookups
    }

    pub fn register(&self, addr: &str, node: NodeId) {
        self.state.lock().unwrap().addrs.insert(addr.into(), node);
    }

    pub(crate) fn set_down(&self, node: NodeId, down: bool) {
        let mut s = self.state.lock().unwrap();
        if down {
            s.down.insert(node);
            s.in_flight.retain(|m| m.to != node && m.from != node);
            for ((from, to), connection) in &mut s.connections {
                if *from == node || *to == node {
                    *connection += 1;
                }
            }
        } else {
            s.down.remove(&node);
        }
    }
}

pub struct SimTransport {
    node: NodeId,
    net: SimNetwork,
    wire: Arc<AtomicU8>,
}

impl SimTransport {
    /// What the daemon on top reads of a message that arrived: one in the version this
    /// transport speaks is read as the daemon's own, and one in any other version is
    /// not, whatever number it carries.
    fn inbound(&self, mut msg: Vec<u8>) -> Vec<u8> {
        let wire = self.wire.load(Ordering::SeqCst);
        if wire != PROTOCOL_VERSION
            && let Some(version) = msg.first_mut()
            && *version != NOTICE_BYTE
        {
            *version = if *version == wire {
                PROTOCOL_VERSION
            } else if *version == PROTOCOL_VERSION {
                PROTOCOL_VERSION + 1
            } else {
                *version
            };
        }
        msg
    }
}

impl Transport for SimTransport {
    fn send(&self, to: NodeId, mut msg: Vec<u8>) {
        let wire = self.wire.load(Ordering::SeqCst);
        if wire != PROTOCOL_VERSION
            && let Some(version) = msg.first_mut()
            && *version != NOTICE_BYTE
        {
            *version = wire;
        }
        let cost = self
            .net
            .state
            .lock()
            .unwrap()
            .send_cost
            .get(&self.node)
            .copied();
        if let Some(cost) = cost {
            std::thread::sleep(cost);
        }
        let mut s = self.net.state.lock().unwrap();
        if s.no_openings.contains(&self.node)
            && matches!(Message::decode(&msg), Ok(Message::StateChunk(c)) if c.opens())
        {
            return;
        }
        if !s.reachable(self.node, to) {
            s.lose(self.node, to);
            return;
        }
        s.traffic.push((self.node, to, msg.clone()));
        let delay = s.delays.get(&(self.node, to)).copied().unwrap_or_default();
        let deliver_at = self.net.clock.now() + delay.as_nanos() as u64;
        let connection = *s.connections.entry((self.node, to)).or_default();
        s.in_flight.push(InFlight {
            connection,
            deliver_at,
            from: self.node,
            to,
            msg,
        });
    }

    fn local(&self) -> NodeId {
        self.node
    }

    fn set_notice(&self, notice: Option<Vec<u8>>) {
        let mut s = self.net.state.lock().unwrap();
        match notice {
            Some(n) => s.notices.insert(self.node, n),
            None => s.notices.remove(&self.node),
        };
    }

    fn learn(&self, _node: NodeId, _addr: &str) {
        self.net.state.lock().unwrap().address_lookups += 1;
    }

    fn last_error(&self, node: NodeId) -> Option<String> {
        let s = self.net.state.lock().unwrap();
        s.errors.get(&(self.node, node)).cloned()
    }

    fn rtt(&self, node: NodeId) -> Option<Duration> {
        let s = self.net.state.lock().unwrap();
        if !s.reachable(self.node, node) {
            return None;
        }
        let there = s
            .delays
            .get(&(self.node, node))
            .copied()
            .unwrap_or_default();
        let back = s
            .delays
            .get(&(node, self.node))
            .copied()
            .unwrap_or_default();
        Some(there + back)
    }

    fn resolve(&self, addr: &str) -> Option<NodeId> {
        self.net.state.lock().unwrap().addrs.get(addr).copied()
    }

    // What the peer has not yet taken off the network stands for what a real transport
    // still holds for a peer that is not reading.
    fn queued(&self, to: NodeId) -> u64 {
        let s = self.net.state.lock().unwrap();
        s.in_flight
            .iter()
            .filter(|m| m.from == self.node && m.to == to && !Message::is_bulk(&m.msg))
            .map(|m| m.msg.len() as u64)
            .sum()
    }

    fn backlog(&self, to: NodeId) -> u64 {
        let s = self.net.state.lock().unwrap();
        s.in_flight
            .iter()
            .filter(|m| m.from == self.node && m.to == to && Message::is_bulk(&m.msg))
            .map(|m| m.msg.len() as u64)
            .sum()
    }

    fn losses(&self, to: NodeId) -> u64 {
        let s = self.net.state.lock().unwrap();
        s.losses.get(&(self.node, to)).copied().unwrap_or(0)
    }

    fn inbox(&self) -> Option<Inbox> {
        let now = self.net.clock.now();
        let s = self.net.state.lock().unwrap();
        let waiting = s
            .in_flight
            .iter()
            .filter(|m| m.to == self.node && m.deliver_at <= now);
        let (messages, bytes) = waiting.fold((0, 0), |(n, b), m| (n + 1, b + m.msg.len() as u64));
        Some(Inbox {
            messages,
            bytes,
            limit_bytes: None,
        })
    }

    fn oldest_waiting(&self) -> Option<Duration> {
        let now = self.net.clock.now();
        let s = self.net.state.lock().unwrap();
        s.in_flight
            .iter()
            .filter(|m| m.to == self.node && m.deliver_at <= now)
            .map(|m| Duration::from_nanos(now - m.deliver_at))
            .max()
    }

    fn recv_on_connection(&self) -> Option<(NodeId, u64, Vec<u8>)> {
        let now = self.net.clock.now();
        let mut s = self.net.state.lock().unwrap();
        // Oldest deliverable message first; re-check reachability so a
        // partition raised while a message was in flight still cuts it off.
        let pos = s
            .in_flight
            .iter()
            .position(|m| m.to == self.node && m.deliver_at <= now)?;
        let m = s.in_flight.remove(pos);
        if let Some(cost) = s.recv_cost.get(&self.node).copied() {
            drop(s);
            std::thread::sleep(cost);
            s = self.net.state.lock().unwrap();
        }
        if s.reachable(m.from, m.to) {
            Some((m.from, m.connection, self.inbound(m.msg)))
        } else {
            s.lose(m.from, m.to);
            None
        }
    }
}
