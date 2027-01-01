# First contributor walkthrough

Try this in a new folder without copying any local files. Start at [the root README](README.md). Use a normal user account. On Windows, if you install `rustup`, Visual Studio C++ Build Tools, or JDK 17 during setup, open a fresh terminal (or refresh `PATH`) before continuing. The final network check combines both builds. No game download is needed. Extract the entire ZIP to a short path with spaces permitted, for example `C:/dev/rally`. Keep hidden folders such as `.cargo`.

## 1. Verify the network fixture

Follow the root setup and run `python check.py`. Expect 26 Node tests, 27 browser cases and six groups of 12 paired timing trials. A PASS for malformed packets or disconnects means the expected failure was handled. Record the first error if a command fails. Compare behavior before comparing performance across machines.

## 2. Verify the Flash runtime

Follow [the engine guide](engine/README.md) from the same repository root. The browser audit prints eight lines with 120 matched frames and two successful control checks. Launch the game, press Play, move both paddles and pause. Closing the tab leaves the local server running until Ctrl+C.

## 3. Test Rally Lights over WebRTC

From the project root, run `python engine/demo/run.py --test-net`. Both browser engines run on this computer. No account, second machine or firewall change is needed. If you only want the demo after installing the tools, build with `python check.py --build-only` and `python engine/build_engine.py` to skip the separate fixture suite.

| Command option | Inputs per match | Expected checksums per peer | Injected stalls per peer in stress match |
|---|---:|---:|---:|
| `--test-net` | 180 | 182 | 1 |
| `--test-net-full` | 3600 | 3602 | 3 |

Each run compares both peers with a separate Flash VM, first under normal conditions and then with 48 ms of incoming delay, up to 24 ms of jitter and 140 ms stalls. The checksums include the initial state and one frame of input delay. Both peers must correct predictions under stress. The last test operates Host and Join, checks both paddles on both canvases and closes the guest to test disconnect handling. Frame counts and timings vary with system load.

Successful runs write `engine/target/rally-net.json` or `engine/target/rally-net-full.json`. These are the last passing results. Check the exit code before using them. The report omits connection codes and peer addresses. Drift measures how late the last simulated frame started relative to a 30 Hz clock anchored at the first frame. The picture count excludes the final verification image.

For a manual two-computer trial, follow [Play Rally Lights over WebRTC](README.md#play-rally-lights-over-webrtc). Both players need matching scripts, GGRS, SWF and engine builds. If the handshake rejects a version mismatch, check toolchain versions and rebuild on both machines. Keep connection codes private.

## 4. Try a first change

Change one paddle color in engine/demo/Rally.as. Rebuild with `python engine/build_engine.py`, rerun the demo tests and confirm the color changed. Undo your own edit. Rebuild once more and verify `git status --short` is empty (if testing from a ZIP archive instead of `git clone`, compare against an unedited copy instead). If something was already modified, preserve that work.

## 5. Report what happened

Send the maintainer the following notes privately while this is a preview. Remove usernames, personal paths, credentials and network details. For security issues follow [SECURITY.md](SECURITY.md).

- Revision and operating system
- Tool versions and whether anything was already installed
- First command that needed help, or none
- Network tests, Flash tests and keyboard controls, each marked pass, fail or skipped
- Time to first playable frame and anything unclear
- Whether the small change worked and the tree ended clean

A maintainer should record which steps a new contributor completed without coaching and fix any undocumented prerequisite before release.
