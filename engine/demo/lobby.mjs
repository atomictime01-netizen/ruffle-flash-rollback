import './page.mjs';
import { iceOptions, setupRooms } from './rooms.mjs';

const el = selector => document.querySelector(selector);
const code = el('textarea');
const help = el('#help');
const peer = window.peer;
const bindings = new Map([['KeyW', 1], ['ArrowUp', 1], ['KeyS', 2], ['ArrowDown', 2]]);

function parse(type) {
    const description = JSON.parse(code.value);
    if (description.type !== type || typeof description.sdp !== 'string') throw Error('Expected ' + type);
    return { type, sdp: description.sdp };
}

function action(id, fn) {
    const button = el('#' + id);
    button.onclick = async () => {
        button.disabled = true;
        try { await fn(); }
        catch (error) { el('#status').textContent = error.message + ' · Reload to retry'; }
        finally { button.disabled = false; }
    };
}

async function begin(mode) {
    const options = iceOptions();
    if (el('[data-session-relay]') && !el('#turn').value.trim()) {
        const response = await fetch('/session-ice', {
            method: 'POST', cache: 'no-store', signal: AbortSignal.timeout(10000),
        });
        if (!response.ok) throw Error('Session relay unavailable');
        const { policy, ...server } = await response.json();
        options.iceServers.push(server);
        options.iceTransportPolicy = policy;
    }
    peer.configureIce(options);
    el('#credential').value = '';
    el('#settings').hidden = true;
    el('#manual').hidden = mode !== 'manual';
    el('#automatic').hidden = mode !== 'automatic';
    el('#create').hidden = el('#enter').hidden = true;
}

if (location.protocol === 'https:') {
    el('#local-note').hidden = true;
    el('#discovery').hidden = false;
    el('#discover').onchange = event => {
        el('#stun').value = event.target.checked ? 'stun:stun.cloudflare.com:3478' : '';
    };
    el('#stun').oninput = () => { el('#discover').checked = false; };
}
setupRooms(action, begin, play);

function describe(description) {
    code.value = JSON.stringify(description);
    el('#host').hidden = el('#join').hidden = true;
    el('#copy').hidden = false;
    code.select();
}

action('host', async () => {
    await begin('manual');
    el('#join').hidden = true;
    describe(await peer.offer());
    help.textContent = 'Send this offer to the guest. Replace it with their answer and choose Connect.';
    el('#accept').hidden = false;
});
action('join', async () => {
    const offer = parse('offer');
    await begin('manual');
    el('#host').hidden = true;
    describe(await peer.answer(offer));
    help.textContent = 'Send this answer back to the host. Stay on this page.';
    await play(1);
});
action('copy', async () => {
    code.select();
    await navigator.clipboard.writeText(code.value);
});
action('accept', async () => {
    await peer.accept(parse('answer'));
    await play(0);
});

async function play(player) {
    el('#status').textContent = 'Connecting peers...';
    const start = performance.now();
    while (!peer.isOpen()) {
        if (performance.now() - start > 120000) throw Error('Connection timed out');
        await new Promise(resolve => setTimeout(resolve, 100));
    }
    code.value = '';
    el('section').hidden = true;
    await peer.start({ game: 'rally', player, inputs: 3600, inputDelay: 1, draw: true,
        live: true, paced: true, deadlineMs: 180000 }, { bindings });
    let last = performance.now(), previous = 0;
    const timer = setInterval(() => {
        const { frames, ping, depth } = peer.progress();
        const now = performance.now();
        const fps = Math.round(1000 * (frames - previous) / (now - last));
        el('output').textContent = (player ? 'Pink · right' : 'Mint · left') +
            ' · ' + fps + ' fps · ' + Math.round(ping) + ' ms · peak rollback ' + depth;
        previous = frames;
        last = now;
        if (peer.result()) {
            clearInterval(timer);
            const r = peer.result();
            if (r.status === 'complete') {
                const type = side => r.route?.[side]?.split(' ')[0] ?? 'unknown';
                el('#summary').textContent = [
                    type('local') + ' to ' + type('remote'),
                    (r.transport.roundTripMs.p50 ?? '?') + ' ms median RTT',
                    r.shown.frames + ' pictures', r.rollbacks.count + ' rollbacks',
                    r.timing.driftMs + ' ms drift', r.final.checksums.length + ' checksums',
                ].join(' | ');
            }
            peer.releaseMatch();
        }
    }, 1000);
}
