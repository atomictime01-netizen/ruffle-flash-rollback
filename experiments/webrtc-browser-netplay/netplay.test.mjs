// Two real GGRS sessions and Netplay under a clock that the test moves, so thousands of matches with
// different delays and starting moments take seconds. Needs build.mjs to have run.
//   node --test experiments/webrtc-browser-netplay/netplay.test.mjs

import assert from 'node:assert/strict';
import fs from 'node:fs';
import test from 'node:test';

const RealDate = Date;
let clock = 1000;
globalThis.performance = { now: () => clock }; // GGRS reads both
globalThis.Date = class extends RealDate { constructor() { super(1.7e12 + clock); } };

const built = new URL('../../target/task017/ggrs-web/', import.meta.url);
const ggrs = await import(new URL('ggrs_wasm.js', built));
ggrs.initSync({ module: fs.readFileSync(new URL('ggrs_wasm_bg.wasm', built)) });
const { Netplay } = await import('./netplay.mjs');
const { DelayLine } = await import('./delay-line.mjs');
const { FixtureGame, fixtureInputs } = await import('./fixture-game.mjs');
const { appliedInputs } = await import('./metrics.mjs');
const { LiveInput } = await import('./keyboard.mjs');
const { TraceEndpoint } = await import('./trace-endpoint.mjs');

const TICK = 1000 / 30, INPUTS = 60, DELAYS = [0, 1, 2];
const players = [fixtureInputs(0), fixtureInputs(1)];

/** The checksum of every frame of a run without network that uses these inputs. */
function checksums(applied) {
    const game = new FixtureGame();
    return [game.checksum(), ...applied.map(([a, b]) => { game.step(a, b); return game.checksum(); })];
}
/** For each input delay: the inputs every frame must use, and the checksums they lead to. */
const wanted = DELAYS.map((delay) => {
    const applied = appliedInputs(players, INPUTS, delay);
    return { applied, sums: checksums(applied) };
});

function peer(player, inputDelay, options) {
    return new Netplay({
        endpoint: new ggrs.Endpoint(player, 8, inputDelay, 30, 3000, 500, 1), stride: ggrs.request_stride(), game: new FixtureGame(),
        maxPrediction: 8, inputs: INPUTS, inputDelay, inputAt: players[player], ...options,
    });
}

/** A whole match; `late` starts `startLater` ms after the other. Returns what went wrong, or null. */
function match({ inputDelay, delays, late, startLater, seen }) {
    clock += 1000;
    const start = clock;
    const sides = delays.map((delay, player) => ({ player, line: new DelayLine(delay), wire: [], next: start + (player === late ? startLater : 0), net: null }));
    for (;;) {
        const me = sides[0].next <= sides[1].next ? sides[0] : sides[1];
        clock = me.next;
        me.next += TICK;
        me.net ??= peer(me.player, inputDelay, {
            receive(now) {
                while (me.wire.length && me.wire[0].at <= now) { const { at, bytes } = me.wire.shift(); me.line.push(bytes, at); }
                return me.line.release(now);
            },
            send: (bytes) => sides[1 - me.player].wire.push({ at: clock + 1, bytes }),
        });
        me.net.tick(clock);
        if (me.net.failure) return `${me.net.failure} at frame ${me.net.frame}`;
        if (sides.every((s) => s.net?.complete)) break;
        if (clock - start > 30000) return 'not finished';
    }
    const want = wanted[inputDelay];
    for (const { net } of sides) {
        for (let f = 0; f <= INPUTS + inputDelay; f++) if (net.sums[f] !== want.sums[f]) return `frame ${f} is wrong`;
        for (const [f, [a, b]] of want.applied.entries()) if (net.used[f][0] !== a || net.used[f][1] !== b) return `frame ${f} used other inputs`;
        seen.limits += net.stats.thresholdTicks > 0;
        seen.fromFrame8 += net.stats.stalls.some((s) => s.frame === 8);
        seen.deepest = Math.max(seen.deepest, ...net.stats.depths);
    }
    return null;
}

test('the wanted timelines are right: neutral padding, then every input once', () => {
    for (const delay of DELAYS) {
        const { applied } = wanted[delay];
        assert.equal(applied.length, INPUTS + delay);
        assert.deepEqual(applied.slice(0, delay), Array(delay).fill([0, 0]));
        assert.deepEqual(applied.slice(delay), wanted[0].applied); // the run without delay, moved
        for (const i of [0, INPUTS - 1]) for (const input of players) assert.notEqual(input(i), 0);
    }
    // With no delay: the plain run of TASK-016, written out here on its own.
    const game = new FixtureGame(), sums = [game.checksum()];
    while (game.frame < INPUTS) { game.step(players[0](game.frame), players[1](game.frame)); sums.push(game.checksum()); }
    assert.deepEqual(wanted[0].sums, sums);
    assert.equal(new Set(DELAYS.map((d) => wanted[d].sums.at(-1))).size, 3);
});

for (const inputDelay of DELAYS) test(`input delay ${inputDelay}: every connection delay and starting moment gives the result of a run without network`, () => {
    const failures = {}, seen = { limits: 0, fromFrame8: 0, deepest: 0 };
    let random = 12345;
    const upTo = (n) => { random = Math.imul(random, 48271) >>> 0; return (random / 2 ** 32) * n; };
    for (const [a, b] of [[0, 0], [100, 67], [67, 100], [100, 0], [133, 133], [150, 150], [200, 200], [250, 250], [300, 50]]) {
        for (let i = 0; i < 150; i++) {
            const delays = [a, b].map((delayMs) => ({ delayMs, jitterMs: 20, seed: 1 + Math.floor(upTo(1e9)) }));
            const wrong = match({ inputDelay, seen, delays, late: i % 2, startLater: delays[i % 2].delayMs + upTo(40) });
            if (wrong) (failures[`${a}/${b}`] ??= []).push(wrong);
        }
    }
    assert.deepEqual(failures, {});
    assert.ok(seen.fromFrame8 > 100, `only ${seen.fromFrame8} peers waited at the first prediction limit`);
    assert.equal(seen.deepest, inputDelay === 0 ? 8 : 7);
});

test('the fixed trace corrects 2 and 3 frames in turn, with real wrong guesses, and ends like a run without network', () => {
    const net = new Netplay({
        endpoint: new TraceEndpoint(players, INPUTS), stride: 5, game: new FixtureGame(), maxPrediction: 8,
        inputs: INPUTS, inputDelay: 0, inputAt: players[0], receive: () => [], send() {},
    });
    const outcomes = new Set();
    while (!net.complete) outcomes.add(net.tick(0));
    assert.deepEqual([...outcomes], ['advanced']);
    assert.deepEqual(net.sums.slice(0, INPUTS + 1), wanted[0].sums);
    assert.deepEqual(net.used.slice(0, INPUTS), wanted[0].applied);
    const { stats } = net;
    assert.deepEqual(stats.rolledBackTo.slice(0, 4), [3, 7, 13, 17]);
    assert.deepEqual(stats.depths.slice(0, 4), [2, 3, 2, 3]);
    // The first guess after the last known input can be right only if the key did not change, and here it always does.
    const inTime = stats.depths.filter((d, i) => stats.rolledBackTo[i] + d <= INPUTS);
    assert.ok(stats.wrongPredictions >= inTime.reduce((a, b) => a + b, 0) * 0.9, `${stats.wrongPredictions} wrong guesses`);
    assert.ok(stats.correctedFrames >= stats.wrongPredictions);
});

test('a longer input delay than 2 frames is refused', () => {
    assert.throws(() => new ggrs.Endpoint(0, 8, 3, 30, 3000, 500, 1), /0 to 2 frames/);
});

test('the delay line keeps the order whatever the jitter', () => {
    const line = new DelayLine({ delayMs: 5, jitterMs: 500, seed: 9 });
    const out = [];
    for (let now = 0; now < 2000; now += 3) {
        if (now < 1500) line.push(now, now);
        for (const sent of line.release(now)) { assert.ok(now - sent >= 5); out.push(sent); }
    }
    out.push(...line.release(1e9));
    assert.deepEqual(out, Array.from({ length: 500 }, (_, i) => i * 3));
});

function directPair(inputAt0, inputDelay = 0) {
    const inbox = [[], []], sounds = [];
    const nets = [0, 1].map((p) => peer(p, inputDelay, {
        inputs: 300, receive: () => inbox[p].splice(0), send: (bytes) => inbox[1 - p].push(bytes),
        onConfirmed: (f) => { if (p === 0) sounds.push(f); }, ...(p === 0 && inputAt0 && { inputAt: inputAt0 }),
    }));
    for (let i = 0; i < 40; i++) { clock += TICK; for (const net of nets) net.tick(clock); }
    assert.ok(nets[0].frame > 20);
    /** The next packet with inputs from player 1 to player 0. */
    const inputPacket = () => {
        clock += TICK;
        nets[1].tick(clock);
        const i = inbox[0].findIndex((b) => new DataView(b.buffer, b.byteOffset).getUint32(2, true) === 2);
        assert.ok(i >= 0);
        return { at: i, bytes: inbox[0][i] };
    };
    return { inbox, nets, sounds, inputPacket };
}

for (const inputDelay of DELAYS) test(`input delay ${inputDelay}: a peer that says it is gone inside an input packet ends the match`, () => {
    const { nets, sounds, inputPacket } = directPair(undefined, inputDelay);
    inputPacket().bytes[14 + 5] = 1; // the `disconnected` flag of player 1
    const frame = nets[0].frame, heard = sounds.length;
    for (let i = 0; i < 20; i++) { clock += TICK; nets[0].tick(clock); }
    assert.equal(nets[0].failure, 'disconnected');
    // Its inputs for the next `inputDelay` frames had arrived, and those are real.
    assert.ok(nets[0].frame <= frame + 1 + inputDelay && sounds.length <= heard + 2 + inputDelay, `went on to frame ${nets[0].frame}`);
});

for (const inputDelay of DELAYS) test(`input delay ${inputDelay}: a time-out in the middle of a tick makes no guessed frame final`, () => {
    let pause = 0;
    const { nets, sounds } = directPair((i) => { clock += pause; return players[0](i); }, inputDelay);
    for (let i = 0; i < 85; i++) { clock += TICK; nets[0].tick(clock); } // player 1 is silent
    const heard = sounds.length;
    assert.equal(nets[0].failure, null);
    pause = 400;
    for (let i = 0; i < 3; i++) { clock += TICK; nets[0].tick(clock); }
    assert.equal(nets[0].failure, 'disconnected');
    assert.equal(sounds.length, heard);
});

for (const inputDelay of DELAYS) test(`input delay ${inputDelay}: keys let go by a lost focus stay up on both sides, through every rollback`, () => {
    let rollbacks = 0;
    for (let seed = 1; seed <= 20; seed++) {
        clock += 1000;
        const start = clock;
        const sides = [0, 1].map((player) => {
            const side = { live: new LiveInput(), line: new DelayLine({ delayMs: 60 + 40 * player, jitterMs: 20, seed: seed + player }), wire: [], next: start + player * seed };
            side.net = peer(player, inputDelay, {
                inputAt: (i) => side.live.at(i),
                receive(now) {
                    while (side.wire.length && side.wire[0].at <= now) { const { at, bytes } = side.wire.shift(); side.line.push(bytes, at); }
                    return side.line.release(now);
                },
                send: (bytes) => sides[1 - player].wire.push({ at: clock + 1, bytes }),
            });
            return side;
        });
        const lostAt = [20 + seed, 25 + seed]; // each player holds two keys and then loses the focus
        while (!sides.every((s) => s.net.complete)) {
            const player = sides[0].next <= sides[1].next ? 0 : 1, me = sides[player];
            clock = me.next;
            me.next += TICK;
            if (me.net.frame === lostAt[player] - 8 && !me.live.held) me.live.change({ held: 5, reason: 'down' });
            if (me.net.frame === lostAt[player] && me.live.held) me.live.change({ held: 0, reason: 'blur' });
            me.net.tick(clock);
            assert.ok(!me.net.failure && clock - start < 30000, `${me.net.failure} at frame ${me.net.frame}`);
        }
        const applied = appliedInputs(sides.map((s) => (i) => s.live.inputs[i]), INPUTS, inputDelay);
        const sums = checksums(applied);
        for (const { net } of sides) {
            assert.deepEqual(net.used.slice(0, applied.length), applied);
            assert.deepEqual(net.sums.slice(0, sums.length), sums);
            rollbacks += net.stats.correctedFrames;
        }
        for (const [player, { live }] of sides.entries()) {
            const lost = live.log.find((change) => change.reason === 'blur').after;
            assert.equal(live.inputs[lost], 5);
            assert.ok(live.inputs.slice(lost + 1).every((mask) => mask === 0));
            assert.ok(applied.slice(lost + 1 + inputDelay).every((frame) => frame[player] === 0));
        }
    }
    assert.ok(rollbacks > 0);
});

// The last test: the invalid packet makes GGRS panic, and its module cannot be used after that.
test('packets that are not valid stop the match with an error', () => {
    const { inbox, nets, inputPacket } = directPair();
    inbox[0].push(new Uint8Array([255, 255, 255]));
    assert.throws(() => nets[0].tick(clock), /not a GGRS packet/);
    // Valid encoding, but without the two connection states GGRS expects: it panics.
    const { bytes } = inputPacket();
    inbox[0].splice(0, inbox[0].length, new Uint8Array([...bytes.slice(0, 6), 0, 0, 0, 0, 0, 0, 0, 0, ...bytes.slice(24)]));
    const { error } = console;
    console.error = () => {}; // the panic message
    try { assert.throws(() => nets[0].tick(clock), WebAssembly.RuntimeError); } finally { console.error = error; }
});
