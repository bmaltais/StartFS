//! A member whose work is backed up is up, but behind: `status` says so, and
//! the others send it nothing new until it catches up. Weights decide how much
//! of the placement a member takes, apart from the space it offers.

use startfs_core::net::NodeId;
use startfs_core::ops::*;
use startfs_core::protocol::Message;
use startfs_core::sync::{WINDOW_BATCHES, WINDOW_BYTES};
use startfs_harness::{Cluster, noise};
use std::time::Duration;

const G: u64 = 1 << 30;

fn put(fs: &impl FsOps, name: &str, data: &[u8]) {
    let f = fs.create(ROOT_INO, name, 0o644).unwrap();
    assert_eq!(fs.write(f.ino, 0, data).unwrap(), data.len());
}

/// Ten seconds in which node `stuck` only keeps up its liveness traffic.
fn stuck_round(c: &Cluster, stuck: usize) {
    c.advance(Duration::from_secs(10));
    c.tick_except(stuck);
    c.keepalive(stuck);
}

#[test]
fn a_member_whose_tick_is_stuck_stays_up_but_is_reported_behind() {
    let c = Cluster::with_filesystem(2, 3, "");
    for _ in 0..8 {
        stuck_round(&c, 2);
    }

    let s = c.control(0).status().unwrap();
    let stuck = &s.members[2];
    assert_eq!(stuck.state, startfs_core::control::NodeState::Online);
    let load = stuck.behind.expect("reported behind");
    assert!(load.tick_secs_ago >= 60, "{load:?}");
    assert!(load.inbox_messages > 0, "{load:?}");
    assert!(s.members[1].behind.is_none());
    assert!(
        s.warnings.iter().any(|w| w.contains("behind")),
        "{:?}",
        s.warnings
    );

    // Once it is working again, the report goes.
    for _ in 0..3 {
        c.advance(Duration::from_secs(10));
        c.sync();
    }
    assert!(c.control(0).status().unwrap().members[2].behind.is_none());
}

#[test]
fn a_member_with_a_deep_inbox_is_sent_nothing_new_until_it_drains() {
    let c = Cluster::with_filesystem(2, 3, "behind_inbox_messages = 4");
    for _ in 0..4 {
        stuck_round(&c, 2);
    }
    assert!(c.control(0).status().unwrap().members[2].behind.is_some());

    let sent = c.network().traffic().len();
    for i in 0..10 {
        put(&c.fs(0), &format!("f{i}"), &noise(8 * 1024, i + 1));
    }
    for _ in 0..3 {
        stuck_round(&c, 2);
    }
    let pushes = c.network().traffic()[sent..]
        .iter()
        .filter(|(_, to, raw)| {
            *to == NodeId(2) && matches!(Message::decode(raw), Ok(Message::ChunkPush(..)))
        })
        .count();
    assert_eq!(pushes, 0);

    // It drains, and the copies it was spared are made.
    for _ in 0..6 {
        c.advance(Duration::from_secs(10));
        c.sync();
    }
    let s = c.control(0).status().unwrap();
    assert!(s.unreplicated.is_empty(), "{:?}", s.unreplicated);
    assert!(c.control(2).status().unwrap().usage.chunks > 0);
}

#[test]
fn placement_follows_the_weight_and_not_the_offer() {
    let c = Cluster::with_offers(1, &[G, 3 * G, 0]);
    // The big node offers three times the space but takes only as much as the small one.
    c.control(1).set_weight(G).unwrap();
    c.advance(Duration::from_secs(10));
    c.sync();
    for i in 0..200 {
        put(&c.fs(2), &format!("f{i}"), &noise(8 * 1024, i + 1));
    }
    c.sync();

    let held: Vec<u64> = (0..2)
        .map(|i| c.control(i).status().unwrap().usage.chunks)
        .collect();
    assert_eq!(held.iter().sum::<u64>(), 200, "{held:?}");
    // Half each (100 +- 30), where the offers would have given a quarter and three.
    assert!((70..=130).contains(&held[0]), "{held:?}");
}

/// The lengths of the entry batches node 0 sent to node 2 since `from` messages had gone out.
fn batches_to_node_2(c: &Cluster, from: usize) -> Vec<usize> {
    c.network().traffic()[from..]
        .iter()
        .filter(|(by, to, raw)| {
            (*by, *to) == (NodeId(0), NodeId(2))
                && matches!(Message::decode(raw), Ok(Message::Entries(_)))
        })
        .map(|(_, _, raw)| raw.len())
        .collect()
}

/// More files than one batch of entries carries.
fn create_many(c: &Cluster) {
    for i in 0..1000 {
        c.fs(0).create(ROOT_INO, &format!("tmp{i}"), 0o644).unwrap();
    }
}

#[test]
fn a_member_that_confirms_nothing_is_sent_no_more_entry_bytes_than_the_window() {
    let c = Cluster::with_filesystem(2, 3, "");
    let sent = c.network().traffic().len();
    let f = c.fs(0).create(ROOT_INO, "f", 0o644).unwrap();
    // Entries of 4 KiB and more, twice the window of them.
    let writes = 2 * WINDOW_BYTES / 4096;
    for i in 0..writes {
        c.fs(0)
            .setxattr(f.ino, "user.x", &noise(4096, i as u64 + 1))
            .unwrap();
    }
    for _ in 0..20 {
        c.tick_except(2);
    }
    let bytes: usize = batches_to_node_2(&c, sent).iter().sum();
    assert!(
        (WINDOW_BYTES / 2..=WINDOW_BYTES).contains(&bytes),
        "{bytes} bytes of entries sent"
    );

    // It answers, and is sent the rest.
    c.sync();
    let last = noise(4096, writes as u64);
    assert_eq!(c.fs(2).getxattr(f.ino, "user.x").unwrap(), last);
}

#[test]
fn a_member_that_confirms_nothing_is_sent_no_more_batches_than_the_window() {
    let c = Cluster::with_filesystem(2, 3, "");
    let sent = c.network().traffic().len();
    // Writes that trickle in, each sent on its own.
    for i in 0..WINDOW_BATCHES + 50 {
        c.fs(0).create(ROOT_INO, &format!("tmp{i}"), 0o644).unwrap();
        c.tick_except(2);
    }
    assert_eq!(batches_to_node_2(&c, sent).len(), WINDOW_BATCHES);

    c.sync();
    let files = c.fs(2).readdir(ROOT_INO).unwrap().len();
    assert_eq!(files, WINDOW_BATCHES + 50);
}

#[test]
fn a_member_that_is_behind_is_sent_no_entries_until_it_catches_up() {
    let c = Cluster::with_filesystem(2, 3, "behind_inbox_messages = 4");
    for _ in 0..4 {
        stuck_round(&c, 2);
    }
    assert!(c.control(0).status().unwrap().members[2].behind.is_some());

    let sent = c.network().traffic().len();
    create_many(&c);
    for _ in 0..8 {
        stuck_round(&c, 2);
    }
    assert!(batches_to_node_2(&c, sent).is_empty());

    for _ in 0..12 {
        c.advance(Duration::from_secs(10));
        c.sync();
    }
    assert_eq!(c.fs(2).readdir(ROOT_INO).unwrap().len(), 1000);
}
