import { loadSim } from './sim-abi.mjs';
import { WasmSwapSnapshot } from './wasm-swap-adapter.mjs';
import { Stopwatch } from './stopwatch.mjs';

const keys = ['KeyW', 'KeyS', 'ArrowUp', 'ArrowDown'];
const encoder = new TextEncoder();

async function read(url) {
    const response = await fetch(url);
    if (!response.ok) throw Error('Missing ' + url);
    return new Uint8Array(await response.arrayBuffer());
}

function check(code, operation) {
    if (code < 0) throw Error(operation + ' failed: ' + code);
}

export async function loadRally(sha256) {
    const [wasm, swf] = await Promise.all([read('soft.wasm'), read('Rally.swf')]);
    return {
        identity: { guest: 'rally-1', wasm: sha256(wasm), swf: sha256(swf) },
        inputs: player => frame => 1 << (Math.floor(frame / (player ? 7 : 5)) % 2),
        boot: async () => new RallyGame(wasm, swf, sha256),
    };
}

class RallyGame {
    constructor(wasm, swf, sha256) {
        const { Sim, exports: ex } = loadSim(wasm, {
            fileExists: name => name === 'Rally.swf', readFile: () => swf, log: console.debug,
        });
        this.ex = ex;
        this.sim = new Sim('file:///rally/', 'Rally.swf', false, 320, 180);
        this.watch = new Stopwatch();
        this.sha256 = sha256;
        for (let i = 0; i < 8; i++) this.sim.step();
        this.sim.take_trace();
        ex.ff_sim_present(this.sim.h);
        this.snap = new WasmSwapSnapshot(ex, { slots: 16384, growAheadSlots: 1024, excludeStack: false });
        this.sums = new Map([[0, 0n]]);
    }

    get frame() { return this.snap.frame; }

    step(left, right) {
        const trace = this.watch.time('simulation', () => {
            const mask = (left & 3) | ((right & 3) << 2);
            keys.forEach((key, i) => this.sim.key(Boolean(mask & (1 << i)), key));
            this.sim.step();
            const state = this.sim.take_trace().trim();
            if (!state) throw Error('Missing Rally trace');
            // Present even during replay. Rendering mutates the VM and belongs in the snapshot.
            this.ex.ff_sim_present(this.sim.h);
            return state;
        });
        this.watch.time('save', () => check(this.snap.save(0), 'save'));
        const digest = this.sha256(encoder.encode(trace));
        this.sums.set(this.frame, BigInt('0x' + digest.slice(0, 16)));
    }

    restore(frame) { check(this.snap.restore(frame), 'restore'); }
    fold(frame) {
        while (this.snap.confirmed < frame) {
            this.sums.delete(this.snap.confirmed);
            check(this.snap.fold(), 'fold');
        }
    }
    checksum() { return this.sums.get(this.frame); }
    pcm() { return new Uint8Array(0); } // The demo is silent.
    hashInto(sha) { sha.update(new Uint8Array(this.ex.memory.buffer)); }
    fingerprint() { return this.sha256(this.pixels()); }
    pixels() {
        const ptr = this.ex.ff_sim_frame_ptr(this.sim.h) >>> 0;
        if (this.ex.ff_sim_frame_len(this.sim.h) !== 320 * 180 * 4) throw Error('Invalid framebuffer');
        return new Uint8Array(this.ex.memory.buffer, ptr, 320 * 180 * 4);
    }
    picture(pack) { return { rgbaBuffer: pack(this.pixels().slice().buffer) }; }
}
