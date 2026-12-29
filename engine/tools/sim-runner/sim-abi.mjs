// JS wrapper for the raw-ABI ff-sim module (crates/ff-sim/src/abi.rs): instantiates ff_sim.wasm
// with its three `ff.*` imports and exposes the same `Sim` class and `simMemory()` that the old
// wasm-bindgen glue did, so tools can load either kind of build.
//
//   const { Sim, simMemory } = loadSim(wasmBytes, { fileExists, readFile, log });
//
// The module keeps no JS objects: every value crosses as a number, and strings travel through
// linear memory (in: ff_alloc + write + ff_free; out: returned length at ff_out_ptr()).

const enc = new TextEncoder();
const dec = new TextDecoder();

/**
 * @param {BufferSource} wasmBytes the module
 * @param {{ fileExists(rel: string): boolean, readFile(rel: string): Uint8Array, log(line: string): void }} host
 */
export function loadSim(wasmBytes, host) {
    let ex = null;
    const mem = () => new Uint8Array(ex.memory.buffer); // fresh view: memory may have grown
    const str = (ptr, len) => dec.decode(mem().subarray(ptr >>> 0, (ptr >>> 0) + (len >>> 0)));

    // file_size is always followed by read_file for the same path, so keep the bytes between.
    let cached = { path: null, bytes: null };
    const load = (rel) => {
        if (cached.path !== rel) cached = { path: rel, bytes: host.readFile(rel) };
        return cached.bytes;
    };
    const imports = {
        ...(host.methodProfile && { method_profile: {
            register(id, ptr, len) { host.methodProfile.register(id, str(ptr, len)); },
            enter: host.methodProfile.enter,
            leave: host.methodProfile.leave,
        } }),
        ff: {
            file_size(ptr, len) {
                const rel = str(ptr, len);
                if (!host.fileExists(rel)) return -1;
                return load(rel).byteLength;
            },
            read_file(ptr, len, dst) {
                const bytes = load(str(ptr, len));
                mem().set(bytes, dst >>> 0);
                markDirty(dst >>> 0, bytes.byteLength);
                cached = { path: null, bytes: null };
            },
            log(ptr, len) {
                host.log(str(ptr, len));
            },
        },
    };
    // Pages the host writes itself must be marked too, in builds instrumented by wasm-dirty.
    const markDirty = (dst, n) => {
        if (!n || !ex.ff_dirty_map) return;
        mem().fill(1, (ex.ff_dirty_map() >>> 0) + (dst >>> 12), (ex.ff_dirty_map() >>> 0) + ((dst + n - 1) >>> 12) + 1);
    };
    const instance = new WebAssembly.Instance(new WebAssembly.Module(wasmBytes), imports);
    ex = instance.exports;

    /** Call `fn(ptr, len, ...rest)` with `s` copied into linear memory for the duration. */
    const withStr = (s, fn) => {
        const bytes = enc.encode(s);
        const ptr = ex.ff_alloc(bytes.length) >>> 0;
        mem().set(bytes, ptr);
        markDirty(ptr, bytes.length);
        try {
            return fn(ptr, bytes.length);
        } finally {
            ex.ff_free(ptr, bytes.length);
        }
    };
    /** Read a string result: `len` bytes at ff_out_ptr(). */
    const out = (len) => str(ex.ff_out_ptr(), len);

    class Sim {
        constructor(baseUrl, root, air, width, height) {
            const h = withStr(baseUrl, (bp, bl) =>
                withStr(root, (rp, rl) => ex.ff_sim_new(bp, bl, rp, rl, air ? 1 : 0, width, height)),
            );
            if (!h) throw new Error(out(ex.ff_out_len()));
            this.h = h;
        }
        load_script(text) {
            const r = withStr(text, (p, l) => ex.ff_sim_load_script(this.h, p, l));
            if (r < 0) throw new Error(out(ex.ff_out_len()));
            return r;
        }
        key(down, code) {
            withStr(code, (p, l) => ex.ff_sim_key(this.h, down ? 1 : 0, p, l));
        }
        mouse(kind, x, y) {
            ex.ff_sim_mouse(this.h, kind, x, y);
        }
        setDrawDisplayList(on) {
            ex.ff_sim_set_draw_display_list(this.h, on ? 1 : 0);
        }
        step() {
            ex.ff_sim_step(this.h);
        }
        steps() {
            return ex.ff_sim_steps(this.h);
        }
        frame_rate() {
            return ex.ff_sim_frame_rate(this.h);
        }
        root_frame() {
            return ex.ff_sim_root_frame(this.h);
        }
        sim_time_ms() {
            return ex.ff_sim_time_ms(this.h);
        }
        take_trace() {
            return out(ex.ff_sim_take_trace(this.h));
        }
        take_fetch_log() {
            return out(ex.ff_sim_take_fetch_log(this.h));
        }
        render_counts() {
            return out(ex.ff_sim_render_counts(this.h));
        }
        mem_stats() {
            return out(ex.ff_sim_mem_stats(this.h));
        }
        byteArrayStats() {
            return out(ex.ff_sim_bytearray_stats(this.h));
        }
        display_fingerprint(maxDepth) {
            return out(ex.ff_sim_display_fingerprint(this.h, maxDepth));
        }
        setGcPacing(sleep, minSleep, mark, trace, keep, drop, free) {
            ex.ff_sim_set_gc_pacing(this.h, sleep, minSleep, mark, trace, keep, drop, free);
        }
        free() {
            ex.ff_sim_free(this.h);
            this.h = 0;
        }
    }

    return { Sim, simMemory: () => ex.memory, setRngSeed: (s) => ex.ff_set_rng_seed(s >>> 0), exports: ex };
}
