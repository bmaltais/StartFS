//! A node that returns after a long absence is caught up by several members at once, on a disk
//! where a durable commit is slow (seen live: six full state transfers to one node, each chunk
//! an fsync). It does the work once, and never claims what a crash or a lost message took.

use startfs_core::members::MemberId;
use startfs_core::net::NodeId;
use startfs_core::ops::*;
use startfs_core::protocol::Message;
use startfs_harness::Cluster;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

const BIG: u64 = 10 << 30;
const CHUNK_BYTES: usize = 2048;

fn secs(n: u64) -> Duration {
    Duration::from_secs(n)
}

/// A name and the mode of what it names, for every entry of the root.
fn listing(c: &Cluster, node: usize) -> Vec<(String, u32)> {
    let fs = c.fs(node);
    let mut v: Vec<(String, u32)> = fs
        .readdir(ROOT_INO)
        .unwrap()
        .into_iter()
        .map(|e| {
            let mode = fs.lookup(ROOT_INO, &e.name).unwrap().mode;
            (e.name, mode)
        })
        .collect();
    v.sort();
    v
}

/// `nodes` members holding `files` files; the last is then cut off while `away` happens, and
/// the others compact their logs past it. The network is still cut on return.
fn gone_for_long(nodes: usize, config: &str, files: usize, away: impl FnOnce(&Cluster)) -> Cluster {
    let config = format!("state_chunk_bytes = {CHUNK_BYTES}\n{config}");
    let c = Cluster::start_with_config(nodes, &config);
    let token = c.control(0).create("home", 2).unwrap();
    for i in 1..nodes {
        c.control(i).join(&token, Some(BIG)).unwrap();
    }
    c.sync();
    for i in 0..files {
        c.fs(0)
            .create(ROOT_INO, &format!("file-{i:04}"), 0o644)
            .unwrap();
    }
    c.sync();
    let back = nodes - 1;
    assert_eq!(listing(&c, back).len(), files);
    let rest: Vec<NodeId> = (0..back).map(|i| NodeId(i as u32)).collect();
    c.network().partition(&[&rest, &[NodeId(back as u32)]]);
    away(&c);
    for _ in 0..6 {
        c.advance(secs(1800));
        c.sync();
    }
    assert!(c.control(0).status().unwrap().log.entries < 3);
    c
}

/// A change to every hundredth file and a few new ones: most of what the member holds is
/// still right.
fn a_little_changes(c: &Cluster) {
    let fs = c.fs(0);
    for i in (0..600).step_by(100) {
        let ino = fs.lookup(ROOT_INO, &format!("file-{i:04}")).unwrap().ino;
        let mode = SetAttr {
            mode: Some(0o600),
            ..Default::default()
        };
        fs.setattr(ino, mode).unwrap();
    }
    for i in 0..20 {
        fs.create(ROOT_INO, &format!("new-{i:02}"), 0o644).unwrap();
    }
}

fn everything_changes(c: &Cluster) {
    for i in 0..300 {
        c.fs(0)
            .create(ROOT_INO, &format!("file-{i:03}"), 0o644)
            .unwrap();
    }
}

fn state_chunks_to(c: &Cluster, node: usize) -> usize {
    c.network()
        .traffic()
        .iter()
        .filter(|(_, to, raw)| {
            *to == NodeId(node as u32) && matches!(Message::decode(raw), Ok(Message::StateChunk(_)))
        })
        .count()
}

/// Per origin, the most `node` has said it holds, in the hellos from `from` on.
fn claims(c: &Cluster, node: usize, from: usize) -> u64 {
    c.network().traffic()[from..]
        .iter()
        .filter(|(sender, _, _)| *sender == NodeId(node as u32))
        .filter_map(|(_, _, raw)| match Message::decode(raw) {
            Ok(Message::Hello(frontier)) => frontier.get(&MemberId(0)).copied(),
            _ => None,
        })
        .max()
        .unwrap_or(0)
}

struct CaughtUp {
    chunks: usize,
    commits: usize,
}

/// Heal and run until the returned member shows what node 0 does, with every durable commit
/// there taking 10 ms.
fn catch_up(c: &Cluster) -> CaughtUp {
    let back = c.node_count() - 1;
    let want = listing(c, 0);
    let commits = Arc::new(AtomicUsize::new(0));
    let seen = commits.clone();
    c.fs(back).on_each_durable_commit(move || {
        seen.fetch_add(1, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(10));
    });
    let before = state_chunks_to(c, back);
    c.network().heal();
    let mut rounds = 0;
    while listing(c, back) != want {
        rounds += 1;
        assert!(rounds < 600, "not caught up after {rounds} rounds");
        c.advance(secs(1));
        c.tick();
    }
    let commits = commits.load(Ordering::SeqCst);
    // What the senders still have under way.
    for _ in 0..100 {
        c.advance(secs(1));
        c.tick();
    }
    let chunks = state_chunks_to(c, back) - before;
    println!("{rounds} rounds, {chunks} state chunks, {commits} durable commits");
    CaughtUp { chunks, commits }
}

/// The state chunks one full transfer of the 600 files takes.
const ONE_TRANSFER: std::ops::Range<usize> = 40..100;

#[test]
fn six_members_do_not_all_send_their_state_to_one_that_returns() {
    let c = gone_for_long(7, "", 600, a_little_changes);
    let done = catch_up(&c);
    assert!(done.chunks < 2 * ONE_TRANSFER.end, "{} chunks", done.chunks);
    assert!(
        done.commits < ONE_TRANSFER.start,
        "{} durable commits",
        done.commits
    );
}

/// Members on an earlier release all start at once, whatever the receiver does.
#[test]
fn six_transfers_at_once_cost_the_receiver_little_more_than_one() {
    let c = gone_for_long(7, "state_turn_secs = 0", 600, a_little_changes);
    let done = catch_up(&c);
    assert!(
        done.chunks > 3 * ONE_TRANSFER.start,
        "only {} chunks: the transfers did not run together",
        done.chunks
    );
    assert!(
        done.commits < ONE_TRANSFER.start,
        "{} durable commits",
        done.commits
    );
}

/// Three members, the third one away while 300 files appear, then caught up until it has taken
/// a few chunks of a transfer from node 0 and not the last.
fn in_the_middle_of_a_transfer() -> Cluster {
    let c = gone_for_long(3, "", 0, everything_changes);
    c.network().heal();
    // Stops with a chunk that is applied and not yet on disk.
    for _ in 0..200 {
        let sent = state_chunks_to(&c, 2);
        if sent >= 5 && (c.fs(2).has_unsynced() || sent >= 9) {
            break;
        }
        c.advance(secs(1));
        c.tick_one(0);
        c.tick_one(2);
    }
    assert!(state_chunks_to(&c, 2) >= 5, "the transfer never started");
    assert!(listing(&c, 2).len() < 300, "the transfer had already ended");
    c
}

/// Run until the third member holds everything, checking after every round that it has not
/// said it holds node 0's log before it shows all of it.
fn catches_up_without_overclaiming(c: &Cluster, from: usize) {
    let all = claims(c, 0, 0);
    assert!(all >= 300, "{all}");
    for round in 0.. {
        let held = listing(c, 2).len();
        let claimed = claims(c, 2, from);
        assert!(
            claimed < all || held == 300,
            "claims {claimed} of {all} entries while showing {held} of 300 files"
        );
        if claimed >= all && held == 300 {
            break;
        }
        assert!(round < 900, "not caught up: {held} files, claims {claimed}");
        c.advance(secs(1));
        c.tick_one(0);
        c.tick_one(2);
    }
}

#[test]
fn a_power_cut_in_the_middle_of_a_transfer_never_leaves_a_claim_to_what_was_lost() {
    for chunk_in_flight in [false, true] {
        let c = in_the_middle_of_a_transfer();
        assert!(c.fs(2).has_unsynced(), "nothing the cut could lose");
        if chunk_in_flight {
            c.advance(secs(1));
            c.tick_one(0);
        }
        let from = c.network().traffic().len();
        c.power_cut(2);
        c.restart(2);
        catches_up_without_overclaiming(&c, from);
    }
}

#[test]
fn a_transfer_that_lost_a_chunk_on_the_way_is_not_completed() {
    let c = in_the_middle_of_a_transfer();
    let from = c.network().traffic().len();
    // One chunk is lost, and the link is back before anybody says hello again.
    c.network().set_drop(NodeId(0), NodeId(2), true);
    c.tick_one(0);
    c.network().set_drop(NodeId(0), NodeId(2), false);
    for _ in 0..100 {
        c.tick_one(0);
        c.tick_one(2);
    }
    catches_up_without_overclaiming(&c, from);
}

/// Lose what is on its way from node 0 to node 2 without node 0 learning of it.
fn lose_unnoticed(c: &Cluster) {
    c.network().break_link(NodeId(0), NodeId(2));
}

#[test]
fn a_transfer_that_lost_a_chunk_its_sender_never_heard_of_is_not_completed() {
    let c = in_the_middle_of_a_transfer();
    let from = c.network().traffic().len();
    c.tick_one(0);
    lose_unnoticed(&c);
    catches_up_without_overclaiming(&c, from);
}

#[test]
fn a_transfer_that_lost_its_start_is_not_completed() {
    let c = gone_for_long(3, "", 0, everything_changes);
    c.network().heal();
    let from = c.network().traffic().len();
    for _ in 0..200 {
        c.advance(secs(1));
        c.tick_one(2);
        c.tick_one(0);
        if state_chunks_to(&c, 2) > 0 {
            break;
        }
    }
    // The opening and the first chunk: nothing of the start arrives.
    assert_eq!(state_chunks_to(&c, 2), 2, "the transfer never started");
    lose_unnoticed(&c);
    catches_up_without_overclaiming(&c, from);
}

/// The transfers node 0 has sent to its end.
fn transfers_ended(c: &Cluster) -> usize {
    c.network()
        .traffic()
        .iter()
        .filter(|(from, to, raw)| {
            *from == NodeId(0)
                && *to == NodeId(2)
                && matches!(Message::decode(raw), Ok(Message::StateChunk(chunk)) if chunk.last)
        })
        .count()
}

#[test]
fn a_transfer_over_a_link_that_holds_is_taken_the_first_time() {
    let c = gone_for_long(3, "", 0, everything_changes);
    c.network().heal();
    let from = c.network().traffic().len();
    catches_up_without_overclaiming(&c, from);
    assert_eq!(transfers_ended(&c), 1);
}

/// The receiver cannot tell such a transfer from one that lost its start.
#[test]
fn a_transfer_from_a_member_that_sends_no_opening_is_taken_the_second_time() {
    let c = gone_for_long(3, "", 0, everything_changes);
    c.network().send_no_openings(NodeId(0));
    c.network().heal();
    let from = c.network().traffic().len();
    catches_up_without_overclaiming(&c, from);
    assert_eq!(transfers_ended(&c), 2);
}

/// A link that keeps breaking with chunks on it: nothing is claimed that is not held, and
/// the transfer ends as long as a connection now and then lasts: for one transfer, or for
/// two from a member that sends no opening.
#[test]
fn a_transfer_over_a_link_that_keeps_breaking_still_ends() {
    for (openings, lasting) in [(true, 70), (false, 200)] {
        let c = gone_for_long(3, "", 0, everything_changes);
        if !openings {
            c.network().send_no_openings(NodeId(0));
        }
        c.network().heal();
        let from = c.network().traffic().len();
        let all = claims(&c, 0, 0);
        let mut breaks = 0;
        let mut since = 0;
        for round in 0.. {
            let held = listing(&c, 2).len();
            let claimed = claims(&c, 2, from);
            assert!(
                claimed < all || held == 300,
                "claims {claimed} of {all} entries while showing {held} of 300 files"
            );
            if claimed >= all && held == 300 {
                break;
            }
            assert!(round < 2000, "not caught up after {breaks} breaks");
            c.advance(secs(1));
            c.tick_one(0);
            // Too often at first for any transfer, then less often, but never for good.
            since += 1;
            if since == if round < 200 { 17 } else { lasting } {
                lose_unnoticed(&c);
                breaks += 1;
                since = 0;
            }
            c.tick_one(2);
        }
        println!("openings {openings}: caught up after {breaks} breaks");
        assert!(breaks >= 11, "only {breaks} breaks");
    }
}

#[test]
fn another_member_sends_its_state_when_the_one_whose_turn_it_is_cannot() {
    let c = gone_for_long(3, "", 0, everything_changes);
    c.network().heal();
    // Node 0 is up and heard by node 1, but nothing passes between it and the one behind.
    c.network().set_drop(NodeId(0), NodeId(2), true);
    let mut rounds = 0;
    while listing(&c, 2).len() < 300 {
        rounds += 1;
        assert!(rounds < 200, "nobody else caught it up");
        c.advance(secs(10));
        c.tick();
    }
}

#[test]
fn a_member_stops_sending_its_state_once_the_peer_says_it_has_it() {
    let c = gone_for_long(3, "state_turn_secs = 0", 0, everything_changes);
    c.network().heal();
    let from = |c: &Cluster, node: u32| {
        c.network()
            .traffic()
            .iter()
            .filter(|(sender, to, raw)| {
                *sender == NodeId(node)
                    && *to == NodeId(2)
                    && matches!(Message::decode(raw), Ok(Message::StateChunk(_)))
            })
            .count()
    };
    // Node 1 starts when node 0 is half way through.
    while from(&c, 0) < 6 {
        c.advance(secs(1));
        c.tick_one(0);
        c.tick_one(2);
    }
    for _ in 0..60 {
        c.advance(secs(1));
        c.tick();
    }
    assert_eq!(listing(&c, 2).len(), 300);
    let (first, second) = (from(&c, 0), from(&c, 1));
    println!("{first} chunks from node 0, {second} from node 1");
    assert!(second >= 1, "node 1 never sent");
    assert!(second + 4 < first, "node 1 sent {second} of {first} chunks");
}
