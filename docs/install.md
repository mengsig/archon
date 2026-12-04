# Installing Archon

Archon is one program, `archon`. Releases are built for:

| System | CPU | Release target |
| --- | --- | --- |
| Linux | x86_64 | `x86_64-unknown-linux-musl` |
| Linux | arm64 | `aarch64-unknown-linux-musl` |
| macOS 11 or newer | Apple Silicon | `aarch64-apple-darwin` |
| macOS 11 or newer | Intel | `x86_64-apple-darwin` |

The Linux binaries are statically linked and need no particular libc. There
is no native Windows build; on Windows use WSL, where the Linux build runs.
On any other system, [build from source](#building-from-source).

## Install

```sh
curl -fsSL https://raw.githubusercontent.com/mengsig/archon/main/install.sh | sh
```

The installer needs no `sudo`. It:

1. picks the release archive for your system and downloads it with `curl`,
   or `wget` when there is no `curl`;
2. checks the archive against its published SHA-256 and installs nothing
   when they differ, or when neither `sha256sum` nor `shasum` exists;
3. puts `archon` in `~/.local/bin`, replacing an older one in a single
   rename;
4. looks for [Aether](#aether) and offers to install it when it is missing;
5. prints what it installed, [other programs](#other-programs-archon-uses)
   that are missing, whether the directory is on your `PATH` (and the line
   to add when it is not), and the next command, `archon setup`.

It writes only to the install directory. It does not edit your shell
profile, and it never touches Archon's configuration or data.

### Options

Set these in the environment of `sh`, after the pipe:

```sh
curl -fsSL https://raw.githubusercontent.com/mengsig/archon/main/install.sh | ARCHON_VERSION=v1.7.0 sh
```

| Variable | Effect |
| --- | --- |
| `ARCHON_VERSION` | Install this release, such as `v1.7.0`, instead of the latest. |
| `ARCHON_INSTALL_DIR` | Install here instead of `~/.local/bin`. The directory must be yours to write. |
| `ARCHON_SKIP_AETHER=1` | Do not install Aether; print the command that does. |
| `ARCHON_NONINTERACTIVE=1` | Ask nothing: a missing Aether is installed without a question. |
| `ARCHON_INSTALL_BASE_URL` | Download from this address instead of `https://github.com/mengsig/archon/releases`. It must serve `latest/download/<file>` and `download/<tag>/<file>`. `archon update` honours it too. |
| `ARCHON_AETHER_INSTALL_URL` | Fetch Aether's installer from this address. |
| `ARCHON_REMOTE=1` | Set up remote access through Aether without asking (`archon remote setup --yes`, [remote-setup.md](remote-setup.md)); `ARCHON_REMOTE=0` skips the question. Off a terminal it is skipped unless set to 1. A failed setup leaves Archon installed and prints the retry command. |
| `https_proxy`, `http_proxy` | Honoured by `curl` and `wget`. |

The installer exits with 0 when everything is in place, 1 when it installed
nothing, and 2 when Archon is installed but installing Aether failed; it
then prints the command to retry that step.

When there is no terminal to ask on, as in a script or a container build, a
missing Aether is installed without a question, and the output says so.

## Aether

Archon runs its agents on [Aether](https://github.com/mengsig/aether), a
separate program, and does not work without it. When the installer finds no
`aether` on your `PATH` or in the install directory, it runs Aether's own
installer with the same install directory.

What Archon needs is a protocol, not a version number: an `archon` speaks a
range of Aether protocol versions, and an `aether` serves a range. They work
together when the ranges overlap. The installer and `archon update` print
both ranges and warn when they do not overlap; `archon doctor` checks the
running daemon. To see them yourself:

```sh
archon update --requirements    # the protocols this archon speaks
aether schema | grep -E '^  "(min_)?protocol_version"'
```

Update an Aether that is too old with `aether update`.

Archon 1.7.0 requires **Aether 1.5.1**, including its worker policy,
reference attachment support and the Antigravity engine. The installer selects Aether `v1.5.1`
when no `aether` is installed; it preserves an existing installation.
Upgrade an older existing Aether with `aether update --version v1.5.1`
and restart aetherd before using Archon 1.7.0.
A confirmed `archon update` reads the target Archon release's Aether
requirement. It pins `aether update` to that release if the installed Aether
is older. At or above the requirement it runs `aether update --yes` to look
for a newer release. Check the installed release with `aether --version`.
The protocol compatibility probe is separate from the release requirement:
Archon asks for protocol 24 and accepts down to 17.
Since Aether 1.2.7,
Archon uses two features when they are offered: `subtree_update`, which
raises a steer's deadline or budget for a stage agent and its helpers in one
request (an older aetherd gets one request per helper), and
`history_expired`, which reports expired event history by its own code (an
older one is read from the refusal's text).

## Other programs Archon uses

The installer names each of these that is missing; it installs none of
them. `archon doctor` checks the ones your configuration needs. Its `engine`
check fails, naming the login command, when the orchestrator's engine is not
logged in, and `archon setup` says so too: a machine with only `codex` is told
that the default orchestrator model (`claude-code`) is unavailable, and to
choose a `codex` model. The doctor's `release` check reads the same public
`VERSION` file as `archon update --check`, so it needs no `gh`.
If you are already signed in to Claude Code or Codex, neither Archon nor Aether needs a separate login for that engine.

| Program | Used for | Required? | Install |
| --- | --- | --- | --- |
| [Aether](https://github.com/mengsig/aether) (`aether`) | Runs the orchestrator and stage agents | Yes | The Archon installer offers it; see [Aether](#aether). |
| [git](https://git-scm.com/install/) 2.38 or later | A worktree and a branch for every item | Yes | `brew install git`, or your distribution's package |
| [Claude Code](https://code.claude.com/docs/en/quickstart) (`claude`) | Claude engine and its login | One engine required | `curl -fsSL https://claude.ai/install.sh \| bash`, then run `claude` once to log in |
| [Codex](https://github.com/openai/codex) (`codex`) | Codex engine and its login | Alternative engine | `npm install -g @openai/codex`, then `codex login` |
| [GitHub CLI](https://cli.github.com/) (`gh`) | The `pr` ship mode and the GitHub watcher | Optional; local work works without it | `brew install gh`, then `gh auth login` |
| [Node.js / npm](https://nodejs.org/en/download) | Runs Lavish; installs npm CLIs | Optional with Claude Code and no Lavish | `brew install node` (Node 22 or newer for Lavish) |
| [lavish-axi](https://github.com/kunchenguid/lavish-axi) | Annotated HTML review pages | Optional | `npm install -g lavish-axi` |
| [Rust / Cargo](https://rustup.rs/) | Builds Archon from source | Only for source builds | `curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs \| sh` |
| [Playwright](https://playwright.dev/docs/intro) | Browser journeys in the web testing pipelines | Optional | `npm init playwright@latest` in the tested project |

## Verifying a download by hand

Every release carries, for each archive, a `.sha256` file, and one
`SHA256SUMS` file that lists all of them.

```sh
tag=v1.7.0
target=x86_64-unknown-linux-musl
base=https://github.com/mengsig/archon/releases/download/$tag
curl -fsSLO "$base/archon-$target.tar.gz"
curl -fsSLO "$base/SHA256SUMS"
sha256sum --check --ignore-missing SHA256SUMS    # macOS: shasum -a 256 --check --ignore-missing SHA256SUMS
tar -xzf "archon-$target.tar.gz" archon
mkdir -p ~/.local/bin && mv archon ~/.local/bin/archon
```

The check must print `archon-<target>.tar.gz: OK`. The checksum shows that
the archive is the one the release published; it comes from the same place
as the archive, so it does not prove who published it. Beside `archon`, the
archive holds `LICENSE` and `THIRD-PARTY-NOTICES`; the installer and
`archon update` install only `archon`.

## Updating

```sh
archon update                     # ask to run the whole update on a terminal
archon update --yes               # run or resume the update without asking
archon update --version v1.7.0    # select a specific release
archon update --check            # exit 10 if a newer release exists, 0 otherwise
archon update --no-restart        # install the Archon binary only
```

Once confirmed, the updater runs in its own session. It verifies and installs
the Archon release, runs `aether update`, stops archond, and brings Archon's
own aetherd up on the installed build. It waits through Aether's migrations
before starting archond, replacing and briefing the orchestrator, and
restoring the configured remote listener and mount. Archon checks the
archive's SHA-256 before replacing the installed binary.

An archond that supports update handover waits up to 30 seconds for its own
spawns, team merges, deliveries and delivery fast checks already in flight.
It holds new claims for that work until the drain is released or the
replacement takes over. Use `--wait` to set another deadline or
`--requeue` to proceed if it expires. The daemon restart controls work
during that drain. `restart --now --keep-aether` advances the update only
if its plan keeps Aether running. Archond checks that the updater still
publishes the job when it hands over. If an older updater cannot publish
it, resume with the installed `archon update --yes`.
An earlier archond on the same protocol cannot drain for
the updater: it gets the same `--wait` as a grace period and stops once
it reports no more active runs than running agents, or when the grace runs
out. This is best effort: its status counts runs and agents but not which
run each agent belongs to, so a spawn, merge or delivery can still be cut
short while another run has more than one agent. An archond on another protocol stops
on its signal. Running stage agents recover in Aether. When Aether stays up
across the Archon swap, the updater refreshes `archon mcp` on the dedicated
socket or the configured shared endpoint before replacing the orchestrator.
The updater allows up to two minutes for temporary replacement refusals and
unknown orchestrator status to clear. It confirms the generation is live
in Aether before reporting it ready. In shared mode the operator controls
when the shared aetherd restarts. A configured handover
checks the installed versions it can manage and leaves an unstarted
installation ready for its first launch.

Watch progress in the invoking terminal or with `archon status`, including
when archond is down. The feed replays the steps that ran during downtime
once archond returns. The launch-time update shows progress before opening
the TUI. Ctrl-C closes the foreground view and returns 130. The detached
updater keeps running. A failed step reports the last observed state of the
daemons and the orchestrator. Run `archon update --yes` to retry from the
saved step in `update-state.json` under the data directory.
`archon update --yes --version <release>` replaces the pending update
before handover begins, including after the original archond confirms
it released a cancelled or expired drain. The updater's own output is appended to
`update.log` in the data directory.

An archond that accepts the connection but does not finish its handshake
is up, so the update stops at that step rather than taking it for stopped.
Before each step after the release is installed, the updater checks that
the installed `archon` is still that release, and before a step stops or
starts a daemon, that the installed `aether` serves it, even when its
version did not change. If another install replaced `archon` meanwhile, the
step stops and starts nothing and the update is not recorded as done;
reinstall the release with `archon update --no-restart --version
<release>`, then resume. A failed `aether update` stops nothing while the
installed Aether serves the release's protocols and minimum version.

A second `archon update --yes` follows an update that is already running
when it is for the same installation and, with `--version`, installs that
release, and exits 0 only if that update ends on the release it asked
for. One for another release stops and names the running one. An unpinned
update whose latest release is older than the installed one keeps the
installed release, so `--version` of that latest release does not resume
it. It follows only the job the running updater has published, and says it
is waiting until then; an updater of an older release publishes none, so
after 30 seconds the command says to follow it with `archon status`. A
`--version` command waits for an unpinned update to choose its release. A
command always reports the job its own updater ran, or the one it followed,
even when another update has replaced the record since.

An older release may not read the record its newer updater wrote. Before a
pinned downgrade installs it, the updater keeps a copy of itself under
`update-worker/<version>/` in the data directory. If the update then
stops, its message and `archon status` say to resume with that copy:
`<data>/update-worker/<version>/archon update --yes`. The copy finishes only
that update and is removed once it is done. Run it with the update's
`ARCHON_DATA_DIR`, `ARCHON_CONFIG_DIR` and `ARCHON_SOCKET`, if you set them:
for any other data directory it refuses. The `kept-for` file beside it names
the data directory the copy was kept for; only copies marked for this one are
ever removed, and a linked `update-worker` is never followed. A downgrade
keeps its copy only in a directory it made or marked itself, and stops
before it installs when `update-worker/<version>/` holds anything else. It
prepares that directory, marker included, as `update-worker/claim` and then
gives it its name, so a downgrade interrupted at any point can simply be run
again. A command following a downgrade whose updater was killed names the
copy to resume with as well. The
older release's own `archon status` may suggest a plain `archon update --yes`; the copy's `status`
(`<data>/update-worker/<version>/archon status`) names the copy. List
`<data>/update-worker/` to find it.

Off a terminal, use `--yes` or set `[update] auto_update = true` to update
Aether and hand over the daemons. Without either, `archon update` installs
the Archon binary and reports the running versions. For the first upgrade
from a CLI that predates the detached updater, install the new release
binary first. Older protocol handover uses the guarded socket peer and
data lock check on Linux with pidfds. Some historical releases require
additional migration steps. [Upgrading](upgrading.md)

### The check at launch

A bare `archon`, `archon tui` or `archon chat` checks for newer Archon and
Aether releases before opening. The prompt accepts `Y` or Enter to update,
`n` to continue, and `s` to skip those versions. A launch can also offer to
resume an unfinished update. After the updater finishes, the installed
Archon opens the requested view. An update that failed is resumed only when
you answer the prompt, even with `auto_update`, and a launch whose update
fails opens Archon without it, so a lasting failure never blocks a launch.

The check waits at most 1.5 seconds for the network, reuses an answer for
`[update] cache_for` (one hour by default), and retries ten minutes after a
failure. `update-check.json` in the data directory stores the cached
versions and skips. Set `[update] auto_update = true` to accept the update
on launch without a prompt. Set `[update] check_on_launch = false` or
`ARCHON_NO_UPDATE_CHECK=1` to disable the launch-time check.

`archon status`, `archon doctor` and the orchestrator's `queue_status` say
when the running orchestrator is behind: for example `generation 7, created
by 1.2.3; prompt outdated; 3 new lessons`. A restart catches it up.

Or let archond do all of it without interrupting work:

```sh
archon daemon upgrade --archon latest              # --aether too, in dedicated mode
archon daemon upgrade --archon main --wait 600 --requeue
archon daemon restart
archon daemon restart --cancel
archon daemon restart --now
```

Installation keeps dispatch open. Archond runs `archon update --no-restart`
or `aether update` for an installer's binary, since archond restarts the
daemons itself, or `cargo install --locked --git` for one in cargo's bin
directory. It then holds dispatch while its spawns, team merges, deliveries
and delivery fast checks in flight finish, for 30 seconds by default and
at most 15 minutes with `--wait`.
A detached helper restarts archond and Archon's own aetherd. Use
`--keep-aether` to restart archond alone. Aether recovers stage agents on
startup, and the next archond reports the old and new versions in the feed.

Use `--cancel` before handoff to cancel the pending restart. An install
already in progress can finish. Use `--now` to skip the rest of the drain
or start an immediate restart, or set `--requeue` with the initial request
to restart when its wait expires. A drain that expires without `--requeue`
releases dispatch and posts a blocker with the command to restart now.
The orchestrator's chat takes the same upgrade targets as `/upgrade`
([guide](guide.md#upgrading-and-watching-from-the-orchestrators-chat)).

The startup log beside the archond socket shows Aether startup progress.
Archon's aetherd keeps its stderr in `aetherd-stderr.log` in Archon's data
directory, replaced at each start; a start that fails reports Aether's own
error record and then that stderr.
`--now` and `--cancel` need an archond that serves restart controls. An
earlier build on the same protocol takes `--now` as a restart with a
one-second drain and refuses `--cancel`. The CLI and daemon require matching
protocol versions. A compatible protocol-27 web connection translates the former
30-minute default to 30 seconds.
An earlier daemon with restart controls but without an Aether plan check
accepts `--now --keep-aether` for a fresh restart and leaves a pending
handover alone.
Between installation and restart, a new
CLI may be unable to talk to the old archond after a protocol change;
wait for the detached restart to finish. When Aether stays up across an
Archon upgrade, the replacement archond refreshes `archon mcp` through
its Aether connection and schedules an orchestrator restart to load the
tools. The feed reports any refresh failure. When Archon's dedicated
Aether restarts, it loads the installed tools on startup.

### Back up before a release that migrates the store

The steps for each release that migrates the store, such as 1.5.0 (store
schema 23), are in [upgrading.md](upgrading.md); this is the general
procedure.

A release may migrate the queue database (`archon.db` in the data
directory) when its `archond` first starts, and an older `archond` refuses
a migrated store: "store schema version 10 is newer than this archon
supports (7)". The migration is one-way. 1.1.0 migrates a 1.0 store, so
back it up first:

```sh
archon daemon stop
cd ~/.local/share/archon      # or $ARCHON_DATA_DIR; ~/Library/Application Support/archon on macOS
cp archon.db archon-1.0.db
archon update
```

An `archond` that stopped cleanly leaves no `archon.db-wal` beside the
store. If there is one, copy it too, as `archon-1.0.db-wal`.

To go back, stop the new `archond`, install the old release and put the
copy back. Everything the newer release recorded since the copy is lost.

```sh
archon daemon stop
archon update --version v1.0.1
cd ~/.local/share/archon
rm -f archon.db-wal archon.db-shm
cp archon-1.0.db archon.db    # and archon-1.0.db-wal as archon.db-wal, if you copied one
archon daemon start
```

`archon update --version` with an older release installs it even when
the store was migrated; the old `archond` then refuses to start until the
copy is back.

`archon update` only replaces an `archon` that the installer put in a
directory you can write. For a `cargo install` or a build directory it
refuses and prints the command to use instead. Running the installer again
also updates.

On Linux, `archon daemon stop --keep-aether` and `archon daemon restart`
can also stop and replace an archond that speaks a different protocol. If
Archon's own aetherd runs, stopping both in this case requires `--force`,
and restarting both hands the Aether restart to the replacement archond
so it can drain work as usual. On macOS use a client from the running
daemon's build for the initial stop.

## Uninstalling

```sh
archon daemon stop             # stop archond and Archon's own aetherd
rm ~/.local/bin/archon         # or the directory you chose with ARCHON_INSTALL_DIR
```

Remove `~/.local/bin/aether` too if you no longer use Aether; its own data
is described in Aether's documentation.

If you ran Archon in shared mode (`[aether] mode = "shared"`), `archon setup`
appended an `archon` MCP server to your own Aether configuration, and no
command removes it. Open `~/.config/aether/config.toml` (macOS:
`~/Library/Application Support/aether/config.toml`; `AETHER_CONFIG_DIR`
moves it) and delete this block, from the comment to the `classes` line:

```toml
# Added by `archon setup`. Remove this block to unregister Archon.
[[mcp.servers]]
name = "archon"
command = "/home/you/.local/bin/archon"
args = ["mcp"]
send_caller_meta = true
classes = { ... }
```

Then restart your `aetherd` so that it stops offering Archon's tools. In
the default, dedicated mode there is nothing to remove from your Aether
configuration: Archon's registration is in its own Aether instance, in the
directories below.

Uninstalling the program leaves your data in place. To remove that as well:

| What | Linux | macOS |
| --- | --- | --- |
| Configuration: `config.toml`, your own pipelines, Archon's Aether instance | `~/.config/archon` | `~/Library/Application Support/archon` |
| Data: the queue database, worktrees (by default), logs, reports, the Aether instance's data | `~/.local/share/archon` | `~/Library/Application Support/archon` |

`XDG_CONFIG_HOME` and `XDG_DATA_HOME` move the Linux directories, and
`ARCHON_CONFIG_DIR` and `ARCHON_DATA_DIR` move them on either system. For a
second, private setup set both, and `ARCHON_SOCKET` too: where only some of
the three are set, no command starts archond for you
([why](guide.md#which-commands-start-archond)). A
repository's own settings are in its `.archon/` directory. Worktrees hold
unmerged work: look before you delete the data directory.

## Building from source

You need git and [rustup](https://rustup.rs/); `rust-toolchain.toml` pins
the Rust version, and rustup installs it on first use.

```sh
git clone https://github.com/mengsig/archon
cd archon
cargo install --locked --path crates/archon
archon setup
```

This installs `archon` to `~/.cargo/bin`; `make install` runs the same
`cargo install` command. Update a source build with `git pull` and the same
command; `archon update` does not replace it.
