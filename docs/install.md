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
curl -fsSL https://raw.githubusercontent.com/mengsig/archon/main/install.sh | ARCHON_VERSION=v1.6.7 sh
```

| Variable | Effect |
| --- | --- |
| `ARCHON_VERSION` | Install this release, such as `v1.6.7`, instead of the latest. |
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

Archon 1.6.7 requires **Aether 1.4.4**, including its worker policy,
reference attachment support and the Antigravity engine. The installer selects Aether `v1.4.4`
when no `aether` is installed; it preserves an existing installation.
Upgrade an older existing Aether with `aether update --version v1.4.4`
and restart aetherd before using Archon 1.6.7.
A confirmed `archon update` run by Archon 1.6.5 or later pins Aether to
the required release only when the installed Aether is older. An update from 1.6.4 or
earlier runs that release's own Aether step, so upgrade Aether first as above. At the required release or later it runs `aether update --yes`, allowing
future releases without forcing a downgrade;
`--check`, `--requirements`, `--no-restart` and a declined question leave
Aether as it is. Check the installed release with `aether --version`.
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
tag=v1.6.7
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
archon update            # install the latest release when it is newer
archon update --check    # only report: exit 0 when up to date, 10 when a newer release exists
archon update --version v1.6.7     # install exactly this release
```

A release that needs more than this, such as 1.5.0 from 1.4.x, lists its
steps in [upgrading.md](upgrading.md).

`archon update` downloads the same archive as the installer, makes the same
SHA-256 check, and renames the new binary over the old one in the same
directory. A failed download or check leaves the installed `archon` as it
was, and so does an update you interrupt, which also removes what it had
downloaded. The rename is the last thing an update does, after every
download and check: a signal that arrives later than that stops nothing,
and the update reports the new version. An update that was killed outright
can leave a `.archon-update.*` directory beside the binary; a later update
removes it once it is more than an hour old. It uses the network only when
you run it,
and sends nothing but the download requests. Like the installer, it runs `curl` or `wget`,
`sha256sum` or `shasum`, and `tar`.

The install itself interrupts no running item. A running `archond` keeps
the old version until it restarts. On a terminal `archon update` then says
what it would restart and asks `[Y/n]`; `--yes` answers for scripts, and
`--no-restart` installs `archon` alone:

```sh
archon update --yes                  # install, update Aether, restart everything
archon update --yes --wait 600 --requeue
```

An accepted restart does, in order: update Aether as described above; the restart of
`archond` alone, at once (`archon daemon restart --keep-aether`): Aether and
the stage agents running in it keep running, and the new archond takes up
their stages as after any daemon restart; and `archon orchestrator
restart`, which gives the orchestrator the new tools. It never waits for
stage agents to finish. archond waits only for its own spawns, merges and
deliveries under way (at most `--wait`); one still busy after 30 seconds
restarts by itself once they end, or gives up at `--wait` unless
`--requeue`, and the update says so and returns. An archond older than
1.4.9 waits for its stage agents too, so it is given 10 seconds and then
restarts anyway; they keep running all the same. On Linux, if archond
speaks another protocol, the updater verifies the exclusive data-lock owner
and stops it with SIGTERM. The installed binary relaunches it, keeping
Aether running. When Aether has been updated and Archon's own aetherd
still runs the older binary, archond is asked to restart Archon's own
aetherd in the background. It waits for its own spawns, merges and deliveries
for up to `--wait`. Aether recovers the stage agents on startup. If archond
restarts only later, run `archon daemon restart` once it is back. In shared mode your own
aetherd is never restarted; Archon's tools in it are refreshed with `aether
mcp refresh archon`. Nothing is restarted when `archond` is not running: the next
command that needs it starts the new version. When `archond` already runs
the installed version, only an orchestrator another archon created is
restarted (an earlier update cut short after archond's restart leaves one).
An archond restarted on a release with another daemon protocol refuses the
running update at hello; that refusal is taken as the restart done, and the
orchestrator is restarted by the installed `archon` (an updater from 1.4.7
or earlier waits out its deadline instead: run `archon update --yes` again).
The updater of 1.4.8 still waits for every running stage agent before it
restarts archond, up to 30 minutes: to update from 1.4.8, run `archon update
--no-restart`, then `archon update --yes`, which restarts the 1.4.8 archond
in about 10 seconds with its stage agents kept running.
A failed `aether update` is reported as a warning (exit 1) after the
restart. Where some of Archon's config directory, data directory and
socket are moved from their defaults (`ARCHON_CONFIG_DIR`,
`ARCHON_DATA_DIR`, `ARCHON_SOCKET`) and others are not, the new archon is
installed but nothing is restarted, and the command fails naming them: the
archond it would reach may be another setup's.

Each step is said on stderr as it starts (`archon: update: restarting
archond (pid 4242, for at most 30s; running stage agents keep running)`),
and each has a deadline: `aether update` ten minutes, the archond restart
30 seconds, the question to a current archond about which archon created
the orchestrator one minute, the orchestrator restart three minutes. With
`--yes` and a running `archond`, the command exits 0 once archond runs the
new version and the orchestrator, if one runs, is in a generation the new
version created, or once archond said it restarts by itself; otherwise it
exits non-zero naming the step that did not finish.
The install report then names no commands to run by hand. Ctrl-C (SIGINT),
SIGTERM or SIGHUP ends it at any step, the question included: it names the
step it stopped, says what finishes the restart by hand, and exits 128 plus
the signal (130 for Ctrl-C); at launch it then exits instead of opening.
Without `--yes`, off a terminal, the command prints what to run by hand:

```sh
archon daemon restart --keep-aether
```

It also reports whether your Aether serves what the new version needs, and
prints `aether update` when it does not.

### The check at launch

Each `archon`, `archon tui` and `archon chat` on a terminal looks for a
newer release of Archon and of Aether before it opens, and offers:

```text
Archon 1.6.7 is available (this is 1.6.6).
Update and restart now? [Y/n/s] (s: skip these versions)
```

`Y` (or Enter) runs `archon update --yes` and then starts the new `archon`
against the restarted archond;
`n` goes on and asks again at the next launch; `s` skips these versions
until a newer one is released. The check waits at most 1.5 seconds for
GitHub, reuses an answer for `[update] cache_for` (an hour), is silent
offline and retries ten minutes after a failure, and sends only the
requests `archon update --check` and `aether update --check` send. The
answer and the skipped versions are kept in `update-check.json` in the data
directory. Switch it off with `[update] check_on_launch = false`, or for one
shell with `ARCHON_NO_UPDATE_CHECK=1`. Nothing is asked off a terminal.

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

Installation keeps dispatch open. Archond runs `<program> update` for an
installer's binary or `cargo install --locked --git` for one in cargo's bin
directory. It then holds dispatch while its own spawns, merges and deliveries
finish, for 30 seconds by default and at most 15 minutes with `--wait`.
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
Between installation and restart, a new
CLI may be unable to talk to the old archond after a protocol change;
wait for the detached restart to finish. In shared mode, or when keeping
Aether running, existing agents retain their old `archon mcp` processes.
After an Archon protocol change those tools may be incompatible with the
new archond; restart the affected agents (`archon orchestrator restart`
for the orchestrator). Dedicated mode restarts Aether and its tools too.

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
