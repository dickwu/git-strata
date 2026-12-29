# Releasing git-strata

Releases are built by `.github/workflows/release.yml` on the self-hosted Apple
silicon runner `dsgnmac2`, falling back to GitHub's `macos-15` (see
[Build runner](#build-runner)), and installed with Homebrew from the existing tap
[dickwu/homebrew-tap](https://github.com/dickwu/homebrew-tap):

```sh
brew install --cask dickwu/tap/git-strata-desktop  # GIT STRATA.app (DMG) with git-strata and git-stratad linked onto PATH
```

The release is app-only. `GIT STRATA.app` carries `git-strata` and `git-stratad`,
and the cask's `binary` stanzas link them into `$(brew --prefix)/bin`. There is no
standalone CLI tarball and CI no longer touches `Formula/git-strata.rb`: see
[Frozen formula](#frozen-formula).

Only arm64 (Apple silicon), macOS 13+.

## Artifacts on each GitHub Release

| File | Contents | Used by |
|------|----------|---------|
| `Git-Strata_<v>_arm64.dmg` | `GIT STRATA.app` (with its own copies of both binaries) | `Casks/git-strata-desktop.rb` |
| `Git-Strata_<v>_arm64.app.tar.gz` | Signed app bundle with both binaries and `Contents/Resources/config.toml` | In-app updater |
| `Git-Strata_<v>_arm64.app.tar.gz.sig` | Tauri signature over the updater archive, bound to the release version | In-app updater |
| `latest.json` | Arm64 update feed with the release URL, signature, notes and advisory store schema | In-app updater |
| `*.sha256`, `SHA256SUMS.txt` | The DMG checksum and an aggregate covering the DMG and the updater files | Checking downloads |
| `signing-kind.txt` | The distribution signing kind: `developer-id-notarized`, `developer-id`, `self-signed` or `adhoc` (from 0.3.19) | The tap update, to decide whether the cask shows the quarantine hint |

Binaries are signed with the identifiers `io.github.dickwu.git-strata.cli` and
`io.github.dickwu.git-strata.daemon` inside the app. `scripts/release/check-release-artifacts.sh`
fails the build if a standalone CLI artifact appears in `dist/`.
The assembly script reads the compiled release metadata from
`cargo run --locked -p strata-types --example print-release-meta` and writes
`GitStrataStoreSchema` and `GitStrataDowngradeFloor` into the app's signed
`Info.plist`. The updater feed takes its advisory schema from that bundle and
sets `min_updatable_from` to `0.3.6`, the first release whose in-app updater can download an update (0.3.3 to 0.3.5 hang at "Downloading"). It also sets `manual_reason`, one plain-text sentence that an app below the floor shows in its by-hand update dialog (0.3.7 and later show it; 0.3.6 and older ignore it). Change both together when the floor moves. The wire compatibility floor is still 0.3.3.

## Signing modes

Official release tags require a stable signing identity. On dickwu/git-strata I
sign them with my Developer ID certificate (team `576B5B7T4U`) and notarize them
with an App Store Connect API key; this is the default from 0.3.19. The
self-signed identity (`STRATA_CODESIGN_*`) is the fallback when no Developer ID
`.p12` is configured. Forks and dry runs can use ad-hoc signing when neither
identity is available.

| Mode | Secrets | Gatekeeper (cask app) | TCC grants (e.g. removable volume) |
|------|---------|----------------------|------------------------------------|
| `developer-id` + notarized | `APPLE_DEVELOPER_ID_P12`, `APPLE_DEVELOPER_ID_P12_PASSWORD`, `APPLE_API_KEY` (key id), `APPLE_API_ISSUER`, `APPLE_API_KEY_P8` (the `.p8` key as PEM text) (variable `APPLE_DEVELOPER_ID_CERT_SHA1` optional) | opens normally, with the DMG and updater bundle stapled | app: stable (DR = Apple anchor + team + identifier) |
| `developer-id`, not notarized | the two P12 secrets only | blocked on first open; Open Anyway | app: stable |
| `self-signed` | `STRATA_CODESIGN_P12`, `STRATA_CODESIGN_P12_PASSWORD` (variable `STRATA_CODESIGN_CERT_SHA1` optional; see `apps/desktop/scripts/make-signing-identity.sh`) | blocked on first open; Open Anyway | app: stable (DR = identifier + certificate) |
| `adhoc` (forks and dry runs) | none | blocked on first open; Open Anyway | **reset by every upgrade** (DR = cdhash) |

The Developer ID `.p12` should hold one identity plus the Apple intermediate
certificate (or pin it with `APPLE_DEVELOPER_ID_CERT_SHA1`); `import-identity.sh`
uses the first identity it finds, adds the throwaway keychain to the user search
list so `codesign` can see it, and `import-identity.sh --restore` puts the original
list back after signing (including when a later step fails).

For an official tag push I rebuild the CLI and daemon with `cargo build
--frozen` after the identity import. I supply the selected certificate's
public fingerprint as `STRATA_SKILL_RELEASE_CERT` to that build and check
that both binaries contain it. I keep the private key and password out of
the build environment. The [skill updater](modules/daemon.md#bundled-agent-skill)
checks both the app and executable against the embedded certificate before
writing automatically. Local builds, forks and manual dry runs still embed
the skill and support explicit updates.

Notarization uses `xcrun notarytool submit --key ... --key-id "$APPLE_API_KEY"
--issuer "$APPLE_API_ISSUER"`. The workflow writes `APPLE_API_KEY_P8` to
`$RUNNER_TEMP/AuthKey_<key id>.p8` (mode 0600) for that step only, deletes it at
the end of the step, and the final `always()` cleanup removes it again if the job
was interrupted. If notarization is not `Accepted`, the workflow prints
`notarytool log` for the submission and fails. On a dickwu/git-strata tag push, a
Developer ID build with any of the three API key secrets missing fails instead of
shipping signed but not notarized; a `workflow_dispatch` run or a fork only warns
and skips notarization.

After notarizing and stapling, the workflow checks the result and fails the job
if any check fails: `spctl -a -vv -t exec` on the app, `xcrun stapler validate`
on the DMG and on the app, and `codesign -dv --verbose=2` on the app, which must
show `TeamIdentifier=576B5B7T4U` and a `Developer ID Application` authority. It
then writes the distribution signing kind to `dist/signing-kind.txt`.

What this means:

- **Formula (history, 0.3.3 and earlier).** Homebrew downloaded the CLI tarball
  with curl and did not set the quarantine attribute, so Gatekeeper did not check
  those binaries. The CLI now ships only inside the app, so notarization of the
  DMG covers it.
- **Cask (app).** Homebrew quarantines cask downloads. A notarized Developer ID
  build opens normally, so I leave the first-open hint out of its cask caveats
  and release notes. Without a notarized Developer ID build (self-signed,
  ad-hoc, or Developer ID that was not notarized), macOS refuses the first open;
  allow it once in System Settings > Privacy & Security > Open Anyway, or, if it
  is not listed, run
  `sudo xattr -dr com.apple.quarantine "/Applications/GIT STRATA.app"`. For
  those builds the cask's caveats print the same hint; the cask does not strip
  the attribute itself. (`--no-quarantine` is no longer supported by Homebrew.)
  `scripts/release/render-tap.sh` decides from `STRATA_CASK_SIGNING`: the
  `update-tap` job in `release.yml` passes the build job's distribution kind,
  and `homebrew.yml` (reruns) reads `signing-kind.txt` from the release. A
  release without that file, or any kind other than `developer-id-notarized`,
  keeps the hint. Checked on a
  Mac with dickwu/tap formulas installed: their binaries carry
  `com.apple.provenance` only, while the r2 cask app carries
  `com.apple.quarantine`.
- **TCC.** macOS keys privacy grants (for example access to a removable or
  external volume holding repos) to the binary's designated requirement. An
  ad-hoc DR is the cdhash, which changes with every build, so after each
  `brew upgrade` macOS asks again. A self-signed or Developer ID identity keeps
  the app's grant (TCC keys a bundle by its id) across upgrades as long as the
  same certificate signs every release. The formula's `git-stratad` is a bare
  binary that launchd runs from the versioned Cellar path behind the `opt`
  symlink; TCC may key it by that path, so expect the prompt again after a
  formula upgrade in every mode until a real upgrade shows otherwise.
  Development builds (`scripts/dev-install.sh`) use the identifiers
  `com.gwd.git-strata(d)`, release builds `io.github.dickwu.git-strata.cli` /
  `.daemon`: their grants are never shared.
- **Touch ID (confirmations).** The daemon's confirmations use
  LocalAuthentication (`LAContext`, device-owner authentication) with no
  keychain items, so Touch ID and the password fallback work the same in every
  signing mode; nothing is bound to the code identity and nothing needs
  re-approval after an upgrade. The prompt names the requesting process.
- **Changing modes later** (for example ad-hoc to Developer ID) changes the DR
  once: expect one more TCC prompt on the first upgrade after the switch.

## Updater signing key

Updater signing runs only in the GitHub Actions release workflow. Configure
the repository secrets `TAURI_SIGNING_PRIVATE_KEY` and
`TAURI_SIGNING_PRIVATE_KEY_PASSWORD`. The matching public key belongs in
`plugins.updater.pubkey` in `apps/desktop/src-tauri/tauri.conf.json`
(current Minisign key ID `42527D19B72BC853`). The app requires a version-bound
signature. Local builds keep `createUpdaterArtifacts: false`. Keep a
separate encrypted offline copy of the updater private key. Losing the key
requires a manual update for apps that trust it.

Tag pushes to `dickwu/git-strata` require both secrets before the build starts.
Forks and `workflow_dispatch` dry runs can skip updater artifacts when either
secret is absent. The updater test runs in those builds with disposable
credentials. The release workflow signs with
`tauri signer sign --app-version <version>`. Before generating `latest.json`,
it verifies the archive signature against the app's configured updater public
key and checks the signed version. It extracts the archive using the updater's
bundle layout, verifies the macOS code signature and compatibility metadata,
and checks the bundled daemon's version.

## First updater release (0.3.0)

Before tagging 0.3.0, pass all three manual gates using 0.3.0's own signed
CI artifacts. Use a signed `workflow_dispatch` build (or a throwaway tag on a
fork). Tagging publishes the GitHub Release and makes the in-app update live.
Run the gates on a GitHub macOS runner or in a spare macOS user account
with the test bundle outside `/Applications`.

- **G1** exercises the updater plugin's swap of the signed app bundle with its
  nested binaries, then confirms the app relaunches.
- **G2** checks quarantine, Open Anyway and App Management for the bundled
  daemon when launched by launchd and for an app replacing its own bundle.
- **G3** exercises exit-75 respawn of the bundled daemon under a throwaway
  launchd label and checks for repeated codesign kills. Verify that a disabled
  loaded job stays stopped after a nonzero exit and that disabling it also
  cancels a respawn pending in launchd's throttle. Verify that launchd refuses
  `kickstart` for the disabled loaded job. A disabled-job respawn blocks the
  release until validated replacements exist for all dependent fences.

## Build runner

The macOS `build` job of `release.yml` runs on the self-hosted runner
`dsgnmac2` (labels `self-hosted`, `macOS`, `ARM64`, `dsgnmac2`). The `publish`
and `update-tap` jobs stay on `ubuntu-latest`. No other workflow (CI, desktop
pack, wire contract) uses the self-hosted runner, and pull requests never do.

A small `pick-runner` job on `ubuntu-latest` chooses the runner:

1. A manual run (`workflow_dispatch`) has a `runner` input: `auto`,
   `self-hosted` or `github-hosted`. `auto` goes to rule 2.
2. The repository variable `RELEASE_RUNNER` (`self-hosted` or
   `github-hosted`). Unset means `self-hosted`.
3. If the secret `RELEASE_RUNNER_STATUS_TOKEN` is set (a fine-grained token for
   this repository with **Administration: read**, which lists runners), a
   `self-hosted` pick checks that `dsgnmac2` is online and otherwise builds on
   `macos-15`. Without the secret, a tag build waits in the queue while
   `dsgnmac2` is offline.

Forks always build on `macos-15`.

To build on GitHub's machines while `dsgnmac2` is down:

```sh
gh variable set RELEASE_RUNNER --body github-hosted -R dickwu/git-strata
gh run cancel <run-id> -R dickwu/git-strata  # the tag build waiting for dsgnmac2
gh run rerun <run-id> -R dickwu/git-strata
gh variable delete RELEASE_RUNNER -R dickwu/git-strata   # back to self-hosted
```

For a one-off manual build: `gh workflow run release.yml -f runner=github-hosted`.

### The runner on dsgnmac2

| What | Where |
|------|-------|
| Runner install | `/Volumes/GWD/actions-runner/git-strata` |
| Work dir (checkouts, `target/`, `_temp`) | `/Volumes/GWD/actions-runner/git-strata/_work` |
| Caches (`CARGO_HOME`, `RUSTUP_HOME`, tool cache, `TMPDIR`, bun and npm caches) | `/Volumes/GWD/actions-runner/cache` |
| Job guard hooks | `/Volumes/GWD/actions-runner/hooks` |
| Service | LaunchAgent `actions.runner.dickwu-git-strata.dsgnmac2` (user `gwddeveloper`) |
| Logs | `~/Library/Logs/actions.runner.dickwu-git-strata.dsgnmac2/`, `_diag/` |

The runner's `.env` points every cache at `/Volumes/GWD` so builds do not fill
the system disk. Rust comes from its own rustup under the cache dir, and
setup-bun installs into the job temp dir, so a release build never changes the
user's own `~/.cargo`, `~/.rustup` or `~/.bun`. `CARGO_TARGET_DIR` is not set:
the workflow reads `target/` inside the checkout, which is already on
`/Volumes/GWD`.

The LaunchAgent starts the runner's bundled `node` directly (not `runsvc.sh`),
because macOS asks for access to the external volume per program. That `node`
needs the Removable Volumes permission (System Settings > Privacy & Security >
Files and Folders). Without it the service hangs at start and the runner stays
offline.

Signing on a persistent machine: `import-identity.sh` creates a throwaway
keychain in `$RUNNER_TEMP`, adds it to the user search list and never writes the
login keychain. The restore step and a final `always()` cleanup step remove it
from the search list and delete it. A preflight step drops one left by a job that
was killed, and refuses to build with less than 80 GB free on the work volume.

The runner's job-started hook (`ACTIONS_RUNNER_HOOK_JOB_STARTED`) runs on the
host before any step. It fails every job that is not `release.yml` in
`dickwu/git-strata` on a `v*` tag push or a `workflow_dispatch`. A pull request
from a fork that edits a workflow to use the `self-hosted` label is refused
there, before its code is checked out. Keep the repository setting
**Require approval for all external contributors** as a second guard.

launchd sets `TMPDIR` to the per-user temp dir on the system disk, and a
`TMPDIR` in the runner's `.env` does not replace it. The LaunchAgent therefore
sets `TMPDIR=/Volumes/GWD/actions-runner/cache/tmp/` in its own
`EnvironmentVariables`, so `mktemp` in release steps writes to `/Volumes/GWD`.

Service commands (run in `/Volumes/GWD/actions-runner/git-strata`):
`./svc.sh status`, `./svc.sh stop`, `./svc.sh start`. `./svc.sh install`
rewrites the LaunchAgent to `runsvc.sh`. After a reinstall, point
`ProgramArguments` at `externals/node24/bin/node bin/RunnerService.js` again
and add `PATH` (from `.path`) and `TMPDIR` to `EnvironmentVariables`.

## Release steps

1. Bump the version in every crate's `Cargo.toml`, `apps/desktop/src-tauri/Cargo.toml`,
   `apps/desktop/src-tauri/tauri.conf.json` and `apps/desktop/package.json`. Refresh the
   lock files and merge to `main`. The workflow checks the tag against `git-strata`,
   `strata-daemon` and `tauri.conf.json`. Assembly checks `strata-types` against
   the app. Check every other version field during the bump.

   Update `strata_types::STORE_SCHEMA` when the store schema changes. If the
   store, pins or config format changes, check that `strata_types::DOWNGRADE_FLOOR`
   names the oldest release that can read the files this release writes.
2. Optional dry run: Actions > Release > Run workflow on `main`. It builds,
   signs and uploads the files as a workflow artifact. Configure both updater
   signing secrets to exercise updater signing in the dry run.
3. Tag and push:

   ```sh
   git tag -a v0.1.0 -m "git-strata 0.1.0" <commit on main>
   git push origin v0.1.0
   ```

   The workflow builds, signs (and, for Developer ID, notarizes with the App
   Store Connect API key and verifies the result), publishes a
   GitHub Release (not a draft) with the DMG, updater archive, signature,
   manifest and checksums (no CLI tarball), and then updates the cask in the
   Homebrew tap.
   Publishing moves `releases/latest` and makes the in-app update live
   immediately, so finish the [first updater release gates](#first-updater-release-030)
   on a `workflow_dispatch` build before tagging 0.3.0.

   A release published with `GITHUB_TOKEN` does not trigger other workflows, so
   the `update-tap` job in `.github/workflows/release.yml` downloads the public
   DMG, computes its sha256, renders `Casks/git-strata-desktop.rb` from
   `packaging/homebrew/git-strata-desktop.rb.in` (`scripts/release/render-tap.sh`,
   which writes the cask only) and PUTs it to dickwu/homebrew-tap with
   `gh api` (updating with the existing blob sha, or creating the file). The job
   refuses to write any other tap path. It
   needs the repository secret **`HOMEBREW_TAP_TOKEN`**: a token with contents
   write access to dickwu/homebrew-tap. Tags with a pre-release suffix (for example `v0.3.0-rc.1`)
   do not update the tap. `.github/workflows/homebrew.yml`
   remains to rerun the same update: Actions > Update Homebrew tap > Run
   workflow with `tag` = `v0.1.0`, or `gh workflow run homebrew.yml -f tag=v0.1.0`.
   It updates the cask only, and only for tags released app-only.

4. Check that the published release contains `latest.json`, its matching archive
   and signature, and the checksums for all three. Confirm the manifest version
   and URLs point to this tag, that the release has no CLI tarball, and that the
   `update-tap` job on the Release workflow run committed the cask only. The updater feed takes its notes
   from the opening paragraph of `docs/release-notes/v<version>.md`. Official
   tag builds warn if that paragraph is missing. To put the notes file above the
   generated notes:

   `{ cat docs/release-notes/vX.Y.Z.md; echo; gh release view vX.Y.Z --json body -q .body; } > /tmp/notes.md && gh release edit vX.Y.Z --notes-file /tmp/notes.md`

   Do not update the tap by hand. If `update-tap` fails after the GitHub
   Release is public, rerun it with the dispatch command above.

5. Check: `brew update && brew info --cask dickwu/tap/git-strata-desktop` shows
   the new version and the two `binary` links. `brew info dickwu/tap/git-strata`
   must still show the frozen 0.3.3 and the deprecation notice until the formula
   is disabled.

The release must be public: Homebrew downloads the DMG anonymously.

## Frozen formula

The last release with a standalone CLI tarball is 0.3.3. Its `Formula/git-strata.rb`
in dickwu/homebrew-tap stays at that url and sha256 for good, with `deprecate!` and
`replacement_cask: "dickwu/tap/git-strata-desktop"`. The reviewed file is
`packaging/homebrew/git-strata.rb.frozen` (placeholders for the 0.3.3 sha256 and the
deprecation date). Do not update the formula by hand on later releases either, and
do not add a `tap_migrations.json`: a migration would unlink the formula under a
running LaunchAgent. Rules:

1. Commit the frozen formula and the updated tap README in the tap on the day of the
   first app-only release, before or with that release's cask commit.
2. About six months after the deprecation date, change `deprecate!` to `disable!` (same
   arguments) in a commit of its own. Remove the file only later, after checking that
   no workflow writes the path.
3. CI never writes `Formula/git-strata.rb`: `render-tap.sh` renders the cask only, and
   the tap job refuses any other path. A rerun of `homebrew.yml` on an older tag fails,
   by design, instead of overwriting the frozen formula.
