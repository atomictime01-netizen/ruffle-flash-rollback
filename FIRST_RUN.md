# First contributor walkthrough

Try this in a new folder without copying any local files. Start at [the root README](README.md). Use a normal user account. On Windows, if you install `rustup`, Visual Studio C++ Build Tools, or JDK 17 during setup, open a fresh terminal (or refresh `PATH`) before continuing. The network test and Rally Lights are separate exercises. Neither needs a game download.

## 1. Verify the network fixture

Follow the root setup and run `python check.py`. Expect 26 Node tests, 27 browser cases and six groups of 12 paired timing trials. A PASS for malformed packets or disconnects means the expected failure was handled. Record the first error if a command fails. Compare behavior before comparing performance across machines.

## 2. Verify the Flash runtime

Follow [the engine guide](engine/README.md) from the same repository root. The browser audit prints eight lines with 120 matched frames and two successful control checks. Launch the game, press Play, move both paddles and pause. Closing the tab leaves the local server running until Ctrl+C.

## 3. Try a first change

Change one paddle color in engine/demo/Rally.as. Rebuild with `python engine/build_engine.py`, rerun the demo tests and confirm the color changed. Undo your own edit. Rebuild once more and verify `git status --short` is empty (if testing from a ZIP archive instead of `git clone`, compare against an unedited copy instead). If something was already modified, preserve that work.

## 4. Report what happened

Send the maintainer the following notes privately while this is a preview. Remove usernames, personal paths, credentials and network details. For security issues follow [SECURITY.md](SECURITY.md).

- Revision and operating system
- Tool versions and whether anything was already installed
- First command that needed help, or none
- Network tests, Flash tests and keyboard controls, each marked pass, fail or skipped
- Time to first playable frame and anything unclear
- Whether the small change worked and the tree ended clean

A maintainer should record which steps a new contributor completed without coaching and fix any undocumented prerequisite before release.
