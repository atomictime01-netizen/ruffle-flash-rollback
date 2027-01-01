"""Compare real WebRTC peers to a fresh no-prediction VM."""
from playwright.sync_api import sync_playwright


def audit_network(url, full=False):
    with sync_playwright() as p:
        browsers = [p.chromium.launch(), p.firefox.launch()]
        base = dict(game='rally', inputs=3600 if full else 180, inputDelay=1, draw=True, deadlineMs=180000 if full else 30000)
        errors = []

        def new(browser):
            page = browser.new_page()
            page.on('pageerror', lambda e: errors.append(str(e)))
            page.goto(url)
            page.wait_for_function('!!window.peer')
            return page

        def result(page, expected):
            page.wait_for_function('!!peer.result()', timeout=base["deadlineMs"] + 65000)
            data = page.evaluate('peer.result()')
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
                if not data['shown']['frames'] or not data['finalPicture']:
                    raise RuntimeError('No visible frames')
                corrections = data['rollbacks']['correctedFrames']
                if stress and not corrections:
                    raise RuntimeError('No corrected predictions')
                if data['shown']['notNewer']:
                    raise RuntimeError('Repeated or out-of-order presentation')
                print('chromium' if page is a else 'firefox', round(data['playedMs']), 'ms',
                      data['shown']['frames'], 'pictures', data['rollbacks']['count'], 'rollbacks',
                      'max depth', max(data['rollbacks']['depths'], default=0), flush=True)
                print('stress' if stress else 'clean', len(data['final']['checksums']),
                      'checksums matched, corrected frames', corrections, flush=True)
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
