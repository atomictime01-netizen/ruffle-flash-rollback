# Ruffle Flash Rollback

Rollback netplay engine for Flash (ActionScript 3) games in the browser, built on [Ruffle](https://ruffle.rs).

[![CI](https://github.com/atomictime01-netizen/ruffle-flash-rollback/actions/workflows/fixture.yml/badge.svg)](https://github.com/atomictime01-netizen/ruffle-flash-rollback/actions/workflows/fixture.yml)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)

Ruffle Flash Rollback adds deterministic frame stepping, fast incremental WebAssembly memory snapshots, rollback-safe audio, and peer-to-peer WebRTC netplay (via [GGRS](https://github.com/gschup/ggrs)) on top of Ruffle. It lets ActionScript 3 Flash games run responsive, desync-checked rollback netplay directly in Chromium and Firefox without plugins.

> **Independent and unofficial project.** Ruffle Flash Rollback is not affiliated with, endorsed by, or connected to Ruffle LLC, the Ruffle project, Adobe, McLeodGaming, or any third-party game developer. **No third-party game files or proprietary assets are included.**

## Rally Lights

[![Rally Lights two-player gameplay](assets/rally-lights-demo.gif)][clip]

[Watch the original MP4 (720p, 12.8 seconds)][clip] | [Run the demo locally](engine/README.md)

[clip]: https://raw.githubusercontent.com/atomictime01-netizen/ruffle-flash-rollback/main/assets/rally-lights-demo.mp4

### Play Rally Lights over WebRTC

Build once on the host using the [quick start](#quick-start), including wasm-bindgen. Run `python check.py --build-only` and `python engine/build_engine.py` from the repository root.

| Where to play | Host command | How to join |
| --- | --- | --- |
| Two browsers on one computer | `python engine/demo/run.py --net` | Open the same local URL in both browsers. |
| Two computers | `python engine/demo/run.py --share` | Install [cloudflared on the host](SIGNALING.md#temporary-two-computer-https-lab). The guest only needs a browser. |

1. For a shared lobby, open the printed HTTPS address and enter the temporary password. For different networks, both players can enable Cloudflare STUN before pairing.
2. Choose **Create room**. Send the invite privately and the password separately. The guest opens the link and selects **Join room** within two minutes. A 13-character code works in the same lobby too.
3. Keep both tabs active. Use **W/S** or **Up/Down**. The host plays left. Send the puck through the gold gate for double points.

The HTTPS tunnel handles the lobby. WebRTC carries player inputs. If direct connections fail, configure a [temporary TURN relay](SIGNALING.md#optional-session-turn-in-a-password-protected-lobby) before pairing. Bring your own relay and check its usage limits. The project operates no public matchmaking or relay service.

#### Two-laptop playtest

Two active matches between home Wi-Fi and mobile data used a TCP TURN relay on both ends. Each finished with **3,602 matching checksums**. Host measurements from the same setup follow.

| Match | Median round trip | 95th percentile | Rollbacks | Deepest rollback |
| --- | ---: | ---: | ---: | ---: |
| 5 | 91.9 ms | 172.2 ms | 85 | 5 frames |
| 7 | 83.4 ms | 133.6 ms | 53 | 3 frames |

These are individual Chromium playtests. Network conditions and player inputs varied. Match 6 had an inactive guest and is excluded. The experimental TCP tunnel remains unverified in Firefox. See [connection options and tests](SIGNALING.md).

#### Manual fallback

1. On a trusted LAN, expand **Manual connection** on each computer and choose **Host** and send the offer privately to your opponent.
2. They paste it into their page, choose **Join**, and send the answer back.
3. Replace the offer with the answer and choose **Connect**. Keep both pages active. Use W/S or the up/down arrows to control your paddle. The host plays left.

Connection codes include network details. Exchange them only with a trusted peer. No public signaling or relay service is bundled. Optional STUN/TURN settings apply to both modes. If direct connectivity fails, reload both pages before retrying. One match runs for 3,600 input frames at 30 Hz with one frame of input delay. The demo uses software rendering and is silent.

Run `python engine/demo/run.py --test-net` to compare Chromium and Firefox against a clean Flash simulation, inject jitter and stalls, and exercise the lobby, keyboard and disconnect paths.

For two full matches run `python engine/demo/run.py --test-net-full`. Allow at least four minutes. See [the contributor walkthrough](FIRST_RUN.md#3-test-rally-lights-over-webrtc) for pass criteria.

## Features

- **Deterministic Flash VM** — Pinned Ruffle patches plus a frame-stepped WebAssembly simulation (`ff-sim`) with deterministic time, RNG, and frame execution.
- **Fast incremental snapshots** — Static WASM write instrumentation (`wasm-dirty`) paired with a compiled multi-memory swap snapshot kernel (`swap-kernel-v2`) that copies and checksums only dirty 4 KiB pages.
- **Browser GPU rendering & cache** — Hardware-accelerated WebGL scene presentation with a WASM `v128` SIMD texture-deduplication cache (`scene-cache`).
- **Rollback-safe audio** — Frame-clocked `AudioWorklet` playback that only emits confirmed frames so resimulation never duplicates sound effects.
- **Peer-to-peer WebRTC + GGRS netplay** — Direct browser-to-browser input exchange, 8-frame prediction window, stall recovery, and frame-by-frame checksum verification between Chromium and Firefox.
- **Game-free verification & CI** — Ships with **Rally Lights** (an original MIT-licensed AS3 game) and a synthetic WebRTC fixture verified automatically on Windows and Ubuntu.

## Progress & Gameplan

### Completed
- [x] **Deterministic Flash VM (`ff-sim`)** — Fixed-step Ruffle WASM runtime with deterministic host ABI and AVM2/GC optimizations.
- [x] **Incremental WASM snapshots** — `wasm-dirty` page tracking + compiled multi-memory swap kernel (`copy_in_and_sum` fused copy & 64-bit checksum, bounded tail-zeroing).
- [x] **Browser rendering & rollback-safe audio** — WebGL scene presenter, WASM `v128` scene cache, and confirmed-frame `AudioWorklet` output.
- [x] **Cross-browser WebRTC + GGRS netplay** — Automated Chromium-vs-Firefox rollback, jitter, 900 ms stall recovery, and desync detection (26 Node tests, 27 browser scenarios, 144 virtual pacing matches).
- [x] **Game-free Flash demo (`Rally Lights`)** — Source-built AS3 game verifying 120/120 deterministic frames and 30 four-frame rollback corrections across software and GPU renderers on both browsers.
- [x] **Internal complex-game validation** — Actively testing and optimizing Ruffle rollback netcode against demanding ActionScript 3 titles such as Super Smash Flash 2 (SSF2) internally with encouraging progress (kept strictly separate from this public engine repository).
- [x] **Rally Lights over WebRTC** - Direct peer sessions with Flash snapshots and a cross-browser rollback audit.

### Next Up (Gameplan)
- [ ] **Generic game-profile SDK** — Separate game-specific input bindings, boot/menu hooks, and display profiles from the core VM so any compatible AS3 Flash game can plug in cleanly.
- [ ] **Internet rollback & transport hardening** — Validate relay operation, controlled 30–150 ms latency trials and real cross-network play.
- [ ] **Player & developer ergonomics** — Configurable keyboard/controller bindings, rematch flow, connection quality indicators, and direct-connect local-file reference client.
- [ ] **Continued VM & GC performance** — Further reduce sustained mid-match simulation and GC overhead for heavy AS3 titles on lower-end hardware.

## Current Scope & Limitations

- **Maturity:** Experimental developer preview. APIs, wire formats, and build scripts may change.
- **Network demo scope:** Only Rally Lights is wired into the Flash network demo. Generic local SWF loading remains open.
- **Engine vs. platform boundary:** This repository focuses on the reusable open-source rollback engine and eventual direct-connect local-file client. Any hosted consumer platform (accounts, matchmaking, rankings, tournaments, hosted relays/TURN) remains separate; the engine will expose generic interfaces so third parties can run their own services.
- **No third-party game files:** Only original MIT-licensed demo code is included.

## Prerequisites

| Tool | Required version | Needed for |
|---|---|---|
| **OS** | x86-64 Windows or glibc Linux (Ubuntu) | Pinned Playwright wheels |
| **Python** | 3.12 (`venv` enabled) | Both fixture & Flash engine |
| **Rust** (`rustup`) | `1.100.0` + `wasm32-unknown-unknown` target | Both fixture & Flash engine |
| **C/C++ build tools** | Visual Studio C++ Build Tools (Windows) or `build-essential` + `pkg-config` (Ubuntu) | Native Rust build scripts |
| **Node.js** | `24.22.3` | WebRTC fixture (`check.py`) |
| **wasm-bindgen-cli** | `0.2.127` (`--locked`) | WebRTC fixture (`check.py`) |
| **Git + JDK 17** (`java` on `PATH`) | JDK 17 | Flash engine (`engine/build_engine.py`) |

## Quick Start

Create and activate a Python 3.12 virtual environment from a fresh checkout, then install the pinned toolchain and browsers:

```bash
python -m venv .venv
# PowerShell: .\.venv\Scripts\Activate.ps1   (or: $env:Path = "$PWD/.venv/Scripts;$env:Path")
# Bash:       source .venv/bin/activate

rustup toolchain install 1.100.0 --profile minimal --target wasm32-unknown-unknown
rustup override set 1.100.0
python -m pip install --require-hashes -r requirements.txt
python -m playwright install chromium firefox
# On Ubuntu, use: python -m playwright install --with-deps chromium firefox
```

### 1. Run the Standalone WebRTC Rollback Lab

Install the locked `wasm-bindgen-cli` into `.venv/bindgen` and put it first on `PATH` (a pre-installed system binary can emit different bytes even at the same version):

```powershell
# PowerShell
cargo install wasm-bindgen-cli --version 0.2.127 --locked --root .venv/bindgen
$env:Path = "$PWD/.venv/bindgen/bin;$env:Path"
(Get-Command wasm-bindgen).Source
python check.py
```

```bash
# Bash
cargo install wasm-bindgen-cli --version 0.2.127 --locked --root .venv/bindgen
export PATH="$PWD/.venv/bindgen/bin:$PATH"
command -v wasm-bindgen
python check.py
```

**Expected result:** `check.py` generates and validates the v2 snapshot kernel, builds the locked GGRS WASM endpoint, runs **26 Node tests**, and runs **27 Chromium-vs-Firefox WebRTC scenarios** (including forced disconnects, malformed packets, and 900 ms stalls), exiting `0` and writing `target/fixture.json`.

To run the virtual-clock pacing benchmark (72 matched pairs / 144 synthetic matches):

```bash
node experiments/webrtc-browser-netplay/synthetic-stress.mjs
```

### 2. Build & Play the Flash Engine Demo (Rally Lights)

From the same repository root and virtual environment (does not require Node or `wasm-bindgen-cli`):

```bash
python engine/build_engine.py
python engine/demo/run.py --test
python engine/demo/run.py
```

**Expected result:**
- `build_engine.py` downloads pinned upstream Ruffle (`e986b2c6f`), applies `engine/ruffle-engine.patch`, compiles `engine/demo/Rally.as`, and instruments the release WASM with `wasm-dirty`.
- `run.py --test` prints **8 passing runs** of **120 matched frames** (clean + 30 four-frame rollback corrections across software and GPU renderers on Chromium and Firefox) plus **2 passing keyboard checks**.
- `run.py` launches a local server and opens playable two-player **Rally Lights** in your browser (`W`/`S` and `Up`/`Down`; press `Ctrl+C` to stop).

See [engine/README.md](engine/README.md) for engine build details and [FIRST_RUN.md](FIRST_RUN.md) for the full guided contributor walkthrough.

## Repository Structure

| Path | Contents |
|---|---|
| `engine/crates/ff-sim/` | Deterministic, frame-stepped Ruffle WebAssembly simulation core |
| `engine/tools/wasm-dirty/` | Static WASM write instrumentation for 4 KiB dirty-page tracking |
| `engine/ruffle-engine.patch` | Auditable diff applied cleanly to pinned upstream Ruffle (`e986b2c6f`) |
| `engine/demo/` | **Rally Lights** original AS3 game (`Rally.as`) and cross-browser rollback test runner |
| `experiments/ff-sim-contract/` | Compiled multi-memory swap snapshot kernel (`swap-kernel.build.mjs`) and adapter |
| `experiments/webrtc-browser-netplay/` | Peer-to-peer WebRTC + GGRS rollback session, pacing, and fixture test suite |
| `.github/workflows/fixture.yml` | Pinned Windows & Ubuntu CI covering both the WebRTC fixture and Flash engine |

## Contributing & Security

- **First time here?** Follow the [first contributor walkthrough](FIRST_RUN.md) and read [CONTRIBUTING.md](CONTRIBUTING.md).
- **Security:** See [SECURITY.md](SECURITY.md) for the local trust boundary and private vulnerability reporting instructions.

## License, Credits & Voluntary Attribution

Original engine code and Rally Lights are licensed under the [MIT License](LICENSE) (`Copyright (c) 2026 Ang Wei Liang (@atomictime01)`).

**Built with open-source foundations:**
- **[Ruffle](https://github.com/ruffle-rs/ruffle)** by Ruffle LLC and contributors (including upstream PR work by **otsono**), dual-licensed under MIT or Apache-2.0 — see [engine/RUFFLE-LICENSE.md](engine/RUFFLE-LICENSE.md) and [engine/THIRD_PARTY.md](engine/THIRD_PARTY.md).
- **[GGRS](https://github.com/gschup/ggrs)** by Georg Schuppe and contributors (MIT or Apache-2.0) — see [THIRD_PARTY.md](THIRD_PARTY.md).
- **[gc-arena](https://github.com/kyren/gc-arena)** by kyren, moulins, and Aaron Hill (MIT / CC0) — see [engine/THIRD_PARTY.md](engine/THIRD_PARTY.md).

**Voluntary attribution:** Not required by the MIT License, but if you build a game, client, or platform using this engine, we appreciate a `"Powered by Ruffle Flash Rollback"` credit linking back to this GitHub repository.
