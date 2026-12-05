//! The wire protocol peers speak over a [`Transport`](crate::net::Transport).

use crate::chunkstore::ChunkId;
use crate::control::{NodeStats, Repair, Shortfall, Stranded};
use crate::crypto::KeyWrap;
use crate::load::Load;
use crate::members::{Admission, JoinRequest, Member, MemberId, TokenRec};
use crate::oplog::{Entry, Frontier, StateChunk};
use crate::upgrade::UpgradeGossip;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Message {
    /// "This is what I have; send me what I lack."
    Hello(Frontier),
    /// Log entries, in per-origin order.
    Entries(Vec<Entry>),
    /// One piece of the sender's merge state, for a peer whose missing log
    /// entries were compacted.
    StateChunk(StateChunk),
    /// A member's view of who belongs to the filesystem.
    Members(Vec<Member>),
    /// A new node asks the member named in its token to admit it.
    JoinRequest(JoinRequest),
    /// The admission, or why the admitting member refused. Deliberate exception
    /// to typed errors: the refusal is plain text, since the wire format has no
    /// error codes and changing it would break the protocol.
    JoinReply(Result<Admission, String>),
    /// "Send me this chunk if you hold it."
    ChunkRequest(ChunkId),
    /// The chunk's bytes, or `None` when the sender does not hold it.
    ChunkReply(ChunkId, Option<Vec<u8>>),
    /// Ask the receiver to hold a replica of a chunk. Without the bytes it is
    /// a question: "do you hold it, and would you take it?"
    ChunkPush(ChunkId, Option<Vec<u8>>),
    /// The receiver's answer to a [`Message::ChunkPush`].
    ChunkAck(ChunkId, Replica),
    /// A member's view of the join tokens: any member can admit with any of them.
    Tokens(Vec<TokenRec>),
    /// How well replicated the sender's own chunks are, so any member's
    /// status can speak for the whole cluster.
    Health(Health),
    /// The filesystem's number of copies and the revision of that setting;
    /// the higher revision wins.
    Copies { copies: u32, rev: u64 },
    /// "Tell me your storage figures now."
    StatsRequest,
    /// The sender's own storage figures, in answer to a [`Message::StatsRequest`].
    StatsReply(NodeStats),
    /// "Reclaim the chunks no file uses now, without waiting out the retention
    /// period." The reclaim gate still applies.
    Purge,
    /// The release the sender runs and, while an upgrade is under way, what it is
    /// moving to and how far the sender has got (ADR 0007).
    Upgrade(UpgradeGossip),
    /// Which release the cluster is on, in a form every release reads whatever its
    /// protocol version (ADR 0006). It never goes through the enum's own encoding:
    /// see [`NOTICE_BYTE`].
    UpgradeNotice(UpgradeNotice),
    /// How long the filesystem keeps versions, in seconds, and the revision of
    /// that setting; the higher revision wins, a tie goes to the longer window.
    KeepVersions { secs: u64, rev: u64 },
    /// Every recovery key's wrap of the filesystem key. A wrap opens nothing without its
    /// recovery key, so members hand them to anyone who is a member.
    KeyWraps(Vec<KeyWrap>),
    /// The directories that hold their own number of copies, by path, and the revision of
    /// that setting; the higher revision wins, a tie goes to the greater list.
    DirCopies {
        entries: Vec<(String, u32)>,
        rev: u64,
    },
    /// The marks table, deleted names included (ADR 0012): per name the higher revision
    /// wins, a tie goes to the earlier instant.
    Marks(Vec<(String, crate::control::MarkEntry)>),
}

/// Which release the cluster is on, sent to a member that cannot otherwise hear
/// the others because its protocol version differs. The form is frozen: a change
/// to it breaks every deployed daemon (ADR 0006), so it names a release and a
/// protocol number and nothing else, and never carries a binary or a command.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpgradeNotice {
    /// The release tag, as `v1.10.0`.
    pub release: String,
    /// That release's protocol version.
    pub protocol: u8,
}

/// The first byte of an [`UpgradeNotice`], in the place of a protocol version. No
/// protocol version will be this value, so `decode` routes it to the notice instead
/// of refusing it as a mismatch.
pub const NOTICE_BYTE: u8 = 0xFF;

/// The kinds of traffic the activity view tells apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Category {
    /// Chunk requests, replies, pushes and their acknowledgements.
    Chunk,
    /// Operation log entries and state transfer.
    Metadata,
    /// Hello, members, tokens, health, the copies, directory copies, versions and marks settings and upgrades.
    Gossip,
    /// Joining and storage-figure queries.
    Other,
}

/// One member's view of its replication, as gossiped to the others.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Health {
    pub unreplicated: Vec<Shortfall>,
    pub repair: Option<Repair>,
    /// When the sender last heard from each other member, so the cluster
    /// remembers a member's last sighting even when one node forgets it.
    pub seen: Vec<Sighting>,
    /// For each member the sender does not see, the single-copy chunks its
    /// last report listed (none included), as the sender or its peers heard
    /// them, so the cluster remembers what a sleeping member alone may hold.
    pub reports: Vec<Stranded>,
    /// For each member the sender saw asleep within the stand-in retention,
    /// how long ago (rounded up), so the others keep the extra copies made for
    /// it for as long as the sender would.
    pub slept: Vec<Sighting>,
    /// How far behind the sender's tick and inbox are, so the others can say
    /// it is behind (and not down) and hold off sending it more.
    pub load: Load,
}

/// That the sender observed a member `secs_ago` seconds ago: heard from it, or
/// (in `Health.slept`) saw it asleep. A duration, not
/// a timestamp, since members' clocks do not agree.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sighting {
    pub member: MemberId,
    pub secs_ago: u64,
}

/// A node's standing towards holding a replica of one chunk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Replica {
    /// It holds the chunk.
    Stored,
    /// It does not, and would take it.
    Missing,
    /// It does not, and has no room (or offers no space).
    Full,
}

/// Version of the wire protocol. Bumped whenever messages change shape.
pub const PROTOCOL_VERSION: u8 = 21;

/// Which side of a version mismatch is behind, in the words of the node reading it.
pub fn upgrade_hint(ours: u8, theirs: u8) -> &'static str {
    if theirs > ours {
        "upgrade this node"
    } else {
        "upgrade the peer"
    }
}

/// Why a received message could not be understood.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DecodeError {
    #[error(
        "protocol version mismatch: the peer speaks version {theirs}, this node speaks version {ours}; {}",
        upgrade_hint(*ours, *theirs)
    )]
    VersionMismatch { ours: u8, theirs: u8 },
    #[error("malformed message")]
    Malformed,
}

impl Message {
    /// The wire form: a version byte, then the message.
    pub fn encode(&self) -> Vec<u8> {
        if let Message::UpgradeNotice(notice) = self {
            let mut raw = vec![NOTICE_BYTE];
            postcard::to_io(notice, &mut raw).expect("notice serialises");
            return raw;
        }
        let mut raw = vec![PROTOCOL_VERSION];
        postcard::to_io(self, &mut raw).expect("message serialises");
        raw
    }

    pub fn decode(raw: &[u8]) -> Result<Message, DecodeError> {
        let (&theirs, body) = raw.split_first().ok_or(DecodeError::Malformed)?;
        if theirs == NOTICE_BYTE {
            return postcard::from_bytes(body)
                .map(Message::UpgradeNotice)
                .map_err(|_| DecodeError::Malformed);
        }
        if theirs != PROTOCOL_VERSION {
            return Err(DecodeError::VersionMismatch {
                ours: PROTOCOL_VERSION,
                theirs,
            });
        }
        postcard::from_bytes(body).map_err(|_| DecodeError::Malformed)
    }

    /// Whether an encoded message carries chunk bytes. Transports send these
    /// on streams of their own so they never hold up the metadata exchange.
    pub fn is_bulk(raw: &[u8]) -> bool {
        // Postcard writes the variant index first; the chunk-carrying
        // variants are `ChunkReply` and `ChunkPush`. A notice has no index.
        raw.first() != Some(&NOTICE_BYTE) && matches!(raw.get(1), Some(7 | 8))
    }

    /// Whether an encoded message is periodic gossip that nothing waits on, so a node that is
    /// idle need not wake for it: it reads it at its next round.
    pub fn is_background(raw: &[u8]) -> bool {
        // The variant index again; see `is_bulk`: `Members`, `Tokens`, `Health`, `Copies`,
        // `Upgrade`, `KeepVersions`, `KeyWraps`, `DirCopies` and `Marks`.
        raw.first() != Some(&NOTICE_BYTE)
            && matches!(raw.get(1), Some(3 | 10 | 11 | 12 | 16 | 18 | 19 | 20 | 21))
    }

    /// For a message that says all an earlier one of its kind from the same sender said,
    /// that kind, so a queue keeps only the newest. Each carries the sender's whole current
    /// value, and the receiver merges it by revision or replaces what it had: a frontier
    /// only grows (`Hello`); members, tokens, key wraps and marks are whole tables whose
    /// entries are never taken out (`Members`, `Tokens`, `KeyWraps`, `Marks`); the
    /// settings win by revision (`Copies`, `KeepVersions`, `DirCopies`); and the receiver
    /// keeps only the latest `Health`, `Upgrade` and upgrade notice. It also takes up the
    /// intent an `Upgrade` carries, which a sender replaces only with a newer one and
    /// drops only when it gives it up, so no later message leaves out one still wanted.
    pub fn superseded_kind(raw: &[u8]) -> Option<u8> {
        if raw.first() == Some(&NOTICE_BYTE) {
            return Some(NOTICE_BYTE);
        }
        // The variant index again; see `is_bulk`: `Hello`, `Members`, `Tokens`, `Health`,
        // `Copies`, `Upgrade`, `KeepVersions`, `KeyWraps`, `DirCopies` and `Marks`.
        raw.get(1)
            .copied()
            .filter(|kind| matches!(kind, 0 | 3 | 10 | 11 | 12 | 16 | 18 | 19 | 20 | 21))
    }

    /// What an encoded message is for, as the activity view groups traffic.
    pub fn category(raw: &[u8]) -> Category {
        // The variant index again; see `is_bulk`.
        if raw.first() == Some(&NOTICE_BYTE) {
            return Category::Gossip;
        }
        match raw.get(1) {
            Some(6..=9) => Category::Chunk,
            Some(1 | 2) => Category::Metadata,
            Some(0 | 3 | 10..=12 | 13 | 18 | 19 | 20 | 21) => Category::Gossip,
            _ => Category::Other,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::oplog::Frontier;

    #[test]
    fn a_message_survives_the_wire() {
        let msg = Message::ChunkRequest([7u8; 32]);
        assert_eq!(Message::decode(&msg.encode()), Ok(msg));
    }

    #[test]
    fn a_message_from_another_protocol_version_fails_with_a_clear_error() {
        let mut raw = Message::Hello(Frontier::default()).encode();
        raw[0] = PROTOCOL_VERSION + 1;
        let err = Message::decode(&raw).unwrap_err();
        assert_eq!(
            err,
            DecodeError::VersionMismatch {
                ours: PROTOCOL_VERSION,
                theirs: PROTOCOL_VERSION + 1
            }
        );
        let text = err.to_string();
        assert!(
            text.contains("version") && text.contains("mismatch"),
            "{text}"
        );
    }

    /// The upgrade notice is the one message whose form never changes (ADR 0006):
    /// every release, whatever its protocol version, must read it. Pinned as bytes
    /// so any change to it fails here.
    #[test]
    fn the_upgrade_notice_keeps_its_frozen_form() {
        let notice = UpgradeNotice {
            release: "v1.10.0".into(),
            protocol: 15,
        };
        let mut frozen = vec![NOTICE_BYTE, 7];
        frozen.extend_from_slice(b"v1.10.0");
        frozen.push(15);
        let msg = Message::UpgradeNotice(notice);
        assert_eq!(msg.encode(), frozen);
        assert_eq!(Message::decode(&frozen), Ok(msg));
    }

    #[test]
    fn a_notice_is_read_whatever_the_protocol_version_that_sent_it() {
        // `decode` never reads the version byte of an ordinary message as a notice.
        assert_ne!(NOTICE_BYTE, PROTOCOL_VERSION);
        let raw = Message::UpgradeNotice(UpgradeNotice {
            release: "v2.0.0".into(),
            protocol: PROTOCOL_VERSION + 1,
        })
        .encode();
        assert!(matches!(
            Message::decode(&raw),
            Ok(Message::UpgradeNotice(n)) if n.protocol == PROTOCOL_VERSION + 1
        ));
        assert!(!Message::is_bulk(&raw));
        assert_eq!(Message::category(&raw), Category::Gossip);
    }

    /// The `(PROTOCOL_VERSION, digest)` the sample messages below encoded to
    /// when the version was last bumped.
    const PINNED: (u8, &str) = (
        21,
        "44f60953dbc5f9f68ab644a53f84f414d6c6cfe6cd5db4a8c491c7aacd7ad39c",
    );

    /// One of every message, with fixed contents: what the wire-shape pin and the traffic
    /// classes are checked against.
    fn samples() -> Vec<Message> {
        use crate::control::{Efficiency, FilesystemInfo, NodeStats, Repair, Shortfall, Usage};
        use crate::members::{Admission, IdRange, Member, MemberId, TokenRec};
        use crate::net::NodeId;
        use crate::upgrade::{Intent, Progress, Release};
        let member = Member {
            id: MemberId(2),
            endpoint: NodeId(1),
            addr: "host:7600".into(),
            offer_bytes: 5,
            weight_bytes: 4,
            site: "home".into(),
            storage_only: true,
            rev: 3,
            leaving: false,
            removed: false,
        };
        let fs = FilesystemInfo {
            id: "fs".into(),
            name: "home".into(),
            copies: 3,
            copies_rev: 1,
            repair_grace_secs: 1800,
            gc_retention_secs: 604800,
            standin_days: 3,
            keep_versions_secs: 86400,
            keep_versions_rev: 2,
            encrypted: true,
            dir_copies: [("/scratch".to_string(), 1)].into(),
            dir_copies_rev: 6,
            marks: [(
                "before".to_string(),
                crate::control::MarkEntry {
                    at: 7,
                    by: MemberId(1),
                    rev: 1,
                },
            )]
            .into(),
        };
        let samples = [
            Message::Hello(Frontier::default()),
            Message::Entries(vec![]),
            Message::JoinRequest(crate::members::JoinRequest {
                fs_id: "fs".into(),
                token_id: "t".into(),
                addr: "host:7600".into(),
                offer_bytes: 5,
                site: "home".into(),
                storage_only: true,
                key_proof: Some([4; 32]),
            }),
            Message::ChunkRequest([3; 32]),
            Message::ChunkReply([3; 32], Some(vec![1, 2])),
            Message::ChunkPush([3; 32], None),
            Message::JoinReply(Ok(Admission {
                fs,
                id: MemberId(2),
                ids: IdRange { start: 1, end: 9 },
                members: vec![member.clone()],
                key_wraps: vec![crate::crypto::KeyWrap {
                    id: "k".into(),
                    check: [5; 32],
                    wrapped: vec![6; 5],
                }],
            })),
            Message::KeyWraps(vec![]),
            Message::JoinReply(Err("no".into())),
            Message::Members(vec![member]),
            Message::Tokens(vec![TokenRec {
                id: "t".into(),
                expires: 9,
                revoked: false,
            }]),
            Message::Health(Health {
                unreplicated: vec![Shortfall {
                    copies: 1,
                    chunks: 2,
                }],
                repair: Some(Repair {
                    at_risk: 1,
                    degraded: 2,
                }),
                seen: vec![Sighting {
                    member: MemberId(2),
                    secs_ago: 7,
                }],
                reports: vec![Stranded {
                    member: MemberId(3),
                    chunks: 4,
                    secs_ago: 8,
                }],
                slept: vec![Sighting {
                    member: MemberId(3),
                    secs_ago: 9,
                }],
                load: Load {
                    tick_secs_ago: 10,
                    inbox_messages: 11,
                    inbox_bytes: 12,
                },
            }),
            Message::Copies { copies: 3, rev: 2 },
            Message::KeepVersions { secs: 4, rev: 5 },
            Message::DirCopies {
                entries: vec![("/scratch".into(), 1)],
                rev: 6,
            },
            Message::Marks(vec![(
                "before".into(),
                crate::control::MarkEntry {
                    at: 7,
                    by: MemberId(1),
                    rev: 1,
                },
            )]),
            Message::StateChunk(StateChunk {
                pin: crate::oplog::StatePin {
                    frontier: Frontier::from([(MemberId(1), 2)]),
                    hlc: crate::oplog::Hlc::ZERO,
                },
                objects: vec![(3, vec![4])],
                versions: vec![(3, vec![5])],
                last: true,
            }),
            Message::ChunkAck([1u8; 32], Replica::Missing),
            Message::StatsRequest,
            Message::Purge,
            Message::Upgrade(UpgradeGossip {
                running: Release {
                    version: "1.10.0".into(),
                    protocol: 15,
                },
                intent: Some(Intent {
                    tag: "v1.11.0".into(),
                    rev: 2,
                    issuer: Some(MemberId(1)),
                    go: true,
                    force: true,
                }),
                progress: Some(Progress::Failed("why".into())),
                pause_secs: Some(30),
            }),
            Message::StatsReply(NodeStats {
                usage: Usage {
                    chunks: 1,
                    stored_bytes: 2,
                    offer_bytes: 3,
                },
                efficiency: Efficiency {
                    logical_bytes: 4,
                    referenced_bytes: 5,
                    inline_bytes: 6,
                    local_plain_bytes: 7,
                    local_disk_bytes: 8,
                    raw_chunks: 9,
                    zstd_chunks: 10,
                    zstd_plain_bytes: 11,
                    version_bytes: 13,
                    mark_bytes: 14,
                },
                pending_gc_bytes: 12,
            }),
        ];
        samples.to_vec()
    }

    #[test]
    fn a_change_to_the_wire_shape_comes_with_a_protocol_version_bump() {
        let samples = samples();
        // Without the version byte, so only the shape of the messages is pinned.
        let bytes: Vec<u8> = samples
            .iter()
            .flat_map(|m| m.encode()[1..].to_vec())
            .collect();
        let digest = blake3::hash(&bytes).to_hex().to_string();
        assert!(
            PINNED.0 == PROTOCOL_VERSION && digest == PINNED.1,
            "the wire shape changed (digest {digest}): bump PROTOCOL_VERSION (ADR 0002) \
             and set PINNED to ({PROTOCOL_VERSION}, \"{digest}\")",
        );
    }

    #[test]
    fn only_messages_carrying_chunk_bytes_are_bulk() {
        let id = [1u8; 32];
        let bulk = [
            Message::ChunkReply(id, Some(vec![1, 2, 3])),
            Message::ChunkReply(id, None),
            Message::ChunkPush(id, Some(vec![1])),
        ];
        let small = [
            Message::Hello(Frontier::default()),
            Message::Entries(vec![]),
            Message::Members(vec![]),
            Message::Tokens(vec![]),
            Message::Health(Health::default()),
            Message::Copies { copies: 3, rev: 2 },
            Message::ChunkRequest(id),
            Message::ChunkAck(id, Replica::Stored),
        ];
        assert!(bulk.iter().all(|m| Message::is_bulk(&m.encode())));
        assert!(small.iter().all(|m| !Message::is_bulk(&m.encode())));
    }

    #[test]
    fn only_periodic_gossip_is_background() {
        let id = [1u8; 32];
        let background = [
            Message::Members(vec![]),
            Message::Tokens(vec![]),
            Message::Health(Health::default()),
            Message::Copies { copies: 3, rev: 2 },
            Message::KeepVersions { secs: 4, rev: 5 },
            Message::DirCopies {
                entries: vec![],
                rev: 6,
            },
            Message::Marks(vec![]),
            Message::Upgrade(UpgradeGossip {
                running: crate::upgrade::Release {
                    version: "1.10.0".into(),
                    protocol: 15,
                },
                intent: None,
                progress: None,
                pause_secs: None,
            }),
        ];
        let urgent = [
            Message::Hello(Frontier::default()),
            Message::Entries(vec![]),
            Message::ChunkRequest(id),
            Message::ChunkReply(id, None),
            Message::ChunkAck(id, Replica::Stored),
            Message::StatsRequest,
            Message::Purge,
        ];
        assert!(
            background
                .iter()
                .all(|m| Message::is_background(&m.encode()))
        );
        assert!(urgent.iter().all(|m| !Message::is_background(&m.encode())));
    }

    /// What each message is, by an exhaustive match: a new variant does not compile until it
    /// is classified here, and the raw-byte classifiers must agree.
    fn expected(m: &Message) -> (Category, bool, bool) {
        use Category::*;
        // (category, background, bulk)
        match m {
            Message::Hello(_) => (Gossip, false, false),
            Message::Entries(_) | Message::StateChunk(_) => (Metadata, false, false),
            Message::Members(_)
            | Message::Tokens(_)
            | Message::Health(_)
            | Message::KeyWraps(_) => (Gossip, true, false),
            Message::Copies { .. }
            | Message::KeepVersions { .. }
            | Message::DirCopies { .. }
            | Message::Marks(_) => (Gossip, true, false),
            Message::JoinRequest(_) | Message::JoinReply(_) => (Other, false, false),
            Message::ChunkRequest(_) | Message::ChunkAck(..) => (Chunk, false, false),
            Message::ChunkReply(..) | Message::ChunkPush(..) => (Chunk, false, true),
            Message::StatsRequest => (Gossip, false, false),
            Message::StatsReply(_) | Message::Purge => (Other, false, false),
            // Counted as Other although `Category::Gossip` lists upgrades; pinned as it is.
            Message::Upgrade(_) => (Other, true, false),
            Message::UpgradeNotice(_) => (Gossip, false, false),
        }
    }

    #[test]
    fn every_message_is_classified_the_way_its_variant_says() {
        let samples = samples();
        let mut seen: Vec<u8> = Vec::new();
        for m in &samples {
            let raw = m.encode();
            let (category, background, bulk) = expected(m);
            assert_eq!(Message::category(&raw), category, "category of {m:?}");
            assert_eq!(Message::is_background(&raw), background, "background {m:?}");
            // The periodic gossip, hellos and the upgrade notice: all else is one-off.
            let newest_only =
                background || matches!(m, Message::Hello(_) | Message::UpgradeNotice(_));
            assert_eq!(
                Message::superseded_kind(&raw).is_some(),
                newest_only,
                "superseded {m:?}"
            );
            assert_eq!(Message::is_bulk(&raw), bulk, "bulk {m:?}");
            if !matches!(m, Message::UpgradeNotice(_)) {
                seen.push(raw[1]);
            }
        }
        // The samples cover every variant: their indices leave no gap below the highest.
        seen.sort_unstable();
        seen.dedup();
        let top = *seen.last().unwrap();
        assert_eq!(
            seen,
            (0..=top).filter(|i| *i != 17).collect::<Vec<u8>>(),
            "add a sample of the new message to `samples()`"
        );
    }

    #[test]
    fn the_samples_are_the_same_every_time() {
        let bytes = |v: Vec<Message>| v.iter().flat_map(Message::encode).collect::<Vec<u8>>();
        assert_eq!(bytes(samples()), bytes(samples()));
    }
}
