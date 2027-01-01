"""Compare real WebRTC peers to a fresh no-prediction VM."""
import json
from pathlib import Path

from playwright.sync_api import sync_playwright


def audit_network(url, full=False, trials=None, password=None, chrome_guest=False):
    with sync_playwright() as p:
        browsers = [p.chromium.launch(), (p.chromium if chrome_guest else p.firefox).launch()]
        base = dict(game='rally', inputs=3600 if full else 180, inputDelay=1, draw=True, deadlineMs=180000 if full else 30000)
        errors = []
        summary = []

        def new(browser):
            page = browser.new_page()
            page.on('pageerror', lambda e: errors.append(str(e)))
            page.goto(url, timeout=60000)
            if password:
                page.fill('#access', password)
                page.click('#unlock')
                page.wait_for_function('!!window.peer', timeout=60000)
            page.wait_for_function('!!window.peer')
            return page

        def result(page, expected):
            page.wait_for_function('!!peer.result()', timeout=base["deadlineMs"] + 65000)
            # Avoid serializing every tick, packet and address through the automation API.
            data = json.loads(page.evaluate('''() => {
                const r = peer.result();
                return JSON.stringify({
                    localType: r.route?.local?.split(' ')[0],
                    remoteType: r.route?.remote?.split(' ')[0],
                    status: r.status, error: r.error, mismatches: r.mismatches, pageErrors: r.pageErrors,
                    differencesToPeer: r.differencesToPeer, baseMemorySha256: r.baseMemorySha256,
                    final: r.final, finalPicture: r.finalPicture, playedMs: r.playedMs, rtt: r.transport?.roundTripMs,
                    driftMs: r.timing?.driftMs, frames: r.shown.frames, lastShown: r.shown.lastFrame, repeated: r.shown.notNewer,
                    corrections: r.rollbacks?.correctedFrames, rollbacks: r.rollbacks?.count,
                    maxDepth: Math.max(0, ...(r.rollbacks?.depths ?? []))
                });
            }'''))
            if data['status'] != expected or data['pageErrors']:
                raise RuntimeError(str(data)[:1300])
            return data

        solo = new(browsers[0])
        solo.evaluate('c => peer.start(c)', dict(base, reference=True))
        reference = result(solo, 'reference')
        expected = base['inputs'] + base['inputDelay'] + 1
        if len(reference['final']['checksums']) != expected:
            raise RuntimeError('Truncated reference')
        print('Reference ready', expected, flush=True)
        solo.close()
        for trial in trials or [{'name': 'clean'}, {'name': 'stress'}]:
            stress = trial['name'] == 'stress'
            a, b = pages = [new(browser) for browser in browsers]
            for player, page in enumerate(pages):
                options = dict(base, player=player, paced=True)
                if not player and trial.get('short_host'):
                    page.evaluate('''url => {
                        const configure = peer.configureIce;
                        peer.configureIce = options => {
                            for (const server of options.iceServers)
                                if (server.urls.startsWith('turn:')) server.urls = url;
                            configure(options);
                        };
                    }''', trial['short_host'])
                if trial.get('discover'):
                    page.check('#discover')
                if trial.get('rtt'):
                    options['delay'] = dict(delayMs=trial['rtt']/2)
                if trial.get('turn') or trial.get('stun'):
                    page.click('#settings summary')
                    if trial.get('stun'):
                        page.fill('#stun', trial['stun'])
                    if trial.get('turn'):
                        page.fill('#turn', (trial.get('host_turn') or trial['turn']) if player == 0 else trial['turn'])
                        page.fill('#username', trial['user'])
                        page.fill('#credential', trial['password'])
                        page.check('#relay')
                if stress:
                    options.update(delay=dict(delayMs=48, jitterMs=24, seed=3+player),
                                   test=dict(stall=[dict(frame=i+player*30, ms=140)
                                                    for i in ([470, 1600, 2700] if full else [70])]))
                # Use the real lobby, substituting scripted inputs at session start.
                page.evaluate('''options => {
                    const start = peer.start;
                    peer.start = c => {
                        if (c.player !== options.player) throw Error('Wrong seat');
                        return start(options);
                    };
                }''', options)
            a.click('#create')
            a.wait_for_selector('#sharing')
            b.fill('#room', a.input_value('#room'))
            b.click('#enter')
            for page in pages:
                try:
                    page.wait_for_function('peer.isOpen() || !!peer.result()', timeout=45000)
                except Exception:
                    for side in pages:
                        print(side.evaluate("peer.candidateTypes()"), side.inner_text('#status')[:80])
                    raise
            for page in pages:
                data = result(page, 'complete')
                if data['differencesToPeer'] or data['baseMemorySha256'] != reference['baseMemorySha256']:
                    raise RuntimeError('Peer or initial memory mismatch')
                if page is a and data['finalPicture'] != reference['finalPicture']:
                    raise RuntimeError('Chromium final canvas mismatch')
                for field, value in reference['final'].items():
                    if data['final'][field] != value:
                        raise RuntimeError('Reference mismatch: ' + field)
                if not data['frames'] or not data['finalPicture']:
                    raise RuntimeError('No visible frames')
                corrections = data['corrections']
                if stress and not corrections:
                    raise RuntimeError('No corrected predictions')
                if data['lastShown'] > reference['final']['frame']:
                    raise RuntimeError('Displayed a frame past the end of the match')
                if data['repeated']:
                    raise RuntimeError('Repeated or out-of-order presentation')
                record = {key: data[key] for key in
                          ('playedMs', 'rtt', 'driftMs', 'frames', 'rollbacks', 'maxDepth', 'corrections')}
                record['candidates'] = page.evaluate('peer.candidateTypes()')
                if (trial.get('stun') or trial.get('discover')) and 'srflx' not in record['candidates']:
                    raise RuntimeError('No server-reflexive ICE candidate. STUN discovery unconfirmed.')
                record.update(localType=data.get('localType'), remoteType=data.get('remoteType'))
                if (trial.get('turn') or trial.get('require_relay')) and (data.get('localType'), data.get('remoteType')) != ('relay', 'relay'):
                    raise RuntimeError('Relay not confirmed: ' + str(record))
                record.update(browser='chromium' if page is a else ('chromium-guest' if chrome_guest else 'firefox'),
                              scenario=trial['name'], matchedChecksums=expected)
                summary.append(record)
                print(json.dumps(record), flush=True)
            for page in pages:
                page.close()
        if trials:
            if errors:
                raise RuntimeError(errors)
            for browser in browsers:
                browser.close()
            return summary
        # Exercise manual signaling and both real keyboards through the public UI.
        a, b = [new(browser) for browser in browsers]
        for page in (a, b):
            page.click('#manual summary')
        a.click('#host')
        a.wait_for_selector('#accept')
        b.fill('textarea', a.input_value('textarea'))
        b.click('#join')
        b.wait_for_selector('#copy')
        a.fill('textarea', b.input_value('textarea'))
        a.click('#accept')
        for page in (a, b):
            page.wait_for_function('peer.progress().frames > 3')
        a.keyboard.down('w')
        b.keyboard.down('ArrowDown')
        for page in (a, b):
            page.wait_for_function('''() => {
                const ctx = document.querySelector('canvas').getContext('2d');
                return ctx.getImageData(16, 25, 1, 1).data[1] > 200 &&
                       ctx.getImageData(303, 155, 1, 1).data[0] > 200;
            }''', timeout=10000)
        a.keyboard.up('w')
        b.keyboard.up('ArrowDown')
        b.close()
        result(a, 'disconnected')
        a.wait_for_function('!peer.isOpen()')
        a.close()
        print('Manual signaling, keyboard, remote paddle visibility and disconnect passed')
        for invite in (True, False):
            host, guest = [new(browser) for browser in browsers]
            host.click('#create')
            host.wait_for_selector('#sharing')
            code = host.input_value('#room')
            if invite:
                guest.goto(host.input_value('#invite'))
                guest.wait_for_function('document.querySelector("#room").value.length === 13')
                if guest.input_value('#room') != code or '#' in guest.url:
                    raise RuntimeError('Invite was not consumed')
            else:
                guest.fill('#room', code.lower())
            guest.click('#enter')
            for page in (host, guest):
                page.wait_for_function('peer.progress().frames > 3', timeout=20000)
            host.keyboard.down('s')
            guest.keyboard.down('ArrowUp')
            for page in (host, guest):
                page.wait_for_function('''() => {
                    const ctx = document.querySelector('canvas').getContext('2d');
                    return ctx.getImageData(16, 155, 1, 1).data[1] > 200 &&
                           ctx.getImageData(303, 25, 1, 1).data[0] > 200;
                }''', timeout=10000)
            guest.close()
            result(host, 'disconnected')
            host.close()
            print('Automatic pairing passed:', 'invite' if invite else 'code', flush=True)
        page = new(browsers[0])
        page.click('#settings summary')
        page.check('#relay')
        page.click('#create')
        page.wait_for_function("document.querySelector('#status').textContent.includes('requires TURN')")
        page.fill('#stun', 'stun:127.0.0.1:3478')
        page.fill('#turn', 'turn:127.0.0.1:3478?transport=udp')
        page.fill('#username', 'fixture')
        page.fill('#credential', 'temporary')
        configured = page.evaluate('''async () => {
            const { iceOptions } = await import('./rooms.mjs');
            const test = new RTCPeerConnection(iceOptions());
            const cfg = test.getConfiguration();
            test.close();
            return cfg.iceTransportPolicy === 'relay' && cfg.iceServers.length === 2;
        }''')
        if not configured:
            raise RuntimeError('ICE settings missing')
        page.close()
        print('STUN/TURN configuration and relay-only validation passed')
        if errors:
            raise RuntimeError(errors)
        for browser in browsers:
            browser.close()

    # Write only after both scenarios and the interactive checks passed.
    output = Path(__file__).resolve().parents[1] / 'target'
    report = output / ('rally-net-full.json' if full else 'rally-net.json')
    report.write_text(json.dumps(summary, indent=2) + '\n', encoding='utf-8')
    print('Passed. Summary:', report.name)
