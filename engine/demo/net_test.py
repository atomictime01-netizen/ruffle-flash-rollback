"""Compare real WebRTC peers to a fresh no-prediction VM."""
import json
from pathlib import Path

from playwright.sync_api import sync_playwright


def audit_network(url, full=False):
    with sync_playwright() as p:
        browsers = [p.chromium.launch(), p.firefox.launch()]
        base = dict(game='rally', inputs=3600 if full else 180, inputDelay=1, draw=True, deadlineMs=180000 if full else 30000)
        errors = []
        summary = []

        def new(browser):
            page = browser.new_page()
            page.on('pageerror', lambda e: errors.append(str(e)))
            page.goto(url)
            page.wait_for_function('!!window.peer')
            return page

        def result(page, expected):
            page.wait_for_function('!!peer.result()', timeout=base["deadlineMs"] + 65000)
            # Avoid serializing every tick, packet and address through the automation API.
            data = json.loads(page.evaluate('''() => {
                const r = peer.result();
                return JSON.stringify({
                    status: r.status, error: r.error, mismatches: r.mismatches, pageErrors: r.pageErrors,
                    differencesToPeer: r.differencesToPeer, baseMemorySha256: r.baseMemorySha256,
                    final: r.final, finalPicture: r.finalPicture, playedMs: r.playedMs,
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
        for stress in (False, True):
            a, b = pages = [new(browser) for browser in browsers]
            a.evaluate('s => peer.accept(s)', b.evaluate('s => peer.answer(s)', a.evaluate('peer.offer()')))
            for page in pages:
                page.wait_for_function('peer.isOpen()')
            for player, page in enumerate(pages):
                options = dict(base, player=player, paced=True)
                if stress:
                    options.update(delay=dict(delayMs=48, jitterMs=24, seed=3+player),
                                   test=dict(stall=[dict(frame=i+player*30, ms=140)
                                                    for i in ([470, 1600, 2700] if full else [70])]))
                page.evaluate('c => peer.start(c)', options)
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
                          ('playedMs', 'driftMs', 'frames', 'rollbacks', 'maxDepth', 'corrections')}
                record.update(browser='chromium' if page is a else 'firefox',
                              scenario='stress' if stress else 'clean', matchedChecksums=expected)
                summary.append(record)
                print(json.dumps(record), flush=True)
            for page in pages:
                page.close()
        # Exercise manual signaling and both real keyboards through the public UI.
        a, b = [new(browser) for browser in browsers]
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
        if errors:
            raise RuntimeError(errors)
        for browser in browsers:
            browser.close()

    # Write only after both scenarios and the interactive checks passed.
    output = Path(__file__).resolve().parents[1] / 'target'
    report = output / ('rally-net-full.json' if full else 'rally-net.json')
    report.write_text(json.dumps(summary, indent=2) + '\n', encoding='utf-8')
    print('Passed. Summary:', report.name)
