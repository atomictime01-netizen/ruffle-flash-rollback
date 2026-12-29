// HAG-59 TASK-007 part B: the swap snapshot of ff-sim-adapter.mjs with its data plane in a compiled
// WebAssembly kernel (swap-kernel.build.mjs).
//
// What moves into the kernel: finding the marked pages, the mode-1 compare (v128), every page copy
// between the engine's memory and the pool (memory.copy between two memories), and the scans of
// reset(). What stays in JavaScript: the bookkeeping per saved page (slot choice, undo log, the
// newest-version table), the frame ring, all checks and error codes, tail zeroing and map clears
// (single fills). The bookkeeping tables live in the kernel's memory and are used from here
// through typed-array views, so nothing is staged twice.
//
// Memory path: the kernel imports the engine's own WebAssembly.Memory as its memory 0. There is no
// second copy of the live heap and no page crosses the JavaScript boundary: a save copies each
// kept page once, engine memory -> pool; a restore copies each page once, pool -> engine memory.
// The pool is the kernel's memory 1 and grows a slab at a time (memory.grow).
//
// `WasmSwapSnapshot` extends `FfSimSnapshot` (kind 'swap') and keeps its contract: the same layout
// guard before any mutation, the same pages and slot numbers, the same return codes (-1 out of
// delta slots or nothing to fold or frame out of range, -2 ring full, -3 marks beyond the live
// pages, -4 layout or heap end, -5 slab budget or allocation, -6 invalid after a failed reset),
// exact heap end with a partial last page, tail zeroing, `checkSwapOwners`, `memoryStats`,
// `setMaxSlabs`, `verifiedHostWrite`. `fold()` and `checkSwapOwners()` are the inherited code,
// running on the tables in kernel memory.
//
// Three differences, all forced by WebAssembly memory:
//  1. A wasm memory cannot shrink. reset() keeps the pool's committed pages and reuses them;
//     `slabAllocatedBytes`/`poolSlabs` count the slabs in use (as the JS pool does) and
//     `kernelMemoryBytes` is what is really committed (tables + the pool's high-water mark + the
//     room committed ahead: by default one grow also commits space for a full set of delta slots).
//  2. A save decides whether it fits (delta slots, slot budget, slab budget, memory.grow) before it
//     writes anything, so a refused save needs no undo. When a save would run out of delta slots
//     and an injected allocation failure would also have stopped it earlier, the code is -1.
//  3. Allocation failure is injected with `growGate(slabIndex)` (throw or return false) instead of
//     `allocBuffer`; a real one is memory.grow failing (`kernelMaxMemoryPages` makes that testable).
//     `slabPages` must be a power of two >= 16 (slabs are whole 64 KiB wasm pages).
//  4. `peakSlabBytes` is the most slabs ever in use. The JS pool also counts slabs it allocated
//     during a save or reset it then refused, so its peak can be higher after such a refusal.

import { FfSimSnapshot, PAGE, ZERO_SLOT, pageEnd } from './ff-sim-adapter.mjs';
import { buildSwapKernel, kernelSha256 } from './swap-kernel.build.mjs';

export { PAGE, ZERO_SLOT };

const FRAMES = 32; // the frame ring of FfSimSnapshot
const WASM_PAGE = 65536;
const alignUp = (n, a) => Math.ceil(n / a) * a;

const modules = new Map();
function kernelModule(bytes) {
    const sha = kernelSha256(bytes);
    let m = modules.get(sha);
    if (!m) modules.set(sha, m = new WebAssembly.Module(bytes));
    return { module: m, sha };
}

/** The snapshot for a candidate kind: `copy` and `swap` in JavaScript, `wswap` with the compiled kernel. */
export function makeSnapshot(guest, kind, options = {}) {
    return kind === 'wswap' ? new WasmSwapSnapshot(guest, options) : new FfSimSnapshot(guest, kind, options);
}

export class WasmSwapSnapshot extends FfSimSnapshot {
    constructor(guest, options = {}) {
        const {
            slots = 256, growAheadSlots = slots, slabPages = 256, maxSlabs = Infinity, deferReset = false,
            growGate = null, kernelBytes = null, kernelMaxMemoryPages = null, allocBuffer = null,
            ...rest
        } = options;
        if (allocBuffer !== null) throw new TypeError('allocBuffer does not apply to the wasm pool; use growGate');
        if (growGate !== null && typeof growGate !== 'function') throw new TypeError('growGate must be a function or null');
        if (!Number.isInteger(slabPages) || slabPages < 16 || (slabPages & (slabPages - 1)) !== 0) {
            throw new RangeError(`slabPages must be a power of two >= 16 (whole wasm pages), got ${slabPages}`);
        }
        if (!(guest?.memory instanceof WebAssembly.Memory)) throw new TypeError('guest.memory must be a WebAssembly.Memory');
        // The whole layout guard, before any allocation or guest mutation. No reset yet.
        super(guest, 'swap', { ...rest, slots, slabPages, maxSlabs, deferReset: true });
        if (!Number.isInteger(growAheadSlots) || growAheadSlots < 0 || growAheadSlots > slots) {
            throw new RangeError('growAheadSlots must be an integer between 0 and slots');
        }
        this.growAheadSlots = growAheadSlots;
        this.variant = 'wswap';

        const bytes = kernelBytes ?? buildSwapKernel({ maxMemoryPages: kernelMaxMemoryPages });
        const { module, sha } = kernelModule(bytes);
        this.kernelSha256 = sha;
        this._kernel = new WebAssembly.Instance(module, { guest: { memory: guest.memory } }).exports;
        this._kmem = this._kernel.memory;
        this._growGate = growGate;

        // The kernel's memory: mask, newest-version table, two work lists, undo log, free list, pool.
        const listLen = Math.max(this.maxPages, this.cap);
        let at = PAGE;
        const take = (bytesLen) => {
            const a = at;
            at = alignUp(at + bytesLen, 8);
            return a;
        };
        this._maskAddr = take(this.maxPages);
        this._latestAddr = take(this.maxPages * 8);
        this._listAAddr = take(listLen * 4);
        this._listBAddr = take(listLen * 4);
        this._logAddr = take(this.cap * 16);
        this._freeAddr = take(this.cap * 4);
        this._listLen = listLen;
        this._poolAddr = alignUp(at, WASM_PAGE);
        this.slabBytes = slabPages * PAGE;
        if (this._poolAddr + this.poolMaxSlots * PAGE > 2 ** 32) {
            throw new RangeError(`the pool (${this.poolMaxSlots} slots) does not fit the kernel's 4 GiB address space`);
        }
        try {
            this._kmem.grow((this._poolAddr - this._kmem.buffer.byteLength) / WASM_PAGE);
        } catch (e) {
            throw new Error(`the kernel could not allocate its tables (${this._poolAddr} bytes): ${e.message}`);
        }
        this._kbuf = null;
        this.kernelViewRefreshes = 0;
        this._kviews();
        new Uint8Array(this._kbuf, this._maskAddr, this.maxPages).set(this.excludedMask);
        this._latest64.fill(0xffffffffn); // slot ZERO_SLOT, frame 0

        this._slabs = 0;
        this._peakSlabs = 0;
        const self = this;
        this.pool = { // what callers read from the JS pool
            get allocatedSlabs() { return self._slabs; },
            get allocatedBytes() { return self._slabs * self.slabBytes; },
            get peakSlabs() { return self._peakSlabs; },
            get peakBytes() { return self._peakSlabs * self.slabBytes; },
            slabPages, slabBytes: this.slabBytes, maxSlots: this.maxPages + this.cap, maxSlabs: Infinity,
        };
        this.freeLen = 0;
        this.poolUsedTotal = 0;

        if (!deferReset) {
            const res = this.reset();
            if (res < 0) throw new Error(`initial reset failed with code ${res}`);
        }
    }

    /** Views on the tables in kernel memory; a memory.grow detaches the old ones. */
    _kviews() {
        const buf = this._kmem.buffer;
        if (buf !== this._kbuf) {
            this._kbuf = buf;
            this.latest = new Uint32Array(buf, this._latestAddr, this.maxPages * 2);
            this._latest64 = new BigUint64Array(buf, this._latestAddr, this.maxPages);
            this._listA = new Uint32Array(buf, this._listAAddr, this._listLen);
            this._listB = new Uint32Array(buf, this._listBAddr, this._listLen);
            this.log = new Uint32Array(buf, this._logAddr, this.cap * 4);
            this.free = new Uint32Array(buf, this._freeAddr, this.cap);
            this.kernelViewRefreshes++;
        }
    }

    /** Make the pool hold `totalSlots` slots. False (and nothing changed) if a budget, the gate or memory.grow refuses. */
    _ensureSlots(totalSlots) {
        const target = Math.ceil(totalSlots / this.slabPages);
        if (target <= this._slabs) return true;
        if (target > this._maxSlabs) return false;
        if (this._growGate) {
            for (let s = this._slabs; s < target; s++) {
                try {
                    if (this._growGate(s) === false) return false;
                } catch {
                    return false;
                }
            }
        }
        const need = this._poolAddr + target * this.slabBytes - this._kmem.buffer.byteLength;
        if (need > 0) {
            // memory.grow costs more the larger the memory already is (1 to 2 ms near 900 MB, measured by
            // wasm-swap-probe.mjs), so one grow also commits room for growAheadSlots: saves
            // then stay free of grows. The untouched pages take no physical memory. If that much is
            // refused, exactly what is needed is tried.
            const slabLimit = Math.min(Math.ceil(this.poolMaxSlots / this.slabPages), this._maxSlabs); // never past the slab budget
            const limit = this._poolAddr + slabLimit * this.slabBytes - this._kmem.buffer.byteLength;
            const ahead = Math.min(need + Math.ceil(this.growAheadSlots / this.slabPages) * this.slabBytes, limit);
            let grown = false;
            for (const bytes of ahead > need ? [ahead, need] : [need]) {
                try {
                    this._kmem.grow(bytes / WASM_PAGE);
                    grown = true;
                    break;
                } catch { /* try the smaller amount */ }
            }
            if (!grown) return false;
            this._kviews();
        }
        this._slabs = target;
        if (target > this._peakSlabs) this._peakSlabs = target;
        return true;
    }

    _oobMarks(g, startPage) {
        if (this.mapAddr + this.activeMapLen > g.byteLength) return true;
        return this._kernel.scan_marks(this.mapAddr, startPage, this.activeMapLen, this._maskAddr, this._listAAddr) > 0;
    }

    reset() {
        const { g } = this.refreshGuestViews();
        if (this.mapReservedEnd > g.byteLength || this.heapBase > g.byteLength) return -4;
        const curEnd = this.guest.ff_heap_end() >>> 0;
        if (curEnd < this.heapBase || curEnd > this.maxBytes || curEnd > g.byteLength) return -4;
        const cp = pageEnd(curEnd);
        if (cp > this.maxPages || cp > this.activeMapLen) return -4;

        // Phase 1: the non-zero pages of [0, heap end), outside the excluded ranges. The work list is
        // scratch space, so the snapshot in place is untouched if the reset is refused.
        const k = this._kernel;
        const partialTail = curEnd & (PAGE - 1);
        const fullPages = partialTail !== 0 ? cp - 1 : cp;
        let n = k.scan_nonzero(0, fullPages, this._maskAddr, this._listAAddr);
        let partial = false;
        if (partialTail !== 0 && !this.excludedMask[cp - 1] && k.range_nonzero((cp - 1) * PAGE, curEnd)) {
            this._listA[n++] = cp - 1;
            partial = true;
        }
        if (n + this.cap > this.poolMaxSlots) return -5;
        if (Math.ceil(n / this.slabPages) > this._maxSlabs) return -5;

        // Phase 2: release first, then the baseline.
        this.valid = false;
        this.start.fill(0);
        this.count.fill(0);
        this.heapEnd.fill(0);
        this.head = 0;
        this.used = 0;
        this.peak = 0;
        this.frame = 0;
        this.confirmed = 0;
        this.confirmedHeapEnd = 0;
        this.confirmedPages = 0;
        this.highWaterEnd = 0;
        this._dirtyTailEnd = 0;
        this.lastSaveSum = null;
        this.log.fill(0);
        this.free.fill(0);
        this.freeLen = 0;
        this.poolUsedTotal = 0;
        this._latest64.fill(0xffffffffn);
        this._slabs = 0; // the committed pages stay and are reused
        const pages = this._listA.slice(0, n); // a grow below would detach the view
        if (!this._ensureSlots(n)) {
            this._slabs = 0;
            return -5;
        }
        this._updatePeakSlabBytes();
        const listA = this._listA, listB = this._listB, latest = this.latest;
        for (let i = 0; i < n; i++) {
            const p = pages[i];
            listA[i] = p;
            listB[i] = i;
            latest[p * 2] = i;
        }
        const whole = partial ? n - 1 : n;
        k.copy_in(this._listAAddr, this._listBAddr, whole, this._poolAddr);
        if (partial) k.copy_in_partial(cp - 1, n - 1, partialTail, this._poolAddr);
        this.poolUsedTotal = n;

        // Phase 3: zero the guest tail and clear the whole reserved dirty map.
        if (curEnd < g.byteLength) g.fill(0, curEnd, g.byteLength);
        g.fill(0, this.mapAddr, this.mapAddr + this.reservedMapLen);

        this.confirmedHeapEnd = curEnd;
        this.confirmedPages = cp;
        this.highWaterEnd = curEnd;
        this._dirtyTailEnd = curEnd;
        this.heapEnd[0] = curEnd;
        this.valid = true;
        return n;
    }

    save(mode = 1, { sumSeed = null } = {}) {
        if (!this.valid) return -6;
        const { g } = this.refreshGuestViews();
        if (this.mapReservedEnd > g.byteLength) return -4;
        const curEnd = this.guest.ff_heap_end() >>> 0;
        if (this.frame >= 0xffffffff || this.frame - this.confirmed >= FRAMES) return -2;
        const prevEnd = this._currentHeadEnd();
        if (curEnd < prevEnd || curEnd < this.heapBase || curEnd > this.maxBytes || curEnd > g.byteLength) return -4;
        const activePages = pageEnd(curEnd);
        if (activePages > this.maxPages || activePages > this.activeMapLen) return -4;
        if (this._oobMarks(g, activePages)) return -3;

        const k = this._kernel;
        let n = k.scan_marks(this.mapAddr, 0, activePages, this._maskAddr, this._listAAddr);
        if (mode === 1) n = k.filter_changed(this._listAAddr, n, this._latestAddr, this._poolAddr);

        // Does it fit? Decided before anything is written.
        const capRoom = this.cap - this.used;
        // A slab budget lowered below what is in use refuses new slabs only; slots already there stay usable.
        const slotLimit = Math.min(this.poolMaxSlots, Math.max(this._slabs, this._maxSlabs) * this.slabPages);
        const poolRoom = this.freeLen + Math.max(0, slotLimit - this.poolUsedTotal);
        if (n > capRoom || n > poolRoom) return capRoom <= poolRoom ? -1 : -5;
        const fresh = n > this.freeLen ? n - this.freeLen : 0;
        if (fresh > 0 && !this._ensureSlots(this.poolUsedTotal + fresh)) return -5;
        this._updatePeakSlabBytes();

        const listA = this._listA, listB = this._listB, latest = this.latest, log = this.log, free = this.free;
        const oldHead = this.head, f = this.frame + 1, cap = this.cap;
        let head = oldHead, freeLen = this.freeLen, poolUsedTotal = this.poolUsedTotal;
        for (let i = 0; i < n; i++) {
            const p = listA[i], l = p * 2;
            const slot = freeLen > 0 ? free[--freeLen] : poolUsedTotal++;
            const e = head * 4;
            head = head + 1 === cap ? 0 : head + 1;
            log[e] = p;
            log[e + 1] = slot;
            log[e + 2] = latest[l];
            log[e + 3] = latest[l + 1];
            latest[l] = slot;
            latest[l + 1] = f;
            listB[i] = slot;
        }
        this.head = head;
        this.freeLen = freeLen;
        this.poolUsedTotal = poolUsedTotal;
        this.used += n;

        const partialTail = curEnd & (PAGE - 1);
        const partial = n > 0 && partialTail !== 0 && listA[n - 1] === activePages - 1; // the list rises
        const whole = partial ? n - 1 : n;
        if (sumSeed !== null && typeof k.copy_in_and_sum === 'function') {
            this.lastSaveSum = BigInt.asUintN(64, k.copy_in_and_sum(
                this._listAAddr, this._listBAddr, whole,
                partial ? activePages - 1 : 0, partial ? listB[n - 1] : 0, partial ? partialTail : 0,
                this._poolAddr, sumSeed,
            ));
        } else {
            k.copy_in(this._listAAddr, this._listBAddr, whole, this._poolAddr);
            if (partial) k.copy_in_partial(activePages - 1, listB[n - 1], partialTail, this._poolAddr);
            this.lastSaveSum = null;
        }

        g.fill(0, this.mapAddr, this.mapAddr + this.activeMapLen);
        const rec = f % FRAMES;
        this.frame = f;
        this.start[rec] = oldHead;
        this.count[rec] = n;
        this.heapEnd[rec] = curEnd;
        if (curEnd > this.highWaterEnd) this.highWaterEnd = curEnd;
        const activeBound = Math.min(g.byteLength, activePages * PAGE);
        if (activeBound > this._dirtyTailEnd) this._dirtyTailEnd = activeBound;
        if (this.used > this.peak) this.peak = this.used;
        return n;
    }

    restore(t, { keepStale = false } = {}) {
        if (!this.valid) return -6;
        const { g } = this.refreshGuestViews();
        if (this.mapReservedEnd > g.byteLength) return -4;
        const curEnd = this.guest.ff_heap_end() >>> 0;
        if (t < this.confirmed || t > this.frame) return -1;
        const headEnd = this._currentHeadEnd();
        if (curEnd < headEnd || curEnd < this.heapBase || curEnd > this.maxBytes || curEnd > g.byteLength) return -4;
        const zeroEnd = curEnd > this.highWaterEnd ? curEnd : this.highWaterEnd;
        const hwPages = pageEnd(zeroEnd);
        if (hwPages > this.maxPages || hwPages > this.activeMapLen) return -4;
        if (this._oobMarks(g, hwPages)) return -3;

        const targetEnd = t === this.confirmed ? this.confirmedHeapEnd : this.heapEnd[t % FRAMES];
        const targetPages = pageEnd(targetEnd);
        const k = this._kernel;
        const listA = this._listA, listB = this._listB, latest = this.latest, log = this.log, free = this.free;
        const mask = this.excludedMask, cap = this.cap;

        // Undo the frames after t, newest first. A page goes back to the version it had at t: the
        // one an undone entry replaced, if that version is from t or before.
        let c = 0, freeLen = this.freeLen;
        while (this.frame > t) {
            const rec = this.frame % FRAMES;
            const cnt = this.count[rec], first = this.start[rec];
            for (let i = 0; i < cnt; i++) {
                const e = ((first + i) % cap) * 4;
                const page = log[e], ps = log[e + 2], pf = log[e + 3];
                free[freeLen++] = log[e + 1];
                latest[page * 2] = ps;
                latest[page * 2 + 1] = pf;
                if (pf <= t && page < targetPages && !mask[page]) {
                    listA[c] = page;
                    listB[c++] = ps;
                }
            }
            this.used -= cnt;
            this.head = first;
            this.frame--;
        }
        this.freeLen = freeLen;
        k.copy_out(this._listAAddr, this._listBAddr, c, this._poolAddr, this.mapAddr); // also clears their marks

        // Pages written since the last save (still marked) go back to their newest version.
        const m = k.scan_marks(this.mapAddr, 0, targetPages, this._maskAddr, this._listAAddr);
        for (let i = 0; i < m; i++) listB[i] = latest[listA[i] * 2];
        k.copy_out(this._listAAddr, this._listBAddr, m, this._poolAddr, this.mapAddr);

        const activeBound = Math.min(g.byteLength, hwPages * PAGE);
        if (activeBound > this._dirtyTailEnd) this._dirtyTailEnd = activeBound;
        if (!keepStale) {
            const fillEnd = Math.min(g.byteLength, this._dirtyTailEnd);
            if (targetEnd < fillEnd) g.fill(0, targetEnd, fillEnd);
            this._dirtyTailEnd = targetEnd;
        }
        g.fill(0, this.mapAddr, this.mapAddr + this.activeMapLen);
        this.highWaterEnd = targetEnd;
        return c + m;
    }

    /** The 4096 bytes of a slot (a copy), for tests. */
    slotBytes(slot) {
        if (slot === ZERO_SLOT) return new Uint8Array(PAGE);
        return new Uint8Array(this._kmem.buffer, this._poolAddr + slot * PAGE, PAGE).slice();
    }

    memoryStats() {
        const frameMetaBytes = this.start.byteLength + this.count.byteLength + this.heapEnd.byteLength;
        const metadataBytes = this._poolAddr + frameMetaBytes; // every table, the lists and the mask
        const slabAllocatedBytes = this._slabs * this.slabBytes;
        return {
            kind: this.kind, variant: this.variant, valid: this.valid, stackTop: this.stackTop, mapAddr: this.mapAddr,
            activeMapLen: this.activeMapLen, reservedMapLen: this.reservedMapLen, writerAddr: this.writerAddr, writerLen: this.writerLen,
            heapBase: this.heapBase, excludedPageCount: this.excludedPageCount, guestLiveBytes: this.guest.memory.buffer.byteLength,
            peakDeltaSlots: this.peak, deltaCapacity: this.cap,
            metadataBytes, slabAllocatedBytes,
            peakSlabBytes: Math.max(this.peakCombinedSlabBytes, this._peakSlabs * this.slabBytes),
            poolSlabs: this._slabs, poolUsedTotal: this.poolUsedTotal,
            totalAllocatedBytes: metadataBytes + slabAllocatedBytes,
            kernelMemoryBytes: this._kmem.buffer.byteLength, kernelSha256: this.kernelSha256, kernelViewRefreshes: this.kernelViewRefreshes,
        };
    }
}
