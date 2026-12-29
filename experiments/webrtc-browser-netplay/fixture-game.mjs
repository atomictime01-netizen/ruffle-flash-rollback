// A tiny deterministic game for fast tests of the network code. Every input bit reaches every word
// of the state within a few frames, so no wrong prediction can go unnoticed.

import { Stopwatch } from './stopwatch.mjs';

export class FixtureGame {
    constructor() {
        this.watch = new Stopwatch();
        this.frame = 0;
        this.state = Uint32Array.from({ length: 64 }, (_, i) => Math.imul(i + 1, 0x9e3779b1));
        this.ring = new Map([[0, this.state.slice()]]);
        this.oldest = 0;
    }

    step(input0, input1) { this.watch.time('simulation', () => this._step(input0, input1)); }

    _step(input0, input1) {
        const s = this.state;
        this.frame++;
        for (let i = 0; i < s.length; i++) {
            const left = s[(i + s.length - 1) % s.length];
            s[i] = Math.imul(s[i] ^ (left >>> 15) ^ (i % 2 ? input1 : input0) ^ this.frame, 0x85ebca6b) + left;
        }
        this.ring.set(this.frame, s.slice());
    }

    restore(frame) {
        const saved = this.ring.get(frame);
        if (!saved) throw new Error(`frame ${frame} is not in the ring`);
        this.state.set(saved);
        for (const f of this.ring.keys()) if (f > frame) this.ring.delete(f);
        this.frame = frame;
    }

    fold(frame) {
        while (this.oldest < frame && this.frame - this.oldest > 8) this.ring.delete(this.oldest++);
    }

    checksum() {
        let a = 0x811c9dc5, b = this.frame;
        for (const w of this.state) {
            a = Math.imul(a ^ w, 0x01000193);
            b = Math.imul(b ^ (w >>> 7) ^ a, 0x85ebca6b);
        }
        return (BigInt(a >>> 0) << 32n) | BigInt(b >>> 0);
    }

    pcm() { return new Uint8Array(this.state.buffer.slice(0, 32)); }
    fingerprint() { return this.checksum().toString(16).padStart(16, '0'); }
    hashInto(sha) { sha.update(new Uint8Array(this.state.buffer)); }
}

/**
 * A different input stream for each player. It changes every frame, so every prediction is wrong, and
 * no input is 0, so none can be mistaken for the neutral one.
 */
export function fixtureInputs(player) {
    let s = 0x1234567 + player * 0x9e3779b1 >>> 0;
    const inputs = [];
    let held = 0;
    for (let i = 0; i < 4096; i++) {
        s ^= s << 13; s >>>= 0; s ^= s >>> 17; s ^= s << 5; s >>>= 0;
        held ^= 1 << (s >>> 8) % 6;
        inputs.push(held | 64);
    }
    return (i) => inputs[i];
}
