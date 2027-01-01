// The page of one peer. Owns the RTCPeerConnection and its data channel, and moves packets between
// the channel and the Worker. The test runner calls window.peer; it exchanges the two session
// descriptions and never sees a game packet.

import { followKeyboard } from './keyboard.mjs';
import { audioGaps, connectionReport, spread } from './metrics.mjs';

const PING = 2, PONG = 3; // answered here, so they measure the connection and not the game

let pc = null;
let ice = { iceServers: [] };
const ensurePc = () => (pc ??= new RTCPeerConnection(ice));
const worker = new Worker('./peer-worker.mjs', { type: 'module' });
const canvas = document.getElementById('stage');
const status = document.getElementById('status');

const link = { sent: 0, received: 0, bytesOut: 0, bytesIn: 0, bufferedHighWater: 0, roundTripMs: [] };
const shown = { frames: 0, notNewer: 0, resent: 0, lastFrame: 0, drawMs: [] };
const sound = { blocks: 0, duplicates: 0, gaps: 0, lastFrame: 0 };
let channel = null, config = null, result = null, phase = 'connecting', draw = null, speaker = null, frameId = 0, silent = false;
const pageErrors = [];
let finalPicture = null, finalDrawing = null, capture = [];
const captures = [];

function send(packet) {
    if (channel.readyState !== 'open') return; // GGRS or the close event reports the loss
    channel.send(packet);
    link.sent++;
    link.bytesOut += packet.byteLength;
    link.bufferedHighWater = Math.max(link.bufferedHighWater, channel.bufferedAmount);
}

function stamp(kind, time) {
    const packet = new DataView(new ArrayBuffer(9));
    packet.setUint8(0, kind);
    packet.setFloat64(1, time);
    return packet.buffer;
}

function attach(c) {
    channel = c;
    c.binaryType = 'arraybuffer';
    c.onmessage = ({ data }) => {
        if (silent) return;
        link.received++;
        link.bytesIn += data.byteLength;
        const packet = new Uint8Array(data);
        if (packet[0] === PING) return send(stamp(PONG, new DataView(data).getFloat64(1)));
        if (packet[0] === PONG) { link.roundTripMs.push(performance.now() - new DataView(data).getFloat64(1)); return; }
        worker.postMessage({ type: 'packet', packet }, [data]);
    };
    c.onclose = () => worker.postMessage({ type: 'closed' });
    c.onopen = () => {
        const ping = setInterval(() => {
            if (result || c.readyState === 'closed') return clearInterval(ping);
            if (!silent) send(stamp(PING, performance.now()));
        }, 100);
    };
}

async function describe(description) {
    const conn = ensurePc();
    await conn.setLocalDescription(description);
    const deadline = performance.now() + 30000;
    while (conn.iceGatheringState !== 'complete') {
        if (performance.now() > deadline) throw Error('ICE gathering timed out');
        await new Promise(resolve => setTimeout(resolve, 50));
    }
    if (ice.iceTransportPolicy === 'relay' && !conn.localDescription.sdp.includes(' typ relay'))
        throw Error('No relay candidate. Check TURN availability and credentials');
    return conn.localDescription.toJSON();
}

async function openSpeaker() {
    const context = new AudioContext({ sampleRate: 44100, latencyHint: 'interactive' });
    await context.audioWorklet.addModule('./audio-worklet.mjs');
    const node = new AudioWorkletNode(context, 'netplay-sound', { numberOfInputs: 0, outputChannelCount: [2] });
    node.connect(context.destination);
    context.resume();
    return node;
}

async function showFrame(message) {
    const t = performance.now();
    // A replayed frame would not be newer than the last one shown.
    if (message.frame <= shown.lastFrame) shown.notNewer++;
    let needsBase = false;
    try {
        await draw({ ...message, id: ++frameId });
        shown.frames++;
        shown.depth = Math.max(shown.depth ?? 0, message.depth ?? 0);
        shown.lastFrame = message.frame;
        if (message.frame >= capture[0]) {
            capture.shift();
            captures.push({ frame: message.frame, picture: canvas.toDataURL() });
        }
    } catch (error) {
        if (!error.needsBase) throw error;
        needsBase = true;
        shown.resent++;
    }
    shown.drawMs.push(performance.now() - t);
    worker.postMessage({ type: 'drawn', needsBase, frame: message.frame, at: performance.timeOrigin + performance.now() });
}

/** The addresses the connection really uses. */
async function route() {
    if (!pc) return null;
    const stats = [...(await pc.getStats()).values()];
    const selected = stats.find(s => s.type === 'transport' && s.selectedCandidatePairId);
    const pair = stats.find(s => selected ? s.id === selected.selectedCandidatePairId :
        s.type === 'candidate-pair' && (s.nominated || s.selected) && s.state === 'succeeded');
    const end = (id) => { const c = stats.find((s) => s.id === id); return c && `${c.candidateType} ${c.protocol} ${c.address || 'hidden address'}`; };
    return pair ? { local: end(pair.localCandidateId), remote: end(pair.remoteCandidateId) } : null;
}

function finish(value) {
    result ??= {
        ...value, userAgent: navigator.userAgent, connection: pc?.connectionState ?? 'new', pageErrors,
        transport: { ...link, ...connectionReport(link.roundTripMs), roundTrips: link.roundTripMs },
        shown: { ...shown, drawMs: spread(shown.drawMs) }, sound, finalPicture, captures,
    };
    const mismatches = result.mismatches?.map((m) => `${m.field} is ${m.local} here and ${m.remote} there`);
    status.textContent = [result.status, ...mismatches ?? [], result.error ?? ''].join('\n').trim();
    worker.terminate();
    // Closing tells the other side to stop. The delay lets a last message get through, and a finished
    // match stays connected because the other side may still be waiting for our 'finished'.
    if (!['complete', 'reference'].includes(result.status)) setTimeout(() => pc?.close(), 1000);
}

/** What the audio thread really got and played. */
function speakerStats() {
    return new Promise((resolve) => {
        setTimeout(() => resolve({ error: 'no answer from the audio thread' }), 1000);
        speaker.port.onmessage = ({ data }) => resolve(data);
        speaker.port.postMessage({ type: 'stats' });
    });
}

const handlers = {
    send: ({ packet }) => send(packet),
    phase(message) {
        phase = message.phase;
        status.textContent = phase;
        if (phase === 'playing') link.roundTripMs = []; // while loading, both computers are busy with something else
    },
    async result(message) {
        if (speaker) {
            sound.speaker = await speakerStats();
            const { gaps, sampleRate } = sound.speaker;
            if (gaps) sound.silence = { bufferMs: sound.speaker.startupMs, ...audioGaps(gaps, sampleRate, config.stallFrames) };
        }
        await finalDrawing;
        finish({ ...message.result, host: await (await fetch('/host.json')).json(), route: await route() });
    },
    finalPicture(message) {
        finalDrawing = draw({ ...message, id: ++frameId }).then(() => { finalPicture = canvas.toDataURL(); });
        return finalDrawing;
    },
    frame: showFrame,
    audio({ frame, pcm }) {
        sound.blocks++;
        if (frame <= sound.lastFrame) sound.duplicates++;
        else if (frame !== sound.lastFrame + 1) sound.gaps++;
        sound.lastFrame = Math.max(sound.lastFrame, frame);
        speaker?.port.postMessage({ type: 'push', pcmBuffer: pcm.buffer }, [pcm.buffer]);
    },
    // Test only: go silent like a crashed or frozen tab, or close the connection.
    vanish() { silent = true; result = { status: 'vanished by test' }; worker.terminate(); },
    close() { pc?.close(); },
};
worker.onmessage = async ({ data }) => {
    try { await handlers[data.type](data); } catch (error) { finish({ status: 'error', error: `${error}\n${error?.stack ?? ''}` }); }
};
for (const type of ['error', 'unhandledrejection']) addEventListener(type, (event) => pageErrors.push(String(event.reason ?? event.message)));
worker.onerror = (event) => finish({ status: 'error', error: `Worker: ${event.message}` });

window.peer = {
    candidateTypes: () => [...new Set(Array.from(
        (pc?.localDescription?.sdp ?? '').matchAll(/ typ (host|srflx|prflx|relay)\b/g), m => m[1]))],
    configureIce(options) {
        if (pc) throw Error('Connection already started');
        ice = options;
    },
    async offer() {
        const conn = ensurePc();
        attach(conn.createDataChannel('netplay', { ordered: true }));
        return describe(await conn.createOffer());
    },
    async answer(offer) {
        const conn = ensurePc();
        conn.ondatachannel = (event) => attach(event.channel);
        await conn.setRemoteDescription(offer);
        return describe(await conn.createAnswer());
    },
    accept: (answer) => ensurePc().setRemoteDescription(answer),
    isOpen: () => channel?.readyState === 'open',
    async start(options, controls) {
        config = options;
        if (config.draw && config.game === 'rally') {
            const ctx = canvas.getContext('2d');
            draw = async ({ rgbaBuffer }) => {
                ctx.putImageData(new ImageData(new Uint8ClampedArray(rgbaBuffer), 320, 180), 0, 0);
            };
        } else if (config.draw) {
            draw = (await import('/scene.mjs')).scenePresenter(canvas, false);
            capture = config.capture ?? [];
            if (!config.reference) {
                // Yield one macrotask so cold WebGL init and cold AudioContext init do not chain into one long task.
                await new Promise((resolve) => setTimeout(resolve, 0));
                speaker = await openSpeaker();
            }
        }
        if (config.live) {
            const tell = keys => worker.postMessage({ type: 'keys', ...keys });
            if (controls?.connect) controls.connect(tell);
            else followKeyboard(controls?.view ?? window, tell, controls?.bindings);
        }
        worker.postMessage({ type: 'start', config });
    },
    // Called by the one-match LAN page only after both digests and the local save.
    releaseMatch() {
        if (!result) return;
        silent = true;
        pc?.close();
        if (speaker) {
            speaker.disconnect();
            speaker.context.close().catch(() => {});
            speaker = null;
        }
        draw = null;
    },
    progress: () => ({ frames: shown.frames, ping: link.roundTripMs.at(-1) ?? 0, depth: shown.depth ?? 0 }),
    phase: () => phase,
    heard: () => sound.lastFrame, // the last confirmed frame: more than 0 once both sides really play
    result: () => result,
};
