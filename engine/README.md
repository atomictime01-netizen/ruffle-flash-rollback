# Rally Lights (Ruffle Flash Rollback Engine Demo)

> **Independent and unofficial project.** Ruffle Flash Rollback is built on [Ruffle](https://ruffle.rs) and is not affiliated with or endorsed by Ruffle LLC or the Ruffle project.

An original two-player ActionScript 3 paddle game. W and S move the left paddle. Up and Down move the right. Shoot through the moving gate to charge a two-point goal. The first player to seven resets the scoreboard.

## Build from source

Use a fresh checkout. Install Git, a JDK 17 with java on PATH, Python 3.12, a native Rust build toolchain and Rust 1.100.0 with the wasm32-unknown-unknown target. On Windows use Visual Studio C++ Build Tools. Run from the **repository root** in a Python virtual environment as described in the root README. Use x86-64 Windows or glibc Linux for the pinned wheels.

```sh
rustup toolchain install 1.100.0 --profile minimal --target wasm32-unknown-unknown
rustup override set 1.100.0
python -m pip install --require-hashes -r requirements.txt
python -m playwright install chromium firefox
python engine/build_engine.py
python engine/demo/run.py --test
python engine/demo/run.py
```

On Ubuntu use `python -m playwright install --with-deps chromium firefox` for the browser installation step. This demo does not require Node or wasm-bindgen-cli.

The last command starts a loopback server and opens your browser. Press Play. Stop with Ctrl+C. The interactive version is local two-player. Automated corrections run in separate browser pages. The WebRTC fixture at the repository root is a separate test.

On Windows the builder enables long paths in its own Ruffle Git checkout only. If a previous download failed, start from a new empty checkout. The builder downloads pinned [upstream Ruffle](https://github.com/ruffle-rs/ruffle/tree/e986b2c6f1b340bb01dbf67bfbc0183c16f21dd9), verifies the patch, compiles Rally.as with upstream's ASC and instruments release WASM with wasm-dirty. It generates a software renderer for interactive play and a GPU scene encoder. The test compares 120 state traces and RGBA hashes or scene hashes per run. It corrects 30 four-frame mistakes per browser and renderer. The GPU test checks commands before rasterization. It does not test a physical network.

## Source notices

Rally Lights and the project code use the [MIT license](LICENSE). Voluntary attribution (not required by MIT): if you ship a project using this engine, a `"Powered by Ruffle Flash Rollback"` GitHub credit is appreciated. The cumulative Ruffle changes derive from Ruffle LLC and contributors. See [source notices](THIRD_PARTY.md) and retain RUFFLE-LICENSE.md. The modified gc-arena 0.7.0 source keeps its MIT and CC0 files. Cargo.lock records dependencies separately from the standalone fixture. The ASC tool and upstream tree download during the build. Review applicable license texts and attribution before distributing any binaries. No commercial game data is required.
