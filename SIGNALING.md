# Rally Lights shared lobby

Use this reference server for trusted development sessions. It keeps a maximum of 32 pending rooms in one Python process. No accounts, service discovery or hosted infrastructure are included.

## Try it on one computer

1. Build both components using the [quick start](README.md#quick-start).
2. Run `python engine/demo/run.py --net` once. Open the printed URL in Chromium and Firefox.
3. Choose **Create room** in Chromium. Copy the invite into Firefox, or enter the room code there. Choose **Join room**.
4. Play with W/S or the arrow keys. The host controls the left paddle. Use **Leave / new match** to start over.

The invite includes a random room code in its fragment. Treat it as a bearer secret. Opening a link fills the code but does not reserve the seat. The first guest to join claims the seat. The host polls until it receives the answer. A room disappears after answer retrieval, host cancellation or two minutes. If pairing fails after the guest joins, create a new room. Signaling handles offers and answers only. Inputs use the WebRTC data channel.

## Shared trusted lab

A loopback link on one computer cannot reach another. For two devices without a shared lobby, use the [manual fallback](README.md#manual-fallback) on independent local copies.

For automatic pairing across devices, use one trusted, access-controlled HTTPS reverse proxy on the same machine as this server. It must forward the whole origin to 127.0.0.1, preserve the public Host and Origin headers, disable caching of signaling traffic and avoid logging request bodies. Limit access and request rates at the proxy. Do not expose the Python server directly. Set the following on the server only, substituting the actual origin with no trailing slash.

```powershell
$env:RALLY_ORIGIN = 'https://rally.example.org'
$env:RALLY_PORT = '8787'
python engine/demo/run.py --net
```

Both browsers must use that same HTTPS origin. A new terminal without the variables restores local defaults. A single server process holds all pending rooms. The trusted server sees session descriptions including candidate network addresses. A room code does not authenticate the person behind it. Exchange invites privately.

## Connection settings

Before creating or joining, each participant can configure their own ICE servers. Empty fields use local candidates only. Use only servers you trust and are authorized to use.

- STUN example `stun:stun.example.org:3478` for address discovery.
- TURN example `turns:turn.example.org:5349?transport=tcp` with a temporary username and password from the relay operator. Relay traffic can incur charges.
- Enable **Relay only** on both clients to require relayed candidates. Without a reachable TURN service pairing should fail. Do not put relay credentials in URLs, source files or reports.

For a live relay trial, confirm a selected relay candidate pair in browser WebRTC diagnostics on both devices. Check keyboard input in both directions, finish the match and confirm both pages report complete. Record only candidate types and timing summaries. Keep raw browser diagnostics private.

## Verification

Run `python -m unittest discover -s engine/demo`, then `python engine/demo/run.py --test-net` or `--test-net-full`. The browser suite creates rooms for the reference comparisons and separately tests invite links, room codes, manual signaling and ICE configuration. It requires no outside ICE service and cannot certify a live relay.
