"""Verified browser matches with injected RTT or an explicitly supplied relay."""
import json
import os
from pathlib import Path
from net_test import audit_network


def measure(url, ice=False):
    trials = [dict(name=f'added-{ms}ms', rtt=ms) for ms in (0, 30, 60, 100, 150)]
    if ice:
        trials = []
    if ice and os.getenv('RALLY_STUN'):
        trials.append(dict(name='stun', stun=os.environ['RALLY_STUN']))
    if ice and os.getenv('RALLY_TURN'):
        trials.append(dict(name='relay', turn=os.environ['RALLY_TURN'], host_turn=os.getenv('RALLY_HOST_TURN'),
                           user=os.environ['RALLY_TURN_USER'], password=os.environ['RALLY_TURN_PASSWORD']))
    if not trials:
        raise RuntimeError('Set RALLY_STUN or RALLY_TURN for the ICE audit')
    result = audit_network(url, trials=trials, chrome_guest=ice and os.getenv('RALLY_ICE_GUEST') == 'chromium')
    output = Path(__file__).resolve().parents[1] / ('target/rally-ice.json' if ice else 'target/rally-connectivity.json')
    output.write_text(json.dumps(result, indent=2), encoding='utf-8')


def verify_shared(url, password):
    import time
    from urllib.request import urlopen, Request
    from urllib.error import HTTPError, URLError
    for attempt in range(12):
        try:
            with urlopen(url, timeout=10) as response:
                if b'id=unlock' in response.read():
                    break
        except URLError:
            pass
        time.sleep(2)
    else:
        raise RuntimeError('HTTPS lobby unreachable')
    for request in [Request(url + 'soft.wasm'),
                    Request(url + 'session-ice', data=b'', headers={'Origin': url.rstrip('/')}),
                    Request(url + 'room', data=b'{}', headers={'Origin': url.rstrip('/')}),
                    Request(url + 'unlock', data=b'x' * 24, headers={'Origin': url.rstrip('/')})]:
        try:
            urlopen(request, timeout=10).close()
        except HTTPError as exc:
            if exc.code == 403:
                continue
            raise
        raise RuntimeError('Unauthenticated request accepted')
    print('HTTPS gate passed', flush=True)
    forced = os.getenv('RALLY_SESSION_RELAY') == 'relay'
    trial = dict(name='https-relay' if forced else 'https', discover=not forced, require_relay=forced)
    if forced and os.getenv('RALLY_HOST_TURN'):
        trial['short_host'] = os.environ['RALLY_HOST_TURN']
    result = audit_network(url, password=password, trials=[trial],
                           chrome_guest=os.getenv('RALLY_ICE_GUEST') == 'chromium')
    output = Path(__file__).resolve().parents[1] / 'target/rally-https.json'
    output.write_text(json.dumps(result, indent=2), encoding='utf-8')
