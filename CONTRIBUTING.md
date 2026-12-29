# Contributing

Start with the [first contributor walkthrough](FIRST_RUN.md). Run `python check.py` from the root to verify the standalone WebRTC fixture, and follow [engine/README.md](engine/README.md) (`python engine/build_engine.py` and `python engine/demo/run.py --test`) when touching the Flash engine or Rally Lights demo.

Under `experiments/webrtc-browser-netplay`, `page.mjs` handles WebRTC, `peer-worker.mjs` schedules inputs, `netplay.mjs` executes GGRS requests and `fixture-game.mjs` supplies deterministic state. Start with a regression in `netplay.test.mjs` or a delay scenario in `fixture.py`. After building, run `node --test experiments/webrtc-browser-netplay/netplay.test.mjs` for a short feedback loop.

Submit a focused pull request with the failing scenario, expected behavior, browser versions and test results. For timing changes include a fixed seed, both peer results and reversed run order. Keep the eight-frame prediction bound and verify corrected checksums and confirmed audio. Use synthetic inputs only. Exclude generated binaries, traces, credentials, private paths and game files. Identify the origin and license of any copied code.

Good first contributions include a burst-delay regression, a clearer first-difference diagnostic and accessibility improvements to the local test page.
