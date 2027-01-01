// The Worker of one peer: its own game, its own snapshots, its own GGRS session. The page only
// carries packets between here and the data channel, draws, and plays sound.

import initGgrs, { Endpoint, Sha256Stream, request_stride } from '/ggrs/ggrs_wasm.js';
import { DelayLine } from './delay-line.mjs';
import { LiveInput } from './keyboard.mjs';
import { nextDeadline, deferPicture, STARTUP_FRAMES, appliedInputs, spread, tickReport } from './metrics.mjs';
import { Netplay } from './netplay.mjs';
import { TraceEndpoint } from './trace-endpoint.mjs';

const GAME = 0, CONTROL = 1; // first byte of every packet
const PROTOCOL = 2;
const MAX_PREDICTION = 8;
const FPS = 30;

const post = (message, transfer) => self.postMessage(message, transfer);
const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, Math.max(0, ms)));
const hex64 = (n) => n.toString(16).padStart(16, '0');
const sha256 = (bytes) => { const sha = new Sha256Stream(); sha.update(bytes); return sha.hex(); };

/** The same clock in the page and in the Worker, to time a picture from input to drawing. */
const sharedNow = () => performance.timeOrigin + performance.now();

let line = null, closed = false, lastPacketAt = 0;
const early = [], gamePackets = [], controls = [];

function arrive(packet) {
    lastPacketAt = performance.now();
    line.push(packet, lastPacketAt);
}

/** Sort what has got through the delay line. */
function drain(now) {
    for (const packet of line.release(now)) {
        if (packet[0] === GAME) gamePackets.push(packet.subarray(1));
        else if (packet[0] === CONTROL) controls.push(JSON.parse(new TextDecoder().decode(packet.subarray(1))));
        else throw new Error(`unknown packet kind ${packet[0]}`);
    }
}

function sendPacket(kind, bytes) {
    const packet = new Uint8Array(1 + bytes.length);
    packet[0] = kind;
    packet.set(bytes, 1);
    post({ type: 'send', packet }, [packet.buffer]);
}
const sendControl = (message) => sendPacket(CONTROL, new TextEncoder().encode(JSON.stringify(message)));

const takeControl = (type) => {
    const i = controls.findIndex((c) => c.type === type);
    return i < 0 ? null : controls.splice(i, 1)[0];
};

/** Before the match only: wait for one message of the other side. */
async function expectControl(type, timeoutMs) {
    const end = performance.now() + timeoutMs;
    for (;;) {
        drain(performance.now());
        const message = takeControl(type);
        if (message) return message;
        if (closed) throw new Error(`the channel closed while waiting for '${type}'`);
        if (performance.now() > end) throw new Error(`no '${type}' from the other side in ${timeoutMs} ms`);
        await sleep(5);
    }
}

const differences = (local, remote) => [...new Set([...Object.keys(local), ...Object.keys(remote)])]
    .filter((field) => local[field] !== remote[field])
    .map((field) => ({ field, local: local[field] ?? null, remote: remote[field] ?? null }));

function memoryHash(game) {
    const sha = new Sha256Stream();
    game.hashInto(sha);
    return sha.hex();
}

async function loadGame({ game: name, scenario = 'split', test }) {
    if (name === 'rally') {
        const { loadRally } = await import('./rally-game.mjs');
        return loadRally(sha256);
    }
    if (name === 'fixture') {
        const { FixtureGame, fixtureInputs } = await import('./fixture-game.mjs');
        return { identity: { guest: 'fixture-1' }, inputs: fixtureInputs, boot: async () => new FixtureGame() };
    }
    const { loadSsf2 } = await import('./ssf2-game.mjs');
    return loadSsf2(scenario, sha256, test?.reserveMatchMemory === true);
}

/** What two runs must agree on at the last frame. Call it with the game exactly there. */
function verdict(game, sums, pcmSha, applied, packScene) {
    const memorySha256 = memoryHash(game);
    // A peer draws this with the textures it sent earlier, the reference without any.
    if (packScene) {
        const picture = game.picture((commands) => packScene(commands));
        post({ type: 'finalPicture', ...picture }, [picture.rgbaBuffer]);
    }
    return {
        frame: game.frame,
        memorySha256,
        displayFp: game.fingerprint(), // last, because it runs engine code
        confirmedPcmSha256: pcmSha.hex(),
        checksums: sums.slice(0, game.frame + 1).map(hex64),
        appliedInputs: applied.slice(0, game.frame), // of both players, for every frame
    };
}

async function scenePacker(config, game = null) {
    if (!config.draw) return null;
    if (config.game === 'rally') return rgba => rgba;
    return (await import('/scene-cache.mjs')).sceneCache(undefined, { guestMemory: game?.ex?.memory });
}

/**
 * The same inputs on the same frames, with no network, no prediction and no rollback: those of the
 * automated match, or `config.applied`, what each frame of an earlier match used.
 */
async function reference(config, loaded) {
    const game = await loaded.boot();
    const base = memoryHash(game);
    const applied = config.applied ?? appliedInputs([loaded.inputs(0), loaded.inputs(1)], config.inputs, config.inputDelay);
    const pcmSha = new Sha256Stream();
    const sums = [game.checksum()];
    const stages = config.stages ? [game.stageHash()] : null;
    const wanted = [...config.capture ?? []];
    for (const [input0, input1] of applied) {
        game.step(input0, input1);
        sums.push(game.checksum());
        pcmSha.update(game.pcm());
        stages?.push(game.stageHash());
        game.fold(game.frame);
        if (game.frame === wanted[0]) {
            wanted.shift();
            const packAll = await scenePacker(config, game);
            const drawn = new Promise((resolve) => { onDrawn = resolve; });
            const picture = game.picture((commands) => packAll(commands));
            post({ type: 'frame', frame: game.frame, ...picture }, [picture.rgbaBuffer]);
            await drawn;
        }
    }
    return { status: 'reference', identity: loaded.identity, grantedPages: game.grantedPages, inputDelay: config.inputDelay, baseMemorySha256: base, stages,
        final: verdict(game, sums, pcmSha, applied, await scenePacker(config, game)) };
}

/** A match against the other peer, or with `config.trace` alone, with the fixed corrections of trace-endpoint.mjs. */
async function play(config, loaded, ggrsSha256) {
    const { scripts } = await (await fetch('/host.json')).json();
    const identity = {
        protocol: PROTOCOL, scripts, ggrs: ggrsSha256, maxPrediction: MAX_PREDICTION, fps: FPS,
        inputDelay: config.inputDelay, inputs: config.inputs, scenario: config.scenario ?? 'split', keyboard: Boolean(config.live), ...loaded.identity, ...config.test?.identity,
    };
    if (!config.trace) {
        sendControl({ type: 'hello', identity });
        const hello = await expectControl('hello', 20000);
        const mismatches = differences(identity, hello.identity);
        if (mismatches.length) return { status: 'rejected', stage: 'identity', mismatches };
    }

    post({ type: 'phase', phase: 'booting' });
    if (config.test?.failBoot) throw new Error('this peer cannot start (test)');
    const game = await loaded.boot();
    const base = { baseMemorySha256: memoryHash(game) };
    if (game.grantedPages !== undefined) {
        base.requestedPages = (loaded.identity.reserveMiB ?? 0) * 16;
        base.grantedPages = game.grantedPages;
    }
    if (!config.trace) {
        sendControl({ type: 'ready', base });
        const ready = await expectControl('ready', 180000);
        const baseMismatches = differences(base, ready.base);
        if (base.grantedPages !== base.requestedPages || ready.base.grantedPages !== ready.base.requestedPages) {
            return { status: 'rejected', stage: 'memory reservation', identity, ...base,
                peerGrantedPages: ready.base.grantedPages, mismatches: baseMismatches };
        }
        if (baseMismatches.length) return { status: 'rejected', stage: 'starting state', mismatches: baseMismatches };
    }

    if (config.test?.desyncAt !== undefined) { // test only: this copy plays one frame with a wrong key
        const step = game.step.bind(game);
        game.step = (a, b) => step(a ^ (game.frame === config.test.desyncAt ? 32 : 0), b);
    }

    live = config.live ? new LiveInput() : null;
    const pcmSha = new Sha256Stream();
    const endpoint = config.trace ? new TraceEndpoint([loaded.inputs(0), loaded.inputs(1)], config.inputs)
        : new Endpoint(config.player, MAX_PREDICTION, config.inputDelay, FPS, 3000, 500, 1);
    // Reproduce a recorded input stream over real WebRTC for the pacing benchmark.
    const recorded = config.test?.recorded;
    const net = new Netplay({
        endpoint, game, stride: request_stride(), maxPrediction: MAX_PREDICTION,
        inputs: config.inputs, inputDelay: config.inputDelay, inputAt: live ? (i) => live.at(i) : recorded ? (i) => recorded[i] : loaded.inputs(config.player),
        receive: (now) => { drain(now); return gamePackets.splice(0); },
        send: (bytes) => sendPacket(GAME, bytes),
        onConfirmed: (frame, pcm) => {
            pcmSha.update(pcm);
            post({ type: 'audio', frame, pcm }, [pcm.buffer]);
        },
    });

    const packScene = await scenePacker(config, game);
    const drawing = { busy: false, reset: true, skipped: 0 };
    // When each input was given, and how long until a picture that contains it was drawn.
    const givenAt = [], responseMs = [];
    let messageMs = Infinity;
    onDrawn = ({ needsBase, frame, at }) => {
        drawing.busy = false;
        drawing.reset ||= needsBase;
        messageMs = Math.min(messageMs, sharedNow() - at); // negative if the two clocks disagree
        if (needsBase) return;
        for (let i = responseMs.length; i < config.inputs && i + config.inputDelay < frame; i++) responseMs.push(at - givenAt[i]);
    };

    const ticks = [];
    const queues = { unacknowledgedInputs: 0 };
    const counts = {};
    // The receiver may already have future inputs when delivery is suspended.
    // Record the actual confirmation boundary on the first refused tick.
    const forcedWaits = [];
    let injectedFrame = null;
    const stalls = [config.test?.stall ?? []].flat(); // each one once, in this order
    let finished = false, remoteFinished = Boolean(config.trace), stallUntil = null, status = null, failedAt = null;
    post({ type: 'phase', phase: 'playing' });
    const started = performance.now();
    const paced = Boolean(config.paced);
    let next = started, deferred = false, latePictures = 0;

    while (!status) {
        const now = performance.now();
        const { vanishAt, closeAt, junkAt } = config.test ?? {};
        if (line.stalled && now >= stallUntil) line.stalled = false;
        if (net.frame >= stalls[0]?.frame) {
            injectedFrame = stalls[0].frame;
            line.stalled = true;
            stallUntil = now + stalls.shift().ms;
        }
        if (net.frame === vanishAt) { post({ type: 'vanish' }); return new Promise(() => {}); }
        if (net.frame === closeAt) { post({ type: 'close' }); return { status: 'closed by test' }; }
        if (net.frame === junkAt) sendPacket(GAME, new Uint8Array([255, 255, 255]));

        const outcome = net.tick(now);
        drawing.maxDepth = Math.max(drawing.maxDepth ?? 0, net.depth ?? 0);
        if (line.stalled && injectedFrame !== null && outcome === 'stalled') {
            forcedWaits.push({ injectedFrame, frame: net.frame, confirmed: endpoint.confirmed_frame() });
            injectedFrame = null;
        }
        counts[outcome] = (counts[outcome] ?? 0) + 1;
        if (outcome === 'advanced') givenAt.push(performance.timeOrigin + now);
        // GGRS advances beyond the match to confirm the last inputs. Never show
        // those extra Rally frames before restoring the verified final picture.
        const drainingRally = config.game === 'rally' && net.frame > net.lastFrame;
        if (outcome === 'advanced' && packScene && !drainingRally) {
            deferred = paced && deferPicture(performance.now(), next, deferred);
            if (deferred) latePictures++;
            if (drawing.busy || deferred) drawing.skipped++;
            else {
                const picture = game.picture((commands) => packScene(commands, drawing.reset));
                drawing.reset = false;
                drawing.busy = true;
                post({ type: 'frame', frame: net.frame, depth: drawing.maxDepth, ...picture }, [picture.rgbaBuffer]);
            }
        }
        const parts = game.watch.take();
        if (['advanced', 'stalled', 'skipped'].includes(outcome)) {
            ticks.push({ frame: net.frame, at: now - started, ms: performance.now() - now, outcome, depth: net.depth, parts });
        }
        queues.unacknowledgedInputs = Math.max(queues.unacknowledgedInputs, endpoint.unacknowledged());

        if (!finished && net.complete) { finished = true; if (!config.trace) sendControl({ type: 'finished' }); }
        if (takeControl('finished')) remoteFinished = true;
        if (finished && remoteFinished) status = 'complete';
        else if (net.failure === 'desync') {
            // Keep answering for a moment, so that the other side can find the mismatch itself.
            failedAt ??= now;
            if (now - failedAt > 500) status = 'desync';
        } else if (net.failure) status = net.failure;
        else if (closed) status = 'disconnected';
        // Both sides were ready a moment ago, and GGRS itself has no time limit for its handshake.
        else if (outcome === 'synchronizing' && now - started > 10000) status = 'disconnected';
        else if (now - started > config.deadlineMs) status = 'deadline';

        if (paced) {
            const end = performance.now();
            next = nextDeadline(next, end, outcome);
            await sleep(outcome === 'stalled' ? 250 / FPS : next - end);
            continue;
        }
        next += 1000 / FPS;
        if (next < performance.now() - 2000 / FPS) next = performance.now(); // too far behind: do not race to catch up
        await sleep(next - performance.now());
    }

    const { stats } = net;
    const depths = {};
    for (const d of stats.depths) depths[d] = (depths[d] ?? 0) + 1;
    const details = game.details?.();
    const result = {
        status, identity, ...base, player: config.player, match: config.match ?? null,
        startedAt: performance.timeOrigin + started,
        stoppedAtFrame: net.frame, playedMs: performance.now() - started, msSinceLastPacket: performance.now() - lastPacketAt,
        channelClosed: closed,
        maxPrediction: MAX_PREDICTION,
        keyboard: live && { changes: live.log, inputs: live.inputs },
        rollbacks: { count: stats.loads, depth: spread(stats.depths), byDepth: depths, to: stats.rolledBackTo, depths: stats.depths, wrongPredictions: stats.wrongPredictions, correctedFrames: stats.correctedFrames },
        ticks: { ...counts, thresholdTicks: stats.thresholdTicks },
        stalls: stats.stalls, forcedWaits,
        packets: { out: stats.packetsOut, in: stats.packetsIn },
        queues: { ...queues, incoming: line.highWater },
        injectedDelayMs: { ...config.delay, measuredWait: spread(line.waits) },
        inputDelay: config.inputDelay,
        timing: tickReport(ticks, net.lastFrame),
        // From giving an input until the first picture that contains it was handed to the graphics card.
        // Its own work and the screen come on top.
        inputToPictureMs: { ...spread(responseMs.slice(STARTUP_FRAMES)), quickestMessageMs: Number.isFinite(messageMs) ? messageMs : null },
        raw: { ticks, steps: stats.steps, responseMs },
        drawingSkipped: drawing.skipped, latePictures, paced,
        soundsDroppedBeforePlaying: stats.soundsDropped,
        snapshotMemory: details?.memory,
        events: net.events,
    };
    if (status === 'complete') {
        game.restore(net.lastFrame);
        result.final = verdict(game, net.sums, pcmSha, net.used, packScene);
        if (config.trace) return result;
        // Both sides tell each other what they got, so two computers need no third one to compare.
        const { checksums, appliedInputs: applied, ...digest } = result.final;
        Object.assign(digest, { checksums: checksums.join(), appliedInputs: applied.join() });
        for (const key of ['checksums', 'appliedInputs']) digest[key] = sha256(new TextEncoder().encode(digest[key]));
        sendControl({ type: 'final', digest });
        const theirs = await expectControl('final', 60000).catch((error) => ({ error: String(error) }));
        result.differencesToPeer = theirs.digest ? differences(digest, theirs.digest) : [{ field: 'final', error: theirs.error }];
        if (config.game === 'rally' && result.differencesToPeer.length) {
            result.status = theirs.digest ? 'desync' : 'unverified';
        }
    }
    return result;
}

let onDrawn = () => {};
let live = null; // the keyboard of this player, if a person plays
self.onmessage = async ({ data }) => {
    if (data.type === 'packet') { if (line) arrive(data.packet); else early.push(data.packet); return; }
    if (data.type === 'closed') { closed = true; return; }
    if (data.type === 'keys') { live?.change(data); return; }
    if (data.type === 'drawn') { onDrawn(data); return; }
    const { config } = data;
    try {
        line = new DelayLine(config.delay);
        for (const packet of early.splice(0)) arrive(packet);
        const module = new Uint8Array(await (await fetch('/ggrs/ggrs_wasm_bg.wasm')).arrayBuffer());
        await initGgrs({ module_or_path: module });
        const loaded = await loadGame(config);
        const result = config.reference ? await reference(config, loaded) : await play(config, loaded, sha256(module));
        post({ type: 'result', result });
    } catch (error) {
        post({ type: 'result', result: { status: 'error', error: `${error}\n${error?.stack ?? ''}` } });
    }
};
