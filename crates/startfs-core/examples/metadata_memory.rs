//! Peak memory of the passes that read a large namespace, on a made-up one (see
//! `scripts/profile-metadata-memory.sh`).
//!
//! `metadata_memory make DIR OBJECTS DEAD_PERCENT` builds it from a peer's entries: directories of
//! 100 files, DEAD_PERCENT of them deleted with their directory.
//! `metadata_memory run DIR PASS` runs one pass over it and prints the process's resident memory
//! before, and its peak during, the pass.

use startfs_core::chunkstore::ChunkId;
use startfs_core::clock::SystemClock;
use startfs_core::fs::{ChunkRef, Content, LocalFs, NodeConfig};
use startfs_core::members::MemberId;
use startfs_core::oplog::{Entry, Hlc, Op, Snapshot};
use startfs_core::ops::*;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

const PEER: MemberId = MemberId(1);
const FILES_PER_DIR: u64 = 100;
const BATCH: usize = 20_000;

fn open(dir: &Path) -> LocalFs {
    let node = NodeConfig {
        node: MemberId(2),
        uid: 1000,
        gid: 1000,
    };
    LocalFs::open(dir, node, 1 << 20, Arc::new(SystemClock)).expect("open")
}

struct Peer<'a> {
    fs: &'a LocalFs,
    pending: Vec<Entry>,
    seq: u64,
    wall: u64,
}

impl Peer<'_> {
    fn emit(&mut self, op: Op) -> Hlc {
        self.wall += 1;
        let hlc = Hlc {
            wall: self.wall,
            counter: 0,
            node: PEER,
        };
        self.pending.push(Entry {
            origin: PEER,
            seq: self.seq,
            hlc,
            op,
        });
        self.seq += 1;
        if self.pending.len() == BATCH {
            self.ship();
        }
        hlc
    }

    fn ship(&mut self) {
        self.fs.apply_remote(&self.pending).expect("apply");
        self.pending.clear();
    }

    fn create(&mut self, ino: Ino, kind: FileKind, parent: Ino, name: String) -> Hlc {
        let content = match kind {
            // Half the files hold one chunk, half are small enough to live inline.
            FileKind::File if ino.is_multiple_of(2) => Content::Chunks(vec![ChunkRef {
                id: ChunkId::from(*blake3::hash(&ino.to_le_bytes()).as_bytes()),
                len: 40_000,
            }]),
            FileKind::File => Content::Inline(vec![7; 200]),
            _ => Content::Inline(Vec::new()),
        };
        let snap = Snapshot {
            mode: 0o644,
            mtime: self.wall,
            xattrs: BTreeMap::new(),
            content,
        };
        self.emit(Op::Create {
            ino,
            kind,
            parent,
            name,
            snap,
        })
    }
}

fn make(dir: &Path, objects: u64, dead_percent: u64) {
    let fs = open(dir);
    // Deleted long enough ago that no version window still holds them.
    let wall = 1_600_000_000 * 1_000_000_000;
    let mut peer = Peer {
        fs: &fs,
        pending: Vec::new(),
        seq: 0,
        wall,
    };
    fs.begin_batch();
    let mut next = (2u64 << 40) | 1;
    let dirs = objects / (FILES_PER_DIR + 1);
    for d in 0..dirs {
        let dead = d % 100 < dead_percent;
        let dir_ino = next;
        next += 1;
        let dir_slot = peer.create(
            dir_ino,
            FileKind::Dir,
            ROOT_INO,
            format!("build-output-{d:06}"),
        );
        for f in 0..FILES_PER_DIR {
            let ino = next;
            next += 1;
            let name = format!("object-file-{f:04}.o");
            let slot = peer.create(ino, FileKind::File, dir_ino, name);
            if dead {
                peer.emit(Op::Unlink { ino, slot });
            }
        }
        if dead {
            peer.emit(Op::Unlink {
                ino: dir_ino,
                slot: dir_slot,
            });
        }
    }
    peer.ship();
    fs.end_batch().expect("end batch");
    fs.sync().expect("sync");
    println!("objects {}", fs.object_count().expect("count"));
}

/// A line of `/proc/self/status`, in MiB.
fn status_mib(field: &str) -> u64 {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    status
        .lines()
        .find_map(|l| l.strip_prefix(field))
        .and_then(|v| v.split_whitespace().nth(1))
        .and_then(|kb| kb.parse::<u64>().ok())
        .map_or(0, |kb| kb / 1024)
}

fn run(dir: &Path, pass: &str) {
    let fs = open(dir);
    // Start the peak from here.
    std::fs::write("/proc/self/clear_refs", "5").expect("reset peak");
    let before = status_mib("VmRSS");
    let start = Instant::now();
    match pass {
        "reconcile" => fs.rebuild_tree().expect("reconcile"),
        // The purge of deleted objects: it changes the namespace, so run it on a copy.
        "purge" => fs
            .compact(&fs.frontier().expect("frontier"), true)
            .expect("compact"),
        "gc" => {
            fs.collect_garbage(Duration::from_secs(3600), None, |_, _| false)
                .expect("gc");
        }
        "used" => {
            fs.refresh_used();
        }
        "efficiency" => {
            fs.efficiency().expect("efficiency");
        }
        "df" => {
            fs.space().expect("space");
        }
        other => panic!("unknown pass {other}"),
    }
    let took = start.elapsed();
    println!(
        "{pass}: rss before {before} MiB, peak {} MiB, took {:.1} s",
        status_mib("VmHWM"),
        took.as_secs_f64()
    );
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match args[..] {
        ["make", dir, objects, dead] => make(
            Path::new(dir),
            objects.parse().expect("objects"),
            dead.parse().expect("percent"),
        ),
        ["run", dir, pass] => run(Path::new(dir), pass),
        _ => panic!("usage: make DIR OBJECTS DEAD_PERCENT | run DIR PASS"),
    }
}
