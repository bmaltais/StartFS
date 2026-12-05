//! Transport interface. Real QUIC and the simulated network both implement it.
//! Poll-based so a deterministic simulator can drive delivery.

use serde::{Deserialize, Serialize};

/// A node's transport endpoint on the wire. Not its member id: that is
/// [`MemberId`](crate::members::MemberId), assigned by the filesystem at join.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default, Serialize, Deserialize,
)]
pub struct NodeId(pub u32);

/// What has arrived and waits for the daemon to handle it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Inbox {
    pub messages: u64,
    pub bytes: u64,
    /// The most bytes it holds from all peers together; `None` when it has no bound.
    pub limit_bytes: Option<u64>,
}

pub trait Transport: Send + Sync {
    /// Fire-and-forget; delivery is best effort.
    fn send(&self, to: NodeId, msg: Vec<u8>);
    /// Next message that has arrived, if any.
    fn recv(&self) -> Option<(NodeId, Vec<u8>)> {
        self.recv_on_connection().map(|(from, _, msg)| (from, msg))
    }
    /// [`recv`](Self::recv), with a number for the connection the message came over. Of a
    /// peer's log entries and state, those given with one number arrive in the order sent
    /// with none missing between them, except what the peer dropped before sending, which
    /// its [`losses`](Self::losses) count. Whatever may have been lost on the way is
    /// followed by another number. Required, so no transport leaves a receiver of state
    /// taking a broken run of chunks for a whole one.
    fn recv_on_connection(&self) -> Option<(NodeId, u64, Vec<u8>)>;
    /// This node's own endpoint.
    fn local(&self) -> NodeId;
    /// The endpoint listening at a `host:port` address from a join token.
    fn resolve(&self, addr: &str) -> Option<NodeId>;
    /// Tell the transport where a member's endpoint listens (`host:port`), as
    /// the member list says, so it can be reached without a join token.
    /// A transport whose endpoints need no addresses ignores this.
    fn learn(&self, _node: NodeId, _addr: &str) {}
    /// Why the last attempt to reach `node` failed, in words for the user
    /// (peer refused, protocol version mismatch, unreachable).
    fn last_error(&self, _node: NodeId) -> Option<String> {
        None
    }
    /// How long ago a frame from `node` last arrived, whether or not the
    /// daemon has handled it yet; `None` when none has.
    fn last_heard(&self, _node: NodeId) -> Option<std::time::Duration> {
        None
    }
    /// The transport's own smoothed round-trip time to `node`, when it has a
    /// live path to it and can measure one.
    fn rtt(&self, _node: NodeId) -> Option<std::time::Duration> {
        None
    }
    /// Messages received but not yet taken by [`recv`](Self::recv), when the
    /// transport can count them.
    fn inbox(&self) -> Option<Inbox> {
        None
    }
    /// How long the oldest message that [`recv`](Self::recv) has still to give has waited;
    /// `None` when none waits or the transport cannot tell. Messages from one peer on one
    /// kind of stream are given in the order they arrived, so what arrived before that one
    /// has been given, except what a full inbox has not yet taken in. Required, for the same
    /// reason as [`set_notice`](Self::set_notice).
    fn oldest_waiting(&self) -> Option<std::time::Duration>;
    /// The upgrade notice (already encoded) to hand to a peer that cannot talk to this
    /// node because its protocol version differs, or `None` when there is none. A
    /// transport that refuses such a peer before any message reaches the daemon sends
    /// it along with the refusal; one that delivers the message anyway ignores this.
    /// Required, so a transport that wraps another cannot swallow the notice by inheriting
    /// a default: the daemon only ever sees the outermost one.
    fn set_notice(&self, notice: Option<Vec<u8>>);
    /// Chunk bytes sent to `to` that the transport still holds, queued or not yet
    /// taken by the peer. The replicator stops pushing to a peer past a limit, so a
    /// slow link costs time and not memory.
    fn backlog(&self, _to: NodeId) -> u64 {
        0
    }
    /// Bytes of metadata and gossip sent to `to` that the transport has not yet written to
    /// the connection. A peer that takes them slowly, or not at all, keeps this up, and the
    /// syncer holds its next state chunk back meanwhile.
    fn queued(&self, _to: NodeId) -> u64 {
        0
    }
    /// How many times log entries or state for `to` were dropped, or messages to it may
    /// have been lost (a connection that broke or a peer that restarted with messages on
    /// the way); it only grows. A sender that assumed delivery sends again what the peer
    /// has not confirmed.
    fn losses(&self, _to: NodeId) -> u64 {
        0
    }
}
