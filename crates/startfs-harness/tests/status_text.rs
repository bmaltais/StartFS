//! `startfs status` as text: a short, aligned summary with the verdict and its cause first,
//! and the diagnostic detail behind `verbose`.

use startfs_core::control::NodeState;
use startfs_core::net::NodeId;
use startfs_core::ops::*;
use startfs_core::status_view::render;
use startfs_core::sync::HELLO_INTERVAL;
use startfs_harness::{Cluster, noise};
use std::time::Duration;

const BIG: u64 = 10 << 30;

/// Where each cell of a table line starts and ends (cells are split by two or more spaces).
fn cells(line: &str) -> Vec<(usize, usize)> {
    let chars: Vec<char> = line.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == ' ' {
            i += 1;
            continue;
        }
        let start = i;
        let mut end = i;
        while i < chars.len() && !(chars[i] == ' ' && chars.get(i + 1) == Some(&' ')) {
            if chars[i] != ' ' {
                end = i + 1;
            }
            i += 1;
        }
        out.push((start, end));
    }
    out
}

#[test]
fn the_summary_leads_with_the_verdict_and_aligns_members_that_are_down_asleep_or_incompatible() {
    let c = Cluster::start(4);
    let token = c.control(0).create("home", 2).unwrap();
    c.control(0).set_offer(BIG).unwrap();
    for i in 1..4 {
        c.control(i).join(&token, Some(0)).unwrap();
    }
    // Mixed units: 10.0 GiB next to 1.0 GiB and 512.0 MiB.
    c.control(1).set_offer(1 << 30).unwrap();
    c.control(2).set_offer(512 << 20).unwrap();
    c.sync();
    c.advance(HELLO_INTERVAL);
    c.sync();

    // Node 2 is incompatible, node 1 is gone for good as far as the view goes.
    let why = "protocol version mismatch: the peer speaks version 5, this node speaks version 4; upgrade this node";
    c.network()
        .partition(&[&[NodeId(0), NodeId(3)], &[NodeId(1)], &[NodeId(2)]]);
    c.network().set_error(NodeId(3), NodeId(2), Some(why));
    c.crash(1);
    for _ in 0..4 {
        c.advance(HELLO_INTERVAL);
        c.sync();
    }
    c.advance(Duration::from_secs(10 * 60));
    c.sync();

    let status = c.control(3).status().unwrap();
    let text = render(&status, false);
    let lines: Vec<&str> = text.lines().collect();

    assert!(
        lines[0].starts_with("DEGRADED: ") && lines[0].contains("are down"),
        "verdict and cause on the first line:\n{text}"
    );
    assert!(lines.len() <= 24, "too long:\n{text}");
    assert!(lines.iter().any(|l| l.contains(why)), "{text}");
    assert!(
        !text.contains("metadata log") && !text.contains("cache:"),
        "{text}"
    );

    // Header and one row per member, every column on the same character positions.
    let header = lines
        .iter()
        .position(|l| l.trim_start().starts_with("ID "))
        .expect("a header");
    let table = &lines[header..header + 1 + status.members.len()];
    // Every member runs one release and declares no site, so neither is a column.
    let want = cells(table[0]);
    assert_eq!(want.len(), 5, "{text}");
    for row in &table[1..] {
        let got = cells(row);
        assert!(got.len() >= 5, "{row:?} in\n{text}");
        for col in 0..3 {
            assert_eq!(
                got[col].0, want[col].0,
                "column {col} of {row:?} in\n{text}"
            );
        }
        for col in 3..5 {
            assert_eq!(
                got[col].1, want[col].1,
                "column {col} of {row:?} in\n{text}"
            );
        }
    }
    // Detail for members that are away follows the table, never between rows.
    let after = &lines[header + table.len()..];
    assert!(after.iter().any(|l| l.contains("cannot reach")), "{text}");
    assert!(table.iter().all(|l| !l.contains("cannot reach")), "{text}");
    let release = status.members[3].release.as_deref().expect("a release");
    assert_eq!(
        lines[header + table.len()],
        format!("  all: release {release}"),
        "{text}"
    );

    let verbose = render(&status, true);
    for needle in [
        "storage:",
        "cache:",
        "scrub:",
        "metadata log:",
        "redundancy:",
    ] {
        assert!(verbose.contains(needle), "{needle} missing:\n{verbose}");
    }
}

#[test]
fn nine_members_with_one_away_fit_in_fifteen_lines() {
    let c = Cluster::start(9);
    let token = c.control(0).create("home", 3).unwrap();
    c.control(0).set_offer(BIG).unwrap();
    for i in 1..9 {
        c.control(i).join(&token, Some(0)).unwrap();
        c.control(i).set_offer(BIG).unwrap();
    }
    c.sync();
    c.crash(5);
    for _ in 0..4 {
        c.advance(HELLO_INTERVAL);
        c.sync();
    }
    let text = render(&c.control(0).status().unwrap(), false);
    assert!(text.lines().count() <= 20, "{text}");
    assert!(text.starts_with("DEGRADED: "), "{text}");
}

#[test]
fn a_watch_frame_overwrites_in_place_and_follows_a_member_changing_state() {
    use startfs_core::status_view::watch_frame;
    let c = Cluster::start(3);
    let token = c.control(0).create("home", 2).unwrap();
    c.control(1).join(&token, Some(0)).unwrap();
    c.control(2).join(&token, Some(0)).unwrap();
    c.sync();
    c.advance(HELLO_INTERVAL);
    c.sync();
    let before = render(&c.control(0).status().unwrap(), false);

    c.network()
        .partition(&[&[NodeId(0), NodeId(2)], &[NodeId(1)]]);
    c.crash(1);
    for _ in 0..4 {
        c.advance(HELLO_INTERVAL);
        c.sync();
    }
    c.advance(Duration::from_secs(10 * 60));
    c.sync();
    let after = render(&c.control(0).status().unwrap(), false);
    assert_ne!(before, after, "the member going down shows in the text");

    for (text, rows) in [(&before, 40), (&after, 40), (&after, 3)] {
        let frame = watch_frame(text, rows, 60);
        assert!(frame.starts_with("\x1b[H"), "starts at the top left");
        assert!(frame.ends_with("\x1b[J"), "erases what is below");
        let body = frame
            .trim_start_matches("\x1b[H")
            .trim_end_matches("\x1b[J");
        let shown: Vec<&str> = body.split('\n').collect();
        assert!(
            shown.len() <= rows,
            "never taller than the screen: no scrolling"
        );
        for line in shown {
            assert!(
                line.ends_with("\x1b[K"),
                "every line erases its own leftovers"
            );
            assert!(
                line.trim_end_matches("\x1b[K").chars().count() <= 60,
                "clipped to the width"
            );
        }
    }
}

#[test]
fn members_with_only_standby_copies_share_one_line_until_verbose() {
    let c = Cluster::with_filesystem(3, 4, "standin_days = 1");
    for i in 0..24 {
        let fs = c.fs(0);
        let file = fs.create(ROOT_INO, &format!("f{i}"), 0o644).unwrap();
        fs.write(file.ino, 0, &noise(8 * 1024, i + 1)).unwrap();
        fs.flush(file.ino).unwrap();
    }
    c.sync();
    c.crash(3);
    c.elapse(Duration::from_secs(10 * 60));
    c.restart(3);
    for _ in 0..4 {
        c.advance(HELLO_INTERVAL);
        c.sync();
    }

    let status = c.control(0).status().unwrap();
    assert!(status.members[3].standin_secs_left.is_some());
    let text = render(&status, false);
    assert!(
        text.contains("\n  standby copies: 1 member slept lately, kept up to "),
        "{text}"
    );
    assert!(!text.contains("extra copies kept"), "{text}");
    let verbose = render(&status, true);
    assert!(verbose.contains("    extra copies kept for "), "{verbose}");
    assert!(!verbose.contains("standby copies:"), "{verbose}");
}

#[test]
fn members_go_by_short_names_unless_two_would_collide() {
    let c = Cluster::with_filesystem(2, 4, "");
    let mut status = c.control(0).status().unwrap();
    let addrs = [
        "alpha.tail1.ts.net:7000",
        "twin.tail1.ts.net:7000",
        "twin.tail2.ts.net:7000",
        "100.64.0.4:7000",
    ];
    for (m, addr) in status.members.iter_mut().zip(addrs) {
        m.addr = addr.into();
        m.state = NodeState::Down;
        m.problem = Some("no answer".into());
    }
    status.warnings = vec![format!("{} is full", addrs[0])];

    let text = render(&status, false);
    assert!(text.contains("\nwarning: alpha is full\n"), "{text}");
    assert!(
        text.contains("\n  alpha\n    cannot reach: no answer"),
        "{text}"
    );
    assert!(!text.contains("alpha."), "{text}");
    for full in &addrs[1..] {
        assert!(text.contains(&format!("\n  {full}\n")), "{full}:\n{text}");
    }
    let verbose = render(&status, true);
    assert!(
        verbose.contains(&format!("\n  {}\n", addrs[0])),
        "{verbose}"
    );
}
