//! A node that is always behind still works off its replication queue (seen live: 62k chunks to
//! check on 2 vCPUs, the queue unchanged for ten minutes), and meanwhile neither looks down to
//! its peers nor stops answering.

use startfs_core::net::{NodeId, Transport};
use startfs_core::ops::*;
use startfs_core::protocol::{Message, Replica};
use startfs_harness::{Cluster, noise};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

const GIB: u64 = 1 << 30;
const NODE: NodeId = NodeId(0);
const PEER: NodeId = NodeId(1);

fn secs(n: u64) -> Duration {
    Duration::from_secs(n)
}

fn write(c: &Cluster, node: usize, name: &str, seed: u64) -> Ino {
    let fs = c.fs(node);
    let f = fs.create(ROOT_INO, name, 0o644).unwrap();
    fs.write(f.ino, 0, &noise(3 << 10, seed)).unwrap();
    fs.flush(f.ino).unwrap();
    f.ino
}

fn queue(c: &Cluster, node: usize) -> u64 {
    c.control(node).activity().unwrap().queue.chunks
}

/// `nodes` members each holding every one of `chunks` chunks, node 0 just restarted, so it has
/// to ask about all of them again.
fn restarted_holding(nodes: usize, chunks: u64) -> Cluster {
    let c = Cluster::with_offers(nodes as u32, &vec![GIB; nodes]);
    // In batches: the queue is built up without relying on a long one draining.
    for batch in 0..chunks.div_ceil(400) {
        for i in batch * 400..chunks.min((batch + 1) * 400) {
            write(&c, 0, &format!("f{i}"), i + 1);
        }
        for round in 0.. {
            assert!(round < 200, "the setup's chunks did not replicate");
            c.advance(Duration::from_millis(1100));
            c.tick();
            if queue(&c, 0) == 0 {
                break;
            }
        }
    }
    c.sync();
    c.crash(0);
    c.restart(0);
    c
}

/// Fill node 0's inbox up to `messages` with acknowledgements of a chunk nobody asked about.
fn top_up(c: &Cluster, messages: u64) {
    let waiting = c.transport(0).inbox().unwrap().messages;
    for _ in waiting..messages {
        c.transport(1)
            .send(NODE, Message::ChunkAck([7; 32], Replica::Stored).encode());
    }
}

#[test]
fn a_slow_node_that_is_always_behind_works_its_queue_off_steadily() {
    let c = restarted_holding(2, 2000);
    // Answers take longer than a retry, handling a message costs, and so does every look at
    // the metadata, while entries keep arriving and changing the tree.
    c.network().set_delay_to(PEER, NODE, secs(8));
    c.network().set_recv_cost(NODE, Duration::from_micros(500));
    c.fs(0)
        .on_each_survey(|| std::thread::sleep(Duration::from_millis(50)));
    let mut left = vec![2000];
    let mut dirs = 0;
    // Sampled every 16 ticks: asks repeated while the peer was merely slow bring second
    // answers, and for some ticks the node reads those and nothing leaves the queue.
    for _ in 0..3 {
        for _ in 0..16 {
            dirs += 1;
            c.fs(1).mkdir(ROOT_INO, &format!("d{dirs}"), 0o755).unwrap();
            c.advance(Duration::from_millis(2500));
            c.tick_one(1);
            c.tick_one(0);
        }
        left.push(queue(&c, 0));
        if left.last() == Some(&0) {
            break;
        }
    }
    println!("queue every 16 ticks: {left:?}");
    assert!(
        left.windows(2).all(|w| w[1] < w[0]),
        "the queue did not fall steadily: {left:?}"
    );
    assert!(
        *left.last().unwrap() < 1200,
        "the queue fell too slowly: {left:?}"
    );
}

#[test]
fn a_costly_look_at_the_metadata_is_not_taken_every_tick() {
    let c = restarted_holding(2, 1500);
    // Nothing is answered, so held chunks stay due round after round.
    c.network().set_delay_to(NODE, PEER, secs(3600));
    let looks = Arc::new(AtomicUsize::new(0));
    let seen = looks.clone();
    c.fs(0).on_each_survey(move || {
        seen.fetch_add(1, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(200));
    });
    for i in 0..20 {
        c.fs(0).mkdir(ROOT_INO, &format!("d{i}"), 0o755).unwrap();
        c.advance(Duration::from_millis(1100));
        c.tick_one(0);
    }
    let looks = looks.load(Ordering::SeqCst);
    println!("looks in 20 ticks: {looks}");
    // A 200 ms look may take one part in twenty of the time: one every 4 s of 22 s.
    assert!((1..=7).contains(&looks), "{looks} looks in 20 ticks");
}

/// A look at the metadata that is not taken every tick must not have a chunk that came into use
/// since the last one taken for garbage, and left alone for the long wait garbage gets.
#[test]
fn a_chunk_that_comes_into_use_between_two_looks_is_still_checked_soon() {
    let c = Cluster::with_offers(2, &[GIB, GIB]);
    c.control(0).set_keep_versions(0).unwrap();
    let ino = write(&c, 0, "f", 1);
    c.sync();
    let id = c
        .network()
        .traffic()
        .iter()
        .find_map(|(_, _, raw)| match Message::decode(raw) {
            Ok(Message::ChunkPush(id, _)) => Some(id),
            _ => None,
        })
        .expect("the file's chunk was pushed");
    c.fs(0).unlink(ROOT_INO, "f").unwrap();
    assert!(c.fs(0).getattr(ino).is_err());
    c.advance(secs(2));
    c.sync();
    c.crash(0);
    c.restart(0);
    c.fs(0)
        .on_each_survey(|| std::thread::sleep(Duration::from_millis(500)));
    // The first look finds the chunk unused.
    c.advance(secs(1));
    c.tick_one(0);
    // The same content comes into use again, and a change of membership has it looked at
    // before the next look is due (20 x 500 ms).
    write(&c, 1, "again", 1);
    c.control(1).set_offer(2 * GIB).unwrap();
    let before = c.network().traffic().len();
    for _ in 0..60 {
        c.advance(Duration::from_millis(500));
        c.tick();
    }
    let asked = c.network().traffic()[before..]
        .iter()
        .any(|(from, _, raw)| {
            *from == NODE && matches!(Message::decode(raw), Ok(Message::ChunkPush(i, _)) if i == id)
        });
    assert!(
        asked,
        "the chunk was not checked within 30 s of coming back into use"
    );
}

#[test]
fn an_ask_lost_while_the_inbox_is_never_empty_is_repeated_before_the_longest_wait() {
    let c = Cluster::with_offers(2, &[GIB, GIB]);
    c.network().set_recv_cost(NODE, Duration::from_millis(2));
    let round = |c: &Cluster| {
        top_up(c, 60);
        c.advance(secs(2));
        c.tick_one(1);
        c.tick_one(0);
    };
    for _ in 0..5 {
        round(&c);
    }
    // The first ask goes out on a link so slow that it is as good as lost.
    c.network().set_delay_to(NODE, PEER, secs(3600));
    write(&c, 0, "f", 1);
    c.tick_one(0);
    c.network().set_delay_to(NODE, PEER, Duration::ZERO);
    let sent = c.now();
    let mut done = None;
    for _ in 0..40 {
        round(&c);
        if queue(&c, 0) == 0 {
            done = Some(Duration::from_nanos(c.now() - sent));
            break;
        }
    }
    assert!(c.transport(0).inbox().unwrap().messages > 0);
    println!("asked again and done after {done:?}");
    assert!(
        done.is_some_and(|d| d <= secs(40)),
        "the lost ask was not repeated within 40 s: {done:?}"
    );
}

#[test]
fn a_chunk_whose_answer_waits_in_the_inbox_is_not_counted_at_risk() {
    let c = restarted_holding(3, 20);
    c.network().set_recv_cost(NODE, Duration::from_millis(2));
    c.tick_one(0);
    c.tick_one(1);
    // Node 2 answers behind a long line of other messages.
    top_up(&c, 400);
    c.tick_one(2);
    let mut worst = None;
    // Short of the 15 s of silence after which the simulated node takes node 2 for down.
    for _ in 0..11 {
        c.advance(secs(1));
        c.tick_one(0);
        worst = worst.or(c.control(0).status().unwrap().repair);
    }
    assert!(c.transport(0).inbox().unwrap().messages > 0);
    assert_eq!(queue(&c, 0), 20, "node 2's answers are still waiting");
    assert_eq!(worst, None);
}

#[test]
fn a_tick_whose_other_work_is_long_takes_more_of_what_arrived() {
    let c = Cluster::with_offers(2, &[GIB, GIB]);
    c.network().set_send_cost(NODE, Duration::from_millis(50));
    c.network().set_recv_cost(NODE, Duration::from_millis(2));
    top_up(&c, 600);
    for _ in 0..8 {
        c.advance(secs(5));
        c.tick_one(0);
    }
    let left = c.transport(0).inbox().unwrap().messages;
    println!("left of 600 after 8 ticks: {left}");
    assert!(
        left < 300,
        "{left} of 600 messages still wait after 8 ticks"
    );
}

/// Start `slow`, hold it inside its look at node 0's metadata, and require that `meanwhile`
/// still finishes.
fn during_a_long_look(c: &Cluster, slow: impl FnOnce() + Send, meanwhile: impl FnOnce() + Send) {
    let (entered_tx, entered) = mpsc::channel();
    let (release, released) = mpsc::channel::<()>();
    let held = Mutex::new(Some((entered_tx, released)));
    c.fs(0).on_each_survey(move || {
        let first = held.lock().unwrap().take();
        if let Some((entered, released)) = first {
            entered.send(()).unwrap();
            // Ends when the test drops its end, too.
            released.recv_timeout(secs(30)).ok();
        }
    });
    std::thread::scope(|scope| {
        scope.spawn(slow);
        entered.recv_timeout(secs(20)).expect("a look was taken");
        let (done_tx, done) = mpsc::channel();
        scope.spawn(move || {
            meanwhile();
            done_tx.send(()).unwrap();
        });
        let finished = done.recv_timeout(secs(5)).is_ok();
        release.send(()).unwrap();
        assert!(finished, "it waited for the long look to end");
    });
}

fn hellos(c: &Cluster) -> usize {
    c.network()
        .traffic()
        .iter()
        .filter(|(from, _, raw)| {
            *from == NODE && matches!(Message::decode(raw), Ok(Message::Members(_)))
        })
        .count()
}

/// The keepalive of a node whose time has come for a hello sends it.
fn says_hello(c: &Cluster) {
    c.advance(secs(6));
    let before = hellos(c);
    c.keepalive(0);
    assert!(hellos(c) > before, "no hello went out");
}

#[test]
fn a_tick_stuck_looking_at_the_metadata_does_not_make_the_node_look_down() {
    let c = restarted_holding(2, 10);
    during_a_long_look(
        &c,
        || {
            c.tick_one(0);
        },
        || says_hello(&c),
    );
}

#[test]
fn a_status_that_takes_long_does_not_make_the_node_look_down() {
    let c = restarted_holding(2, 10);
    during_a_long_look(
        &c,
        || {
            c.control(0).status().unwrap();
        },
        || says_hello(&c),
    );
}

/// The sweep for staged chunks nothing uses looks at the metadata with the replicator's state
/// held, which a hello's figures are read from.
#[test]
fn a_replication_round_that_takes_long_does_not_make_the_node_look_down() {
    let c = Cluster::with_filesystem(2, 2, "replication_hold_secs = 3600");
    write(&c, 0, "held-back", 1);
    during_a_long_look(
        &c,
        || {
            c.advance(secs(3));
            c.tick_one(0);
        },
        || says_hello(&c),
    );
}

#[test]
fn activity_answers_while_a_tick_is_stuck_looking_at_the_metadata() {
    let c = restarted_holding(2, 10);
    during_a_long_look(
        &c,
        || {
            c.tick_one(0);
        },
        || {
            c.control(0).activity().unwrap();
        },
    );
}
