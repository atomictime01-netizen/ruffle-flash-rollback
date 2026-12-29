// Browser-compatible counterpart to ../swap-kernel.build.mjs for Web Worker testing.
// Emits the exact same multi-memory WASM swap kernel bytes (using TextEncoder instead of Node
// Buffer) and computes synchronous FIPS 180-4 SHA-256 without node:crypto, so unmodified
// wasm-swap-adapter.mjs can run directly inside Chromium and Firefox Web Workers.

const enc = new TextEncoder();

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
    const b = [...enc.encode(s)];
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
    ne() { return this.op(0x47); }
    geU() { return this.op(0x4f); }
    i64Mul() { return this.op(0x7e); }
    i64Xor() { return this.op(0x85); }
    i64ShrU() { return this.op(0x88); }
    ret() { return this.op(0x0f); }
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
    item(list, index) { return this.get(list).get(index).shl(2).add().load32(OWN); }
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

    const any64 = (f, a) => f.get(a).vload(GUEST, 0).get(a).vload(GUEST, 16).vor().get(a).vload(GUEST, 32).vor().get(a).vload(GUEST, 48).vor().anyTrue();

    fn('scan_marks', 5, 1, [I32, I32, I32], (f) => {
        const [map, from, to, mask, list, p, n, addr] = [0, 1, 2, 3, 4, 5, 6, 7];
        f.get(from).set(p);
        f.block('done', () => f.loop('next', () => {
            f.get(p).get(to).geU().brIf('done');
            f.get(to).get(p).sub().c(64).geU().when(() => {
                f.get(map).get(p).add().set(addr);
                any64(f, addr).eqz().when(() => f.inc(p, 64).br('next'));
            });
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
            f.get(pool).item(slots, i).shl(12).add();
            f.item(list, i).shl(12);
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

// Synchronous pure-JS SHA-256 (FIPS 180-4) for small kernel binaries (~1 KiB).
const K = new Uint32Array([
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
]);

export function kernelSha256(bytes) {
    const data = bytes instanceof Uint8Array ? bytes : new Uint8Array(bytes);
    const bitLen = data.length * 8;
    const paddedLen = (((data.length + 9 + 63) >> 6) << 6);
    const buf = new Uint8Array(paddedLen);
    buf.set(data);
    buf[data.length] = 0x80;
    const dv = new DataView(buf.buffer);
    dv.setUint32(paddedLen - 8, Math.floor(bitLen / 0x100000000), false);
    dv.setUint32(paddedLen - 4, bitLen >>> 0, false);

    let h0 = 0x6a09e667, h1 = 0xbb67ae85, h2 = 0x3c6ef372, h3 = 0xa54ff53a;
    let h4 = 0x510e527f, h5 = 0x9b05688c, h6 = 0x1f83d9ab, h7 = 0x5be0cd19;
    const w = new Uint32Array(64);

    for (let off = 0; off < paddedLen; off += 64) {
        for (let i = 0; i < 16; i++) w[i] = dv.getUint32(off + i * 4, false);
        for (let i = 16; i < 64; i++) {
            const s0 = ((w[i - 15] >>> 7) | (w[i - 15] << 25)) ^ ((w[i - 15] >>> 18) | (w[i - 15] << 14)) ^ (w[i - 15] >>> 3);
            const s1 = ((w[i - 2] >>> 17) | (w[i - 2] << 15)) ^ ((w[i - 2] >>> 19) | (w[i - 2] << 13)) ^ (w[i - 2] >>> 10);
            w[i] = (w[i - 16] + s0 + w[i - 7] + s1) >>> 0;
        }
        let a = h0, b = h1, c = h2, d = h3, e = h4, f = h5, g = h6, h = h7;
        for (let i = 0; i < 64; i++) {
            const S1 = ((e >>> 6) | (e << 26)) ^ ((e >>> 11) | (e << 21)) ^ ((e >>> 25) | (e << 7));
            const ch = (e & f) ^ (~e & g);
            const t1 = (h + S1 + ch + K[i] + w[i]) >>> 0;
            const S0 = ((a >>> 2) | (a << 30)) ^ ((a >>> 13) | (a << 19)) ^ ((a >>> 22) | (a << 10));
            const maj = (a & b) ^ (a & c) ^ (b & c);
            const t2 = (S0 + maj) >>> 0;
            h = g; g = f; f = e; e = (d + t1) >>> 0;
            d = c; c = b; b = a; a = (t1 + t2) >>> 0;
        }
        h0 = (h0 + a) >>> 0; h1 = (h1 + b) >>> 0; h2 = (h2 + c) >>> 0; h3 = (h3 + d) >>> 0;
        h4 = (h4 + e) >>> 0; h5 = (h5 + f) >>> 0; h6 = (h6 + g) >>> 0; h7 = (h7 + h) >>> 0;
    }
    return [h0, h1, h2, h3, h4, h5, h6, h7].map((x) => x.toString(16).padStart(8, '0')).join('');
}
