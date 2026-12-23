# StartFS

A small, decentralised filesystem for a Tailscale tailnet. Each machine runs one
daemon and mounts the same filesystem. Data is split into content-defined chunks,
deduplicated, compressed, and kept in N copies across the member machines. If a
machine disappears for good, the others re-replicate its data back to N copies.

One binary, `startfs`, is both the daemon and the CLI. See `DESIGN.md` for the
design and `docs/validation.md` for what has and has not been measured.

Status: v1, tested on Linux only. **Read "Known limits" before using it for real data.**

## Install

Every machine needs [Tailscale](https://tailscale.com) running (peers are identified
through `tailscaled`) and a FUSE library. Prebuilt binaries are attached to each
[release](https://github.com/bmaltais/StartFS/releases); no Rust toolchain is needed.

| Platform | Tarball suffix |
|---|---|
| Linux, 64-bit Intel/AMD | `x86_64-linux` |
| Linux, ARM64 (Raspberry Pi 4/5, ARM servers) | `aarch64-linux` |

### Linux

1. Install FUSE 3 and Tailscale with your distro's package manager:

   | Distro | Command |
   |---|---|
   | Omarchy / Arch | `sudo pacman -S fuse3 tailscale` |
   | Ubuntu / Debian | `sudo apt install fuse3` (Tailscale: <https://tailscale.com/download/linux>) |
   | Fedora | `sudo dnf install fuse3 tailscale` (add the Tailscale repo first, see the link above) |

   Then `sudo systemctl enable --now tailscaled && sudo tailscale up`.

2. Install the latest release for your CPU (detects x86_64 or aarch64, checks the
   checksum, installs `~/.local/bin/startfs`, then enables and starts the systemd user
   service that mounts `~/StartFS`, restarts after a crash and starts at boot):

   ```sh
   curl -fsSL https://raw.githubusercontent.com/bmaltais/StartFS/main/scripts/install.sh | sh
   ```

   Set `STARTFS_VERSION=v1.18.7` to pin a release, `INSTALL_DIR` to change the
   target, or `STARTFS_NO_SERVICE=1` to install the unit without starting it. If `~/.local/bin` is not on your `PATH` (it is on Omarchy; on Ubuntu and
   Fedora it is only after you log out and in again), the installer ends by printing the
   `export PATH=...` line to run in the current shell; add `-s -- --fixpath` after `sh` to have it append that line to your shell profile (once) instead. `startfs --version` shows what is
   installed.

The service is the only step after the install: check it with
`systemctl --user status startfs`.

To try it by hand instead: `startfs daemon --mount ~/StartFS`.

The binaries are built on Ubuntu 22.04 and need glibc 2.35 or newer, which every
currently supported Ubuntu, Fedora and Arch release has. On an older distro, build
from source.

### macOS

No macOS build is released. The mount adapter is written but has **never been run**;
see `dist/README.md` to build it from source (FUSE-T or macFUSE, a launchd agent).

### Building from source

Needs a Rust toolchain and the FUSE development headers (`libfuse3-dev` on
Debian/Ubuntu, `fuse3-devel` on Fedora, `fuse3` on Arch):

```sh
cargo build --release
install -Dm755 target/release/startfs ~/.local/bin/startfs
install -Dm644 dist/startfs.service ~/.config/systemd/user/startfs.service
```

## Upgrading

Run the installer again on each machine. It is the same command as the first install:

```sh
curl -fsSL https://raw.githubusercontent.com/bmaltais/StartFS/main/scripts/install.sh | sh
```

On a machine that already has StartFS, this is what it does, in order:

1. **Picks the release.** The latest published release, or the one named by
   `STARTFS_VERSION=v1.18.7`. If that is the version already installed it prints
   "already up to date" and stops without touching anything. If it is older than the
   installed one it refuses, unless you named it with `STARTFS_VERSION`, in which case
   it warns and goes ahead.
2. **Downloads and verifies.** It fetches the tarball for this OS and CPU and checks its
   SHA-256 checksum. Nothing on your machine changes until this passes.
3. **Warns about protocol changes.** If the new release speaks a different
   [protocol version](GLOSSARY.md) from the installed one (`startfs --version` shows
   both), it prints a warning: members on different protocols cannot sync, so upgrade
   every member.
4. **Stops the service.** First it lists the programs with a working directory or open
   file on `~/StartFS`, since they lose the mount; on a terminal it asks before going on
   (`STARTFS_FORCE=1` never asks; Linux only, macOS skips the check). Then the daemon unmounts the mount, or detaches it
   after a few seconds if something is still using it. `startfs status` says "stopping"
   meanwhile. Press Ctrl-C at any point after this and the installer puts the old binary
   and the running service back.
5. **Replaces the binary**, keeping the old one next to it as `startfs.prev`, and
   refreshes the systemd unit (Linux) before reloading it.
6. **Starts the service and checks it.** It waits up to 15 seconds for the new daemon to
   answer `startfs status`.
7. **Rolls back if it does not answer.** The old binary is restored, the service is
   started again, and the installer exits with an error, so the loop below stops at the
   first machine that failed.

It never touches your data directory (`~/.local/share/startfs`) or `config.toml`. A
service that was stopped before the upgrade stays stopped. With `STARTFS_NO_SERVICE=1`
it replaces the files and leaves the service alone. On macOS it restarts the launchd
agent only if one is already loaded; it does not set one up.

**Upgrade every member.** Nothing is lost while members run different releases, but if
the release changes the protocol (step 3 warned you) the upgraded machine and the others
cannot sync until all of them match. Until then `startfs status` lists the others as
down with the reason, for example:

```
  ID  NAME             STATE  RELEASE  SITE    OFFERED  RTT
  2   100.64.0.7:7600  down   v1.13.8  -     100.0 GiB    -
  100.64.0.7:7600 (2): cannot reach: protocol version mismatch: the peer speaks version 5, this node speaks version 4; upgrade this node
```

For several machines:

```sh
for host in alpha beta gamma; do
  ssh "$host" 'curl -fsSL https://raw.githubusercontent.com/bmaltais/StartFS/main/scripts/install.sh | sh' || break
done
```

Afterwards run `startfs status` on any machine: every member should be `up`.

Downgrading is allowed but not recommended: a newer build can write state an older one
refuses to read. If you built from source, rebuild and `systemctl --user restart
startfs.service` instead.

### Upgrading a whole cluster

`startfs update` on any member moves every member to a release, with no ssh and no host list:

```sh
startfs update            # the latest stable release (never a pre-release)
startfs update v1.18.7    # or a release you name
```

The command picks the release once, so one published while the cluster is moving cannot split
it, and says so, doing nothing, when every member that is up already runs it. The members then
carry it out among themselves, using the installer's own fetch, checksum, swap and rollback
logic (a daemon has no download path of its own). Follow it with `startfs status`, which shows
each member as staging, staged, waiting on its mount, restarting or failed, and says whether the
upgrade is rolling or lockstep.

First every member **stages** the release: it fetches and checks it and keeps it next to the
binary (`startfs.staged/`) without swapping it. Running the staged binary's `--version` tells the
member the release's protocol, which decides how the cluster moves:

- **Same protocol: a rolling upgrade.** One member at a time, lowest member number first. Before
  restarting, a member announces an *upgrade pause*: the others send it nothing new, make no
  stand-in copies for it and keep the verdict as it was (`status` shows it as `upgrading`). The
  pause lasts as long as it takes a member to be taken for asleep (5 minutes); after that it is
  simply asleep. The next member starts only when nobody is paused or still away, and nothing is
  short of copies. A member that went down to restart and does not come back stops the upgrade.
- **Different protocol: a lockstep upgrade.** Members on different protocols cannot talk, so the
  member that ran `update` waits until every member that is up has staged, then sends one
  go-signal and all swap together. If it disappears first, the stages expire after 10 minutes and
  nothing has restarted. After the go-signal each member rolls back only itself if its new
  daemon does not answer, and `status` lists the members on another protocol as a split.

Members that are away do not hold either mode up. One that returns on an older release is told
which release the cluster is on, even when it can no longer be reached in the ordinary way (an
*upgrade notice*, in a fixed form every release reads) and catches up by itself. A member only
ever moves to a later release than its own, and only on word from a member it knows.

**A mount in use.** A member whose mount is in use (a shell inside `~/StartFS`, an open file)
stages the release but does not restart; `status` says it is waiting. Free the mount and it
goes on within seconds, or run `startfs update --force` on any member to restart every busy
member anyway. A rolling upgrade carries on past it; a lockstep one waits for it. A rolling
upgrade waits only while some data is down to a single copy, not for a member that is asleep.

Any member can order every member to move to a release: that is fine on a tailnet whose members
you all trust (see Known limits), which StartFS already assumes. The mount still drops while a
daemon restarts.

**The first hop is manual.** Releases before the one that introduced `startfs update` do not
understand it, and that release changes the protocol (15). Upgrade every member to it with
`scripts/rolling-upgrade.sh --lockstep vX.Y.Z local HOST...` (it installs on every node over ssh,
waiting for each to answer at the new version, then for each to be ready, and is safe to rerun), or
run the installer on each machine in turn. After that, use `startfs update`. The script will be
retired a release or two later.

Protocol 14 (release 1.8.0) added each member's site to the member list. It was a protocol
change, so it too needed `--lockstep`.

## Quickstart

The daemon is already running after the Linux install (on macOS or a manual install, run
`startfs daemon --mount ~/StartFS &` first).

**First machine:** create the filesystem. `--example` prints the whole command to paste
on the others:

```sh
$ startfs create --name home --copies 2 --example
startfs join startfs1-AbC...
```

**Each further machine:** paste that line (add `--offer 100G` for the space this machine
contributes):

```sh
startfs join startfs1-AbC... --offer 100G
```

Add `--site home` (or `cloud`, any label) to say where the machine lives, so that copies are
spread across sites; see [Surviving machine loss](#surviving-machine-loss).

For a machine that should only hold copies (an always-on box, a cloud node) and never be
mounted, join with `--storage-only`. It keeps a replica and takes part in repair like any
member, but refuses to mount and refuses every file operation, so nothing is written through
it by mistake. `startfs config --storage-only` and `--no-storage-only` change the role later
(unmount first; a storage-only member must offer space). `status` marks it. Like any new
field on a member, this bumps the protocol version, so upgrade every member together.

**Add a machine over SSH.** From any member, `startfs add [user@]host [--offer 100G] [--site home]
[--storage-only]` installs StartFS on a Linux machine (the same release this node runs), installs FUSE
unless `--storage-only` (pacman, apt or dnf, via `sudo`), joins it, and revokes the 10-minute join token it
made, whether or not it worked. It runs in your terminal with your own SSH credentials (`tailscale ssh`
for a tailnet machine, plain `ssh` otherwise; `--via ssh|tailscale` picks), so password and sudo prompts
work. The daemon never opens SSH sessions. Tailscale must already be installed and logged in there.
If it stops after the install, run it again: nothing is uninstalled on failure. An encrypted
filesystem is refused (the recovery key must not travel on a command line); macOS and Windows
targets are not supported. See `docs/adr/0011-member-provisioning-runs-from-the-cli.md`.

**Encryption** (opt-in; writes of large files are slower, see `docs/validation.md`). `create --encrypt`
encrypts the new filesystem at rest (chunks and metadata). It then shows a **recovery key** once, on stderr (`sfrk1-...`): keep it. A
machine joining an encrypted filesystem, or a rebuilt one coming back, needs it:

```sh
startfs join startfs1-AbC... --key sfrk1-...
startfs recover sfrk1-... startfs1-AbC...      # the same, for a rebuilt machine
```

The key is checked by a member before it tells the machine anything. Lost every copy of the key
but have a machine that still runs? **As a last resort** run `startfs recovery-key` on it: that
makes a *new* recovery key (the original is never stored, so it cannot be shown again). Older
keys keep working and nothing is re-encrypted. Each member keeps the filesystem key in
`fs.key` (mode 0600) in its data directory so it can restart on its own: this protects copies
of the data made without that file, not a running member's own operator. Storage-only members
cannot join an encrypted filesystem yet. See `docs/adr/0010-encryption-at-rest-with-recovery-keys.md`.

That is all: `~/StartFS` is now the same filesystem on both. Use it like any directory.

- `startfs token --example` prints a fresh join command later; tokens expire after 24h
  and `startfs revoke <token>` cancels one. A token names the machine by its MagicDNS name
  when the tailnet has one, otherwise by its tailnet IP.
- Without `--example`, `create` and `token` print just the token, for scripts:
  `TOKEN=$(startfs token)`.

## Use it with an AI assistant

`skills/startfs/SKILL.md` teaches a coding assistant how to install, set up and check
StartFS. For Claude Code, copy it into place:
`mkdir -p ~/.claude/skills && cp -r skills/startfs ~/.claude/skills/`.

## Space savings

Identical data is stored once (deduplication) and chunks are compressed, so your files
take less of the space the machines offer than their sizes add up to. The saving depends
on your data: copies, backups and text shrink a lot, already-compressed media barely at all.

`df` on the mount shows the logical size of your files as used, against the usable size of
the cluster (the space the machines offer, divided by the number of copies). It does not show
the saving. `startfs status --verbose` does, in its `storage:` lines: the size of the files, what is
left after deduplication, how well this node's chunks compress, and what share of the
cluster's replicas this node holds. That share is why this node's disk use can be a small
fraction of your data: each machine stores only its part of every copy. `startfs status --json`
has the same figures under `efficiency`.

## Surviving machine loss

There is no central server: every machine runs the same daemon, and the data lives on
the member machines themselves. `--copies N` (set once at `create`, for the whole
filesystem) keeps N copies of every chunk on N different machines.

- **Up to N-1 machines can fail without losing data**, provided the writes had finished
  replicating. With `--copies 2` one machine can die; with `--copies 3`, two.
- **No action is needed to recover.** A machine unseen for longer than `repair_grace_secs`
  (30 minutes by default) is treated as gone and the others re-replicate its chunks back to N
  copies. If it comes back, its copies count again. Use `startfs remove <member>` to
  declare a dead machine gone sooner. A chunk left with fewer than 2 reachable copies is not
  made to wait: a few seconds after a machine goes down, stand-in copies bring it back to 2
  (and are trimmed again if the machine returns).
- **The margin shrinks until repair finishes.** If a second machine is lost before the first
  one's data is back to N copies, you are one failure closer to loss. `startfs status`
  shows copies possible versus wanted and the repair progress.
- **Machines that sleep are covered for.** See [Machines that sleep](#machines-that-sleep).
- **A local disaster can be survived if you declare sites.** Placement alone does not know where
  machines are, so with four home machines and one cloud machine many chunks would sit wholly at
  home. Tell each machine where it lives (`startfs join TOKEN --site home`, or
  `startfs config --site cloud`; `--site ""` clears it) and every chunk's copies are spread
  over `min(copies, sites)` sites, so a fire or a router failure at home leaves a copy in the
  cloud. A machine with no label is its own site. Sites are declared, never detected. Be aware
  that the off-site machine then takes at least 1/N of all data (its upload bandwidth and disk).
  Labelling or relabelling re-places chunks in the background, at the `repair_bytes_per_sec`
  rate. `startfs status` shows each member's site and warns when the copies cannot span as many
  sites as they should (a site is lost or full); writes are never refused for that, and the
  copies move back when the site returns. When a copy is re-made, a holder at the new copy's own
  site sends it if there is one up, so repair does not cross the long link when it need not.
  See `docs/adr/0005-sites-are-declared.md`.
- A short outage is not a loss. A machine that is merely offline keeps working locally and
  catches up when it returns; concurrent edits to the same file become conflict copies.

This was validated with real processes (`kill -9` of members, 2 and 3 copies, see
`docs/validation.md`), not yet on real separate machines.

## Machines that sleep

Laptops and desktops that suspend at night, or from time to time, would otherwise keep the
filesystem in a degraded state while they are away, and then trigger a round of copying
(and later trimming) every time. StartFS covers for them instead.

- **After 5 minutes unseen**, a member is taken for asleep. The others make **stand-in
  copies** of its chunks on machines that are awake, until every chunk is back to N
  reachable copies. A chunk is not listed as degraded in `startfs status` while stand-ins
  cover for the machine. (A member unseen for under 5 minutes, such as a reboot, causes no
  copying beyond the usual floor of 2 reachable copies.)
- **When the machine wakes**, the stand-ins are **kept** for `standin_days` (3 by default)
  from the last time it was seen asleep, then trimmed lazily.
- **If it sleeps again inside that window, nothing is copied**: the stand-ins are already
  there, so the chunks never go degraded. A machine that sleeps every night therefore pays
  the copying once, the first night. As long as it keeps sleeping, its stand-ins stay;
  the cluster holds N+1 copies of the chunks it shares with that machine. When it stops
  sleeping, the extras go after the retention.
- **A machine that never returns** is handled as before: after `repair_grace_secs` it is
  treated as lost and its chunks are re-replicated for good.

Examples, with `--copies 2` on a desktop, a laptop and a server:

- *The laptop sleeps every night from 23:00 to 07:00.* At 23:05 the desktop and server
  copy the laptop's chunks between themselves. At 07:00 the laptop wakes and catches up.
  The extra copies stay. Tonight nothing moves and `status` stays healthy; before, each
  night meant re-replicating everything the laptop holds, then trimming it all again.
- *The desktop is off for a week's holiday.* It is unseen for more than 30 minutes, so
  it is declared lost and repaired for good, exactly as before.
- *A weekend laptop is used once a month.* Its extras are trimmed three days after each
  use, so the cost is one copy pass per use and no standing extra disk use.

Costs and limits:

- `startfs status` shows, after the members table, for each member whose stand-ins are being kept, how long they
  stay ("extra copies kept for 2d 4h in case it sleeps again"). Members that are up with
  nothing else to report share one line ("standby copies: 2 members slept lately, kept up
  to 2d 4h"); `--verbose` lists each. `status --json` has it as `standin_secs_left` on the
  member.
- `startfs status` also shows, after the members table, for each member that is down or lost, when it was last
  seen ("last seen 2h 14m ago"). The members pool what they each remember, so the
  freshest sighting anywhere counts, and a restarted daemon still shows the right gap;
  only if no member remembers one does it say "over", counting from its own start.
  `status --json` has it as `last_seen` (`secs_ago`, `exact`).
- A member that is down or lost may hold chunks no one else has yet. `startfs status`
  says so ("at risk: 3 chunks may exist only on surface…") from the single-copy count in
  that member's last report, and keeps the verdict at risk until it returns. The members
  relay these reports, so a restarted daemon still knows. Chunks written after the last
  report are not covered. `status --json` has it as `stranded`.
- Stand-ins use disk on the machines that cover: roughly the share of data the sleeping
  machines hold, for up to `standin_days` after they were last asleep.
- The first sleep of a machine pays one copy pass, rate limited like other repair
  (`repair_bytes_per_sec`).
- Stand-ins are stored on members that have room; a member that is full is skipped, and
  if no member can take them the chunk is listed as degraded as before.
- The retention is remembered in memory by each daemon, so after a daemon restart the
  extras it holds are trimmed as soon as the machine they covered for is back.
- While a member's stand-ins are kept, ordinary hand-offs of chunks it shares (after a new
  machine joins, say) are also held back until the retention ends, so those chunks can sit
  above N copies for a while.
- `startfs config --copies` works while stand-ins are kept: the surplus goes once the
  retention has passed.
- A machine that was itself asleep does not take its peers for asleep when it wakes.
- `standin_days` is set when the filesystem is created, like `repair_grace_secs`. Set it to
  `0` to turn stand-ins off and get the earlier behaviour.

## Status

`startfs status` answers "is my data safe right now?" in a short summary. The first line
is the verdict and its cause; then come the members, one aligned row each (number, name,
state, release, site, offered space, round-trip time). Members are named without their
domain or shared port, and a release or site they all share is said once under the table.
Notes under the table say what the one-word state leaves out (why a member cannot be
reached, when it was last seen, storage-only, upgrade steps). Then come the usage and
only what needs attention: an upgrade or protocol split, a partial view, files not yet
fully replicated, repair or scrub under way, warnings, and conflicts:

```
DEGRADED: surface is down, 3 of 3 copies still possible
filesystem: home (3 copies), 3 nodes, this node up

  ID  NAME     STATE    OFFERED    RTT
  0   alpha    up     100.0 GiB  340µs (this node)
  1   beta     up       1.0 GiB   12ms
  2   surface  down   512.0 MiB      -
  all: release v1.18.7, site home

  surface
    last seen 2h 10m ago

usage: 3.2 GiB in 812 chunks; 100.0 GiB offered here, ~33.8 GiB usable
```

`startfs status --verbose` (or `-v`) adds the diagnostic detail: storage and dedup,
compression, cache, scrub, metadata log, garbage collection, each member's protocol and
weight. `startfs status --json` prints everything, including each member's release, as
JSON, for scripts and GUIs.

`startfs stats` asks every member that is up for its storage figures, right then, and
prints one line each: space used on its disk, chunks, compression, its share of the
replicas and what it offers. A member that does not answer is listed as `no answer`.
Run it on any node. `startfs stats --json` gives the full figures per member.

Other commands: `startfs leave` (hand this node's data over and leave),
`startfs remove <member>` (drop a dead member; its data is re-replicated),
`startfs config --offer 500G` (this node's space), `startfs config --site cloud` (where this
node lives, see [Surviving machine loss](#surviving-machine-loss); it moves data), `startfs config --weight 50G` (the share of
new copies this node takes, in the units of the offer, when a big disk is slow; 0 follows the
offer; it moves data) and `startfs config --copies 3`, which
changes the number of copies for the whole filesystem, on every node. Raising it makes the
extra copies in the background (`status` shows the repair). Lowering is refused until every
file has all its copies and every member is reachable, then the surplus is trimmed lazily.

## Configuration

Optional TOML file at `~/.config/startfs/config.toml` (override with `--config`).
Data lives in `~/.local/share/startfs` (override with `--data-dir`). Defaults:

| key | default | meaning |
|---|---|---|
| `port` | 7600 | QUIC port peers connect to |
| `offer_bytes` | 10 GiB | space this node offers (0 = pure client) |
| `cache_bytes` | 1 GiB | LRU cache of chunks fetched from peers |
| `read_cache_bytes` | derived from memory | recently read chunks kept decoded in memory, so reading a file in small pieces does not decode a chunk per read (0 = off). Unset, it is `clamp(RAM / 64, 16 MiB, 128 MiB)` of the host's total RAM (not a container's limit), or 32 MiB if the RAM cannot be read; the daemon logs the size at startup |
| `compression` | `auto` | `auto` compresses only chunks a quick sample shows to shrink, and keeps the result when it saves at least an eighth; `off` stores chunks as they are; `always` compresses every chunk and keeps any saving. Applies to chunks stored from now on |
| `staging_bytes` | unset | most unreplicated writes held before writes are refused. Unset, only the free space of the staging partition bounds it: writes are refused (`ENOSPC`) once staging would use more than four fifths of the free space above 2 GiB, and resume as replication catches up |
| `sync_quiet_ms` | 1000 | how long without a metadata commit before recent creates are made durable on disk |
| `replication_hold_secs` | 30 | how long a chunk written on this node waits before it is sent to the others: a file deleted within it (a build's temporary files) never leaves the node, and no copy of it is kept elsewhere for the GC retention. Meanwhile the data is a single copy on this node's disk. Not applied while staging is more than half full; 0 sends at once |
| `write_commit_delay_ms` | 1000 | how long a file must go unwritten before the background tick commits its buffered writes |
| `write_buffer_bytes` | 8 MiB | most of one file's writes held in memory before a batch is committed (never below 8 MiB) |
| `token_ttl_secs` | 86400 | join token lifetime |
| `repair_grace_secs` | 1800 | on `create`: how long a member may be unseen before re-replication |
| `standin_days` | 3 | on `create`: days the extra copies made while a member slept are kept after it is back (0 = no stand-ins for sleeping members) |
| `gc_retention_secs` | 604800 | on `create`: how long deleted chunks are kept |
| `keep_versions_secs` | 604800 | on `create`: how long an overwritten or deleted file keeps its earlier version, from when it was replaced (0 = none); `startfs config --keep-versions 3d` changes it on every member |
| `repair_bytes_per_sec` | 64 MiB | most bytes per second each node sends when repairing (restoring copies after a lost node or a `config --copies` increase); every holder sends its share, so the cluster's speed grows with its size |
| `behind_inbox_messages` | 5000 | messages waiting in a peer's inbox from which this node sends it nothing new until it drains (0 = off) |
| `scrub_period_secs` | 30 days | full integrity pass period |
| `state_chunk_bytes` | 1 MiB | size of each piece when sending the whole metadata state to a member that missed a log compaction |
| `state_turn_secs` | 300 | how long this node leaves such a member to each member with a lower id that can serve it, before it sends its state too |
| `activity` | `true` | keep the counters and tick timers behind `startfs activity` (a rolling minute, in memory); `startfs config --activity on\|off` changes it until the daemon restarts |
| `mountpoint` | unset | mount here when `--mount` is not given |
| `allowed_tags` | `[]` | Tailscale ACL tags a peer must carry (empty: any tailnet machine) |
| `whois_socket` | platform default | `tailscaled` socket |

### Getting an earlier version back

An overwritten or deleted file keeps its earlier version for `keep_versions_secs` (7 days by
default) from when it was replaced, on every member, so a bad write or an `rm -rf` can be undone:

```
$ startfs history ~/startfs/notes.txt
/home/me/startfs/notes.txt: 2 versions (restore points in UTC; `startfs restore /home/me/startfs/notes.txt --at POINT`)
  20261101-091502.114     12.0 KiB  replaced 20261101-143010.502
  20261101-143010.502      3.1 KiB  current
$ startfs restore ~/startfs/notes.txt --at 20261101-091502.114
```

A restore point is an instant: `restore --at` brings the path back to what it held then, writing
over what is there now or creating the file again. Given a directory, deleted or not, it does that
for every file under it, so `startfs restore ~/startfs/project --at POINT` undoes an `rm -rf`
(files created since are left alone). It is an
ordinary write, so it replicates, and what it replaces becomes a version in turn. A state that
lasted under 30 s is not kept, so a build's short-lived files still never leave the machine.
`startfs status` shows the bytes that only versions use, and `df` counts them as used. A version's
chunks are freed once both the window and the GC retention have passed; `startfs config
--keep-versions` (like `3d`, `12h`; `0` for none) changes the window on every member. Every member
must run protocol 17.

### Marks: keeping a state past the window

Versions are released after the window. To keep the state of everything as of now, for instance
before a migration, name this instant: `startfs mark create before-migration`. Every version
needed to restore to it is then kept on every member until you delete the mark, however long that is
(`startfs mark list`, `startfs mark delete before-migration`). Later,
`startfs restore ~/startfs/project --at before-migration` brings back what the file or directory held then
(a name instead of a restore point; the restore is a write like any other and can itself be undone).
Writes buffered on the node you run `mark create` on are committed first, so the mark includes them.

A mark holds disk: every file changed since the mark keeps its old data. `startfs status` lists the
marks and, in `--verbose`, how many bytes only marks keep. Delete a mark you no longer need.
A file renamed since the mark is not brought back to its old place, and a state that lasted under
30 s is not kept. Marks need protocol 21. See `docs/adr/0012-marks-hold-the-window-open.md`.

### Copies per directory

`startfs copies ~/startfs/scratch 1` gives the directory its own number of copies on every
member (`startfs copies ~/startfs/photos 3`, or `--clear` to follow the filesystem's again). It
covers the files below it down to a directory with an entry of its own. A chunk is content, so one
that files in two places use is kept on the most copies either asks for, and on at least the
filesystem's if a file outside every entry uses it. Entries are by path: renaming a directory
leaves its entry behind. Repair and `status` count each chunk against its own target. Lowering a
directory waits for a healthy cluster, like `config --copies`. Needs protocol 20.

### Keeping a path local, and freeing the cache

A read of a file this node does not hold fetches its chunks into a bounded cache, and the oldest
go first. `startfs keep ~/startfs/project` pins that file or directory in this node's cache: its
chunks are fetched at once if missing and are never evicted for other reads, so it reads without
the network (a file added under a kept directory is pinned once the node sees it, and fetched on
its first read). `startfs keep PATH --release` lets it go. `startfs free` drops everything cached
that is not kept; the replicas this node is responsible for are placement's business and stay.
Both affect this node only, and the kept paths survive a restart. `status` lists them.

### Freeing the space of deleted files

Deleting a file keeps its data for `gc_retention_secs` (7 days by default), so a mistake can be
undone. `startfs purge` ends that wait for what is deleted by now: every member frees the data as
soon as it has caught up with all the others (`startfs status` shows `purge in progress`, and names
a member that holds it back). It **cannot be undone**: the deleted files are gone. A member that is
away is told by the machine that ran the purge once it is back and caught up, and frees its copies
then (if that machine restarted meanwhile, it keeps them for the usual retention); meanwhile the
others do not wait for it. Files deleted after the purge keep their usual 7 days. A purge leaves versions alone:
data a version still uses stays until its window ends, so to free it now shorten the window first
(`startfs config --keep-versions 0`). If a daemon restarts mid-purge, run it again. Every member must run protocol 12 (release 1.5.0 or newer).

### Why is a transfer slow?

`startfs activity` (`--json` for scripts) shows this machine's own last minute: bytes and
messages per peer path in four categories (chunk data, metadata, gossip, other), how long the
background tick takes and how much of the time it is busy, the replication queue, sends that
timed out or were retried, the sizes of the chunks being replicated, what the main in-memory
structures hold, and the daemon's and machine's memory and CPU (from `/proc`; a figure the
operating system does not give reads "unavailable"). `startfs status` adds a `busy:` line when
the tick thread worked more than 80% of the minute. The figures are not sent to other members.

`startfs top` keeps the main figures on one screen until Ctrl-C: the verdict, each member's
traffic (averaged over the last minute) and sends in flight, the tick, the replication queue, the
daemon's memory and CPU, pressure, and short histories of tick busy time, queue length and total
traffic. It reads `activity` every second (`--interval SECONDS` changes that) and the costlier
`status` every 10 seconds. Piped, it prints one frame and exits.

## Known limits and non-goals

Limits found while validating v1 (details and numbers in `docs/validation.md`):

- **Creates reach disk about a second late.** `create` and closing a file, whatever its size, do
  not wait for an fsync; the daemon makes them durable after `sync_quiet_ms` without activity, on `fsync`, before
  talking to peers and on clean shutdown. A power cut (not a killed process) can lose the last
  second of creates and new file contents unless the file was fsynced. Resizing
  a file that has chunks to a size other than empty still waits for disk, since it stores new chunks.
- **Writes are buffered.** A write is held in memory (up to `write_buffer_bytes` per file) and
  committed on `flush`, `fsync` and close, when the buffer fills, and once the file has been
  quiet for `write_commit_delay_ms`. Other nodes see a new file's content after that point.
  Closing a file that already has chunks and is written at or before its end (an append or a
  patch) leaves its commit to the same delay, so a loop that reopens a file to append stores its
  tail chunk once, not at every close.
  Reads see buffered data at once, but if the daemon is killed before a commit, the
  buffered writes are lost, as with any POSIX filesystem that has not been synced. A clean
  shutdown commits them. A write can also fail at `flush`/`close` (for example with no space left),
  so check the result of `close()`.
- Many small files are slower than on a local disk (about 0.2 to 0.3 ms each over FUSE, against
  0.03 ms).
- **Advisory locks are local only.** `fcntl`/`flock` locks work between processes on the same
  machine but are not coordinated between nodes: two machines can both "hold" a lock on the
  same file. Do not rely on them to guard shared files across nodes.
- Real machines on a real tailnet: in daily use on the author's own cluster (up to nine members across home
  and cloud sites, since November 2026), but not measured in `docs/validation.md`. Not verified: macOS.

Non-goals for v1: Windows, erasure coding, per-user access
control, ACLs, directory hardlinks, cross-node locks, pinning, browsable snapshots (marks name an
instant to restore to, see above), a web UI, filesystem
auto-discovery, and more than about 20 nodes. The tailnet is fully trusted: every
member can read everything.
