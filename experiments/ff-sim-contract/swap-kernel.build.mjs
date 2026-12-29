#!/usr/bin/env node
// HAG-59 TASK-007 part B: the compiled data plane of the swap snapshot, as a WebAssembly module
// with two memories.
//
//   memory 0  imported ("guest" "memory"): the engine's own linear memory, the very object ff_sim
//             exports. Nothing is copied to reach it and it grows under the kernel's feet.
//   memory 1  defined and exported ("memory"): the tables and lists of wasm-swap-adapter.mjs, then
//             the page pool. It starts at one page; the adapter grows it, a slab at a time.
//
// rustc cannot target multi-memory on wasm32, and the machine has no wat2wasm or wasm-tools, so
// this file writes the binary itself: a few dozen opcodes, no dependency, the same bytes on every
// run (the SHA-256 is the kernel's identity in benchmark reports).
//
//   node experiments/ff-sim-contract/swap-kernel.build.mjs [--out target/hag-59/swap-kernel.wasm]
//
// Exports (every argument is an i32; addresses of lists and tables are in memory 1, page numbers
// are 4 KiB pages of memory 0, `pool` is the address of slot 0 in memory 1):
//   scan_marks(map, from, to, mask, out) -> n    pages p in [from, to) with guest[map + p] != 0 and
//                                                mask[p] == 0, written to out[0..n) in rising order
//   scan_nonzero(from, to, mask, out) -> n       pages in [from, to), not masked, with a non-zero byte
//   range_nonzero(start, end) -> 0 | 1           any non-zero byte in guest[start, end)
//   filter_changed(list, n, latest, pool) -> m   keeps the pages of list whose 4096 bytes differ from
//                                                their slot latest[2 * page] (0xffffffff: all zero);
//                                                v128, 64 bytes a step
//   copy_in(list, slots, n, pool)                pool[slots[i]] = guest page list[i]   (memory.copy 1 0)
//   copy_in_partial(page, slot, valid, pool)     the first `valid` bytes of the page, the rest zero
//   copy_out(pages, slots, n, pool, map)         guest page pages[i] = pool[slots[i]] (memory.copy 0 1)
//                                                or zeros for slot 0xffffffff; clears guest[map + page]
//   copy_in_and_sum(list, slots, whole, pPage, pSlot, pValid, pool, seed) -> i64
//                                                fused copy_in (+ optional partial page) and page-sum checksum

import crypto from 'node:crypto';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';

const uleb = (n) => {
    const out = [];
    n >>>= 0;
    do {
        let b = n & 0x7f;
        n >>>= 7;
        if (n) b |= 0x80;
        out.push(b);
    } while (n);
    return out;
};
const sleb = (n) => {
    const out = [];
    n |= 0;
    for (;;) {
        const b = n & 0x7f;
        n >>= 7;
        if ((n === 0 && !(b & 0x40)) || (n === -1 && b & 0x40)) {
            out.push(b);
            return out;
        }
        out.push(b | 0x80);
    }
};
const sleb64 = (n) => {
    let v = BigInt.asIntN(64, n);
    const out = [];
    for (;;) {
        const b = Number(v & 0x7fn);
        v >>= 7n;
        if ((v === 0n && !(b & 0x40)) || (v === -1n && (b & 0x40))) {
            out.push(b);
            return out;
        }
        out.push(b | 0x80);
    }
};
const str = (s) => {
    const b = [...Buffer.from(s, 'utf8')];
    return [...uleb(b.length), ...b];
};
const vec = (items) => [...uleb(items.length), ...items.flat()];
const section = (id, body) => [id, ...uleb(body.length), ...body];
const I32 = 0x7f, I64 = 0x7e, V128 = 0x7b;
const GUEST = 0, OWN = 1;
const u32x4Bytes = (a, b, c, d) => {
    const buf = new ArrayBuffer(16);
    new Uint32Array(buf).set([a, b, c, d]);
    return [...new Uint8Array(buf)];
};

/** One function body, written as a stack machine with named labels. */
class Fn {
    constructor(name, paramTypes, resultTypes, locals = []) {
        Object.assign(this, { name, paramTypes, resultTypes, locals, code: [], labels: [] });
    }
    op(...bytes) { this.code.push(...bytes.flat()); return this; }
    get(i) { return this.op(0x20, uleb(i)); }
    set(i) { return this.op(0x21, uleb(i)); }
    tee(i) { return this.op(0x22, uleb(i)); }
    c(n) { return this.op(0x41, sleb(n)); }
    c64(n) { return this.op(0x42, sleb64(n)); }
    add() { return this.op(0x6a); }
    sub() { return this.op(0x6b); }
    shl(n) { return this.c(n).op(0x74); }
    eq() { return this.op(0x46); }
    eqz() { return this.op(0x45); }
    ltU() { return this.op(0x49); }
    ne() { return this.op(0x47); }
    geU() { return this.op(0x4f); }
    i64Mul() { return this.op(0x7e); }
    i64Xor() { return this.op(0x85); }
    i64ShrU() { return this.op(0x88); }
    ret() { return this.op(0x0f); }
    /** local += n */
    inc(i, n = 1) { return this.get(i).c(n).add().set(i); }
    memarg(mem, align, offset) { return mem === 0 ? [...uleb(align), ...uleb(offset)] : [...uleb(align | 0x40), ...uleb(mem), ...uleb(offset)]; }
    load32(mem) { return this.op(0x28, this.memarg(mem, 2, 0)); }
    load8(mem) { return this.op(0x2d, this.memarg(mem, 0, 0)); }
    store32(mem) { return this.op(0x36, this.memarg(mem, 2, 0)); }
    store8(mem) { return this.op(0x3a, this.memarg(mem, 0, 0)); }
    vload(mem, offset, align = 0) { return this.op(0xfd, uleb(0x00), this.memarg(mem, align, offset)); }
    vstore(mem, offset, align = 0) { return this.op(0xfd, uleb(0x0b), this.memarg(mem, align, offset)); }
    vconst(bytes16) { return this.op(0xfd, uleb(0x0c), bytes16); }
    i32x4Splat() { return this.op(0xfd, uleb(0x11)); }
    i64x2Splat() { return this.op(0xfd, uleb(0x12)); }
    i64x2Extract(lane) { return this.op(0xfd, uleb(0x1d), lane); }
    vor() { return this.op(0xfd, uleb(0x50)); }
    vxor() { return this.op(0xfd, uleb(0x51)); }
    anyTrue() { return this.op(0xfd, uleb(0x53)); }
    i32x4Mul() { return this.op(0xfd, uleb(0xb5)); }
    memcopy(dst, src) { return this.op(0xfc, uleb(0x0a), uleb(dst), uleb(src)); }
    memfill(mem) { return this.op(0xfc, uleb(0x0b), uleb(mem)); }
    block(label, body) { return this.nest(0x02, label, body); }
    loop(label, body) { return this.nest(0x03, label, body); }
    nest(opcode, label, body) {
        this.op(opcode, 0x40);
        this.labels.push(label);
        body();
        this.labels.pop();
        return this.op(0x0b);
    }
    /** Consumes an i32 condition. */
    when(then, otherwise = null) {
        this.op(0x04, 0x40);
        this.labels.push(null);
        then();
        if (otherwise) {
            this.op(0x05);
            otherwise();
        }
        this.labels.pop();
        return this.op(0x0b);
    }
    depth(label) {
        const i = this.labels.lastIndexOf(label);
        if (i < 0) throw new Error(`${this.name}: no label ${label}`);
        return this.labels.length - 1 - i;
    }
    br(label) { return this.op(0x0c, uleb(this.depth(label))); }
    brIf(label) { return this.op(0x0d, uleb(this.depth(label))); }
    /** list[index] of a u32 list in the kernel's own memory: pushes the value. */
    item(list, index) { return this.get(list).get(index).shl(2).add().load32(OWN); }
    /** list[index] = value of local `value`. */
    setItem(list, index, value) { return this.get(list).get(index).shl(2).add().get(value).store32(OWN); }
    body() {
        const groups = [];
        for (const t of this.locals) {
            if (groups.length && groups.at(-1)[1] === t) groups.at(-1)[0]++;
            else groups.push([1, t]);
        }
        const b = [...vec(groups.map(([n, t]) => [...uleb(n), t])), ...this.code, 0x0b];
        return [...uleb(b.length), ...b];
    }
}

function functions() {
    const out = [];
    const fn = (name, params, results, locals, build) => {
        const paramTypes = Array.isArray(params) ? params : Array(params).fill(I32);
        const resultTypes = Array.isArray(results) ? results : Array(results).fill(I32);
        const f = new Fn(name, paramTypes, resultTypes, locals);
        build(f);
        out.push(f);
    };

    // Loops over a page end on `a != end`, not `a < end`: the end of the last page below 4 GiB wraps to 0.
    /** Pushes 1 if the 64 bytes at guest address `a` hold a non-zero byte. */
    const any64 = (f, a) => f.get(a).vload(GUEST, 0).get(a).vload(GUEST, 16).vor().get(a).vload(GUEST, 32).vor().get(a).vload(GUEST, 48).vor().anyTrue();

    fn('scan_marks', 5, 1, [I32, I32, I32], (f) => {
        const [map, from, to, mask, list, p, n, addr] = [0, 1, 2, 3, 4, 5, 6, 7];
        f.get(from).set(p);
        f.block('done', () => f.loop('next', () => {
            f.get(p).get(to).geU().brIf('done');
            // sixty-four unmarked pages at once
            f.get(to).get(p).sub().c(64).geU().when(() => {
                f.get(map).get(p).add().set(addr);
                any64(f, addr).eqz().when(() => f.inc(p, 64).br('next'));
            });
            // sixteen unmarked pages at once
            f.get(to).get(p).sub().c(16).geU().when(() => {
                f.get(map).get(p).add().vload(GUEST, 0).anyTrue().eqz().when(() => f.inc(p, 16).br('next'));
            });
            f.get(map).get(p).add().load8(GUEST).when(() => {
                f.get(mask).get(p).add().load8(OWN).eqz().when(() => f.setItem(list, n, p).inc(n));
            });
            f.inc(p).br('next');
        }));
        f.get(n);
    });

    fn('scan_nonzero', 4, 1, [I32, I32, I32, I32], (f) => {
        const [from, to, mask, list, p, n, a, e] = [0, 1, 2, 3, 4, 5, 6, 7];
        f.get(from).set(p);
        f.block('done', () => f.loop('next', () => {
            f.get(p).get(to).geU().brIf('done');
            f.get(mask).get(p).add().load8(OWN).eqz().when(() => {
                f.get(p).shl(12).tee(a).c(4096).add().set(e);
                f.block('page', () => f.loop('more', () => {
                    any64(f, a).when(() => f.setItem(list, n, p).inc(n).br('page'));
                    f.get(a).c(64).add().tee(a).get(e).ne().brIf('more');
                }));
            });
            f.inc(p).br('next');
        }));
        f.get(n);
    });

    fn('range_nonzero', 2, 1, [], (f) => {
        const [a, e] = [0, 1];
        f.block('done', () => f.loop('next', () => {
            f.get(a).get(e).geU().brIf('done');
            f.get(a).load8(GUEST).when(() => f.c(1).ret());
            f.inc(a).br('next');
        }));
        f.c(0);
    });

    fn('filter_changed', 4, 1, [I32, I32, I32, I32, I32, I32, I32, I32], (f) => {
        const [list, n, latest, pool, i, m, p, slot, a, b, e, diff] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11];
        f.block('done', () => f.loop('next', () => {
            f.get(i).get(n).geU().brIf('done');
            f.item(list, i).set(p);
            f.get(latest).get(p).shl(3).add().load32(OWN).set(slot);
            f.get(p).shl(12).tee(a).c(4096).add().set(e);
            f.c(0).set(diff);
            f.get(slot).c(-1).eq().when(() => {
                // no slot: the saved page is all zero
                f.block('page', () => f.loop('more', () => {
                    any64(f, a).when(() => f.c(1).set(diff).br('page'));
                    f.get(a).c(64).add().tee(a).get(e).ne().brIf('more');
                }));
            }, () => {
                f.get(pool).get(slot).shl(12).add().set(b);
                f.block('page', () => f.loop('more', () => {
                    f.get(a).vload(GUEST, 0).get(b).vload(OWN, 0).vxor();
                    for (const off of [16, 32, 48]) f.get(a).vload(GUEST, off).get(b).vload(OWN, off).vxor().vor();
                    f.anyTrue().when(() => f.c(1).set(diff).br('page'));
                    f.inc(a, 64).inc(b, 64);
                    f.get(a).get(e).ne().brIf('more');
                }));
            });
            f.get(diff).when(() => f.setItem(list, m, p).inc(m));
            f.inc(i).br('next');
        }));
        f.get(m);
    });

    fn('copy_in', 4, 0, [I32], (f) => {
        const [list, slots, n, pool, i] = [0, 1, 2, 3, 4];
        f.block('done', () => f.loop('next', () => {
            f.get(i).get(n).geU().brIf('done');
            f.get(pool).item(slots, i).shl(12).add(); // to
            f.item(list, i).shl(12); // from
            f.c(4096).memcopy(OWN, GUEST);
            f.inc(i).br('next');
        }));
    });

    fn('copy_in_partial', 4, 0, [I32], (f) => {
        const [page, slot, valid, pool, d] = [0, 1, 2, 3, 4];
        f.get(pool).get(slot).shl(12).add().tee(d);
        f.get(page).shl(12);
        f.get(valid).memcopy(OWN, GUEST);
        f.get(d).get(valid).add().c(0).c(4096).get(valid).sub().memfill(OWN);
    });

    fn('copy_out', 5, 0, [I32, I32, I32], (f) => {
        const [pages, slots, n, pool, map, i, p, s] = [0, 1, 2, 3, 4, 5, 6, 7];
        f.block('done', () => f.loop('next', () => {
            f.get(i).get(n).geU().brIf('done');
            f.item(pages, i).set(p);
            f.item(slots, i).set(s);
            f.get(s).c(-1).eq().when(
                () => f.get(p).shl(12).c(0).c(4096).memfill(GUEST),
                () => f.get(p).shl(12).get(pool).get(s).shl(12).add().c(4096).memcopy(GUEST, OWN),
            );
            f.get(map).get(p).add().c(0).store8(GUEST);
            f.inc(i).br('next');
        }));
    });

    // Fused copy_in + page-sum checksum (exact match to experiments/webrtc-browser-netplay/page-sum.wat).
    fn('copy_in_and_sum', [I32, I32, I32, I32, I32, I32, I32, I64], [I64],
        [I32, I32, I32, I32, I32, I64, V128, V128, V128, V128, V128, V128], (f) => {
            const [list, slots, whole, pPage, pSlot, pValid, pool, seed,
                i, p, src, dst, end, h, prime, a, b, c, d, tmp] =
                [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19];

            f.c(0x01000193).i32x4Splat().set(prime);
            f.get(seed).i64x2Splat().set(a);
            f.vconst(u32x4Bytes(1, 2, 3, 4)).set(b);
            f.vconst(u32x4Bytes(5, 6, 7, 8)).set(c);
            f.vconst(u32x4Bytes(9, 10, 11, 12)).set(d);

            f.block('done', () => f.loop('pages', () => {
                f.get(i).get(whole).geU().brIf('done');
                f.item(list, i).set(p);
                f.get(a).get(p).i32x4Splat().vxor().get(prime).i32x4Mul().set(a);
                f.get(p).shl(12).tee(src).c(4096).add().set(end);
                f.get(pool).item(slots, i).shl(12).add().set(dst);
                f.loop('words', () => {
                    for (const [acc, off] of [[a, 0], [b, 16], [c, 32], [d, 48]]) {
                        f.get(dst).get(src).vload(GUEST, off, 4).tee(tmp).vstore(OWN, off, 4);
                        f.get(acc).get(tmp).vxor().get(prime).i32x4Mul().set(acc);
                    }
                    f.inc(dst, 64);
                    f.get(src).c(64).add().tee(src).get(end).ne().brIf('words');
                });
                f.inc(i).br('pages');
            }));

            f.get(pValid).when(() => {
                f.get(pool).get(pSlot).shl(12).add().tee(dst);
                f.get(pPage).shl(12).tee(src);
                f.get(pValid).memcopy(OWN, GUEST);
                f.get(dst).get(pValid).add().c(0).c(4096).get(pValid).sub().memfill(OWN);

                f.get(a).get(pPage).i32x4Splat().vxor().get(prime).i32x4Mul().set(a);
                f.get(src).c(4096).add().set(end);
                f.loop('pwords', () => {
                    for (const [acc, off] of [[a, 0], [b, 16], [c, 32], [d, 48]]) {
                        f.get(acc).get(src).vload(GUEST, off, 4).vxor().get(prime).i32x4Mul().set(acc);
                    }
                    f.get(src).c(64).add().tee(src).get(end).ne().brIf('pwords');
                });
            });

            const mixLane = (vecLocal, lane) => {
                f.get(h).get(vecLocal).i64x2Extract(lane).i64Xor().c64(0x9e3779b97f4a7c15n).i64Mul().tee(h);
                f.get(h).c64(32n).i64ShrU().i64Xor().set(h);
            };
            f.get(seed).set(h);
            for (const acc of [a, b, c, d]) {
                mixLane(acc, 0);
                mixLane(acc, 1);
            }
            f.get(h);
        });
    return out;
}

/**
 * The kernel's bytes. `maxMemoryPages` caps the kernel's own memory (64 KiB pages); tests use it to
 * make a real memory.grow fail. The default build has no cap.
 */
export function buildSwapKernel({ maxMemoryPages = null } = {}) {
    const fns = functions();
    const types = [];
    const typeIndex = (f) => {
        const key = `${f.paramTypes.join(',')}:${f.resultTypes.join(',')}`;
        let i = types.findIndex((t) => t.key === key);
        if (i < 0) i = types.push({ key, params: f.paramTypes, results: f.resultTypes }) - 1;
        return i;
    };
    const typeOf = fns.map(typeIndex);
    const typeSection = vec(types.map((t) => [0x60, ...vec(t.params.map((x) => [x])), ...vec(t.results.map((x) => [x]))]));
    const importSection = vec([[...str('guest'), ...str('memory'), 0x02, 0x00, ...uleb(0)]]);
    const functionSection = vec(typeOf.map((t) => uleb(t)));
    const memorySection = vec([maxMemoryPages === null ? [0x00, ...uleb(1)] : [0x01, ...uleb(1), ...uleb(maxMemoryPages)]]);
    const exportSection = vec([[...str('memory'), 0x02, ...uleb(OWN)], ...fns.map((f, i) => [...str(f.name), 0x00, ...uleb(i)])]);
    const codeSection = vec(fns.map((f) => f.body()));
    const names = vec(fns.map((f, i) => [...uleb(i), ...str(f.name)]));
    const nameSection = [...str('name'), 0x01, ...uleb(names.length), ...names];
    return new Uint8Array([
        0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00,
        ...section(1, typeSection), ...section(2, importSection), ...section(3, functionSection), ...section(5, memorySection),
        ...section(7, exportSection), ...section(10, codeSection), ...section(0, nameSection),
    ]);
}

export const kernelSha256 = (bytes) => crypto.createHash('sha256').update(bytes).digest('hex');
export const DEFAULT_KERNEL_PATH = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '../../target/hag-59/swap-kernel.wasm');

/** Writes the kernel to `file` (unless the same bytes are there already) and returns its identity. */
export function writeSwapKernel(file = DEFAULT_KERNEL_PATH) {
    const bytes = buildSwapKernel();
    if (!fs.existsSync(file) || !Buffer.from(bytes).equals(fs.readFileSync(file))) {
        fs.mkdirSync(path.dirname(file), { recursive: true });
        fs.writeFileSync(file, bytes);
    }
    return { file, bytes, sha256: kernelSha256(bytes), size: bytes.length };
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
    const i = process.argv.indexOf('--out');
    const k = writeSwapKernel(i >= 0 ? path.resolve(process.argv[i + 1]) : DEFAULT_KERNEL_PATH);
    new WebAssembly.Module(k.bytes); // validates
    console.log(`${k.file}: ${k.size} bytes, sha256 ${k.sha256}`);
}
