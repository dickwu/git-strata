<!-- Fragment for the first app-only release. Merge it into docs/release-notes/v<version>.md at the
     release cut: the updater feed takes the opening paragraph of that file as its notes. -->

This release stops shipping a standalone CLI tarball and no longer updates the `dickwu/tap/git-strata` Homebrew formula. Install or upgrade the app with `brew install --cask dickwu/tap/git-strata-desktop` (or the in-app updater). The cask now links `git-strata` and `git-stratad` from `GIT STRATA.app` onto your PATH. If you installed the formula, replace it after the LaunchAgent already runs the bundled daemon; leaving it installed keeps the command-line tools at 0.3.3 while the app moves on.

## Replace the formula

1. The Daemon panel must show that the LaunchAgent runs the daemon from the app. If it still runs the formula's, choose **Move the daemon into the app** first.
2. Keep agents idle, then choose **Replace Homebrew command links** in the Daemon panel, or run:

   ```sh
   brew uninstall dickwu/tap/git-strata   # keep ~/Library/LaunchAgents/com.gwd.git-stratad.plist
   brew reinstall --cask dickwu/tap/git-strata-desktop   # or: Install command-line tool in the app
   git-strata --version                   # matches the app
   npx skills update git-strata -g
   ```

   Do not link first and uninstall second: `brew uninstall` deletes `git-strata` and `git-stratad` from `bin` by receipt, even when they point at the app.

## Headless installs

There is no CLI-only package any more. Install the cask, write the LaunchAgent from the bundled binary and start the daemon as the README's CLI-only section shows.

## The frozen formula

`dickwu/tap/git-strata` stays at 0.3.3 with a deprecation notice and the cask as its replacement. It will be disabled about six months after this release. Existing installs keep working, and `brew uninstall` still removes them. No automatic migration runs, because unlinking the formula under a running LaunchAgent would leave it without a binary.
