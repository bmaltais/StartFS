//! A state transfer over the real QUIC transport that loses a chunk with its connection: the
//! sender learns of it only when it has the next chunk to send, which may be the last.

#![allow(
    clippy::let_underscore_must_use,
    reason = "the relay passes on what it can"
)]

use startfs::identity::{PeerIdentity, StaticWhois};
use startfs::quic::QuicTransport;
use startfs_core::clock::{ManualClock, SystemClock};
use startfs_core::fs::{LocalFs, NodeConfig};
use startfs_core::members::MemberId;
use startfs_core::net::{NodeId, Transport};
use startfs_core::ops::*;
use startfs_core::protocol::Message;
use startfs_core::sync::Syncer;
use std::collections::HashSet;
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const FILES: usize = 200;
const CHUNK_BYTES: usize = 2048;

fn ip(last: u8) -> IpAddr {
    IpAddr::from([127, 0, 0, last])
}

/// Passes datagrams between two nodes, or loses what `a` sends while `cut` is set.
struct Relay {
    at: SocketAddr,
    cut: Arc<AtomicBool>,
}

impl Relay {
    fn between(a: SocketAddr, b: SocketAddr) -> Self {
        let socket = UdpSocket::bind(SocketAddr::new(ip(3), 0)).unwrap();
        let at = socket.local_addr().unwrap();
        let cut = Arc::new(AtomicBool::new(false));
        let lose = cut.clone();
        std::thread::spawn(move || {
            let mut datagram = [0u8; 1 << 16];
            while let Ok((len, from)) = socket.recv_from(&mut datagram) {
                if from == a && lose.load(Ordering::SeqCst) {
                    continue;
                }
                let _ = socket.send_to(&datagram[..len], if from == a { b } else { a });
            }
        });
        Self { at, cut }
    }
}

struct Side {
    transport: Arc<QuicTransport>,
    fs: Arc<LocalFs>,
    syncer: Syncer,
    _dir: tempfile::TempDir,
}

impl Side {
    fn new(member: u32, transport: &Arc<QuicTransport>, clock: &Arc<ManualClock>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let config = NodeConfig {
            node: MemberId(member),
            uid: 1000,
            gid: 1000,
        };
        let fs =
            Arc::new(LocalFs::open(dir.path(), config, 1 << 20, Arc::new(SystemClock)).unwrap());
        let mut syncer = Syncer::new(fs.clone(), transport.clone(), clock.clone());
        syncer.set_chunk_bytes(CHUNK_BYTES);
        Self {
            transport: transport.clone(),
            fs,
            syncer,
            _dir: dir,
        }
    }

    /// Handle the next message, if one has arrived; whether it was a state chunk.
    fn take_one(&mut self) -> Option<bool> {
        let (from, connection, raw) = self.transport.recv_on_connection()?;
        let msg = Message::decode(&raw).unwrap();
        let chunk = matches!(msg, Message::StateChunk(_));
        self.syncer.handle(from, connection, msg);
        Some(chunk)
    }

    /// Handle what has arrived.
    fn take(&mut self) {
        while self.take_one().is_some() {}
    }

    /// Handle what arrives until `done`.
    fn take_until(&mut self, what: &str, mut done: impl FnMut(&Self, bool) -> bool) {
        let start = Instant::now();
        loop {
            match self.take_one() {
                Some(chunk) if done(self, chunk) => return,
                Some(_) => {}
                None => std::thread::sleep(Duration::from_millis(5)),
            }
            assert!(start.elapsed() < Duration::from_secs(10), "no {what}");
        }
    }

    /// Handle what arrives until `n` state chunks have.
    fn take_chunks(&mut self, mut n: usize) {
        self.take_until("state chunk", |_, chunk| {
            n -= usize::from(chunk);
            n == 0
        });
    }

    fn poll(&mut self) {
        self.syncer.poll(&HashSet::new(), &HashSet::new());
    }

    fn files(&self) -> usize {
        self.fs.readdir(ROOT_INO).unwrap().len()
    }
}

/// How many chunks the whole state of `fs` takes.
fn chunks_of(fs: &LocalFs) -> usize {
    let pin = fs.state_start().unwrap();
    let mut after = None;
    for n in 1.. {
        let chunk = fs.state_chunk(&pin, after, CHUNK_BYTES).unwrap();
        if chunk.last {
            return n;
        }
        after = chunk.objects.last().map(|(ino, _)| *ino);
    }
    unreachable!()
}

#[test]
fn the_last_chunk_following_a_lost_one_is_not_taken_for_the_whole_state() {
    let whois = Arc::new(StaticWhois::default());
    for last in 1..=3 {
        whois.add(
            ip(last),
            PeerIdentity {
                name: "node".into(),
                tags: vec![],
            },
        );
    }
    let start = |last| {
        let bind = SocketAddr::new(ip(last), 0);
        Arc::new(QuicTransport::start(bind, whois.clone(), vec![]).unwrap())
    };
    let (a, b) = (start(1), start(2));
    let relay = Relay::between(a.local_addr(), b.local_addr());
    // Each sees the other at the relay.
    let peer: NodeId = a.resolve(&relay.at.to_string()).unwrap();
    assert_eq!(b.resolve(&relay.at.to_string()), Some(peer));

    let clock = Arc::new(ManualClock::new(1));
    let mut sender = Side::new(0, &a, &clock);
    let mut receiver = Side::new(1, &b, &clock);
    for i in 0..FILES {
        sender
            .fs
            .create(ROOT_INO, &format!("file-{i:03}"), 0o644)
            .unwrap();
    }
    sender.fs.sync().unwrap();
    let whole = sender.fs.frontier().unwrap();
    sender.fs.compact(&whole, false).unwrap();
    let chunks = chunks_of(&sender.fs);
    assert!(chunks >= 4, "{chunks} chunks");
    sender.syncer.set_peers(&[(peer, MemberId(1))]);
    receiver.syncer.set_peers(&[(peer, MemberId(0))]);

    // The receiver says it holds nothing, and takes the opening and all but the last two
    // chunks.
    receiver.poll();
    sender.take_until("hello", |s, _| s.syncer.confirmed(peer).is_some());
    sender.poll();
    receiver.take_chunks(2);
    for _ in 0..chunks - 3 {
        sender.poll();
        receiver.take_chunks(1);
    }

    // The next chunk is written to a connection that dies with it on the way.
    relay.cut.store(true, Ordering::SeqCst);
    sender.poll();
    let written = Instant::now();
    while a.queued(peer) > 0 {
        assert!(written.elapsed() < Duration::from_secs(5), "never written");
        std::thread::sleep(Duration::from_millis(5));
    }
    std::thread::sleep(Duration::from_millis(100));
    a.sever_link(peer);
    std::thread::sleep(Duration::from_millis(100));
    relay.cut.store(false, Ordering::SeqCst);

    // The sender has the last chunk to send before it knows of the loss.
    sender.poll();
    receiver.take_chunks(1);

    for round in 0.. {
        let held = receiver.files();
        let claims = receiver.fs.frontier().unwrap().get(&MemberId(0)).copied();
        assert!(
            claims < whole.get(&MemberId(0)).copied() || held == FILES,
            "claims {claims:?} while showing {held} of {FILES} files"
        );
        if held == FILES && claims == whole.get(&MemberId(0)).copied() {
            break;
        }
        assert!(round < 200, "not caught up: {held} of {FILES} files");
        clock.advance(Duration::from_secs(5));
        receiver.poll();
        sender.take();
        sender.poll();
        std::thread::sleep(Duration::from_millis(50));
        receiver.take();
    }
}
