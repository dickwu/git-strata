# Dev servers and `tauri dev`: per-session ports

Every session workspace gets its own block of 4 ports (a lease), so two
sessions can run `tauri dev` (or any dev server) at the same time. The main
checkout has no lease and keeps the project's default ports. Never change
ports by editing committed files (`tauri.conf.json`, `package.json`,
`next.config.*`, `.env`); start the server through git-strata instead:

```bash
cd <your workspace>                     # data.manifest.repos.<repo>.path
git-strata session ports                # read the lease: data.leases[0].ports / .env
git-strata session exec -- bun run dev  # any server that reads $PORT (Next.js does)
git-strata session exec -- sh -c 'vite --port "$PORT" --strictPort'
git-strata session exec --tauri -- bun run tauri dev
```

- `exec` runs the command in place of itself (its output, its exit code)
  in exactly one workspace (`--repo R` when the session has several) with:
  `PORT` = `STRATA_DEV_PORT` (web), `STRATA_CONNECTOR_PORT`,
  `STRATA_CONNECTOR_MCP_PORT`, `STRATA_AUX_PORT`, `STRATA_SESSION`,
  `STRATA_REPO`, `TAURI_CONNECTOR_PROJECT` (the Tauri app dir) and
  `STRATA_TAURI_DEV_CONFIG`. Child processes (e.g. Tauri's
  `beforeDevCommand`) inherit them.
- `--tauri` adds `--config $STRATA_TAURI_DEV_CONFIG` to `tauri dev`, which
  points `build.devUrl` at `http://localhost:$PORT`. The frontend dev server
  must then listen on `$PORT`. It understands `tauri dev`, `cargo tauri dev`,
  `npx|bunx|pnpx tauri dev`, `pnpm exec tauri dev`, and `bun|pnpm|yarn|npm
  run <script>` when that script is literally `tauri dev ...` (or the bare
  `tauri` CLI, with `dev` right after the script name: `bun run tauri dev`,
  `npm run tauri -- dev`). Always write `run`: `bun <script>` without it is
  refused, since the package manager may run its own command of that name.
  Options that pick another package (`--prefix`, `--filter`, `-w`,
  `--workspace`, `--cwd`, ...) and, for npm, any option before its `--` are
  refused. Anything else is `InvalidInput` `tauri_launcher`; use the form in
  `detail.fix`:
  `git-strata session exec -- sh -c 'tauri dev --config "$STRATA_TAURI_DEV_CONFIG"'`.
- Before starting, `exec` checks the lease's ports (`--no-check` skips it;
  `session ports --check` only reports):
  - `PortInUse` `already_running`: a process of this workspace already
    listens. Reuse it; stop it only if you started it.
  - `PortInUse` `foreign`: something else holds a port. Nothing moves on its
    own: run `detail.fix` (`git-strata session ports --reassign --session S
    --repo R`) for your own session, then `exec` again. Never kill a process
    you did not start.
  - `Busy` `port_unidentified` / `port_probe_error`: retry shortly.
- A workspace without a lease yet (e.g. one created before this feature)
  gets one from the daemon on first `ports` / `exec`; an existing lease works
  without the daemon. `Busy` `daemon_down` from `ports` / `exec`: report it
  to the human; do not start the daemon yourself. `Busy` `ports_exhausted`
  (`ports` shows the workspace with `"ports": null`): no free block; tell the
  human. `Busy` `lease_changed` (`--reassign`): another caller moved the
  lease since your check; run `session ports --check` again and decide
  afresh. `Unsupported` `daemon_too_old`: the running daemon predates leases;
  tell the human (install the matching git-strata and restart the daemon).
  `Unsupported` `no_policy`: the daemon has no port-allocation policy
  installed (not about `[dev_ports]`, which is optional); tell the human.
- `exec` from another session's workspace is `InvalidInput` `cwd_mismatch`;
  from outside every workspace it runs at the workspace root. A command it
  cannot find is `NoSuchPath`.

## Target the session's Tauri app

Run `git-strata session ports` from the app directory inside the session.
`exec` sets `TAURI_CONNECTOR_PROJECT` to the nearest `tauri_app_root` or,
if none is found, the workspace root. For a nested app, check that the
reported root is the app you intend to drive. Map the ports explicitly
when launching a script that enables the connector.

```bash
git-strata session exec -- sh -c 'TAURI_CONNECTOR_PORT=$STRATA_CONNECTOR_PORT \
  TAURI_CONNECTOR_MCP_PORT=$STRATA_CONNECTOR_MCP_PORT \
  TAURI_CONNECTOR_BRIDGE_PORT=$STRATA_AUX_PORT \
  exec bun run tauri:dev --config "$STRATA_TAURI_DEV_CONFIG"'
```

An exact builder port wins over the exact environment variable, then
come environment and builder ranges and the defaults. A busy exact port
leaves the app running without the connector. Check the fresh record's
`startup_error`, PID, executable, project root and ports before acting.
Look for `.connector.json` or `.connector-<pid>.json` under `target/`,
or in the app's data directory under `.tauri-connector/` for a build
outside `target/`. `new` and `add` strip both record formats from cloned
`target/` caches, including their `debug/` and `release/` directories.

With 0.18, another checkout or nested app can give `project_mismatch`
even when only one instance runs. A separate shell or existing MCP server
does not inherit the launcher's environment. From the same app directory,
use the leased WebSocket port after verifying it. Skip the busy-port
check only for the client.

```bash
git-strata session exec --no-check -- sh -c 'exec tauri-connector --port "$STRATA_CONNECTOR_PORT" snapshot -i'
```

From another directory, pass both `--project` with the absolute app root
and `--port` with the verified WebSocket port. Avoid `--any-app` and
default ports shared by other sessions. For embedded MCP, point the
`url` at `http://127.0.0.1:<connector_mcp>/mcp` using the actual MCP
port. Each `.mcp.json` entry with a `url` needs `"type": "http"`.

- Read refs from the latest interactive snapshot. Take another snapshot
  after the page changes and check the intended result.
- A missing target, failed page action or timed-out wait exits 1. Invalid
  argument values generally exit 2. Check for `not_actionable` on a hidden
  or disabled button and `postcondition_failed` when a selection reverts.
  Inspect the page before retrying a possible write.
- Enter can submit a form or activate a focused control. Space can toggle
  a checkbox or click a button. Use one activation per intended action.
- Treat `ipc_not_allowed` as a Tauri permission denial. Check the target
  window and its capabilities. Earlier steps in a script may have run.
