const el = id => document.getElementById(id);
const pause = ms => new Promise(resolve => setTimeout(resolve, ms));

export function iceOptions() {
    const stun = el('stun').value.trim();
    const turn = el('turn').value.trim();
    const username = el('username').value;
    const credential = el('credential').value;
    const relay = el('relay').checked;
    const iceServers = [];
    if (stun) {
        if (!/^stuns?:[^\s/@]+$/i.test(stun)) throw Error('Use a stun: or stuns: address');
        iceServers.push({ urls: stun });
    }
    if (turn) {
        if (!/^turns?:[^\s/@]+$/i.test(turn) || !username || !credential)
            throw Error('Enter a TURN address, username and temporary password');
        iceServers.push({ urls: turn, username, credential });
    }
    if (relay && !turn) throw Error('Relay-only mode requires TURN');
    return { iceServers, iceTransportPolicy: relay ? 'relay' : 'all' };
}

async function signal(data, keepalive = false) {
    const response = await fetch('/room', {
        method: 'POST', headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify(data), keepalive, signal: AbortSignal.timeout(10000),
    });
    if (!response.ok) throw Error(({
        404: 'Room expired or unknown', 409: 'Room already taken', 503: 'Room limit reached',
    })[response.status] ?? 'Signaling failed');
    return response.json();
}

export function setupRooms(action, begin, play) {
    const room = el('room');
    const note = text => { el('status').textContent = text; };
    function readInvite() {
        const fragment = new URLSearchParams(location.hash.slice(1)).get('room');
        if (!fragment || room.readOnly) return;
        history.replaceState(null, '', location.pathname);
        room.value = fragment;
        note('Invite received. Join only if you trust the host.');
    }
    addEventListener('hashchange', readInvite);
    readInvite();
    action('create', async () => {
        await begin('automatic');
        note('Gathering connection details…');
        const offer = await window.peer.offer();
        const host = await signal({ op: 'offer', sdp: offer.sdp });
        const cancel = () => signal({ ...host, op: 'cancel' }, true).catch(() => {});
        addEventListener('pagehide', cancel, { once: true });
        room.value = host.code;
        room.readOnly = true;
        el('invite').value = location.origin + '/#room=' + host.code;
        el('sharing').hidden = false;
        note('Waiting for guest · share the link or room code privately within two minutes');
        try {
            for (;;) {
                await pause(750);
                const { sdp } = await signal({ ...host, op: 'poll' });
                if (sdp) {
                    await window.peer.accept({ type: 'answer', sdp });
                    break;
                }
            }
        } catch (error) {
            cancel();
            throw error;
        } finally {
            removeEventListener('pagehide', cancel);
        }
        await play(0);
    });
    action('enter', async () => {
        const code = room.value.trim().toUpperCase();
        if (!/^[A-Z2-7]{13}$/.test(code)) throw Error('Enter the 13-character room code');
        await begin('automatic');
        note('Joining room…');
        const guest = await signal({ op: 'join', code });
        const answer = await window.peer.answer({ type: 'offer', sdp: guest.sdp });
        await signal({ op: 'answer', code, token: guest.token, sdp: answer.sdp });
        await play(1);
    });
    action('copyInvite', async () => {
        el('invite').select();
        await navigator.clipboard.writeText(el('invite').value);
        el('copyInvite').textContent = 'Copied';
    });
}
