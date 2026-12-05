//! A tick's cost does not grow with the length of the replication queue, and a peer is not asked
//! about more chunks than it can answer (#157).

use startfs_core::control::NodeState;
use startfs_core::net::NodeId;
use startfs_core::ops::*;
use startfs_core::protocol::Message;
use startfs_harness::{Cluster, noise};
use std::time::{Duration, Instant};

const GIB: u64 = 1 << 30;
const PEER: NodeId = NodeId(1);

/// A cluster whose node 0 has `queued` chunks to replicate to a peer that never answers
/// but is heard from all along, so it stays up and is asked again and again.
fn silent_peer(queued: usize) -> Cluster {
    let c = Cluster::with_offers(2, &[GIB, GIB]);
    c.network()
        .set_delay_to(NodeId(0), PEER, Duration::from_secs(3600));
    let fs = c.fs(0);
    for i in 0..queued {
        let f = fs.create(ROOT_INO, &format!("f{i}"), 0o644).unwrap();
        fs.write(f.ino, 0, &noise(70 << 10, i as u64 + 1)).unwrap();
    }
    c
}

/// The median wall time of a tick once the queue has had a few rounds to be looked at.
fn tick_cost(c: &Cluster) -> Duration {
    for _ in 0..20 {
        c.advance(Duration::from_millis(1100));
        c.tick();
    }
    let mut costs: Vec<Duration> = (0..9)
        .map(|_| {
            c.advance(Duration::from_millis(1100));
            let t = Instant::now();
            c.tick();
            t.elapsed()
        })
        .collect();
    // A peer taken for down or behind would be asked nothing, and the queue would cost
    // nothing whatever the code did with it.
    let status = c.control(0).status().unwrap();
    assert_eq!(status.members[1].state, NodeState::Online);
    assert!(status.members[1].behind.is_none());
    let activity = c.control(0).activity().unwrap();
    assert!(activity.peers.iter().any(|p| p.in_flight > 0));
    costs.sort();
    costs[costs.len() / 2]
}

#[test]
fn a_long_queue_does_not_make_ticks_longer() {
    // Both queues hold more chunks than one round looks at, so each round does a round's
    // worth of work, and only work that grows with the queue can tell them apart.
    let short = tick_cost(&silent_peer(2000));
    let long = tick_cost(&silent_peer(8000));
    assert!(
        long < short * 2 + Duration::from_millis(5),
        "a tick took {short:?} with 2000 chunks queued and {long:?} with 8000"
    );
}

#[test]
fn a_peer_is_asked_about_no_more_chunks_than_it_can_answer() {
    let c = silent_peer(3000);
    for _ in 0..10 {
        c.advance(Duration::from_millis(1100));
        c.tick();
    }
    // Retries repeat the same chunks; what the cap bounds is how many different ones are asked.
    let asked: std::collections::HashSet<_> = c
        .network()
        .traffic()
        .iter()
        .filter(|(from, to, _)| *from == NodeId(0) && *to == PEER)
        .filter_map(|(_, _, raw)| match Message::decode(raw) {
            Ok(Message::ChunkPush(id, _)) => Some(id),
            _ => None,
        })
        .collect();
    assert!(
        asked.len() <= 600,
        "{} different chunks were asked of a peer that answers none",
        asked.len()
    );
}
