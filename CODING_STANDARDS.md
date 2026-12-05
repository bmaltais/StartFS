# Coding standards

Read during review, not implementation. Mechanical rules live in CI (`.github/workflows/ci.yml`), not here.

## Errors

- A failure to persist or apply state (membership, metadata, log entries, counters, buffered writes) is logged or returned. Ignoring a `Result` is for teardown (joins, socket and file cleanup) and best-effort sends to a peer that may be gone; clippy enforces the `reason` on each such `allow`.
- A failure that a background loop retries every tick is logged once per distinct message, not per tick.

## Durability

- Commits made with `Durability::None` are visible at once but not on disk. Log entries and frontiers that leave the node stop at `LocalFs::durable_frontier`, so a power cut cannot take back or reissue log positions peers were told of. Chunk acknowledgements and replies to control requests are preceded by `LocalFs::sync` (`activity` excepted: it says nothing about data and must answer while a tick holds the locks; `sync_local_logged` for replies to peers, which leaves peers' entries applied lazily to their own grouped sync).
- A commit that drops references to chunks stays durable, since old chunks may be collected.
- Only `LocalFs::keep` stores chunks with `put_lazy`; every other writer uses `put`. A durable commit syncs the chunk stores first, so nothing durable refers to a chunk that is not.
- `Cluster::crash` drops the node, and `LocalFs`'s `Drop` syncs, as a clean shutdown does. A test of what a power cut loses uses `Cluster::power_cut`.

## Concurrency

- The harness runs `tick` inside any thread that waits on a peer, so a lock held across a chunk fetch or the wait hook is re-entered by that same thread. Code reachable from `tick` takes such a lock with `try_lock` and skips the round when it is busy.
- A `run`/`run_as` closure holds the node lock, which the tick and every filesystem operation wait on. Slow work (chunking, hashing, compression, chunk I/O, anything that waits on a peer) is done before taking it; the closure only checks and applies the result.

## Docs

- A change to behaviour, the wire protocol or config updates what describes it: `DESIGN.md` (including its "Not done" lines), the README config table, `GLOSSARY.md` for a new domain term, `skills/startfs/SKILL.md` (what users are told) and `docs/validation.md` (measured numbers).

## Tests

- A test of behaviour goes through the cluster harness: `FsOps`, the daemon control interface, the simulated network and clock. Tests of internals are rejected; a pure function with no node state (a cipher, a key or message format, a parser) is tested directly beside its code.
- A test asserts the bound the spec states; when the code misses it, fix the code, not the assertion.
- A fix for something seen on a live cluster is shown to clear it with the same observation, not only a harness test: the harness has no QUIC links, so transport behaviour (stale connections, reconnects) is checked with `scripts/trace-restart.sh` or on the cluster.
- A test of durability fails when the code under test is made eager or lazy the wrong way. `crash` and `restart` keep lazy commits, so they prove nothing about a power cut; observe `has_unsynced` instead.
- A test that spawns real processes or sockets reads each request fully before replying and polls for readiness. Timing guesses make it flaky under load.
