//! What the merge records of deleted objects still decide when the tree is rebuilt: a removed
//! directory something sits in, a resolved or renamed conflict copy, cycles through removed
//! directories, and names the deleted must not claim.

use startfs_core::clock::SystemClock;
use startfs_core::fs::{LocalFs, NodeConfig};
use startfs_core::members::MemberId;
use startfs_core::net::NodeId;
use startfs_core::ops::*;
use startfs_core::sync::HELLO_INTERVAL;
use startfs_harness::Cluster;
use std::sync::Arc;
use std::time::Duration;

fn pair() -> Cluster {
    Cluster::with_filesystem(2, 2, "")
}

fn names(fs: &impl FsOps, dir: Ino) -> Vec<String> {
    fs.readdir(dir)
        .unwrap()
        .into_iter()
        .map(|e| e.name)
        .collect()
}

fn at(fs: &impl FsOps, path: &str) -> Attr {
    let mut parts = path.split('/');
    let first = fs.lookup(ROOT_INO, parts.next().unwrap()).unwrap();
    parts.fold(first, |dir, name| fs.lookup(dir.ino, name).unwrap())
}

fn content(fs: &impl FsOps, path: &str) -> Vec<u8> {
    fs.read(at(fs, path).ino, 0, u32::MAX).unwrap()
}

fn write(fs: &impl FsOps, ino: Ino, data: &[u8]) {
    fs.write(ino, 0, data).unwrap();
    fs.flush(ino).unwrap();
}

fn partition(c: &Cluster) {
    c.sync();
    c.network().partition(&[&[NodeId(0)], &[NodeId(1)]]);
    c.advance(Duration::from_secs(10));
}

fn heal(c: &Cluster) {
    c.network().heal();
    c.advance(HELLO_INTERVAL);
    c.sync();
}

/// Make both nodes derive their whole tree again: a peer removing a directory does that.
fn rebuild_everywhere(c: &Cluster) {
    for i in 0..2 {
        c.advance(Duration::from_secs(1));
        c.fs(i).mkdir(ROOT_INO, "zz-rebuild", 0o755).unwrap();
        c.sync();
        c.advance(Duration::from_secs(1));
        c.fs(i).rmdir(ROOT_INO, "zz-rebuild").unwrap();
        c.sync();
    }
}

#[test]
fn a_removed_directory_shows_only_what_still_needs_it_and_goes_with_it() {
    let c = pair();
    let (a, b) = (c.fs(0), c.fs(1));
    let p = a.mkdir(ROOT_INO, "p", 0o755).unwrap().ino;
    let q = a.mkdir(p, "q", 0o755).unwrap().ino;
    a.mkdir(p, "empty", 0o755).unwrap();
    a.create(p, "old", 0o644).unwrap();
    a.create(q, "old", 0o644).unwrap();
    partition(&c);
    a.unlink(q, "old").unwrap();
    a.unlink(p, "old").unwrap();
    a.rmdir(p, "empty").unwrap();
    a.rmdir(p, "q").unwrap();
    a.rmdir(ROOT_INO, "p").unwrap();
    c.advance(Duration::from_secs(10));
    b.create(q, "new", 0o644).unwrap();
    heal(&c);

    for pass in ["merged", "rebuilt"] {
        for fs in [&a, &b] {
            assert_eq!(names(fs, ROOT_INO), ["p"], "{pass}");
            assert_eq!(names(fs, p), ["q"], "{pass}");
            assert_eq!(names(fs, q), ["new"], "{pass}");
        }
        rebuild_everywhere(&c);
    }

    a.unlink(q, "new").unwrap();
    c.sync();
    rebuild_everywhere(&c);
    for fs in [&a, &b] {
        assert!(names(fs, ROOT_INO).is_empty());
    }
}

#[test]
fn every_name_of_a_file_written_after_its_directories_went_comes_back() {
    let c = pair();
    let (a, b) = (c.fs(0), c.fs(1));
    let x = a.mkdir(ROOT_INO, "x", 0o755).unwrap().ino;
    let y = a.mkdir(ROOT_INO, "y", 0o755).unwrap().ino;
    let f = a.create(x, "f", 0o644).unwrap().ino;
    a.link(f, y, "g").unwrap();
    partition(&c);
    a.unlink(x, "f").unwrap();
    a.unlink(y, "g").unwrap();
    a.rmdir(ROOT_INO, "x").unwrap();
    a.rmdir(ROOT_INO, "y").unwrap();
    c.advance(Duration::from_secs(10));
    write(&b, f, b"kept");
    heal(&c);
    rebuild_everywhere(&c);

    for fs in [&a, &b] {
        assert_eq!(content(fs, "x/f"), b"kept");
        assert_eq!(content(fs, "y/g"), b"kept");
        assert_eq!(fs.getattr(f).unwrap().nlink, 2);
    }
}

#[test]
fn a_write_older_than_a_delete_stays_deleted_and_a_newer_one_keeps_the_file() {
    let c = pair();
    let (a, b) = (c.fs(0), c.fs(1));
    let early = a.create(ROOT_INO, "written-first", 0o644).unwrap().ino;
    let late = a.create(ROOT_INO, "deleted-first", 0o644).unwrap().ino;
    partition(&c);
    write(&b, early, b"before the delete");
    c.advance(Duration::from_secs(10));
    a.unlink(ROOT_INO, "written-first").unwrap();
    a.unlink(ROOT_INO, "deleted-first").unwrap();
    c.advance(Duration::from_secs(10));
    write(&b, late, b"after the delete");
    heal(&c);

    for pass in ["merged", "rebuilt"] {
        for fs in [&a, &b] {
            assert_eq!(names(fs, ROOT_INO), ["deleted-first"], "{pass}");
            assert_eq!(content(fs, "deleted-first"), b"after the delete", "{pass}");
        }
        rebuild_everywhere(&c);
    }
}

#[test]
fn deleted_files_and_directories_claim_no_name() {
    let c = pair();
    let (a, b) = (c.fs(0), c.fs(1));
    let old = a.mkdir(ROOT_INO, "d", 0o755).unwrap().ino;
    a.create(old, "inside", 0o644).unwrap();
    let f = a.create(ROOT_INO, "f", 0o644).unwrap().ino;
    write(&a, f, b"old");
    c.sync();
    c.advance(Duration::from_secs(10));
    a.unlink(old, "inside").unwrap();
    a.rmdir(ROOT_INO, "d").unwrap();
    a.unlink(ROOT_INO, "f").unwrap();
    c.advance(Duration::from_secs(10));
    let d = a.mkdir(ROOT_INO, "d", 0o755).unwrap().ino;
    let f = a.create(ROOT_INO, "f", 0o644).unwrap().ino;
    write(&a, f, b"new");
    c.sync();
    rebuild_everywhere(&c);

    for (i, fs) in [&a, &b].into_iter().enumerate() {
        assert_eq!(names(fs, ROOT_INO), ["d", "f"]);
        assert_eq!(at(fs, "d").ino, d);
        assert!(names(fs, d).is_empty());
        assert_eq!(content(fs, "f"), b"new");
        assert!(c.control(i).status().unwrap().conflicts.is_empty());
    }
}

const COPY: &str = "report (conflict from node0 20231114-221330).txt";

/// Both nodes hold report.txt and write it while partitioned, A first.
fn conflicting_writes() -> Cluster {
    let c = pair();
    let f = c.fs(0).create(ROOT_INO, "report.txt", 0o644).unwrap().ino;
    write(&c.fs(0), f, b"v0");
    partition(&c);
    write(&c.fs(0), f, b"from a");
    c.advance(Duration::from_secs(10));
    write(&c.fs(1), f, b"from b");
    heal(&c);
    c
}

#[test]
fn a_resolved_conflict_copy_stays_resolved_when_the_tree_is_rebuilt() {
    let c = conflicting_writes();
    assert_eq!(names(&c.fs(0), ROOT_INO), [COPY, "report.txt"]);
    c.fs(0).unlink(ROOT_INO, COPY).unwrap();
    c.sync();
    rebuild_everywhere(&c);
    for i in 0..2 {
        assert_eq!(names(&c.fs(i), ROOT_INO), ["report.txt"], "node {i}");
        assert!(c.control(i).status().unwrap().conflicts.is_empty());
    }
}

#[test]
fn a_renamed_and_edited_conflict_copy_stays_so_when_the_tree_is_rebuilt() {
    let c = conflicting_writes();
    let a = c.fs(0);
    a.rename(ROOT_INO, COPY, ROOT_INO, "mine.txt").unwrap();
    let mine = at(&a, "mine.txt").ino;
    c.advance(Duration::from_secs(1));
    write(&a, mine, b"edited");
    c.sync();
    rebuild_everywhere(&c);
    for i in 0..2 {
        let fs = c.fs(i);
        assert_eq!(names(&fs, ROOT_INO), ["mine.txt", "report.txt"], "node {i}");
        assert_eq!(content(&fs, "mine.txt"), b"edited", "node {i}");
        assert_eq!(content(&fs, "report.txt"), b"from b", "node {i}");
    }
}

#[test]
fn a_cycle_of_removed_directories_leaves_the_file_in_them_in_reach() {
    let c = pair();
    let (a, b) = (c.fs(0), c.fs(1));
    let x = a.mkdir(ROOT_INO, "x", 0o755).unwrap().ino;
    let y = a.mkdir(ROOT_INO, "y", 0o755).unwrap().ino;
    partition(&c);
    a.rename(ROOT_INO, "x", y, "x").unwrap();
    c.advance(Duration::from_secs(1));
    b.rename(ROOT_INO, "y", x, "y").unwrap();
    let keep = b.create(y, "keep", 0o644).unwrap().ino;
    write(&b, keep, b"still here");
    c.advance(Duration::from_secs(10));
    a.rmdir(y, "x").unwrap();
    a.rmdir(ROOT_INO, "y").unwrap();
    heal(&c);

    for pass in ["merged", "rebuilt"] {
        for fs in [&a, &b] {
            // y moved last, so it gives way.
            assert_eq!(names(fs, ROOT_INO), ["lost+found"], "{pass}");
            assert_eq!(content(fs, "lost+found/y/keep"), b"still here", "{pass}");
        }
        rebuild_everywhere(&c);
    }
}

#[test]
fn a_purge_of_many_deleted_files_forgets_them_all_and_no_other() {
    let dir = tempfile::tempdir().unwrap();
    let node = NodeConfig {
        node: MemberId(1),
        uid: 1000,
        gid: 1000,
    };
    let fs = LocalFs::open(dir.path(), node, 1 << 20, Arc::new(SystemClock)).unwrap();
    // Several times what the purge holds at once, deleted and kept interleaved.
    for i in 0..3000 {
        fs.create(ROOT_INO, &format!("f{i:04}"), 0o644).unwrap();
    }
    for i in (0..3000).filter(|i| i % 3 != 0) {
        fs.unlink(ROOT_INO, &format!("f{i:04}")).unwrap();
    }
    fs.sync().unwrap();
    let kept = names(&fs, ROOT_INO);

    fs.compact(&fs.frontier().unwrap(), true).unwrap();

    assert_eq!(fs.object_count().unwrap(), 1000);
    fs.rebuild_tree().unwrap();
    assert_eq!(names(&fs, ROOT_INO), kept);
}
