# git-strata

Per-session workspaces over shared base snapshots, for macOS (APFS, FSEvents,
launchd). Every coding session (human or agent) gets its own APFS clone of
each repo plus its dependency set. Edits are recorded as checkpoints,
committed by `publish`, and sent to the remote only by `git-strata push` or a
publish whose repo is configured to push.

This README is written so an agent can run git-strata without asking a human.
Everything here describes the current code. When in doubt, the binary's
`git-strata <command> --help` is the authority (`-h` is the one-line summary).
Design documents (Chinese) are in [docs/](docs/README.md); the agent skill is
[skills/git-strata/SKILL.md](skills/git-strata/SKILL.md) (install it for your
agents with `git-strata skill install`, see [Agent skill](#agent-skill)).

`git-strata ...` and `git strata ...` are the same binary.

## Contents

- [Install and daemon](#install-and-daemon)
- [Agent skill](#agent-skill)
- [macOS troubleshooting for 0.3.0 and later](#macos-troubleshooting-for-030-and-later)
- [Paths](#paths)
- [Output: the JSON envelope](#output-the-json-envelope)
- [Session lifecycle](#session-lifecycle)
- [Session history](#session-history)
- [Project memory](#project-memory)
- [Snapshots](#snapshots)
- [Forks](#forks)
- [Seed files (.env)](#seed-files-env)
- [Dev servers: per-session ports](#dev-servers-per-session-ports)
- [Headless command sequences](#headless-command-sequences)
- [Handoff directories](#handoff-directories)
- [Outbound webhooks](#outbound-webhooks)
- [Flows](#flows)
- [Release builds from a session](#release-builds-from-a-session)
- [Publish conflicts: fix and rerun](#publish-conflicts-fix-and-rerun)
- [Strict publish plans](#strict-publish-plans)
- [Confirmation gate (Touch ID / TTY)](#confirmation-gate-touch-id--tty)
- [Push guards](#push-guards)
- [Error codes and what to do](#error-codes-and-what-to-do)
- [Health check (`doctor`)](#health-check-doctor)
- [Disk usage (`du`)](#disk-usage-du)
- [Commands](#commands)
- [License](#license)

## Install and daemon

Requirements: macOS 13 or later (Apple silicon or Intel), the repos and the
data root on one APFS volume. macOS only: git-strata uses APFS clones,
FSEvents and launchd.

**Upgrade the CLI and daemon together** until the hosted Wire compatibility
workflow passes for the release. The candidate negotiates optional features
per RPC and checks a 0.3.3 floor in both directions when the store schema and
config format match. A migrating release or a new config key can end this window. Use the
updated CLI on PATH if a local store open reports `Unsupported cli_too_old`.
Older releases report `Corrupt user_version` after a store migration.

During an upgrade, `Busy upgrading` with `retry_safe: true` means the daemon
refused that RPC before dispatch. The CLI retries that RPC with delays of
1, 2, 4, 8, then 10 seconds. `--timeout SECS` overrides `GIT_STRATA_TIMEOUT`
(default 600 seconds, 0 unlimited). `--wait` also waits for `Busy starting`
and `store_unavailable`. A down socket returns immediately. If a sent write
times out with `Unknown` and `outcome: in_progress`, inspect status before
taking further action. The compatibility checks and their release boundary are
described in the [wire compatibility notes](docs/upgrade-wire.md).

### Homebrew

GIT STRATA ships as one app, `GIT STRATA.app`, and it carries `git-strata` and
`git-stratad`. Install it with `brew install --cask dickwu/tap/git-strata-desktop`.

Starting with 0.3.19, I sign each GIT STRATA release with my Developer ID
(`PEILIN WU`, Team ID `576B5B7T4U`) and have it notarized by Apple. After a
cask install, open the app normally from `/Applications`. You don't need to
remove the quarantine attribute with `xattr` or choose **Open Anyway**.

The cask links both commands onto your PATH (`$(brew --prefix)/bin`), and the
in-app updater keeps the links valid because it swaps the bundle at the same
path. There is no standalone CLI download. The `dickwu/tap/git-strata` formula is
deprecated and frozen at 0.3.3; do not install it. If you have it, see
[Replace the Homebrew formula](#replace-the-homebrew-formula).

#### Updating the app

These desktop instructions apply to GIT STRATA 0.3.0 and later in
`/Applications`. The status bar shows the app and running daemon versions.
To use in-app updates, first [move your existing daemon](#move-the-daemon-into-the-app)
or [set it up from the app](#set-up-daemon).

Choose **Check for updates** from the menu bar or the **⌘K** command menu.
**Check for updates automatically** is on by default in Settings. **Open at login**
is off by default there: when it is on, GIT STRATA starts in the menu bar after you
log in and does not open the window until you choose **Open GIT STRATA**, click the
Dock icon, or launch the app again. Enable it from the installed
`GIT STRATA.app` (a dev build cannot register the login item). Choose
**Update to …** to review and install a newer stable release. The app waits
for daemon work to finish before replacing the bundle. New writes may get
`Busy` with reason `draining` while the app waits. `Busy` with reason
`daemon_down` is expected during the restart. Agents should report the
interruption and let the app finish. Retry any unrecorded checkpoints once
`git-strata daemon status` reports `data.running: true`.

When **Restart daemon** needs to register a different bundled daemon, the
app waits for the old process to exit first. `daemon_stop_timeout` means
launchd still reported a running process at the deadline. Registration of
the replacement has not started.

Use the in-app updater after the move. If Homebrew replaces the app, follow
the app's **Restart daemon** prompt and review any store schema warning. A
daemon crash before that restart can cause launchd to start the new bundled
binary before you confirm the change. If the app fails to open after an
interruption, see [macOS troubleshooting for 0.3.0 and later](#macos-troubleshooting-for-030-and-later).

#### Move the daemon into the app

If your desktop install uses the Homebrew formula's daemon, keep agents
idle while you switch. Before upgrading the cask to 0.3.0, run
`brew tab --installed-on-request dickwu/tap/git-strata` to keep Homebrew from
autoremoving the formula. Use the named cask upgrade
`brew upgrade --cask dickwu/tap/git-strata-desktop` and verify both packages'
versions before restarting the formula's daemon. Follow the
[0.3.0 transition steps](docs/release-notes/v0.3.0.md#move-an-existing-desktop-installation).

In the **Daemon** panel, choose **Move the daemon into the app**. Once the app
confirms the bundled daemon is running, [replace the Homebrew
formula](#replace-the-homebrew-formula) so hooks and agents keep finding
`git-strata` on PATH, and so the command line stays at the app's version.

#### Set up daemon

For a fresh desktop installation on Apple silicon, run
`brew install --cask dickwu/tap/git-strata-desktop` and open GIT STRATA from
`/Applications`.

In the **Daemon** panel, choose **Set up daemon**. Select your data root and
repository folders on the same APFS volume to create a configuration. If you
already have a configuration, the app keeps it and asks for confirmation
before starting with the retained store. The app validates the configuration
before starting the daemon.

##### macOS troubleshooting for 0.3.0 and later

If macOS blocks a self-signed build from 0.3.0 through 0.3.18, follow the
[legacy first-open steps](#self-signed-builds-0318-and-earlier).

If the app still won't open, quit it if it's running, move these folders to
the Trash if present, then reopen the app.

- `~/Library/Caches/io.github.dickwu.git-strata/`
- `~/Library/Saved Application State/io.github.dickwu.git-strata.savedState/`

Keep `~/Library/Application Support/io.github.dickwu.git-strata/`. It holds
`update.json`, the rollback archive under `previous/` and the saved
LaunchAgent plist under `legacy/`. Reopen the installed app after an
interruption so it can reconcile its update or move records.

#### Command-line tool

`brew install --cask dickwu/tap/git-strata-desktop` links `git-strata` and
`git-stratad` onto PATH on its own, and `brew uninstall --cask` removes those
links. For a DMG or drag-and-drop install, or to repair the links, choose
**Install command-line tool** in the app. It links both names to the bundle in
`/opt/homebrew/bin`, and after **Set up daemon** or a move it does this on its
own when that directory is writable and both names are free. On a Mac without
`/opt/homebrew`, it uses `/usr/local/bin` and asks for administrator
permission only when you choose the button. The app uses vacant paths or
dangling symlinks and never overwrites other entries. In-app updates keep the
bundle at the same path, so the links follow the new version.

#### Replace the Homebrew formula

The formula `dickwu/tap/git-strata` is frozen at 0.3.3. If it stays installed, the
`git-strata` on your PATH stays at 0.3.3 while the app and daemon move on, which
breaks the rule that the CLI and the daemon upgrade together. Replace it once
the **Daemon** panel shows that the LaunchAgent runs the bundled daemon (if it
still runs the formula's, [move it](#move-the-daemon-into-the-app) first). Keep
agents idle, then either choose **Replace Homebrew command links** in the
**Daemon** panel, or run:

```sh
brew uninstall dickwu/tap/git-strata   # keep the LaunchAgent plist; do not stop the daemon
brew reinstall --cask dickwu/tap/git-strata-desktop   # or: Install command-line tool in the app
git-strata --version                   # matches the app
git-strata skill status                # optional, checks the installed skill
```

The order matters: `brew uninstall` deletes `git-strata` and `git-stratad` from
`bin` by receipt even when they point at the app, so link after it, never
before. The app's button does exactly this and refuses unless the daemon is
already the bundled one.

#### Uninstall the desktop app

If the LaunchAgent runs the bundled daemon, quit GIT STRATA and run
`git-strata daemon stop`. If the command-line tool is off PATH, run
`"/Applications/GIT STRATA.app/Contents/MacOS/git-strata" daemon stop` instead.
If the stop times out, leave the files in place and wait for daemon work to
finish. Resolve any other stop error before continuing. Check the job with
`launchctl print gui/$(id -u)/com.gwd.git-stratad`. If the job is still loaded
after a timeout, retry the stop and check again. Continue only if `print`
explicitly reports that the service could not be found in this domain (exit 113).

Remove `~/Library/LaunchAgents/com.gwd.git-stratad.plist` and, if you turned on
**Open at login**, `~/Library/LaunchAgents/io.github.dickwu.git-strata.login.plist`,
and any `git-strata`
and `git-stratad` symlinks in `/opt/homebrew/bin` or `/usr/local/bin` that point
into this app and that the cask did not make (the cask removes its own). Then run `brew uninstall --cask dickwu/tap/git-strata-desktop`
or move the app to the Trash. Keep the config, store and sessions.

With the 0.3.0 desktop cask, `brew uninstall --zap` keeps the app's Application
Support folder and its [recovery records](#macos-troubleshooting-for-030-and-later).

#### CLI-only or headless installation

There is no CLI-only package. Install the app with
`brew install --cask dickwu/tap/git-strata-desktop` (the cask links
`git-strata` and `git-stratad`), then set up the daemon without opening the
window. The commands create only missing files, so you can keep an existing
LaunchAgent plist and configuration.

```sh
APP="/Applications/GIT STRATA.app/Contents/MacOS"
agent_dir="$HOME/Library/LaunchAgents"
config_dir="$HOME/Library/Application Support/git-strata"
mkdir -p "$agent_dir" "$config_dir"
[ -e "$config_dir/config.toml" ] || cp -n "/Applications/GIT STRATA.app/Contents/Resources/config.toml" "$config_dir/config.toml"
# edit config.toml: set [paths] root and add repos, all on one APFS volume
plist="$agent_dir/com.gwd.git-stratad.plist"
if [ ! -e "$plist" ] && [ ! -L "$plist" ]; then
  t=$(mktemp "$agent_dir/.git-stratad.XXXXXX") &&
    "$APP/git-stratad" --print-plist "$APP/git-stratad" > "$t" &&
    mv -n "$t" "$plist"
fi
git-strata daemon start
```

To move an existing formula-backed headless install, wait until daemon work is
idle, rewrite the plist from the app's binary and restart the agent, then
[replace the formula](#replace-the-homebrew-formula):

```sh
APP="/Applications/GIT STRATA.app/Contents/MacOS"
t=$(mktemp ~/Library/LaunchAgents/.git-stratad.XXXXXX) &&
  "$APP/git-stratad" --print-plist "$APP/git-stratad" > "$t" &&
  mv "$t" ~/Library/LaunchAgents/com.gwd.git-stratad.plist
launchctl kickstart -k "gui/$(id -u)/com.gwd.git-stratad"
"$APP/git-strata" daemon status   # the program must be the bundle path
```

Use the single agent `com.gwd.git-stratad`, not `brew services`: a second
(`homebrew.mxcl.*`) agent would run a second daemon on the same socket and
lock. The bundled daemon refreshes existing [agent skills](#agent-skill) after startup by default.

#### Formula-backed desktop releases through 0.2.x

The legacy setup below is history for a fresh 0.2.x installation with no
existing LaunchAgent plist or config. The formula is deprecated and frozen at
0.3.3. For current installations and reinstalls, use
[the headless steps](#cli-only-or-headless-installation).

```sh
brew install dickwu/tap/git-strata         # CLI + daemon (prebuilt, Apple silicon)
# the LaunchAgent is a human step (see below); write it once, pointing at the
# stable opt path so upgrades need no plist edit:
mkdir -p ~/Library/LaunchAgents
t=$(mktemp ~/Library/LaunchAgents/.git-stratad.XXXXXX) \
  && git-stratad --print-plist "$(brew --prefix)/opt/git-strata/bin/git-stratad" > "$t" \
  && mv "$t" ~/Library/LaunchAgents/com.gwd.git-stratad.plist
mkdir -p ~/Library/Application\ Support/git-strata
cp "$(brew --prefix)/share/git-strata/config.toml" \
  ~/Library/Application\ Support/git-strata/config.toml  # then edit
git-strata daemon start
```

Set `[paths] root` in `config.toml` to a directory on the same APFS volume as
your repos (the default `~/.strata` only works when they live on the startup
volume). After `brew upgrade git-strata`, restart the existing agent with
`launchctl kickstart -k gui/$(id -u)/com.gwd.git-stratad`, check
`git-strata daemon status`. macOS
may ask again for the daemon's access to a removable volume after an upgrade
(see [docs/release.md](docs/release.md)). To uninstall, run
`git-strata daemon stop`; only after it succeeds, remove
`~/Library/LaunchAgents/com.gwd.git-stratad.plist`, then `brew uninstall git-strata`
(otherwise launchd keeps restarting a missing binary). If stop fails or times
out, do not continue.

Use the single agent `com.gwd.git-stratad` above, not `brew services`: a
second (`homebrew.mxcl.*`) agent would run a second daemon on the same socket
and lock, and neither the CLI nor the GUI manages it.

Desktop releases through 0.2.x use the formula's daemon. If macOS blocks the
first open on those releases, see the [legacy first-open steps](#self-signed-builds-0318-and-earlier).
For release builds, signing modes and tap updates, see [docs/release.md](docs/release.md).

`git-stratad --version` prints the version. `git-stratad --print-plist [BIN]`
renders the LaunchAgent for this `HOME`, using the running binary when BIN is
omitted. `git-stratad --check-config PATH` validates the config, its canonical
paths and volume compatibility without opening a store or socket.

A sample config is [examples/config.toml](examples/config.toml) (the app carries
it as `Contents/Resources/config.toml`);
the reference is [docs/config.md](docs/config.md). Optional `[webhooks.<name>]`
tables (§2.7) configure [outbound webhooks](#outbound-webhooks).

### The daemon

Two binaries: `git-strata` (the CLI) and `git-stratad` (the per-user daemon).
Write commands go through the daemon over a unix socket.

The daemon runs as the LaunchAgent `com.gwd.git-stratad`, from
`~/Library/LaunchAgents/com.gwd.git-stratad.plist`. The CLI never writes this
plist; installing it is a human step. Its content (from
`strata_daemon::plist::plist_text`):

- `Label` `com.gwd.git-stratad`; `ProgramArguments` the absolute path of `git-stratad`
- `RunAtLoad` true, `KeepAlive` with `SuccessfulExit` false, `LimitLoadToSessionType` `Aqua`, `ProcessType` `Interactive`, `ExitTimeOut` 900 (a stop waits for in-flight writes)
- `EnvironmentVariables.PATH` `~/.bun/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin`
- `StandardErrorPath` `~/Library/Application Support/git-strata/daemon.err.log`
- Opt-in, off by default (`git-stratad --print-plist --sockets`): `Sockets.Listener` (`SockPathName` the daemon socket, `SockPathMode` 384, `SockType` stream): launchd owns the socket, so a client that connects while the daemon restarts waits instead of failing. Left out when the socket path is 104 bytes or longer; the daemon then binds its own socket. See `docs/modules/daemon.md`, "Socket activation"

| Command | What it does | Result |
| --- | --- | --- |
| `git-strata daemon status` | Asks the socket; never fails for a down daemon or missing config | `{running, socket, session?, holders:[], unknown_publishes:[], alerts:[], config?:{generation,hash,loaded_at,last_attempt,restart_required}, version?, pid?, started?, activity?, busy?, volume?, scan?, draining?, inflight?, store_schema?, store_writer?, catch_up?, handover?}` |
| `git-strata daemon start` | Bootstraps an unloaded agent or kickstarts a loaded, stopped agent | `{}` on start, `{already:true}` if running. `InvalidInput` `no_plist` if the plist is missing. A disabled agent returns `Unsupported` (`agent_disabled`). Open GIT STRATA to finish an app update if one is in progress. See `foreign_home` / `foreign_agent` below. |
| `git-strata daemon stop` | `launchctl bootout`, then waits up to 10 s for launchd to confirm the label is absent | `{}` after unload or `{already:true}` if absent. `Unknown` `launchctl` at `step: print` for a failed initial probe or `step: bootout_wait` on timeout. Waits at most 75 s for a launch GIT STRATA has in flight; then (or at once if that launchctl outlived the app's limit, or if the app held the launch gate for all of its 30 s wait: `ahead_of_launch: launch_gate_held`) it stops anyway and re-checks for 15 s, adding `ahead_of_launch`, `rebootouts` and, if the launch is still running, `launch_child_running: true` (run `daemon stop` again if the daemon comes back). A failed check for that launchctl past the limit still re-checks (`ahead_of_launch: launch_child_unknown`, `launch_child_unknown: true`). Each re-check bootout waits for launchd to confirm the unload, and a job still loaded when the re-check ends is `step: bootout_wait`, never success. See `foreign_home` / `foreign_agent` below. |

`draining`, `inflight` and `store_schema` are optional status fields from
daemons with `daemon.drain`. If the status reports a sealed Move, open GIT STRATA
to finish or cancel it. The App manages the drain lease.

Workers advertising `daemon.seal_check` also report `seal_check`: `{idle, blockers, more}`, the same
test a seal runs, naming each request, background pass or lock that would make it refuse (`not_idle`
carries the same `blockers`).

Workers advertising `daemon_status.store_writer` also report `store_writer`:
`{op, since, elapsed_ms, waiting}`. Everything the daemon records goes through
one writer, so when commands hang this names the operation they wait for
(`gc_repo`, for example), how long it has been at it, and how many writes wait.
`op`, `since` and `elapsed_ms` are null while nothing is written. The daemon
also prints a line to `daemon.err.log` when one write takes 5 s, and one for
every gc and archive pass with what it removed or why it failed.

Workers advertising `daemon_status.catch_up` also report `catch_up`:
`{idle_after_secs, idle: [{session, repos}]}`. `idle` names the checkouts that
the daemon leaves behind main because nobody uses their session. See “Sessions
that nobody uses stay where they are” [below](#session-lifecycle). `catch_up` is
null when the daemon cannot read its store.

The daemon runs a gc of every repo on its own, soon after it has started and
then every hour. It moves base generations and dependency sets that are older
than 14 days and that no session uses to the trash. Commands are answered
meanwhile, also right after a restart.

Workers advertising `daemon.handover` also report `handover`. It is null when
idle. During parking it shows the target worker PID, how many requests are
held, and which requests and background passes the worker is waiting for.
Writes, publish previews, cross-session diff, grep and files wait during parking.
Status stays available. On abort the same worker runs parked requests in order
on their original connections. On terminal stop it replies to each untouched
frame by ID with retry-safe `Busy upgrading`.

`daemon status` copies `config` from the daemon when available; it is absent
when the daemon is down or an older daemon omits it. `generation`, `hash` and
`loaded_at` describe the active catalog. `last_attempt` is null before any reload
attempt, then contains the reload report plus `at` and, on rejection, `reason`;
`restart_required` lists restart-only fields from that attempt.

A daemon whose `features` include `daemon_status.activity` also sends these
fields, and `daemon status` copies them the same way (absent when the daemon is
down or older). They are read from memory, so they never slow the reply:

- `version`, `pid`, `started`: which daemon answered and since when (RFC 3339).
- `activity`: long work in flight, oldest first (`[]` when idle). Each item has
  `kind` (`move`, `deps_rollout`, `base_build`, `session_create`,
  `deps_install`, `publish`, `push`, `old_tree_check`), `origin` (`request` or
  `background`), `repo`, `session`, `started`, `elapsed_ms`, `step_elapsed_ms`,
  plus fields of its kind (a move's `cause` and `phase`, a rollout's `sessions`
  and `done`, a publish's `session_ids` and `step`, which is `verify` while a
  strict plan is only checked, an old-tree check's `n` and `phase`). A
  `deps_install` with a null `proposal` serves a request. It does not count as
  progress on a pending proposal in `doctor`.
- `busy`: `{total, recent, truncated}`, the `Busy` replies requests got because
  a lock or a size scan was slow to let go (`reason` `lock_wait` or
  `du_cancel_timeout`). `recent` keeps the last 50 of the past 10 minutes,
  oldest first, each `{at, method, session, reason, scope, holder,
  holder_session}`; `total` counts since the daemon started.
- `volume`: `{free, size, as_of}` in bytes for the volume holding the data
  root, sampled every 10 s; null until a sample succeeds or after one fails. On
  APFS these are the whole container's figures, and `free` leaves out purgeable
  space, so it reads lower than Finder's "available". A daemon with feature
  `daemon_status.volume_name` adds `path` (the data root), `mount` and `name`
  (e.g. `/Volumes/GWD`, `GWD`); this is the only volume git-strata fills, since
  the store, sessions and every repo checkout share it, so an external-disk root
  reports the external disk, not the startup disk.
- `scan`: the size scan's counts `{running, active, queued, done, full,
  unresolved_n, measured_bytes, measured_files}` (see [Disk usage](#disk-usage-du)).
- `holders[]` items gain `origin` (`request` or `background`) and
  `elapsed_ms` (how long the lock has been held). Their `session` is the session
  the holder works on when it names one (a catch-up move names the session it
  moves), else the request's own session.

The desktop app shows this work line by line as **Run output**, in a session's
detail and in the daemon status window: what a publish, a sync, a new session or
an auto-rebase goes through while it goes on, with the checks and git commands
that take long, for the whole run or for one repo or session of it. A daemon
with the feature `daemon_status.runs` keeps the last 20 requests and the last 20
background passes, in memory, so they are gone after a restart. A failed
auto-rebase names the first affected session and repo. The view keeps the
result on screen for 10 seconds before following another run. Pick a run or
section, or scroll up, to keep reading it.

A lock held past its threshold shows as a `LongHold` alert: 30 s for a request,
30 min for background work and for a holder whose move, rollout, base build or
session creation is in flight (measured per step). It names the holder's
`method`, `repo`, `since`, `origin` and `session`.

`start` / `stop` use launchd, not the socket, and are for the human only:
agents never run them (or `launchctl`). Because the `gui/<uid>` domain is per
user, not per `HOME`, both refuse with `InvalidInput` `foreign_home` (before any
`launchctl`) unless `HOME` resolves to the login user's home, and with
`foreign_agent` when the loaded agent came from a plist other than this home's;
the message gives the `launchctl bootout` the human can run to clear it. The
daemon reloads supported `config.toml` changes; after editing, run
`git-strata config reload`. Removal, existing repo identity/exclusion changes,
`paths.root`, and `status.parallel` still require an owner restart.

Without a running daemon only these work, read-only, straight from the store:
`status`, `doctor`, `grep`, `files`, `diff`, `history`, `deps list`,
`daemon status`, and repeating a `checkpoint --tool-call ID` whose checkpoint
already exists. Everything else returns `Busy` with
`detail.reason = "daemon_down"`.

**Downgrade warning:** the first start of 0.3.18 or later migrates the store to
schema v10 and keeps a copy of the old one in `store/backups/`. No older binary
opens a v10 store: the daemons of 0.3.17 and earlier answer `Corrupt` with
`reason: "user_version"`, their CLIs `Unsupported` with `reason: "cli_too_old"`
(before 0.3.3 also `Corrupt`), and the desktop app refuses to roll back to them.
Dropping every [snapshot](#snapshots) and [strict publish
plan](#strict-publish-plans) and removing every [fork](#forks) does not change
that.
To go back, stop the daemon, preserve the current database and sidecars, restore
the compatible `store/backups/store-v<from>-<ns>.db` as described in
[store recovery](docs/modules/store.md), install matching older CLI and daemon
binaries together with a config they accept (before 0.3.15 that means no
`[store.archive]` table), then start. Work recorded after the backup is absent
from the restored store. Leave `store/archives/` where it is: 0.3.15 to 0.3.17
refuse the month files 0.3.18 has written to, and 0.3.18 reads them again after
the next upgrade.

### Testing daemon changes

Cargo integration tests run `git-stratad-test` under a temporary HOME. The
worker checks its config, socket, both lock paths and data root before startup.
The CLI archive and desktop bundle reject test workers and binaries linked with
test seams. See the [daemon fixture guide](docs/modules/daemon.md#worker-fixtures).

### Dev install

`scripts/dev-install.sh` builds both binaries in release mode, stops the
daemon, keeps the previous binaries in a temp directory, copies both into
`~/.cargo/bin` together and starts the daemon again (`--no-start` only builds
and copies).

Signing is opt-in through `STRATA_CODESIGN_IDENTITY`. With it set, both
binaries are signed with that identity and fixed identifiers
(`com.gwd.git-stratad`, `com.gwd.git-strata`), so macOS privacy grants (the
"removable volume" prompt) survive rebuilds; unsigned builds re-prompt after
every install. For local development a self-signed identity is enough:

```sh
openssl req -x509 -newkey rsa:2048 -sha256 -days 3650 -nodes \
  -keyout key.pem -out cert.pem -subj "/CN=git-strata dev" \
  -addext "basicConstraints=critical,CA:false" \
  -addext "keyUsage=critical,digitalSignature" \
  -addext "extendedKeyUsage=critical,codeSigning"
/usr/bin/openssl pkcs12 -export -inkey key.pem -in cert.pem -name "git-strata dev" -out dev.p12
security import dev.p12 -k ~/Library/Keychains/login.keychain-db -T /usr/bin/codesign
security add-trusted-cert -r trustRoot -p codeSign -k ~/Library/Keychains/login.keychain-db cert.pem
security find-identity -v -p codesigning     # lists "git-strata dev"
# then delete key.pem, cert.pem, dev.p12
STRATA_CODESIGN_IDENTITY="git-strata dev" scripts/dev-install.sh
```

`add-trusted-cert` asks for the login password; the first signing may ask to
"Always Allow" codesign to use the key; the first start of a newly signed
daemon asks once for the removable-volume permission.

## Agent skill

I ship the [agent skill](skills/git-strata/SKILL.md) inside the CLI and daemon.
It describes the session loop, the JSON replies and the steps that need a human.
I can install or inspect it offline, even before setting up a daemon.
The [session loop](skills/git-strata/SKILL.md#the-loop) now checks
[project memory](#project-memory) on entry and resume. The skill contains
only instructions. My notes and their local paths stay out of every update.

```sh
git-strata skill install                    # shared copy for agents such as Codex and Cursor
git-strata skill install --agent claude-code --agent cc-switch
git-strata skill status --json              # versions, automatic updates and locations
git-strata skill show                       # print the bundled SKILL.md
git-strata skill show reference.md
git-strata skill update                     # refresh existing copies now
git-strata skill auto-update off            # use on to resume
```

Automatic updates are on by default. After startup the installed daemon checks
existing global copies. After a Homebrew upgrade the new CLI can do this once
in the background before the daemon restarts. Automatic updates require the
official signed CLI or daemon inside `/Applications/GIT STRATA.app`. Both the
app and executable must match the release certificate. The running image and
version must match the installed files. I can still run `skill update`
explicitly from a local build.
A failed refresh leaves the command's result alone. I use `git-strata doctor`
or `git-strata skill status` to check for drift, recorded errors and anything
blocking automatic updates. If an update succeeds for only some agents,
I can find those agents and their backups in the error details.

Only `install` adds missing copies. Its default is `~/.agents/skills/git-strata`.
I can repeat `--agent` or give comma-separated location IDs from `skill status`.
An install touches only the selected locations. Updates also cover
independent copies, including `~/.cc-switch/skills/git-strata`
and `~/.gemini/config/skills/git-strata`. A symlink to the shared directory follows
its updates. The updater leaves links, linked parents and project skills alone.
Deleting a copy keeps it deleted until I explicitly install it again.
`update --force` also rewrites current copies. It never creates a missing copy.

Before replacing a modified or unrecognized copy, git-strata saves the entire
directory beside it as `.git-strata.backup-*`. During migration it backs up the
skills CLI lock beside the original and removes only the `git-strata` entry.
It uses `$XDG_STATE_HOME/skills/.skill-lock.json` when set, otherwise
`~/.agents/.skill-lock.json`. The version, hashes and automatic update preference
live in `~/.agents/.git-strata-skill.json`. Explicit updates still work after I
opt out. Turning off skill updates affects only the updater. The daemon can
still record verified strict flows even if I never install the skill.
[Agent hooks](skills/git-strata/hooks.md) remain a separate manual step.

## macOS Installation

For 0.3.19 and later, follow the [Homebrew instructions](#homebrew) and
[set up the daemon](#set-up-daemon). For help after an interrupted update,
see [macOS troubleshooting for 0.3.0 and later](#macos-troubleshooting-for-030-and-later).

### Self-signed builds (0.3.18 and earlier)

If macOS blocks a self-signed copy of GIT STRATA the first time you open it,
go to **System Settings → Privacy & Security** and choose **Open Anyway**
next to the message about GIT STRATA.

If the app is not listed there, remove the quarantine attribute:

```sh
sudo xattr -dr com.apple.quarantine "/Applications/GIT STRATA.app"
```

The 0.3.3 formula's `git-strata` and `git-stratad` needed no such step: Homebrew
did not quarantine formula downloads (only cask downloads). The app's copies fall
under the app's own first-open check above.

### Legacy macOS installation and reset (0.2.x and earlier)

If the app still will not start and this Mac has stayed on 0.2.x or earlier,
reset the legacy app's state (bundle id `io.github.dickwu.git-strata`) and
open it again.

```sh
rm -rf ~/Library/Application\ Support/io.github.dickwu.git-strata/
rm -rf ~/Library/Caches/io.github.dickwu.git-strata/
rm -rf ~/Library/Saved\ Application\ State/io.github.dickwu.git-strata.savedState/
```

This leaves `~/Library/Application Support/git-strata/` alone: that directory
holds the daemon's config, socket and session data. Do not delete it.

## Paths

| What | Path |
| --- | --- |
| Config | `~/Library/Application Support/git-strata/config.toml` |
| Pinned safety flags | `~/Library/Application Support/git-strata/pins.json` |
| Daemon socket | `~/Library/Application Support/git-strata/daemon.sock` |
| Daemon stderr log | `~/Library/Application Support/git-strata/daemon.err.log` |
| Auto-close audit | `~/Library/Application Support/git-strata/sessions-audit.jsonl` |
| Data root | `[paths] root` in `config.toml`; default `~/.strata` (must share an APFS volume with the repos) |
| Session workspaces | `<root>/sessions/<session-id>/<repo>/` |
| Handoff runs | `<root>/handoff/<run-id>/` |

Only `$HOME` moves the first five; there is no flag or env var. The data root
holds `store/`, `bases/`, `deps/`, `sessions/` and `handoff/`, and must be on the same
APFS volume as the repos. Agents must not edit anything under the root except
their own session workspace and the three [handoff files](#handoff-directories)
allowed below. Config format: [docs/config.md](docs/config.md).
`sessions-audit.jsonl` gets one line per session the daemon judged for
auto-close, closed or not (mode 0600, rotated at 1 MiB to `.1`); the pin
history stays in its own `audit.jsonl`.

## Output: the JSON envelope

By default, each call prints exactly one compact JSON line on stdout:

```json
{"ok":true,"data":{...},"error":null}
{"ok":false,"data":{},"error":{"code":"Busy","message":"the daemon is not running; ask the human to run `git-strata daemon start`","detail":{"reason":"daemon_down","socket":"..."}}}
```

- All three keys are always present. `data` is never null; on an error it may
  still hold partial results (for example repos that already published).
- Exit status is 0 when `ok` is true; ordinary errors use 1.
  `config reload` uses 2 for rejected config, 3 while pending, and 4 for an
  older daemon. Transport, argument and output failures still use 1.
- On success `ls --table` prints a table and `handoff path --plain` prints
  only the path plus a newline. `skill show` prints the selected Markdown file.
  All three print an error envelope and exit 1 on failure.
- Exception: `git-strata session exec` prints no envelope once its command
  starts; its stdout, stderr and exit status are the command's. A failure
  before the start (bad arguments, `PortInUse`, ...) is an envelope.
- Branch on `error.code`, then `error.detail.reason` where present. Never parse `message`.
- stderr carries only human notices: prompts, alerts, `skipped (not in session ...)`,
  and (only when stderr is a terminal) `pending proposal <id> for <repo>`.
- Proposals still pending for the resolved session ride in
  `data.pending_proposals: [{id, repo}]` (key absent when there are none).
  I get no proposal hints from any `memory` command.
- Successful `help`, `--help` and `--version` print plain text on stdout and exit 0,
  with no envelope. Unknown help topics return `InvalidInput` / `help_topic`.
- Bad arguments give `InvalidInput` with `detail.reason` `unknown_command`
  (plus `detail.commands`, and `detail.group` inside a command group)
  or `args`.

## Session lifecycle

In the desktop app, I open a session by clicking its row or pressing **Enter**
or **Space** on a focused row. **⌘K** searches sessions and screens. In the
detail window, I can click the ticket, session ID, path, branch or short hash
to copy the full value. I can also tab to its Copy button or drag to select text.

1. **`new`** creates a session. Two forms:
   - `--repo R` (repeatable or `R1,R2`): only these repos are fetched
     (`git fetch origin <default_branch>`, up to 8 at a time) and get a
     workspace, all **tracked**. Fast; agents should use it. A repo that links
     a sibling by relative path (`../other`) needs that sibling in the session
     too: name it, or `git-strata add` it later.
   - `--repos A,B` (no `--repo`; the original form): every repo in
     `config.toml` is fetched and gets a workspace, because sibling repos link
     to each other by relative path; `A,B` are the **tracked** ones. Only
     tracked repos are watched, checkpointed and published. Untracked siblings
     stay pinned at their base; do not edit them. An edit there is never
     checkpointed and makes `rm` return `Dirty` (`detail.untracked_repos`).
   Giving both is `InvalidInput` (`repo_flags`). The daemon reuses a fetch of
   the same repo younger than 30 s (back-to-back `new`/`add`); publish always
   fetches for itself. When a repo's fetch is due while another request holds
   that repo's lock (a long `sync`, a publish), `new` and `add` do not wait:
   they skip that fetch, start from the tip the lock's last holder left, and
   add `{kind: FetchSkipped, repo, holder, holder_session, last_fetch_at}` to
   `data.warnings`. An explicit `--base` still waits for the lock. A
   `Busy lock_wait` refusal that the daemon marks `detail.retry_safe` (nothing
   was created) is sent again automatically, backing off from 1 s to 10 s, for
   `--timeout SECS` or `GIT_STRATA_TIMEOUT` (default 600, `0` unlimited; it
   bounds only these retries), with the holder named on stderr (TTY or
   `--progress`). Once the session exists, `new` can still wait for a repo
   lock holder before it replies; if an agent's tool call cuts `new` off,
   check `git-strata ls` for the ticket before running it again, so that a
   second session is not created.
   Result: `data.manifest.id` (the session id, `s-` + 8 base32 chars) and
   `data.manifest.repos.<repo>.{path, tracked, base, head}`.
   `--no-seed-caches` skips cloning the repos' `seed_caches` (build caches
   such as `target/`): the session is made faster and starts with a cold build.
   Seed files and dependencies are copied as usual. The daemon must announce
   the feature `new.no_seed_caches`; otherwise the command stops with
   `Unsupported` (`daemon_too_old`) and creates nothing.
   **`add --repo R [--session S]`** gives an existing active session
   workspaces for more repos (tracked), built like `new` builds them, with
   their `seed_caches` even if the session was created with
   `--no-seed-caches`. Repos it
   already has are listed in `data.already` and left alone. A command naming a
   repo the session lacks fails `NoSuchRepo` with `detail.reason`
   `not_in_session` and `detail.fix` = that `add` command.
2. **Work** in `data.manifest.repos.<repo>.path`. Commands without `--session`
   take the session from the cwd. `--session` accepts an id or a ticket.
3. **`checkpoint`** records edits (`-m MSG`, or `--tool-call [ID]` from a hook).
4. **`status`, `diff`, `grep`, `files`** inspect. `--all` / `--session S`
   read other sessions. There is no `search` command: `grep` searches
   content, `files` lists paths by glob.
5. **`restore CHECKPOINT [PATHS]`** rolls back. `history` lists the checkpoints
   there are and shows what they hold ([Session history](#session-history)).
6. **`publish --from SESSION:PATH ...`** commits onto each repo's publish
   branch (after taking a fresh `BeforePublish` checkpoint of each batch).
7. **`push REPO`** pushes the publish chain, only when the human asked.
   I treat `data.status: "noop"` as success and check `data.warnings` for
   checkout commits that stayed local.
8. **Read the publish reply.** Read `data.auto_close.sessions[<your session id>]`
   (`data.closed` is the whole group's and never counts other sessions the push
   re-judged). If its `closed` is `true` the session is gone: there is nothing
   to mark or remove; stay out of its path. Otherwise `reasons[0]` says why it
   stayed open:
   - `disabled`: the daemon neither closes nor marks for this repo set; mark
     done and remove by hand as before (`mark done`, then
     `git-strata rm --session S` when finished).
   - `unpublished`: publish the listed paths (or `mark active` and keep
     working). If `detail.regenerable` lists some of them, those are build
     output by the repo's rule and your own `git-strata rm --session S` lets
     them go. If `detail.landing.<repo>.historical` lists some, they hold an
     older publish's content, not main's: publish them if the revert is meant.
     If `detail.landing.<repo>.why_none` is `no_built_base`, the paths are
     published but the judge cannot prove it: run `git-strata rm --session S`
     yourself (it refuses `Dirty`, so it is safe). If it is `no_landed_publish`
     with `published: true`, they landed as a replayed copy: run
     `git-strata sync --session S`, then `git-strata rm --session S`.
   - For `open_files`, I check [which processes hold the session](#open-files-at-removal)
     and run `git-strata rm --session S` once they release it.
   - `changed_during_remove`: wait until your tools are idle, then
     `git-strata rm --session S`.
   - `not_pushed`, `push_refused`: `detail.repo` may be another repo than the
     one you just published, and an earlier publish of yours may be what is
     waiting (`detail.outstanding` lists them all). If `detail.on_chain` is
     `true`, hand the push to the human; the next push of that repo closes the
     session, and `git-strata rm --session S` is the fallback if it stays
     listed. If it is `false`, no push lands that commit: tell the human if it
     was meant to land and run `git-strata rm --session S` when done.
   - `not_merged`: the repo publishes to another branch than its default, in
     this call or an earlier one: the daemon never closes such a session; run
     `git-strata rm --session S` yourself when done and tell the human the
     merge is theirs.
   - `kept_trees` with every `changed` false: run `git-strata rm --session S`
     when you are done.
   - `embedded_repo`: `detail.embedded_repos` names a nested git repository no
     publish covers: move out what you need, then `git-strata rm --session S`,
     which takes it to the trash.
   - `assigned`: `detail.assigned` lists every path, by repo: publish them, or
     tell the human to assign them to another session (for a repo that is not
     one of this session's, only the human can).
   - `deps_pending` with `detail.own` true and `detail.state`
     `awaiting_publish`: your own deps draft never landed: publish its install
     inputs if you meant the change (a repo with `detail.tracked` false cannot
     be published); no command cancels a draft, so if you dropped the change,
     run `git-strata rm --session S` when you are done.
   - `conflicts` with `detail.report` true: your `sync` left a conflict:
     `cd ~ && git-strata sync --session S --repo <detail.repo>` reports it
     again; resolve it as that says, or run `git-strata rm --session S` if you
     no longer want the sync.
   - `plan_pending`: publish plan `detail.plan` names this session and has not
     published `detail.repos`. With `detail.state` `not_started`, run
     `git-strata publish --plan <detail.plan>` (a `NotTty` goes to the human); if
     nobody wants that plan any more, run `git-strata rm --session S`. With
     `running`, another call is at it. With `unknown`, tell the human.
   - `busy`: another operation had the session, nothing was judged or marked;
     run `git-strata rm --session S` when it is done, or publish again.
   - `extended`: a repo was added to this session while this call ran: nothing
     was judged or marked and the session is yours, so publish the new work
     when it is ready.
   - anything else: tell the human.

   If `mark.written` is `false` and `mark.skipped` is not `unchanged`, these
   reasons are in this reply only: act on them now. Never `rm --discard`. A
   successful publish reply without `data.auto_close` comes from a daemon that
   lacks the `publish.auto_close` feature: mark the session done and leave
   removal to the human, as before. Resume kept work with
   `mark --session S active`.

### Open files at removal

When open files block `rm` or auto-close, I check the command, PID,
parent PID and paths listed for each process. A shell may only have its
current directory (`cwd`) inside the session. In that case I leave the
directory with `cd` in that shell. A root directory, open descriptor (`fd`)
or memory mapping (`mmap`) also keeps the session open, even with `--discard`.

For a process with parent PID 1 holding only its `cwd`, I check
`lsof -nP -p <pid>` and any listening ports. For an SSH tunnel with
`-L 127.0.0.1:13306:127.0.0.1:3306` I check `lsof -nP -iTCP:13306`.
I check `-D` locally and `-R` on the remote host. I leave any decision
to run `kill <pid>` to a human. Git Strata sends no signal.
I recheck the PID before acting on an older note, since a PID can be reused.
The message lists up to ten processes and four paths per process. I find every hold in
`error.detail.open` or `data.auto_close.sessions[S].detail.open`.
I treat command lines as sensitive even with common credentials masked.

### Completion marks

`mark` requires a daemon advertising `session.mark` and a session id or unambiguous
ticket. It is a metadata write, with no TTY or confirmation. Done accepts a note
of 1–2000 UTF-8 bytes (tab/newline allowed, other C0 controls refused); active
takes no note. Only Active/Unknown lifecycle sessions may be marked. Agent
detection follows `new`; the stored setter kind is informational. The usual JSON
envelope contains `{session, mark}`; status, brief summaries, `ls` and
`sync --check` expose the mark too, and `ls --table` has a MARK column.
The app shows a neutral Done badge, a State filter with counts, and the note as
plain text in the ticket tooltip and text search. An absent mark means active.

A full publish closes its session: the workspace goes to the trash and the checkpoints stay. When it stays open, `data.auto_close` (`reasons[0]`) says why and what is left, including when `rm` is yours to run. A done mark is written only when the judge actually marked the session: `disabled` neither closes nor marks, `busy` and `extended` judge and mark nothing, hook or judge errors leave no mark, and a mark set by another writer is kept. Discard still requires the human's TTY and macOS confirmation. Marking adds no archive/export operation.
Reverted checkpointed edits remain restorable but no longer count as unpublished;
that flag follows the current reconciled overlay, with cold trackers conservative.

**After a publish, sessions follow automatically, but only when it is safe.**
A publish tries to move its own sessions onto the published tree, a push that
replays the chain those whose commit it replaced, and a daemon catch-up pass (at
start and every 60 s) every session in use that is behind (`Auto` policy). A
move happens only when the workspace is idle: no process
has a file or cwd open anywhere under it, nothing in it was written within
`rebase.quiet_secs` (default 120 s), and the session's edits project onto the
new tree without conflict (`rm.regenerable` paths excepted). Otherwise the
move is **deferred**, never forced: `status` shows
`behind publish N of REPO: auto-rebase deferred (open_files|recent_writes|conflicts|busy, since HH:MM, attempts k)`
and the catch-up retries with backoff (capped at 30 min). If a blocking file
changes in the session or on main, the next idle catch-up pass can retry
early. An unrelated commit or a rewrite with identical content and mode
keeps the original wait. Retained generated files still need review and
acknowledgement even when the session is up to date.

Your own work goes before the catch-up. A catch-up move stops when a publish,
a push or a sync starts, in any repo, or when another command needs its
session or its repo. A later pass starts it again. Only a move that already
puts its new tree in place is finished first, which takes a moment. Work in other
repos does not keep a session behind for good: after ten minutes its move stops
only for commands that need its session or its repo. Two things are different:

- An agent's hook takes a checkpoint after every command. That waits for a move
  instead of stopping it, or the move would not be made while the agent works.
- If a push replaced the commit that a checkout is based on, `publish` and `sync`
  refuse that checkout until the daemon has moved it to the copy. If that move has
  begun on the workspace, they wait for it. If not, `detail.fix` says what to do.
  Mostly that is to leave the workspace alone for a few minutes and to try again. If
  the push did not get through, it is another `git-strata push`. Where the daemon
  cannot make the move, it is your consent to a `sync --accept-diverged`: the session
  changed what main has changed too, the copy has other dependencies (only with
  `rebase.deps_changed = "wait"`), or a program has to stay in the workspace. The fix
  names that sync only if main has the copy, so it loses nothing. If it reports
  conflicts, the call that resolves them needs `--accept-diverged` as well.

While a publish waits for your approval, its checkouts stay where they are. A
[plan](#strict-publish-plans) does not need that: a workspace that has moved onto a
newer main is no difference to it.

**Sessions that nobody uses stay where they are.** Moving a session costs disk
time that your own work needs, and a paused session gains nothing from it. So the
catch-up moves only sessions in use. A session is in use for 30 minutes after it
was made, after a request to the daemon that worked in it or published from it,
and after its agent asked with `sync --check` whether main went on. Once you or an
agent marked it done, only work after the mark counts. A done mark that the daemon
set, because it could not close the session, changes nothing. The others keep their
base, however far main goes, and you can see which ones those are:

- `status` says `behind origin of REPO: auto-rebase waits until this session is used again`;
- `daemon status` lists them under `catch_up`;
- `doctor` reports each as `session_idle`, with the number of commits.

The next such command, or `git-strata mark --session S active`, puts the session
back in use, and the catch-up moves it like any other, usually within a few
minutes. `sync` moves it at once. Only looking at a session (`status`, `diff`, the
app) does not count, and neither does a `session exec` that finds its port still
reserved. After a longer break, `sync` before you publish: checks that need a
sibling repo use this session's own copy of it.

A move takes the session's `seed_caches` (build caches such as `target/`) along
by renaming them, so their size does not slow it down. Other ignored directories are
cloned and then checked file by file. So is a cache in such a directory
(`.next/cache` where git ignores `.next`), a cache in a dependency directory
(`node_modules/.cache`), and one with files in it that git tracks. List large build
output in `seed_caches`. The files that main changed get the time of the move, so
that cargo and make build from them again. Cargo can also build the repo's own crates
again: the other files have the time at which the new base was made, which can be
later than your last build.

When the publish changed install inputs (`package.json`, `bun.lock`), the repo's effective
`sync.deps` policy controls dependency replacement. In `apply` mode, an eligible
Auto move can use the new sealed set. While dependencies are unavailable, or
the workspace has its own dependency changes/drift, source can move with the old
set (`rebase.deps_changed = "move_source"`, the default; `"wait"` defers that
source-only move). `confirm` mode keeps replacement pending for human approval.
When main moves, the next observation replaces an obsolete pending proposal
from either main or a session. If the target set stays the same, the proposer
keeps the right to switch. Unpublished drafts stay with their owners. A draft
that already landed can be superseded by a later change on main, including a
revert. Check `git-strata deps list` for the current ID.
After a history rewrite, a session on the previous line or waiting for its
replayed commit can still need that set. Sealing it alone does not complete
the rollout.
If something writes into the pre-move tree after the swap, that
tree is kept instead of retired (`status`/`ls` list it under `kept_trees`
with the late-written paths); `rm` refuses until it is published or discarded, and the
`rm --discard` prompt names it.

**R2 client upgrade.** I can check the [bundled skill](#agent-skill) with `git-strata skill status`.
Moving sync now refuses the caller's workspace cwd even when already up to date;
run it from outside with `--session`, then cd back. Other cwd holders need to
leave or be explicitly accepted with `--allow-cwd-holders`; the caller's own
PID chain can be accepted with `--allow-cwd`. Neither overrides dependency-file
or mapped-file guards. The open-file scan ignores the daemon's temporary
close-on-exec descriptors copied into a child during launch. The child's
working directory, mappings and files kept across launch still count.
Staging cwd produces `NoSuchSession stale_cwd`.
In the desktop app, the result of a dependency proposal names the programs that kept
a session from moving. **Move anyway** there moves that one session past the programs
that only have their cwd in its workspace, as `--allow-cwd-holders` does, after the
same prompt.

`status` has a 30 s deadline (120 s with `--all`), `sync` 600 s. Override with
`--timeout SECS` or `GIT_STRATA_TIMEOUT` (flag wins; 0 unlimited). Hooks retain
their five-second bound. A timed-out complete write is `Unknown client_timeout`:
it may still run; check status and do not retry, gc, or rm. Reads/incomplete
frames are `Busy client_timeout`; back off. `--progress` enables stderr notes
without a TTY. stdout remains one compact JSON line: never use `2>&1 | jq`.

**Early warning when main advances.** The desktop and optional Stop hook
flag tracked files changed by both main and the session. Edits to different
lines can still merge cleanly. Once the workspace is quiet, a background
preview names files with overlapping text edits, for sessions in use only. Review
both versions before syncing. The preview leaves your files and the automatic retry
schedule alone.

**Two kinds of conflict.** The desktop shows the paths, session agent and wait
time when available. The optional Stop hook names the repo, paths and target on
the first check after a conflict appears. It repeats when the paths or target
change, or after a daemon restart.

- **Up to date · regenerate 1 file** means the base advanced and the
  workspace kept its copy. Plain sync reports `retained_generated` with
  each path, the matching `rm.regenerable` pattern, target commit and time.
  Regenerate against the current workspace base with all required inputs
  present. Verify the output, then run the supplied `fix`, for example
  `cd ~ && git-strata sync --session S --repo R --resolved PATH`.
  A new checkpoint alone leaves the path blocked for publish. Older moves
  without recorded details can return `review_required`.
- **Auto-sync blocked** means a conflict stopped the move. Check the number
  of commits behind and the attempt count, then run the repo's sync for a
  conflict report. Merge the changes and use the report's target and generation.

Regeneration stays manual. A generator can exit successfully even when a
missing input left stale output in place. Automatic execution is deferred
until a repo can specify trusted commands, required inputs and output checks.

**Syncing main explicitly.** `git-strata sync --check` inspects local upstream;
`cd ~ && git-strata sync --session S --repo R` fetches and attempts a move. A non-following upstream
entry has `following:false` and no sync `fix`; ignore its behind count and only
acknowledge named workspace conflicts. A plain sync returns `not_following`. An entry
that also has `held_by_forks:true` belongs to a session with [forks](#forks), and a
plain sync moves that one.
On a sync conflict, resolve paths with the report's `--target` / `--generation`.
A partial reply makes no move and lists remaining conflicts plus
`detail.resolved` / `detail.kept`. Choices are not saved for automatic reuse:
repeat accepted names with the same flags and accepted bytes, together with new
resolutions and the same binding. HeadMoved requires reviewing a fresh report.

Legacy-only acknowledgements (all named paths in `ws.conflicts`, none in the
saved report) need no binding and make no move, even behind/diverged or with a
separate report. They return
`{"result":"conflicts_cleared","following":true|false,"resolved":[...],"kept":[...]}`.
Mixing legacy-only and report paths in a bound call gives `resolved_unrelated`;
use two calls. Dependency `waiting` and `source_only` replies report the state and a
matching pending proposal when present; only `waiting_human` with that proposal
gets the human-approval fix. `own_change` and `drift` need attention without an
approval fix. Follow the [agent workflow](skills/git-strata/sync.md).

**What `rm` counts as published.** An edit is published when a Done publish
of this session, reachable from origin, has the same bytes (D57), or when a
move onto the newest such publish would discharge the whole entry (for
example the publish merged it with origin's changes in the same file). The
second rule needs that publish's base already built (rm never builds one) and
counts in `detail.landed.<repo>.rebased` / `rebased_onto`. Everything else
makes `rm` refuse with `Dirty` and nothing is removed.

## Project memory

I can inspect local project memory for the repositories tracked by an active
session. From any tracked workspace I get all its tracked repos in name order.
Outside the workspace I supply an exact session ID or an unambiguous live
ticket. I can narrow any read to one tracked repo with `--repo`.

```sh
git-strata memory path
git-strata memory status --session s-abcdefgh --repo api
git-strata memory query --limit 3 -- "pushed origin"
git-strata memory lint --repo web
```

When I enter or resume a session I run `git-strata memory path` once.
I check each row in `data.repos`. A `ready` row gives me an absolute,
read-only bundle path. I read its `index.md` and only the notes relevant
to my task. I cite the repo, relative note path and UTC date. The absolute
path can reveal my account or volume name. I discard cached paths and
repeat discovery after `add`, a fork, a workspace move, a session switch
or a missing edition.

With `memory status` I get counts, bytes, UTC time bounds and limits
without paths or text. An `empty` repo has no edition and zero counts.
An `unavailable` repo has a reason and null counts. Both have null
revisions and return null paths from `memory path`. Other repos can
still be ready.

With `query` I search titles and bodies locally. I use 1–512 UTF-8 bytes of
nonblank text. Every word must match literally, ignoring case. I use `--`
before a term that starts with a dash. I keep sensitive text out of command
arguments because other processes may see them. I get the newest five hits
across all selected repos by default, or 1–20 with `--limit`. I still get
a row for each repo when nothing matches.

With `lint` I check each current edition, including its indexes, binding and
limits. An empty repo passes. If a repo is unavailable, `query` and `lint`
exit 1 with `CheckFailed`. I check the [row reasons](skills/git-strata/errors.md#project-memory)
and use the remaining results only as partial evidence. If the session or
edition changes during the read, I discard the result and try again.

I need a running daemon with `memory.read.v1`. A memory read starts no daemon,
refreshes no global skill and creates no history. I can keep working without
discovery if the CLI or daemon [predates memory](docs/upgrade-wire.md#project-memory-discovery)
or the daemon is down.

### How a record gets there

When I run a [strict publish flow](#flows) with a current CLI and a daemon
that advertises `memory.strict.v1`, the daemon automatically checks the
completed run in the background. I get one local record per repo whose
candidate passed the required tests, received approval and reached a
verified commit or push. If a later step fails, I get no record even if
publication succeeded. An ordinary run, a standalone plan or a separate
push adds no record. I still confirm a guarded push in a terminal.
Memory never prompts.

I can see the UTC completion time, the outcome and how many paths changed
in that repo. A note omits filenames, code, messages, review text, tickets,
agent names and other repos. I treat it as historical evidence only.
`committed` records a local commit. `pushed` records delivery to origin.
I verify deployment and permissions separately. History can lag or have
gaps, including with older peers, a busy worker or missing evidence.
I check flow and publish status and never repeat delivery to fill a gap.

### Retention and removal

The daemon writes private pending records and read-only OKF v0.3 bundles
under `memory/v1` in the configured data root. Each Git common directory
has its own history, even if two clones share a remote. Agents working
in the same repo see the same history. I treat the files as private to
my macOS account. Other processes running under that account can read them.

Each repo retains at most 256 entries and 256 MiB of logical data. The
daemon evicts the oldest entries first. I use `memory status` to check
the totals. Removing a session, pruning handoffs, running store GC or
deleting a skill copy leaves the history in place. I have no command to
add, edit or delete a note. Eviction cannot erase filesystem snapshots
or copies I made elsewhere.

## Session history

`git-strata history` reads what a session's checkpoints recorded. It changes no
session, workspace or checkpoint, and it works without the daemon.

```sh
git-strata history list                       # this session's checkpoints, newest first
git-strata history list --repo web --path src/app.ts --reason manual
git-strata history show 42                    # what checkpoint 42 recorded
git-strata history diff 42 57 --path src      # what changed from 42 to 57
git-strata history diff 57 --base             # 57 against the base it was taken on
git-strata history export 42 --path src/app.ts --to /tmp/from-42
```

- **Pages.** `list`, `show` and `diff` return one page. Pass `data.next_cursor` as
  `--cursor` with the same options to go on; it is null on the last page. Checkpoints
  recorded meanwhile do not shift the pages.
- **`diff` compares whole versions.** Each side is rebuilt from its own base, so two
  checkpoints compare correctly even when the session moved to a newer main between
  them. `data.same_base` is then false, and what main changed is part of the diff.
- **Nothing is cut silently.** `data.truncated` and `data.truncation` say what a limit
  left out (more files, a large file, too much text), and `data.totals` always counts
  every changed file. The limits are `--max-files`, `--max-file-bytes` and
  `--max-text-bytes`.
- **`export` writes a new directory.** The directory must not exist yet, and it cannot
  be inside git-strata's data or a main checkout. It appears complete or not at all,
  and nothing that exists is written to. An export that is interrupted leaves a
  `.strata-export-*` directory beside it, which you can delete. To put files back into
  a live workspace, use `restore`.

**Closed sessions.** A closed session keeps its checkpoints for a while. Name it by its
exact id (`--session s-k3q7xm2a`; the id is in the replies of `new` and `publish`): a
ticket or a directory finds live sessions only. `snapshot list` takes the id too, and so
does `archive show` once the session is archived; most other commands do not. Reading a
closed session does not reopen it. `data.session` tells how long it lasts:

| `state` | What is kept |
| --- | --- |
| `open` | everything |
| `closed` | everything, until `gc --store` deletes sessions closed more than 30 days ago (`retention.reclaimable_from`). A session that a [snapshot](#snapshots) protects stays as long as the snapshot |
| `archived` | the checkpoints and the paths they changed. By default the daemon archives a session 7 days after it closed (`[store.archive]`), and then nothing holds on to its bases and file contents: the daemon drops a base older than 14 days that nothing else uses, and `gc --store` drops the recorded files |

Content that is gone is reported and never replaced by another version: `show` marks
the change `stored: false`, `diff` marks the file `unavailable`, and `export` refuses it.
A checkpoint whose base is gone cannot be compared any more (`NoSuchPath`,
`base_missing`), but the files `show` lists with `stored: true` can still be exported. A
session that `gc --store` deleted answers `NoSuchSession` (`no_history`), like an id that
never existed. One it has only begun to delete answers `history_deleted` instead of
showing what is left.

## Snapshots

```sh
git-strata snapshot create --session TICKET --strict --note "before review"
git-strata snapshot list --session TICKET
git-strata snapshot show snap-k3q7xm2a
git-strata snapshot drop snap-k3q7xm2a
```

A snapshot names one version of every repo of a session: workspace generation,
commit, base, dependency set and, for each tracked repo, a checkpoint of what is
in the workspace now. Use it when a review, a test run or a release has to refer
to exactly that state later. A set of latest checkpoints is not one: each
checkpoint belongs to a single repo and says nothing about the others.

- **Two reads that agree.** strata reads every repo, then reads all of them
  again. The snapshot exists only if no write to a captured file began in between; if
  one did, it starts over, three times in all, and then refuses with `Busy`
  `workspace_changing`. This is not one atomic image of the disk. strata also trusts
  what it read of a file until that file is written again, so it can miss a large write
  that was running during that read, now or for an earlier checkpoint. With `--strict`
  every repo is read once more at the start, so that a refusal writes nothing.
- **What it leaves out is named.** An untracked sibling is recorded at its fixed
  base. If it holds local changes, or a repo holds sockets, embedded
  repositories, setuid, setgid or sticky bits, or a seed file that git does not
  ignore, `complete` is `false` and `data.warnings` says what is missing.
  `--strict` refuses instead (`Dirty` `snapshot_incomplete`). A result for an
  incomplete snapshot says nothing about the content it left out. Ignored files
  are never part of a snapshot.
- **Dependencies.** Each repo records the sealed dependency set, the install
  inputs, the platform and the toolchain, beside those found in the workspace.
  `deps.drift` names what no longer matches. The content of deps dirs and seed
  caches is not read.
- **Protection.** Until it is released, a snapshot keeps its checkpoints, file
  contents, bases, dependency sets and commits from every gc and from the
  archiver, also after `rm`, auto-close and a daemon restart. The commits are
  kept by `refs/strata/snapshots/<id>` in the main checkouts.
- **The end.** A snapshot expires after 7 days (`--keep-days`, 1 to 90) and
  is released within the next hour; `drop` releases it now. While a
  [fork](#forks) is being made from it, a publish or move that may need it is
  running or `Unknown`, or its session is `Unknown`, an expired snapshot waits and
  `drop` is refused (`Busy` `snapshot_held`). Use a snapshot only while its
  `state` is `ready`.
- **Unpushed commits.** A session can be based on a commit that was never
  pushed. After `rm` a snapshot of it may be all that keeps this commit, and git
  can prune it once the snapshot ends. `rm` names it in
  `data.base_rev_snapshot_only`, with the snapshots, their state and expiry, and
  `drop` in `data.base_rev_unreferenced`. After an expiry only the daemon's log
  (`daemon.err.log`) says so. To keep the commit, run `git branch NAME OID` in
  the main checkout.

A checkpoint that a snapshot records carries the message `snapshot <id>`, which
`publish` never uses as a commit subject. An unchanged workspace keeps the
checkpoint and the message it has. A `checkpoint -m` after `snapshot <id>` records
your message, also when nothing changed since.

## Forks

```sh
git-strata snapshot create --session TICKET --note "two ways to fix it"
git-strata fork --snapshot snap-k3q7xm2a --ticket fix-a
git-strata fork --snapshot snap-k3q7xm2a --ticket fix-b
```

A fork is a new session that starts where a [snapshot](#snapshots) has another
one, uncommitted work included. Use forks to try several ways forward from the
same unfinished state, each with its own agent. The session that the snapshot was
taken of is the parent; its forks are the candidates.

- **The same start.** Every fork of a snapshot gets the repos, commits, bases
  and changes of the snapshot. The parent's directories are not read, so what the
  parent did since is in no fork. strata reads each finished workspace back and
  removes the fork again if a tracked repo does not hold exactly what the
  snapshot has (`Corrupt` `fork_state`). If the configuration has put a changed
  file of the snapshot into `deps_dirs` or `seed_caches` since, no fork can be
  made (`InvalidInput` `snapshot_config`): take a new snapshot.
- **Independent from then on.** A fork has its own workspaces, shadow git, pins,
  dev ports and checkpoints. What one candidate does is seen by no other and not
  by the parent. A fork stays whole when its parent is removed, its snapshot is
  dropped and gc has run.
- **What does not come along.** Files that git ignores, such as `.env`, caches
  and runtime state, are never copied from the parent. Seed files and seed caches
  come from the main checkout, as for `new` (`--no-seed-caches` leaves the caches
  out). Where the snapshot has a file of its own, that one stays (warning
  `seeds_skipped`). What the snapshot itself left out (`complete: false`) is
  missing in the fork too, and `data.warnings` names it. So it does with files that
  the parent has not merged with main yet (`conflicts`), and with dependencies of
  the fork that do not match its sealed set (`deps_drift`).
- **A fixed base.** Candidates are compared on the base they share, so a fork
  never follows main. `sync`, `add` and `publish` refuse it with `InvalidInput`
  `fork_candidate`: its workspaces hold work that the parent has not published,
  and a publish would carry that out. New dependencies on the same base are
  possible (`deps propose --switch`).
- **The parent holds still too.** As long as a fork can be merged into a session, it
  does not follow main by itself. `status` says `following: false` and
  `held_by_forks: true`, and a move to main that was already due waits. Its own `sync`,
  `publish` and `deps approve` still work and move it, and so does a `push` that replays
  the commits it is based on. The forks it had then can be compared and no longer
  merged; `sync` names them in `forks_left`. So merge what you want to keep before you
  sync, then take a new snapshot and fork that. A fork in state `Unknown` does not hold
  its parent.
- **No way back.** A fork of an old snapshot is made even if it can only be compared.
  `data.warnings` says so: the parent is closed (`parent_closed`), has left the base of
  the snapshot (`parent_moved`), or still has to move to what it published
  (`parent_leaving`).
- **How many.** The daemon makes four forks at a time. A fifth waits, and the CLI
  asks again until `--timeout` is spent (`Busy` `fork_queue`).
- **The end.** Nothing closes a fork by itself, and no push of another session closes
  a parent that is marked done while a fork can be merged into it. `git-strata rm
  --session ID` removes a fork; if it holds unpublished work, that needs `--discard`
  and with it the human.

`git-strata status` shows `forked_from` in a fork and `forks` in its parent.

### Comparing forks

```sh
git-strata compare --parent TICKET               # files, packages and checks of every fork
git-strata compare --parent TICKET --no-checks   # files and packages only
```

`compare` says for every fork of a session what it changed since it was made (files,
lines, packages) and how the repo's configured `checks` come out. It ranks nothing: you or
the human pick.

- **The same conditions.** The state that the forks started from is checked first, then
  each fork, one after the other in one private directory. All repos of the session are
  there side by side, in a fresh copy for the checks of each repo. So a check that failed
  before anyone changed anything is told from one that a fork broke. Nothing is fetched or
  installed: checks that need dependencies nobody has sealed yet, or a `check_siblings`
  repo that is neither in the session nor built already, are `skipped`. A build cache
  outside of that directory, such as a shared cargo target directory, does not mix two
  forks up: every file counts as new, so each state is built again.
- **What cannot be compared.** `comparable` is false when results may differ for another
  reason than the code, and `differs` names it: other dependencies than the start, content
  that no checkpoint can hold, checks that did not run. Forks of two snapshots are in two
  `groups`, which say nothing about each other. A fork that is busy or keeps changing is in
  `not_compared`.
- **Times.** `seconds` is one run, on a machine that does other work as well.
  `cpu_seconds` is steadier. If speed decides, measure it yourself.
- Each fork is read once, at the start, so its agent can go on working. A line of `checks`
  is ended after 15 minutes. One comparison at a time runs checks (`Busy`
  `compare_running`, which the CLI retries). It ends when the command that asked for it
  does.
- A check that starts a helper which goes on without it, such as a build server, should
  stop it at the end. The checks of the next state could otherwise ask the same one.

### Merging a fork

```sh
git-strata merge --from fix-a --into TICKET --dry-run
cd ~ && git-strata merge --from fix-a --into TICKET
```

`merge` brings the work of one fork back into its parent, for all repos. It is a three-way
merge whose ancestor is the state the fork started from: what only the fork changed comes
over, what only the parent changed stays, and a file that both changed is merged line by
line. It writes to the parent's workspaces, never to a branch, so it asks for no
confirmation; publish from the parent as usual afterwards.

- **Conflicts.** Where both changed the same thing, nothing is merged in any repo, and
  `conflicts` has the path, the kind and the regions (`ours` is the parent, `theirs` the
  fork). Make the file the same in both sessions, or undo the change in one of them, and
  merge again. `--dry-run` says all that and writes nothing.
- **What protects the parent.** Both sessions are checkpointed first. Each new workspace is
  built and verified beside the old one, and both sessions are looked at again. A workspace
  is not replaced when something was written to it meanwhile, when a shell stands in it, or
  when a process has a file of its dependency directories open. Other open files do not
  stop a merge. `data.snapshot` keeps the parent as it was for 7 days.
- **Several repos** are replaced one after the other; no file system swaps several
  directories at once. If one step fails in between, the error has `detail.merge` with the
  repos that are merged and those that are not, `status` shows `half_merged`, and the same
  command run again merges the rest. A repo in `uncertain`, which both name, may or may not
  have the merge: a human has to look at it first (`git-strata resolve`). After an error
  without `detail.merge` the parent is as it was.
- **What stays.** `node_modules`, `.env` and every other ignored file of the parent. When
  the merge changes a lockfile or a manifest, `install_inputs` names it: install again.
  Stop a dev server that writes into the workspace before you merge. A file that one of the
  two only hides, with a new ignore rule for example, is not taken for a deleted one.
- **The same base.** The parent must still be on the base the fork was made on. After a
  sync or a publish that moved it, `merge` answers `HeadMoved` `parent_moved`: take a new
  snapshot, fork again and bring the work over by hand. So merge the winner before you
  publish the parent.
- **More than once.** A fork can go on and be merged again; only what is new since the last
  merge comes over, and what you changed about the first one stays. To take a merge back,
  restore the whole repo to a checkpoint from before it: the next merge then brings that
  work again. No fork is ever closed or removed by a merge, also not the ones you did not
  pick.

## Seed files (.env)

`seed_files` in `config.toml` (default candidates `CLAUDE.md`, `.env`,
`.env.local`, `.claude/settings.local.json`) are gitignored, untracked files
that a repo needs to run. `new` clones each one present in the main checkout
into every workspace of the session (tracked or not). Today that is
billing-api `.env` and front `.env.local`.

- **Publish checks.** I list generated files such as `next-env.d.ts` in
  `seed_files` and keep them in the main checkout. After staging I copy
  eligible seeds into the private check directory, using the candidate's
  tracked files and ignore rules. I cap each check seed at 16 MiB and
  reject escaping links, chains of links and paths into `.git`.
  I can traverse a directory created for another seed, but I cannot
  use that directory itself as the target of a seed file link.
  I skip missing sources. I reject edits and replacements during copying
  even when an editor preserves the file size and modification time.
  I use only trusted checks because they can read local settings. I can
  disable all seeds with `seed_files = []`.
- **Kept current.** Every 2 s (`SEED_REFRESH_EVERY`) the daemon re-clones a
  seed copy whose main-checkout source changed, as long as the copy is still
  exactly what strata wrote (size + mtime, recorded in the store at `new` and
  in the `dev.git-strata.seed` xattr after a refresh). The new copy is staged
  at the layout root and swapped in with one rename; if the copy changed
  meanwhile, the swap is undone.
- **Your edit wins.** A seed you edited or replaced in the workspace is never
  overwritten; `status` warns `SeedStale` while the main checkout's version
  differs; a new session gets the main checkout's version.
- **Never committed or published.** Seeds are excluded from checkpoints, and
  must stay gitignored: a seed that stops being ignored is not refreshed.
  `status` shows only path, source and time, never contents. Do not `cat`,
  print or log seed contents (`.env` holds production credentials).
- Symlink seeds are recreated at `new` and not refreshed.

## Dev servers: per-session ports

Each session workspace leases a block of 4 TCP ports from the daemon when
the session is created (`new`, `add`), so concurrent `tauri dev` / `next dev`
runs in different sessions do not collide. Roles: `web` (base), `connector`
(+1), `connector_mcp` (+2), `aux` (+3). The main checkout has no lease and
keeps the project's own ports. A lease is released when the session is
removed. Range and exclusions: `[dev_ports]` in `config.toml`
([docs/config.md](docs/config.md) §2.6; default `20000-29999`).

```bash
git-strata session ports [--session S] [--repo R] [--check]   # read the lease
git-strata session ports --all                                # every live workspace, read-only
git-strata session exec -- bun run dev                        # PORT=<web> and the rest set
git-strata session exec --tauri -- bun run tauri dev          # also tauri dev --config <devUrl patch>
git-strata session ports --reassign --session S --repo R      # move one lease to another block
```

`exec` replaces itself with the command, run in the workspace with `PORT`,
`STRATA_DEV_PORT`, `STRATA_CONNECTOR_PORT`, `STRATA_CONNECTOR_MCP_PORT`,
`STRATA_AUX_PORT`, `STRATA_SESSION`, `STRATA_REPO`,
`TAURI_CONNECTOR_PROJECT` and `STRATA_TAURI_DEV_CONFIG`
(`{"build":{"devUrl":"http://localhost:<web>"}}`). Committed files are never
edited. Before starting it checks the ports (`--no-check` skips): a listener
from this workspace is `PortInUse` `already_running`; any other listener is
`PortInUse` `foreign` with `detail.fix` = the `--reassign` command. Nothing
is killed and nothing is reassigned automatically. After cloning a `target/`
seed cache, `new` and `add` remove the main checkout's connector records
(`.connector.json` and `.connector-<pid>.json`) from the copy's top level,
`debug/` and `release/`. Once a lease exists, `ports` and `exec` read it
from the store and work without the daemon.

`--tauri` accepts `tauri dev`, `cargo|npx|bunx|pnpx tauri dev`, `pnpm exec
tauri dev`, and `bun|pnpm|yarn|npm run <script>` (always with `run`: without
it the package manager may run its own command of that name) when the
script is literally `tauri dev ...` or the bare `tauri` CLI followed by
`dev` in the command (`"tauri": "tauri"` → `bun run tauri dev`, or
`npm run tauri -- dev`). A script name that starts with `-` is refused. Options
that select another package (`--prefix`, `--filter`, `-w`, `--workspace`,
`--cwd`, ...) and, for npm, any option before its `--` are refused
(`InvalidInput` `tauri_launcher`), since the script that runs would not be
the one checked.

Run `session ports` and `session exec` from the **Tauri app directory**
inside the session. `exec` sets `TAURI_CONNECTOR_PROJECT` to the nearest
app root (`tauri_app_root`), falling back to the workspace root. It leaves
the three connector port variables to the launcher. For a project whose
`tauri:dev` script enables the plugin, map the lease at launch.

```bash
git-strata session exec -- sh -c 'TAURI_CONNECTOR_PORT=$STRATA_CONNECTOR_PORT \
  TAURI_CONNECTOR_MCP_PORT=$STRATA_CONNECTOR_MCP_PORT \
  TAURI_CONNECTOR_BRIDGE_PORT=$STRATA_AUX_PORT \
  exec bun run tauri:dev --config "$STRATA_TAURI_DEV_CONFIG"'
```

An exact builder port takes precedence over an exact environment port,
then come environment and builder ranges and the defaults. A busy exact
port leaves the app running without the connector. Check the launch's
record for `startup_error`, PID, project root and bound ports.

With tauri-connector 0.18, discovery can return `project_mismatch` for a
different checkout or nested app, even if only one app is running. A later
shell does not inherit the launcher's environment. From the same session
app directory, target the verified WebSocket port and let `exec` supply
the project. `--no-check` skips the pre-launch port check for this client.

```bash
git-strata session exec --no-check -- sh -c 'exec tauri-connector --port "$STRATA_CONNECTOR_PORT" snapshot -i'
```

Outside the session, pass the absolute app root as `--project` and the
verified port as `--port`. Avoid `--any-app` and guessed defaults. For
embedded MCP use the session's `connector_mcp` port and include
`"type": "http"` in each `.mcp.json` entry with a `url`. See the
[dev ports guide](skills/git-strata/dev-ports.md) for interaction checks.

`session ports` lists a workspace with no free block as `"ports": null,
"reason": "ports_exhausted"` next to the others; `exec` there is `Busy`
`ports_exhausted`. `--reassign` sends the base it checked; if another caller
moved the lease in between, the daemon refuses with `Busy` `lease_changed`
and nothing moves.

## Headless command sequences

Everything below needs no human, as long as no repo in the publish is gated
(see [Confirmation gate](#confirmation-gate-touch-id--tty)).

```sh
git-strata daemon status                     # data.running must be true
# not running: tell the human (they run `git-strata daemon start`); never start it yourself

git-strata new PROJ-123 --repo tool --repo billing-api
#  -> S = data.manifest.id, W = data.manifest.repos.tool.path
git-strata add --session "$S" --repo front   # only if front is needed later
cd "$W"                                      # edit files here
git-strata checkpoint -m "parse config before connect"
git-strata diff                              # vs the base
cd ~                                        # publish from outside the workspace
git-strata publish --from "${S}:src/a.ts" --from "${S}:src/lib"
#  -> data.commits.<repo> = commit oid; data.pushes = pushes done by publish
#  -> a fully landed session closes itself (data.auto_close.sessions["$S"].closed);
#     otherwise follow step 8 above for .reasons[0]. Do not mark done after a
#     close (NoSuchSession); never discard.
```

Use `git-strata publish --dry-run --from "${S}:src/a.ts"` to checkpoint the
selected content and see which repos a publish would commit. The CLI returns
the daemon's plan before confirmation, commit or push. To fix the content too, so
that somebody can review it first, use a [strict publish plan](#strict-publish-plans).

`diff --session S` outside a workspace and without `--repo` compares the one
repo of S that has changes or checkpoints (`data.repo`); if several do, it is
`InvalidInput` with `detail.reason = "repo"` and `detail.candidates`.

Write `"${S}:path"`, not `"$S:path"`: in zsh `$S:t`, `$S:h`, `$S:r`, ... are
history modifiers applied to `$S`, so `"$S:tool.ts"` silently becomes a
different string.

**`--from SESSION:PATH`.** PATH is relative to the repo root of the workspace
that holds it, with no repo prefix: for `billing-api/app/x.php` in session `S`
write `--from "${S}:app/x.php"`, never `"${S}:billing-api/app/x.php"`. A
directory publishes every checkpointed path under it. The repo is found by
looking the path up in each workspace (on disk or in its base); when several
workspaces have it, the one repo whose checkpoints in the session changed it
is taken. To name the repo outright, write **`--from "${S}:REPO:PATH"`**
(e.g. `--from "${S}:admin:src/utils/a.ts"`). The text between the first and
second `:` counts as REPO only when it is one of the session's repos;
otherwise everything after the first `:` is PATH, so a PATH that itself
starts with `<repo>:` is written `${S}:<repo>:<repo>:...`. Path errors
come back before any TTY check and send nothing to the daemon:

| error | when | `detail` |
| --- | --- | --- |
| `InvalidInput` `from_syntax` | no `:`, empty session, or not a repo path | |
| `InvalidInput` `from_repo_prefix` | PATH starts with a repo name of the session and the rest exists in that repo | `{path, session, repo, expected}`; rerun with `expected` |
| `InvalidInput` `from_path` | no workspace of a multi-repo session has PATH, or `S:REPO:PATH` and REPO's workspace lacks it (or REPO is not in the session) | `{path, session, repos, expected}` |
| `AmbiguousMatch` `from_repo` | several workspaces have PATH and not exactly one of their checkpoints changed it | `{path, session, candidates, changed_in, expected}`; rerun with one of `expected` (`S:REPO:PATH`) |

In a single-repo session any other path is taken as that repo's (the daemon
then reports a path that is not checkpointed as `NoMatch`).

**How long publish takes.** `publish` answers only when everything is done:
checks, the commit, the push (for pushing repos), then the rebase of every
session onto the new base. The push runs `git push` and waits until the
remote closes the connection, which includes the remote's own hooks (a
deploy-on-push remote may keep it open after the branch has already moved);
it is bounded at 120 s, after which the outcome is `Unknown`
(`push_unknown`). The rebase that follows is not bounded. So a publish that
prints nothing for a minute or two after the branch moved on the remote is
still working: wait for its JSON line and do not interrupt or rerun it.

Hook mode (Claude Code `PostToolUse`): `git-strata checkpoint --tool-call`
reads the hook JSON on stdin; see [hooks.md](skills/git-strata/hooks.md#checkpoint-after-every-tool-call-claude-code).

## Handoff directories

Pass a path to the next agent instead of copying a long report into a prompt.
`handoff init` creates a private run outside the workspaces. It requires an
existing store, not a running daemon. Save `data.run_id` as `RUN`:

```sh
git-strata handoff init --session PROJ-123
# Set RUN to the returned run_id. Check success before using a plain path.
OUT=$(git-strata handoff path --run "$RUN" --step implement --create --file output --plain) || exit 1
# Write the report to "$OUT" (mode 0600), then publish its verdict.
git-strata handoff verdict --run "$RUN" --step implement --status ok --summary 'Tests passed'
git-strata handoff verdict --run "$RUN" --step implement  # read it back
```

For `path` and `verdict` without `--run`, select the session's only open run
from the cwd or with `path --session`. Multiple open runs return
`AmbiguousMatch` with candidate IDs.
In directories returned by `handoff path`, agents may write only `output.md`,
`findings.md` and append-only `run.log`. All other writes go through the CLI.
`git-strata du` excludes handoffs.

Preview cleanup across all sessions with `git-strata handoff prune --dry-run`.
Without `--dry-run`, eligible directories are **deleted directly, without trash**.
`init` also tries this cleanup before creating a run and returns deleted IDs in
`data.pruned`. A live session or an active or uncertain flow protects the run.
Open runs must also be idle for over 30 days with a free runner lock. Cleanup
then applies two limits: more than 14 days by default since closure (last
activity for stale opens) or observed session removal, whichever is later,
**or** outside the newest 50 closed runs. `--run` bypasses only these two limits.
See the [file protocol](docs/modules/handoff.md#retention).

## Outbound webhooks

A script can notify a person when work stops at a gate. Configure an HTTPS
receiver under `[webhooks.grok]` in `config.toml` ([fields in §2.7](docs/config.md)).
Prefer an absolute `secret_file` owned by you, mode `0600`: the daemon reads
it, not the CLI, and doesn't inherit your shell's environment. Both commands
require a daemon with `webhook.emit`. Older versions reject the config table.

```sh
git-strata webhook test grok
git-strata webhook emit --event flow.waiting_human --flow release-chain2 --ticket 10033 \
  --status waiting_human --reason deps_pending --gate deps_approve \
  --action 'git-strata deps approve 612' \
  --summary 'hub: proposal 612 needs approval' \
  --event-id rc2-20261218-deps-612
```

`test` makes one real signed POST and returns redacted diagnostics, even on
rejection. `emit` queues for subscribed hooks; `--hook NAME` only narrows the
list. With no hooks configured it still succeeds, with `deliveries: []` and a
`note:` on stderr. Reuse the event ID for retries. Inspect `data.deliveries`
for per-hook results; `--sync` waits for first attempts and `--dry-run`
previews `data.body` without sending. Commands in the payload are instructions
for a person, not executed or approved. Keep secrets out of event fields and
files: the daemon stores queued bodies in its outbox.

For `flow.parked` and `flow.failed` I can read the step reason, exit code
or signal, plan ID, local log path and changed input paths in the
[webhook body](skills/git-strata/reference.md#outbound-webhooks). For
`CheckFailed` I mask credentials in the command and output before saving
the failure and sending a shorter excerpt. I keep quoted values masked
across lines even when their labels scroll out of the output buffer.
I omit the first line of an older daemon's full output tail because it
may start inside a credential.
I still keep sensitive data out of check output because unlabelled values
can escape detection.

The desktop app lists the configured webhooks in a session's detail: the host
each one posts to, its events, whether it is on, and how its last delivery went.
It shows no key, token or header value, and not the rest of the URL.

Use the run and the published verdict from [Handoff directories](#handoff-directories)
to preview a step notification:

```sh
VERDICT=$(git-strata handoff path --run "$RUN" --step implement --file verdict --plain) || exit 1
git-strata webhook emit --event step.completed --run "$RUN" --verdict-file "$VERDICT" --dry-run
```

`--run` requires a valid local manifest. It includes the absolute path as
`handoff_manifest` and fills in `flow`, `session` and `ticket` unless you
supply those flags. Without `--run`, both `run_id` and `handoff_manifest`
are null. `--verdict-file` adds only a short step or review projection, not
the report. If the file names a run, it must agree with `--run` when given.

Opt in to `deps.proposal_created` to have the daemon notify you when a new
proposal is pending approval. The first scan per repo skips existing proposals.
Opt in to `deps.proposal_approved`, `deps.proposal_rejected` and
`deps.proposal_applied` for the outcome of a proposal that was pending
approval: applied (plus approved when it was not an automatic apply) or
superseded. If the daemon finishes a proposal that you approved for only some
sessions, you get `applied` alone. Existing outcomes are not replayed when you
upgrade or subscribe.

## Flows

`git-strata flow run NAME` runs a JSON flow from
`<config dir>/flows/NAME.json` (or the main checkout's
`.git-strata/flows/NAME.json`) step by step on this Mac: commands, a
`review_loop` (an agent reviews, another fixes, up to `max_rounds`; verdicts
go through `git-strata handoff verdict --review ROUND:SCOPE`), and a
`gate: "deps"` step that waits while a dependency proposal of the session is
pending approval. Steps never get a terminal, so a gated command, a pending
proposal or a reviewer's `blocked` stops the run at `waiting_human` with the
command for the human; `git-strata flow resume RUN_ID` continues it.
`flow run NAME --dry-run` checks a flow without running it, and
[examples/flows/release.json](examples/flows/release.json) is an example.

To test and review the exact change that will land, use
[release-strict.json](examples/flows/release-strict.json). Set
`strict_publish.paths` to the session paths to include and list the required
test steps in order. The runner prepares one publish plan, exports the
candidate and its baseline, and runs tests and review against that export.
Send build outputs to `$STRATA_FLOW_OUTPUT_DIR`. The reviewer passes
`--evidence {{ review.evidence }}` to `handoff verdict`. A fix runs in the
source session and starts a new plan with all tests due again.

When a command changes a candidate, I check `error.detail.changed_paths`
and `changed_path_count`. On resume I may see `[redacted]` for the
names if the original step used inherited environment values.
I still get `exit_code` or `signal` when `candidate_changed` takes priority.
For example, if TypeScript exits 2
and writes `tsconfig.tsbuildinfo`, I fix the type errors and direct
`--tsBuildInfoFile` to `"$STRATA_FLOW_OUTPUT_DIR/tsconfig.tsbuildinfo"`
before resuming. I rerun all required tests on the new candidate.

I can set `strict_publish.message` to `"fix: {{ change }}"` and pass
`--var change="restore the generated types"`. I can override that text
with `strict_publish.message_for`, keyed by selected repo. Without either
I use the newest usable manual checkpoint subject for that session and
repo, then `strata publish ID (REPO)` if none exists. I pin the rendered
message when preparing the plan.

At `gate: "publish"` I recheck the evidence and deliver the same plan.
I pause for confirmation only when publication pushes to a repo with
`publish.push = true` and `publish.confirm = true`. The human resumes with
`git-strata flow resume RUN_ID` in a terminal. With `publish.push = false`
I publish immediately to the local chain. Only a later `git-strata push REPO`
can need confirmation. I cannot skip required tests, review or publication.
I need a daemon with `publish.strict_plan`.

`flow run NAME --detach` runs the flow in the background. `git-strata flow
status RUN_ID` shows how far it is, and `git-strata flow cancel RUN_ID` ends
it for good. Runs that share a `lock` never overlap: a second run parks, or
waits its turn with `--queue`. Queued runs start in the order in which you
launched them, also after the daemon restarts. `--settle-secs N` adds a pause
after the lock is released. `--wait-pid PID` starts step 1 only once that
process has exited, and a flow's `wait_until` only once a command succeeds.

Details: [docs/modules/flow.md](docs/modules/flow.md); outcomes:
[skills/git-strata/errors.md](skills/git-strata/errors.md#flows).

## Release builds from a session

A session workspace cannot run a release build, by design:

- its git dir is a strata shadow repo with **no remotes** (origin's URL is
  not copied), so `git pull` / `git fetch` fail;
- `HEAD` is a detached commit (the session's base or last publish), not a
  branch;
- the `pre-push` guard refuses every `git push`;
- the other repos of the session are workspaces too; a build script that
  commits or pushes in its sibling repos would make commits strata never
  sees.

There is no build command, and `git-strata session exec` (see
[Dev servers](#dev-servers-per-session-ports)) only sets dev-port variables
for a command in the workspace; it is not a release path. A release build runs in the
**main checkout**, after the change has been published and pushed:

```sh
git-strata checkpoint -m "release: <what>"               # in the workspace
cd ~                                                    # leave the workspace first
git-strata publish --from "${S}:path/a" --from "${S}:path/b"
#  -> data.commits.<repo> = C; data.pushes[].outcome.kind must be "Pushed"
#     (repo with publish.push = false: git-strata push <repo>, human on a TTY if gated)
cd <main checkout of the repo>                          # e.g. ~/code/web
git status --porcelain                                  # must be empty
git pull --ff-only                                      # fast-forwards to C
git rev-parse HEAD                                      # must equal C
./build.sh                                              # the repo's own release script
```

The build script runs outside strata: whatever it commits or pushes (its own
repo, sibling repos, deploys) is not covered by strata's checks or
confirmation gate, so it is the human's step unless they explicitly asked the
agent to run it.

## Publish conflicts: fix and rerun

No human is needed unless `detail.reason` is `assigned`.

1. `publish` returns `ok: false`, `error.code = "Conflict"`.
   `error.detail.repo` conflicted and nothing was committed there;
   `error.detail.conflicts` lists its paths with hunks. Repos that already
   landed in this call are in `data.commits` / `data.pushes` and stay landed.
2. Fix the listed paths in that repo's workspace.
3. Rerun the **same** `publish --from ...`. Paths whose content already
   landed are reported in `data.already_published` (`{repo, publish, commit, push}`)
   and not committed again; only the rest is published. A successful re-run
   reply carries `data.closed` and `data.auto_close` like a first run's (see
   step 8 above).
4. Repeat while another repo conflicts.

`Conflict` with reason `assigned`: the path belongs to another session
(`git-strata assign` / `publish --assign`); do not retry from yours.

## Strict publish plans

`publish --from` commits what is in the workspace when it runs. When somebody has
to see a change before it is published, make a plan of it, review the plan, and
publish exactly that:

```sh
git-strata publish --prepare --from "${S}:src/lib" --from "${S}:admin:src/a.ts" -m "fix: ..."
#  -> data.plan_id = P. data.repos[] has, per repo, the selected files, the target
#     commit (target.base), the candidate tree (tree), its diff, the message, the
#     settings and the checks
git -C <main checkout> diff <target.base> <tree>   # one repo's whole change
git-strata publish --plan P                        # commits that very tree, or refuses
git-strata publish status P                        # the plan, whether it can still run, how far it got
```

- **`--prepare` delivers nothing.** It takes the checkpoints `publish` takes,
  fetches origin and builds the tree each repo would commit. It makes no commit,
  moves no publish chain and pushes nothing. Checks are opt-in during preparation.
  A directory stands for
  the files that are under it now. What had landed already is listed in
  `data.landed` with its commit.
- **A run publishes the reviewed tree or nothing.** Under the repo lock, after a
  fetch, it reads every pinned fact again: the target, each selected file (content,
  mode, symlink target, deletion, rename), new files under a selected directory, the
  settings and the versions of the repos in `check_siblings`. It stages from the
  plan's checkpoints, never from the workspace, and commits only if the staged tree
  is the reviewed one. A newer checkpoint of the same content is no difference. Nor
  is a workspace that the daemon or `sync` moved onto a newer main, except the
  session's copy of a repo in `check_siblings`: the checks read the version it had.
- **A plan is never adapted.** When something moved, that repo gets no commit. The
  refusal is `HeadMoved` `plan_target_moved` (the target branch has other commits)
  or `Drift` `plan_expired` with `detail.why` and what differs, and `detail.fix` is
  the command that makes a new plan. Review that one again.
- **A plan ID approves nothing.** A push that needs a human asks for one in every
  run ([Confirmation gate](#confirmation-gate-touch-id--tty)). Without a terminal
  the answer is `NotTty`; an agent hands the command to the human.
- **Several repos.** A run checks everything that is left before it asks anyone or
  commits anything. Then it publishes repo by repo and stops at the first failure.
  Run the same plan again to go on with the repos that were not started. Those that
  have their commit are listed in `data.already_published` and left alone. A
  refused push is not repeated either; `git-strata push REPO` sends that commit.
- **Crashes.** A run claims each repo in the store and records every step (commit,
  publish chain, push, rebase, auto-close) before git or origin can see it. After a
  crash or a lost push reply, run the plan again (this asks origin) or restart the
  daemon: it finds out from the claim, git and origin what happened. A repo that got
  its commit is never committed or pushed again; one where nothing was delivered can
  run again. What nothing proves stays `unknown` and stops the plan, with all
  evidence kept. `publish status` shows it per repo in `execution.state` and
  `execution.steps`.
- **A commit without its push.** A run that died between the two leaves
  `committed_not_pushed`. Running the plan again answers `PushRefused`
  `push_not_sent`, and so does preparing or publishing the same change once more.
  `git-strata push REPO` sends the commit; so does the next publish that pushes the
  repo.
- **A commit that was dropped.** When a human took the commit off the chain before
  origin had it (`git-strata chain --repo REPO --accept-origin drop`), nothing is
  left to push. Running the plan again answers `PushRefused` `commit_dropped`, and
  `detail.fix` makes a new plan of what that repo lost. Strata fetches only the
  default branch and `publish.branch`, so a commit that waits on another branch of
  origin, such as an open pull request, counts as dropped too: do not plan that
  change again.
- **Sessions stay open** while a plan that names them still has something to publish
  and can run (`plan_pending` in `data.auto_close`).
- **Lifetime.** A plan can be run for 24 hours. `publish status` works after that,
  after the publish and after the session is gone, until `gc --store` removes the
  plan 30 days after its expiry. A plan with an `unknown` outcome is kept.

`publish --from` and `publish --dry-run` need no plan.

### Checking several repos together

When I change an interface and its consumer together, I can test the final
combination before committing either repo. For example, in the existing
`[repo.web]` table I can add these settings.

```toml
check_siblings = ["shared"]
group_checks = ["bun test contracts"]
file_groups = [["api/schema.json", "src/client.ts"]]
```

```sh
git-strata publish --prepare --validate-group \
  --from "${S}:shared:src/api.ts" \
  --from "${S}:web:api/schema.json" --from "${S}:web:src/client.ts"
```

Each candidate contains the selected changes merged onto its publish target.
The checks in `web` see that exact `shared` tree at `../shared`. Unselected
workspace edits stay out. Other required siblings use a session pin or a
freshly pinned main tip. The daemon requires matching sealed dependencies,
runs each participant's `checks` and extra `group_checks`, and records the
plan only on success. Execution repeats the preflight before the first
confirmation or commit and keeps the normal per-repo checks.

I read `data.group_validation.repos` for each source, tree, dependency set,
status and command counts. **Rollout order is unverified.** Repos deploy
sequentially. An older consumer may still encounter a newer interface, or
vice versa. I verify that transition separately before deploying.

`file_groups` applies to ordinary publishes and strict plans. Changing one
member requires actual changes to every member of that group. On
`file_group_incomplete`, I review `error.detail.groups[].missing` and select
the intended changes explicitly. Strata neither adds paths nor generates files.
Upgrade both binaries before adding the new settings. See
[group validation](docs/modules/publish.md#group-validation).

## Origin moved under the unpushed chain: push replays

When the chain top matches the origin tracking ref (`Equal`), I get exit 0 and
`data.status: "noop"`. I send no commits and run no post-push auto-close.
I fetch before comparing on an unguarded repo. On a guarded repo I still
need confirmation and use the last recorded origin tip. A missing chain,
a chain behind origin or a refused push still returns a nonzero exit.

I check `data.warnings[]` even on a no-op. A `CheckoutCommits` warning names
the checked-out branch, the count and up to five newest SHAs outside the
publish chain. Only that chain goes to origin. I can also see this warning
in `git-strata doctor --repo REPO` as `checkout_commits`. In doctor I stop
counting at 1,001 and mark that count as a lower bound. I skip the warning
if the optional Git queries time out. I keep the original push result.

A repo with `publish.push = false` keeps its published commits on
`refs/strata/publish/<branch>` until `git-strata push`. When someone else
pushes to origin in between, the chain and origin have **diverged**: the
anchor (origin's tip at the last publish) is still on origin, origin has
commits the chain lacks, and a plain push would be refused as
non-fast-forward.

For a repo that needs **no** confirmation (`publish.confirm = false` in the
pin), `git-strata push REPO` handles this headless:

1. it fetches origin;
2. chain leads origin: pushes as before;
3. diverged: replays the unpushed commits (anchor..chain) onto origin's tip,
   as `chain --accept-origin replay` does. If any commit does not apply, it
   stops with `Conflict` `replay_conflict` (`detail.commit` did not apply onto
   `detail.origin`): no ref is written and nothing is pushed;
4. reruns the repo's checks on the replayed tip, with the repo's sealed deps
   set cloned in (`InvalidInput` `replay_deps_unsealed` when that set was
   never built: open a session on the repo, then push again; `CheckFailed`
   when a check fails). Checks that need sibling repos' layouts may fail
   here; then nothing is written either;
5. moves chain and anchor in one ref transaction, pushes once as a
   fast-forward through the same recording, URL-pinned push as always (never
   forced, never retried; a refusal is `PushRefused` and the next push
   replays again);
6. rebases every live session whose workspace head was one of the replayed
   commits onto its copy, as publish rebases its sessions. Sessions that are
   only behind main follow with the catch-up.

`data` = `{kind: "Pushed", commit, replayed: {from, to, onto, commits,
checks_ran} | null, rebases: [{session, from, to, report}], warnings}`.

```sh
git-strata push billing-api
#  -> ok: data.replayed shows the replay (null when origin had not moved)
#  -> Conflict replay_conflict: fix in a session and publish, or hand
#     `git-strata chain --repo billing-api ...` to the human
```

What stays human: a **rewound** chain (origin dropped commits that were
pushed; `chain_rewound`) is never replayed automatically, since that would
push back commits a human removed; and a repo that needs confirmation never
replays on push (diverged is `NoCommit`), so `chain --repo R --accept-origin
replay|drop` / `--restore` remains the human's command (TTY). `publish` still
refuses `chain_diverged` when origin moved before it; for a repo without
confirmation run `git-strata push REPO` first, then rerun the publish.
Pushing right after each publish keeps the window small.

## Confirmation gate (Touch ID / TTY)

Installed full rules: `git-strata help gate`, when supported by the installed
binary. Command help keeps a short summary; on older installs use
`git-strata <command> --help` for that version's rules.

> Keep this section in step with `gate_text!` in
> `crates/git-strata/src/help.rs`, which supplies `git-strata help gate`.
> It describes the current code and is expected to change.

**Which repos are gated.** A repo needs confirmation when
`publish.confirm = true`; that is the only gate
(`RepoConfig::needs_human_confirm`). `deploy_on_push` is information (a push
to that repo deploys) and gates nothing by itself, so a repo may set
`deploy_on_push = true` with `publish.confirm = false` (e.g. billing-api, whose
publish and push run headless). The CLI uses the pinned `confirm` in
`pins.json` ORed with `config.toml`; a missing or unreadable `pins.json`, or
a repo missing from it (new or renamed), counts as needs confirmation. The
daemon pins such a repo with `confirm` on, so deleting `pins.json` or renaming
a repo never loosens the gate; a looser `config.toml` (including a fresh
install's `confirm = false` repos) applies only after `git-strata config relax
REPO` (Touch ID).

**Which commands are gated.** They need a terminal on stdin; most then show a
LocalAuthentication prompt (Touch ID, or the login password) from the daemon:

| Command | Gated when |
| --- | --- |
| `push REPO` | REPO needs confirmation |
| `publish --from ...` | a repo of the batch has `publish.push = true`, needs confirmation, and still has something to commit |
| `rm --session S --discard` | always (TTY + prompt) |
| `deps approve ID` | always (TTY + prompt) |
| `config relax REPO` | always (TTY + prompt) |
| `resolve ...`, `chain ...` | always need a TTY (`chain --restore` may also prompt) |

A `publish` into a repo with `publish.push = false` never asks, even when the
repo needs confirmation; only the later `push REPO` does.

**What an agent sees.** Without a terminal: `NotTty`, `detail`
`{reason: "not_tty", command}`, and nothing was sent to the daemon (for
`publish`, a failed pre-gate step is attached as `detail.plan_error`). A
cancelled, failed or expired prompt is `NotConfirmed` (`detail.reason` e.g.
`cancelled`, `timeout`; the daemon side gives `missing` / `action_mismatch`
when a push arrives without the right confirmation). Exception: `publish`
`NotConfirmed` `plan_changed` means nothing was prompted or written; rerun the
same command once yourself.

There is no flag, env var or config value that skips the gate, and faking a
TTY (`script`, `expect`, a pty) is a bypass. On `NotTty` / `NotConfirmed`,
stop and give the exact command to the human.

**Changing the flags (pins).** At start and reload the daemon tightens pins at once
(`confirm` / `deploy_on_push` ORed, `push` ANDed with the file) and writes
`pins.json`. After editing, run `git-strata config reload`. A loosening
(e.g. `confirm` true -> false) keeps the old pin and `daemon status` alerts
show `ConfigRelaxPending`. The human then runs `git-strata config relax REPO`
(TTY + prompt), which writes the file's flags into the pin; with nothing to
relax it returns `InvalidInput` `not_relaxed`. Pins of repos removed from the
config are kept. Format:
`{"repos":{"<name>":{"deploy_on_push":bool,"confirm":bool,"push":bool,"sync_deps":"apply|confirm","regenerable":[...]}}}`
(`sync_deps` is always written; `regenerable` only when non-empty).

**Main-sync upgrade and rollback.** Stop the daemon, install matching CLI and
daemon binaries (the desktop cask or the in-app updater), configure
`[repo.<name>.sync]`, then start. Set `deps = "confirm"` before that start to
keep human approval; also set `follow_main = false` to keep source following
off. An existing pin without `sync_deps` adopts the default `apply`, so existing
Pending proposals can auto-apply on the first start without that opt-out.
Store v4/v5 and pins containing `sync_deps` are not downgrade-safe. For rollback,
stop the daemon, preserve the current database and sidecars, restore the
compatible `store/backups/store-v<from>-<ns>.db` (for example, `store-v3-<ns>.db`
after v3 → v5), install both old binaries, and remove the sync tables and each
pin's `sync_deps` before starting. The restored store omits work recorded after
the backup; see [store recovery](docs/modules/store.md).

**`rm.regenerable` is pinned too.** `[repo.<name>.rm] regenerable = [globs]`
(the `.strata/lww` dialect) lists files a tool regenerates; their unpublished
Modified/Added/Untracked edits in a tracked, healthy workspace do not block
`rm` (they are checkpointed and listed). A narrower list (positive patterns
deleted and/or negations appended at the end) applies at reload or start; any
other change is pending after reload until `config relax REPO` applies it
without a daemon restart. A repo with no pin has an empty effective list.
Example (docs only): `regenerable = ["src/constants/permissionMap/generated.json"]`
under `[repo.admin.rm]`. Add the new keys only after both binaries are
upgraded and the daemon restarted.

## Push guards

**Workspace guard.** Each session workspace has a `pre-push` hook that refuses
a plain `git push`:

```
git-strata: push refused in a strata workspace; publish with git-strata publish
```

Never run `git push` (or commit on the main checkout), and never set
`STRATA_PUBLISH` or pass `--no-verify`: the hook only stops accidental pushes
(git-strata's own push sets `STRATA_PUBLISH=1` for it), it is not a security
boundary. Commits come from
`publish`; pushes from `git-strata push` or a pushing publish. `daemon status`
reports a disabled or replaced hook as `PrePushGuardDisabled`.

**git-strata's own push.** It reads origin's push URL from the main checkout
(`git remote get-url --push origin`), refuses before sending if git would not
push to that URL as given, and then runs

```
git push --porcelain --no-follow-tags --end-of-options <url> refs/strata/publish/<branch>:refs/heads/<branch>
```

with the URL pinned (`--config-env=url.<url>.insteadOf=…` and
`pushInsteadOf`) and `GIT_CONFIG_COUNT=1`, `core.hooksPath=<guard hooks dir>`.
The guard `pre-push` checks the real destination, then runs the repo's own
`pre-push`. Refusals send nothing and are `InvalidInput` with
`detail {remote, url, reason}`:

| `reason` | Cause |
| --- | --- |
| `url-rewritten` | a `url.<x>.insteadOf` / `pushInsteadOf` rule rewrites the URL; also at push time ("this push would go to a URL other than the one checked") |
| `url-is-remote-name` | the URL is also a remote name (`remote.<url>.url` / `pushurl`, or a legacy `<git dir>/remotes/<url>` or `branches/<url>` file) |
| `empty-url` | origin's push URL is empty |
| `no-such-remote` | the repo has no `origin` |

Message form: `git would not push to <url> as given (<reason>); nothing sent`,
with the user information before `@` in a URL shown as `***` in both the
message and `detail.url`.
Agent action: report to the human; the fix is in the main checkout's git
config. Do not edit git config yourself.

Push outcomes: `Pushed` -> ok; `Refused` -> `PushRefused` (message has the
remote's words); uncertain -> `Unknown` (`push_unknown`), and the kept
staging scene is listed by `daemon status` as `UnknownPush`. For a publish it
lists the publish in `unknown_publishes` until its outcome is proven, and a
staging directory left behind as `PublishStagingLeft` until it is gone
(removing the session takes it along).

## Error codes and what to do

| `error.code` (`detail.reason`) | Agent action |
| --- | --- |
| `Busy` (`daemon_down`) | Report it to the human. During an [in-app update](#updating-the-app), let the app finish. Outside an update, the human can run `git-strata daemon start`. Retry once `daemon status` reports `running`. |
| `Busy` (`draining`) | An in-app stop, restart or Move is draining writes. Wait for the App to finish. |
| `Busy` (`not_idle` / `lease_lost`) | The App could not seal the drain yet or no longer owns the lease. Check `git-strata daemon status` for the current state. |
| `InvalidInput` (`sealed`) | An accepted stop or restart is in progress. Wait for the App to finish. |
| `Busy` (`workspace_changed`) | a file changed while read; retry |
| `Busy` (`publish_unknown`) | an earlier publish of this repo has an unknown outcome. It clears once that outcome is proven: origin has the commit, or neither origin nor a local publish chain has it. Each publish, `push` and `chain` choice checks, and so do the background fetch and `sync` when `publish.branch` is the default branch. A commit still on the chain needs the human: `git-strata push REPO`, or `git-strata chain`. A definite remote refusal never blocks |
| `Busy` (`port_unidentified` / `port_probe_error`) | `session exec` could not identify a port's holder; retry shortly |
| `Busy` (`ports_exhausted`) | no free port block in `[dev_ports]`; tell the human |
| `Busy` (`lease_changed`) | `session ports --reassign`: another caller moved the lease since the check; run `session ports --check` again and decide afresh |
| `Busy` (`client_timeout`) | read deadline or incomplete request; nothing changed by this request, back off before retrying |
| `Unknown` (`client_timeout`) | the complete write may still run; inspect status, do not retry, `gc` or `rm` |
| `Busy` (`pins_tightened`) | rerun the command with a fresh snapshot of the newly applied config; do not retry inside the old operation |
| `Busy` (`reload_pending`) | rerun `config reload`; the current attempt continues (exit 3) |
| `Busy upgrading` with `retry_safe: true` | The CLI retried the refused RPC until its budget expired. Run the same command again. |
| `Busy` (`lock_wait`, `new`/`add` with `detail.retry_safe`) | the CLI already retried for `--timeout` (`detail.retries`, `detail.waited_ms`); nothing was created or changed: rerun, or pass `--timeout 0` to keep retrying |
| `Busy` (`webhook_queue_full` / `webhook_delivery_failed`) | wait before retrying; reuse the event ID for `emit`. See [webhook errors](skills/git-strata/errors.md#outbound-webhooks) |
| `Busy` (`workspace_changing`) | `snapshot create`, `merge`: files kept changing while they were read; stop what writes there and run it again |
| `Busy` (`snapshot_held`) | `snapshot drop`: a fork is being made from the [snapshot](#snapshots) (drop it again afterwards), or an unfinished publish or move may need it; leave it then, it is released after its expiry |
| `Busy` (`plan_running`) | another call runs this [publish plan](#strict-publish-plans); read `git-strata publish status ID` |
| `Busy` (`fork_queue`) | the daemon is making four other [forks](#forks), and the CLI has already retried for `--timeout`; nothing was created: run it again |
| `Busy` (`compare_running`) | another [comparison](#comparing-forks) runs its checks, and the CLI has already retried for `--timeout`; run it again, or pass `--no-checks` |
| `Busy` (other) | repo lock held; wait, retry later |
| `NotTty` | hand the exact command to the human |
| `NotConfirmed` | report; the human reruns (`plan_changed`: rerun once yourself) |
| `AmbiguousMatch` | ticket matches several sessions or a session has several open handoffs; use an ID from `detail.candidates` (`from_repo`: a `--from` path is in several repos; rerun with one of `detail.expected`, the `S:REPO:PATH` form) |
| `NoSuchSession` (`stale_cwd`) | cwd is in a staging/old tree; cd to `detail.workspace` |
| `NoSuchSession` (`no_history` / `history_deleted`) | `history`: `gc --store` deleted the session, or part of it, 30 days or more after it closed (`no_history`: or the id never existed); do not read another session instead |
| `NoSuchSession` | cd into a workspace or pass `--session` |
| `NoSuchRepo` | name not in config; `not_in_session`: run `detail.fix` (`git-strata add --session S --repo R`) |
| `NoSuchPath` (`base_missing` / `content_missing`) | `history`: the recorded content is gone; `history show` lists what is still `stored`, and those files can be exported by their exact paths |
| `Unsupported` (`target_volume`) | `history export`: the target's volume (exFAT, some network shares) has no safe rename; export to an APFS volume and copy from there |
| `NoSuchBranch` | (`new`) a repo has no `origin/<default_branch>`; tell the human |
| `InvalidInput` | fix arguments per `detail.reason` (`from_repo_prefix` / `from_path`: rewrite `--from` as `detail.expected` says); `chain_diverged` on a repo without confirmation: `git-strata push REPO` replays it (see [Origin moved](#origin-moved-under-the-unpushed-chain-push-replays)), then rerun; `chain_rewound`, or diverged on a gated repo: human runs `chain`; push-guard reasons above: tell the human |
| `InvalidInput` (`fork_candidate`) | the session is a [fork](#forks) of `detail.parent`: work and checkpoint in it, but never publish, sync, extend or assign to it; its work goes back to the parent with [`merge`](#merging-a-fork) |
| `InvalidInput` (`not_a_fork` / `not_the_parent`) | `merge`: `--from` must be a [fork](#forks) of `--into`; `detail.parent` names its parent |
| `InvalidInput` (`no_forks`) | `compare`: the session has no fork that is still there |
| `InvalidInput` (`snapshot_config`) | `fork`: the configuration now excludes files that the snapshot has (`detail.paths`); take a new [snapshot](#snapshots) of the parent |
| `InvalidInput` (`config_rejected`) | fallback when a rejected `config reload` report supplies no reason; otherwise the daemon's reason is forwarded. Inspect `data.reasons` and `data.restart_required` (exit 2) |
| `InvalidInput` (`recovery_failed`) | a new repo's pending-rebase reconstruction failed before catalog publication; inspect `data.reasons`, resolve the reported failure, then rerun `config reload` |
| `InvalidInput` (`shown_required`) | use a CLI that sends the displayed flags with `config relax` |
| `InvalidInput` (`config_not_applied`) | apply the current file with `config reload` before `config relax` |
| `Conflict` (publish) | fix and rerun the same publish (above); `move_conflict` first needs `cd ~ && git-strata sync --session S --repo R --resolved PATH` (or `--keep PATH`), with the report's target/generation when required |
| `Conflict` (`sync_conflict`) | resolve every reported path with `cd ~ && git-strata sync --session S --repo R --resolved PATH` (or `--keep PATH`) and the supplied target/generation; see the [agent workflow](skills/git-strata/sync.md) |
| `Conflict` (`base_diverged`) | with a `detail.fix`, a push replaced the commit: do what it says (mostly wait a few minutes, while the daemon moves the session by itself), then rerun. Otherwise stop and ask the human to recover the chain; never accept divergence on your own |
| `Conflict` (`merge_conflicts`) | nothing was [merged](#merging-a-fork); make each path of `detail.repos.<repo>.conflicts` the same in both sessions, or undo it in one, and merge again |
| `Conflict` (`assigned`) | another session owns the path; do not retry |
| `NoMatch` | a `--from` path is not checkpointed; checkpoint, rerun |
| `NoCommit` | I check the chain state before retrying. For an equal chain I get a successful `push` with `status: "noop"` instead. |
| `Dirty` | `rm` on unpublished work (`detail.repos`, `detail.untracked_repos`, `detail.unresolved`); mark done and tell the human what remains; agents never run `rm --discard` or seek a bypass |
| `Dirty` (`snapshot_incomplete`) | `snapshot create --strict` would leave out what `detail.uncaptured` names. Never edit or revert a sibling to get past it: tell the human, or drop `--strict` and say what the snapshot does not cover |
| `OpenFiles` (`caller_cwd`) | run `detail.fix` from outside, preserving its repo/resolution flags; then cd back |
| `OpenFiles` (`cwd_holders`) | use `--allow-cwd` for your own PID chain; other holders must cd out or be explicitly accepted with `--allow-cwd-holders`; re-enter the workspace after moving |
| `OpenFiles` (other) | I [identify the holder](#open-files-at-removal) and retry after it releases the path. |
| `CheckFailed` | the repo's check failed in staging; fix, checkpoint, publish again |
| `CheckMutates` | config problem; tell the human |
| `HeadMoved` (`plan_target_moved`) / `Drift` (`plan_expired`) | the [publish plan](#strict-publish-plans) no longer holds (`detail.why`); nothing was committed in `detail.repo`. Run `detail.fix` for a new plan and have it reviewed again |
| `HeadMoved` (`parent_moved`) | `merge`: the parent has left the base its [fork](#forks) was made on; take a new snapshot, fork again and bring the work over by hand |
| `HeadMoved` | sync: review the fresh report and re-resolve (or deliberately keep) with its binding, at most five retries; other commands: re-read state, do not loop |
| `PushRefused` (`push_not_sent`) | the run of a [publish plan](#strict-publish-plans) died between its commit and its push; hand `detail.fix` (`git-strata push REPO`) to the human |
| `PushRefused` (`commit_dropped`) | a human took the commit of a [publish plan](#strict-publish-plans) off the chain before it was at origin, so there is nothing to push. If the change is still wanted and is in no open pull request, run `detail.fix` for a new plan and have it reviewed |
| `PushRefused` | report the remote's words to the human |
| `Unknown` | outcome uncertain (`push_unknown`, `plan_unknown`, `socket_closed`, `launchctl`): do not retry, `gc` or `rm`; tell the human |
| `Binary` / `TooLarge` | per-entry markers in `diff` / `grep`; not a call failure |
| `Corrupt` | store damage; stop, tell the human |
| `PortInUse` | `already_running`: reuse the server this workspace already runs; `foreign`: run `detail.fix` (`session ports --reassign`) for your own session, then `exec` again |
| `Unsupported` (`daemon_too_old`) | the daemon lacks the requested feature (e.g. sync, dev-port leases or config reload); ask the human to install matching CLI/daemon versions and restart the daemon (`config reload` exits 4) |
| `Unsupported` (`agent_disabled`) | the launch agent is disabled and `daemon start` is human-only. Ask the human to open GIT STRATA to finish the update. Never run `launchctl`. |

The full closed set of codes: Conflict, HeadMoved, Dirty, Busy, NoSuchPath,
NoSuchBranch, NoSuchCommit, NoCommit, NoMergeBase, IsDirectory, NotDirectory,
NotFile, Binary, NotText, NoMatch, AmbiguousMatch, Exists, NotEmpty,
NameTaken, ReservedName, ReadOnly, TooLarge, InvalidInput, NoSuchSession,
NoSuchRepo, NoSuchCheckpoint, NoSuchProposal, NoSuchView, NotConfirmed,
NotTty, OpenFiles, CrossVolume, Drift, CheckFailed, CheckMutates,
PushRefused, Unknown, Unsupported, Corrupt, PortInUse.

## Health check (`doctor`)

`git-strata doctor` looks at everything a session depends on and says what is
wrong and what to do next. It only reads: it never starts the daemon, fetches,
runs `gc`, repairs or publishes. It also works while the daemon is down or the
store cannot be opened. Its read-only `skill/sync` check warns about a
different installed skill, unreadable state or a recorded automatic update failure.

```sh
git-strata doctor                      # what did not pass, the worst first
git-strata doctor --session PROJ-123   # one session and its repos
git-strata doctor --repo tool --json   # every check and the whole timing record
```

```json
{"healthy":false,"summary":{"fail":0,"pass":20,"unchecked":0,"warn":1},
 "scope":{"repo":null,"session":null},
 "checks":[{"object":"workspace:s-tjdtxvly/tool","check":"sync","status":"warn","reason":"behind_main",
   "evidence":{"as_of":"2026-12-21T22:09:09Z","commits":2},
   "next":{"by":"session_agent","run":"cd ~ && git-strata sync --session s-tjdtxvly --repo tool","note":"merges main into the workspace; …"}}],
 "omitted":0,
 "timing":{"available":true,"window_s":600,"truncated":false,
   "slowest":[{"method":"new","repo":"tool","session":null,"elapsed_ms":1864,"longest":{"stage":"git_op","total_ms":1051}}]},
 "elapsed_ms":317}
```

- `status` is `pass`, `warn` (something waits for someone), `fail` (something is
  broken) or `unchecked`. An unchecked item was not looked at and is never a
  pass: `blocked_by` names the check in the way, or `timeout_ms` is the time it
  had. `healthy` means every check passed, so it is also false while a session
  that nobody uses is behind main (`session_idle`), which is no fault. The
  envelope's `ok` only says that doctor itself ran.
- `next.by` says who runs `next.run`: `agent`, any agent; `session_agent`, only
  the agent that works in the session it names, because it changes that session;
  `human`, you. `run` is null when no command does it; `note` then says what to
  do.
- `evidence` never quotes a file. The home directory is shown as `~`, and of a
  URL or an ssh remote only the host is left.
- Without `--json` at most 20 checks are listed and `omitted` counts the rest.
  Sessions that are behind main because nobody uses them (`session_idle`) come last.
  `--timeout SECS` is the time for all checks (default 30, 0 unlimited); one
  object gets at most a third of it, so a hanging disk or daemon does not stop
  the rest.

| Object | Checks | A finding means |
| --- | --- | --- |
| `config` | `readable` | `config.toml` is missing or invalid, or you may not read it |
| `daemon` | `running`, `version`, `capabilities`, `accepting`, `config`, `warnings` | the daemon is down, older or newer than the CLI, draining, works from another `config.toml`, or warns about something |
| `memory` | `root` | I check local permissions, format and backlog even offline. I check `memory.read.v1` under `daemon/capabilities` when the daemon answers. |
| `store` | `open`, `sessions`, `publishes`, `proposals`, and without `--session` / `--repo` also `integrity` and `leftovers` | the store is missing, it or a list in it cannot be read, or a removed session left its directory |
| `publish:N` | `finished` | a publish was interrupted or its outcome is unknown |
| `proposal:N` | `decided` | a dependency proposal waits for approval, or its install failed or does not begin |
| `repo:R` | `checkout`, `fetch`, `chain`, `checkout_commits` | I check for an unreadable checkout, failed fetch, unpushed chain or local commits outside the chain |
| `repo:R` | `memory` | I check the current edition and leftover staging only with `--repo` or for tracked repos of an active `--session`. I leave any damage for owner inspection. |
| `session:S` | `state`, `leftovers` | a session was left half created or half removed, or a failed `add` left files in it |
| `workspace:S/R` | `files`, `deps`, `sync`, `trees` | the workspace is incomplete, its dependencies drifted, it is behind main, waits for a push or has conflicts, or an earlier move or restore left a tree |

Only open publishes and proposals are listed one by one. What
`publish --dry-run` shows is computed when it is asked for and never stored. A
[strict plan](#strict-publish-plans) is stored but not listed here:
`git-strata publish status PLAN_ID` shows it. Its publishes are listed like any
other while they are open.

`timing` shows where the daemon's operations of the last 10 minutes spent their
time: `lock_wait`, `scan`, `clone`, `hash`, `store_tx`, `check` and `git_op`.
Stages nest (a scan includes the hashing it does), so they do not add up to
`elapsed_ms`. The daemon keeps the totals since it started and its last 50
operations of 100 ms or more, in memory only. With `--session` or `--repo` only
the operations that name it are listed; the counts and totals are of all work.

## Disk usage (`du`)

`git-strata du` reports the data root's size from the daemon's cache in about
a second; `git-strata du --refresh` re-sizes everything in the background.
Poll `du` until `data.scan.running` is false; then `data.scan.last_full.started`
at or after your request confirms the sweep. `running` stays true while a
refresh is owed, also while an update, restart or move holds the scan back
(`data.scan.paused` is true then). A cancel or a daemon restart ends the scan
without that sweep. Every figure carries `as_of`
(when its measurement finished) plus `stale` / `pending` / `unmeasured` unit counts.
Read-only; needs the daemon.

`data.scan` reports the background pass: `running` (a pass runs or a full
sweep is owed), `paused` (none runs now, yet a sweep is owed or units wait;
absent from daemons before 0.3.7, read it as false), `started`, `active` (units
being measured now), `done`, `queued`, `full`, `last_full`, `failed` (every
failed measurement) and `unresolved` (one `{unit, error, at}` per unit whose
last measurement failed, dropped once that unit is measured or confirmed gone;
a directory that cannot be read keeps the entries of the units under it). A
`--refresh` sweep counts a unit whose measurement fails as done with that error;
plain reads retry it 10 minutes after the failure, so a unit that always fails
never keeps `running` true.
`daemon status` carries `running`, `paused`, `active`, `queued`, `done`, `full` and
`unresolved_n` (the length of `unresolved`) as `data.scan`; both also carry
`measured_bytes` and `measured_files` (0.3.8+; absent from older daemons): the private
bytes (APFS private size, summed per file: blocks only one file owns; an extent shared by
clones counts nowhere, whether the other clone is in the same unit or another) and files
measured so far in the current progress interval, so a long first sweep shows a rising total
before any unit is done. 0.3.8 sent the allocated size in `measured_bytes`; later versions
send the private size under the same name and list the feature `du.measured_private`. The
desktop app shows the bytes only when the daemon lists that feature.

Groups: `store` (`db` = store.db + -wal/-shm, sized every call; `blobs`, `tmp`,
`trash`, `other`), `bases.repos.<repo>`, `deps.repos.<repo>`,
`sessions.list[]` (workspaces + shadow repos). Each has `logical` (file
lengths), `allocated` (blocks per file; a shared clone extent counts once per
file that has it), `private` (APFS private size: blocks only that file owns)
and `shared` = allocated - private.

Workers advertising `du.checkouts` also return `projects`: `projects.repos.<repo>`
is the repo's project checkout (the configured `path`, outside the data root),
measured with the same figures plus `path`, one entry per configured repo (a
repo not measured yet has `complete: false`, `pending: 1`, `as_of: null`);
`projects.all` sums them. Checkouts are not part of `total` or of any data-root
group. They are re-measured like a mutable unit (10 min) and stop for a drain
like every other unit.

Accuracy: a unit's real cost is between `private` and `allocated`. Two clones
of the same data both show the shared extent in `allocated` and neither in
`private`, so summing `private` undercounts data shared only between units
(e.g. a session and its base) and summing `allocated` overcounts it. APFS has
no public API for "bytes freed if I delete this tree". Snapshots (Time
Machine) can keep freed blocks; `du` does not see them. `exact: false` means
the volume gave no private size (`private` = `allocated`).

Savings: `savings.live` is logical - private of live sessions (what plain
copies would have cost on top). `savings.cumulative` sums sessions recorded at
`new`/`rm` since `since` (`<root>/daemon/du/sessions.jsonl`); sessions from
before are `unknown`.

Trash: `store.trash.eligible` = entries older than 1 h, with
`reclaim_min`..`reclaim_max` (private..allocated). `git-strata gc` deletes
them, except entries a session, workspace, deps staging, move intent,
alternates file or worktree link still names (reported as refused on
stderr). Before 2026-10-26 nothing emptied `store/trash`. In the desktop app,
**Run garbage collection** (the Storage window, or Trash in the daemon status)
uses the same age and reference checks. The daemon reserves the collection
against other GC requests, publishes and pushes, then checks for unknown
outcomes before moving anything. Conflicting requests get `Busy`. The
reservation ends when collection returns, before background deletion finishes.
The app needs `gc.purge` and `gc.guarded` to run a collection. With only
`gc.purge`, the preview and deletion progress remain available. The terminal
command does not request this guard. Never run it after an unknown outcome.

Only `--refresh` measures trash, and what it could not measure is tried again
after 10 minutes. What `rm` and `gc` put there keeps its size if that was still up
to date; any other entry counts as `unmeasured`, and every figure leaves it out,
`reclaim_min` and `reclaim_max` too. Trash sizes do not expire, so the `as_of` of
`total` and `store.all` ignores them. Daemons that do not list the feature
`du.trash_on_request` measure new trash on the next read and all of it again every
7 days.

Store-wide gc is opt-in: `git-strata gc --store --dry-run` reports what it
would reclaim (rows and checkpoints of sessions removed more than 30 days
ago, blobs only they reference, decided deps proposals, closed attempts,
publish plans that expired and records of snapshots that were released more than
30 days ago, store/tmp leftovers, old trash) and changes nothing;
`git-strata gc --store` does it and runs a budgeted
blob integrity scan. Nothing runs it automatically. Neither gc takes what an
unreleased [snapshot](#snapshots) keeps, the rows of its session included.
Afterwards the [history](#session-history) of the deleted sessions is gone.
Archived sessions keep their checkpoints but lose the recorded file contents.

### Archived sessions

The store keeps a record of every removed session: its checkpoints, moves and
publishes. So that the store does not grow with them, the daemon moves the
records of sessions removed more than 7 days ago into one file per month,
`<root>/store/archives/YYYY-MM.db`, and gives the freed space back to the disk.
It looks for work once an hour and archives up to 50 sessions at a time. A session
that a [snapshot](#snapshots) protects waits until the snapshot is released. The
`[store.archive]` table changes the times and limits or turns it off
([config](docs/config.md)).

```sh
git-strata archive stats                 # the files, their sizes and session counts
git-strata archive list --limit 20       # latest removal first
git-strata archive show s-k3q7xm2a       # one session, its checkpoints and publishes
git-strata archive run                   # a pass now instead of at the next hour
```

Archived records are only for looking up: a removed session cannot be restored,
archived or not. No command deletes them. `gc --store` removes the file contents
of sessions removed more than 30 days ago, archived or not, and leaves the
records. `archive run` lists in `failed` what it could not move; those sessions
stay in the store, and the next pass tries them again.

## Commands

Flags, defaults and `data` shapes:
[skills/git-strata/reference.md](skills/git-strata/reference.md). No flag skips
confirmation. Only the local skill updater accepts `--force`.

| Command | Human needed |
| --- | --- |
| `help [TOPIC \| COMMAND ...]` | no |
| `new [TICKET] [--ticket T] (--repo R... \| --repos A,B) [--no-seed-caches] [--timeout SECS] [--progress]` | no |
| `add --repo R... [--session S] [--timeout SECS] [--progress]` | no |
| `status [--session S \| --all] [--brief] [--timeout SECS] [--progress]` | no |
| `checkpoint (--tool-call [ID] \| -m MSG) [--session S] [--path P]...` | no |
| `restore CHECKPOINT [PATHS]... [--session S]` | no |
| `history list [--session S] [--repo R] [--reason REASON]... [--path P] [--limit N] [--cursor C]` | no |
| `history show CHECKPOINT [--session S] [--limit N] [--cursor C]` | no |
| `history diff (FROM TO \| CHECKPOINT --base) [--session S] [--path P]... [--max-files N] [--max-file-bytes B] [--max-text-bytes B] [--cursor C]` | no |
| `history export CHECKPOINT --to DIR --path P... [--session S]` | no |
| `memory path [--session S] [--repo R]` | no |
| `memory status [--session S] [--repo R]` | no |
| `memory query TEXT [--limit N] [--session S] [--repo R]` | no |
| `memory lint [--session S] [--repo R]` | no |
| `grep PATTERN [--session S \| --all]` | no |
| `files [GLOB] [--session S \| --all]` | no |
| `diff [--base \| --session S \| --between A B] [--repo R]` | no |
| `deps propose [--session S] [--repo R] [--switch] [--allow-cwd] [--allow-cwd-holders]` / `deps list [--repo R]` | no |
| `deps approve ID [--sessions S,S] [--allow-cwd] [--allow-cwd-holders]` | yes |
| `publish [--dry-run] --from S:PATH...` / `publish --assign FILE SESSION` | only when gated |
| `publish --prepare [--validate-group] --from S:PATH...` / `publish status PLAN_ID` | no |
| `publish --plan PLAN_ID` | only when gated |
| `push REPO` | only when gated |
| `sync [--session S] [--repo R]... [--check [--hook]] [--no-fetch] [--resolved PATH \| --keep PATH]... [--target HEAD --generation N] [--accept-diverged] [--allow-cwd] [--allow-cwd-holders] [--timeout SECS] [--progress]` | no (`--accept-diverged` only on the human's say-so) |
| `assign --file PATH --session S` | no |
| `snapshot create [--session S] [--strict] [--keep-days N] [--note TEXT]` / `snapshot list [--session S] [--all]` | no |
| `snapshot show ID` / `snapshot drop ID` | no |
| `fork --snapshot ID --ticket T [--no-seed-caches] [--timeout SECS] [--progress]` | no |
| `compare --parent S [--no-checks] [--timeout SECS] [--progress]` | no |
| `merge --from S --into S [--dry-run] [--allow-cwd] [--allow-cwd-holders]` | no |
| `mark --session S done\|active [--note TEXT] [--agent NAME]` | no |
| `rm --session S [--discard]` | `--discard` only |
| `gc` | no |
| `du [--refresh]` | no |
| `skill status [--json]` | no |
| `skill update [--force]` | no |
| `skill install [--agent AGENT]...` | no |
| `skill show [FILE]` | no |
| `skill auto-update on\|off` | no |
| `doctor [--session S] [--repo R] [--json] [--timeout SECS]` | no |
| `daemon start \| stop \| status` | no |
| `resolve --session S --repo R (--abandon \| --accept)` | yes |
| `chain --repo R (--accept-origin replay\|drop \| --restore)` | yes |
| `config reload` | no |
| `config relax REPO` | yes |
| `handoff init [--session S] [--flow NAME] [--ticket TEXT] [--keep-days N] [--json]` | no |
| `handoff path [--run RUN_ID] [--session S] [--step NAME \| --review ROUND:SCOPE] [--file FILE] [--create] [--plain \| --json]` | no |
| `handoff verdict [--run RUN_ID] (--step NAME \| --review ROUND:SCOPE) [--status STATUS ... \| --from-file PATH] [--json]` (all fields: `handoff verdict --help`) | no |
| `handoff prune [--run RUN_ID] [--older-than DAYS] [--keep N] [--dry-run] [--json]` | no |
| `webhook emit --event EVENT [--hook NAME]... [--event-id ID] [--run RUN_ID] [--verdict-file PATH] [--sync] [--dry-run]` (all fields: `webhook emit --help`) | no |
| `webhook test NAME` | no |
| `flow run NAME [--session S] [--repo R] [--branch B] [--var K=V]... [--skip STEP]... [--detach] [--queue] [--settle-secs N] [--wait-pid PID] [--dry-run]` / `flow run NAME --resume RUN_ID` | no (a gated step stops the run at `waiting_human` for the human) |
| `flow resume RUN_ID [--rerun STEP \| --skip STEP \| --abort]` | no |
| `flow cancel RUN_ID` | no |
| `flow status [RUN_ID \| --session S \| --all]` | no |
| `archive stats` / `archive list [--limit N] [--offset N] [--repo R]` / `archive show SESSION_ID` / `archive run [--retention-secs S] [--max-sessions N] [--no-compact]` | no |
| `session ports [--session S] [--repo R] [--all] [--check] [--reassign]` | no |
| `session exec [--session S] [--repo R] [--tauri] [--no-check] -- CMD...` | no |

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or
[MIT license](LICENSE-MIT) at your option. Contributions are dual licensed
the same way unless stated otherwise.
