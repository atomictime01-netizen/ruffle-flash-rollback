# Rally Lights shared lobby

Use this reference server for trusted development sessions. It keeps a maximum of 32 pending rooms in one Python process. No accounts, service discovery or hosted infrastructure are included.

## Try it on one computer

1. Build both components using the [quick start](README.md#quick-start).
2. Run `python engine/demo/run.py --net` once. Open the printed URL in Chromium and Firefox.
3. Choose **Create room** in Chromium. Copy the invite into Firefox, or enter the room code there. Choose **Join room**.
4. Play with W/S or the arrow keys. The host controls the left paddle. Use **Leave / new match** to start over.

The invite includes a random room code in its fragment. Treat it as a bearer secret. Opening a link fills the code but does not reserve the seat. The first guest to join claims the seat. The host polls until it receives the answer. A room disappears after answer retrieval, host cancellation or two minutes. If pairing fails after the guest joins, create a new room. Signaling handles offers and answers only. Inputs use the WebRTC data channel.

## Temporary two-computer HTTPS lab

After building, install [cloudflared](https://developers.cloudflare.com/tunnel/get-started/quick-tunnels/) on the host only. Run `python engine/demo/run.py --share` from a private terminal. This explicitly starts a temporary third-party tunnel and serves only the demo and its signaling endpoint behind a session password. The login page is public. Cloudflare handles HTTPS and can see requests. Use only with trusted players. Do not record the terminal or post passwords, invite URLs or session descriptions.

During pairing the host server briefly stores the forwarding service’s reported client address in memory for the pending room. The host can compare whether both addresses match. The comparison alone cannot identify a provider or prove independent networks.

1. Open the printed HTTPS URL and enter the generated password. Choose the optional Cloudflare STUN checkbox on each device to test across networks. This sends network discovery traffic to Cloudflare.
2. Create a room and send the guest the invite and password separately. They open it in Chromium or Firefox, enter the password, check STUN and click Join room within two minutes. No local build is needed on the guest.
3. Keep both pages active. Play with W/S or the up/down arrows. Record the status and summary on each screen at the end. A successful connection can use host candidates even if STUN also discovered public addresses.
4. Stop with Ctrl+C. The launcher ends after 30 minutes. Do not forward ports. The tunnel carries HTTPS, not WebRTC data channel traffic. A successful lobby connection does not guarantee that a direct peer connection will work across both networks.

## Connectivity audit

Run these optional checks from the project root after building. The browser tests use 180 scripted inputs per match, one delay frame and 182 reference checksums. JSON summaries are under engine/target. Only trust results from a successful run.

- `python engine/demo/run.py --latency` tests 0, 30, 60, 100 and 150 ms of added round-trip delay, split equally between incoming packet queues. Browser ping is outside the injected queues. Record the machine load separately.
- `python engine/demo/run.py --test-share` explicitly starts and closes a temporary tunnel, tests the password gate and pairs two local browsers via HTTPS with Cloudflare STUN. Requires cloudflared and outbound access. The test checks for server-reflexive candidates on both sides.
- `python engine/demo/run.py --test-ice` uses RALLY_STUN and/or RALLY_TURN from the environment. TURN requires RALLY_TURN_USER and RALLY_TURN_PASSWORD. Use temporary credentials and a relay you control. Do not commit secrets. TURN is tested separately in relay-only mode. Both selected endpoints must report relay candidates. No managed relay is included or provisioned.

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

## Optional session TURN in a password-protected lobby

For a private test with trusted players, supply RALLY_TURN, RALLY_TURN_USER
and RALLY_TURN_PASSWORD through the host environment. Use temporary restricted
credentials. Every admitted player can read them. Never use a provider API key.
Set RALLY_SESSION_RELAY to all for normal ICE selection with a relay available,
or relay to require TURN. Run the usual --share command. A manually entered
TURN server takes precedence. Leave the variable unset to disable distribution.

For --test-share, use relay to check the selected pair and RALLY_ICE_GUEST=chromium
to test two Chromium instances. RALLY_HOST_TURN optionally points the host test
at a shorter route to the same server. Firefox did not gather a relay candidate
with the experimental TCP tunnel. Hosting a TURN service is a separate step.
