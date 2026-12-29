// HAG-58: Phase-1 synthetic adapter bridging HAG-55 slab snapshots to real ReviveSSF2 `ff-sim`
// linear-memory layout (1 MiB shadow stack, fixed 1 MiB DIRTY_MAP inside .bss with live statics
// on BOTH sides, reserved vs active map lengths, optional 4 MiB WRITER_MAP, instrumentation guard,
// and verified `sim-abi`-style host writes) for BOTH `copy` and `swap` kernels.
//
// Reuses HAG-55 `slab-pool.mjs` and `pageEnd` read-only without modifying HAG-55.
//
// HAG-59 working copy (experiments/ff-sim-contract). Differences from the HAG-58 original:
//  - `heapBase` is the linker's true `__heap_base` and need NOT be 4096-byte aligned. wasm-ld
//    puts live statics in the page below it (432 bytes in both real builds), so the page that
//    holds `heapBase` is an ordinary snapshotted page: statics below `heapBase`, heap above.
//    Nothing rounds `heapBase`; save/restore already work to the exact byte of `ff_heap_end()`.
//  - An excluded range may not reach past `heapBase` (it would drop heap or boundary-page bytes).
//  - `slab-pool.mjs` sits beside this file and `pageEnd` is defined here.
//  - `excludeStack: false` snapshots the shadow stack like any other pages. The real engine needs
//    it: the stack is dead between calls, but its stale bytes are not unobservable. On SSF2 a
//    replay after a restore that left the stack alone put different bytes into the heap in its
//    first frame (rollback-5f.mjs --exclude-stack reproduces it). The default stays `true` only
//    so that the HAG-58 tests keep their meaning; use `false` with the engine.

import {
  PAGE,
  LazySlabPool,
  ZERO_SLOT,
  isGuestPageZero,
  isGuestRangeZero,
  validateMaxSlabs,
} from './slab-pool.mjs';

function pageEnd(bytes) {
  return Math.ceil(bytes / PAGE);
}

export { PAGE, ZERO_SLOT, pageEnd };

const FRAMES = 32;
const DEFAULT_MAX_MEMORY = 1536 * (1 << 20); // 1.5 GiB (ff-sim arena.rs MAX_MEMORY)
const DEFAULT_RESERVED_MAP_LEN = 1 << 20;    // 1 MiB (ff-sim abi.rs DIRTY_MAP)

function isAlignedPage(v) {
  return Number.isInteger(v) && v >= 0 && v % PAGE === 0;
}

function rangesOverlap(aStart, aEnd, bStart, bEnd) {
  return aStart < bEnd && bStart < aEnd;
}

/**
 * Validate real `ff-sim` layout AND `wasm-dirty` tracking instrumentation strictly BEFORE
 * mutating any guest memory or allocating any slabs.
 */
export function validateFfSimLayout(
  guest,
  {
    stackTop = undefined,
    reservedMapLen = undefined,
    maxMemory = undefined,
    heapBase = undefined,
    extraExcludedRanges = [],
    requireInstrumented = true,
    excludeStack = true,
  } = {},
) {
  if (!guest || !guest.memory || !(guest.memory.buffer instanceof ArrayBuffer)) {
    throw new TypeError('guest must expose WebAssembly memory');
  }
  if (typeof guest.ff_heap_end !== 'function' || typeof guest.ff_dirty_map !== 'function') {
    throw new TypeError('guest must export ff_heap_end() and ff_dirty_map()');
  }

  // 1) Tracking guard: refuse uninstrumented builds that export ff_dirty_map() without wasm-dirty!
  if (requireInstrumented) {
    if (typeof guest.ff_dirty_instrumented !== 'function') {
      throw new Error(
        'tracking guard: guest exports ff_dirty_map() but is missing ff_dirty_instrumented() (uninstrumented build refused before mutation)',
      );
    }
    const marker = guest.ff_dirty_instrumented() | 0;
    if (marker !== 1) {
      throw new Error(
        `tracking guard: guest ff_dirty_instrumented() returned ${marker} (expected 1; uninstrumented build refused before mutation)`,
      );
    }
  }

  const guestByteLen = guest.memory.buffer.byteLength;

  // 2) Resolve & validate maxMemory -> activeMapLen (4 KiB pages within MAX_MEMORY)
  const exportedMaxMemory = typeof guest.ff_max_memory === 'function' ? (guest.ff_max_memory() >>> 0) : undefined;
  const resolvedMaxMemory = maxMemory ?? exportedMaxMemory ?? DEFAULT_MAX_MEMORY;
  if (
    !Number.isInteger(resolvedMaxMemory) ||
    resolvedMaxMemory <= 0 ||
    resolvedMaxMemory > 4294967296 ||
    resolvedMaxMemory % PAGE !== 0
  ) {
    throw new RangeError(`layout invalid: maxMemory must be a 4 KiB-aligned integer in (0, 4 GiB], got ${resolvedMaxMemory}`);
  }
  if (exportedMaxMemory !== undefined && resolvedMaxMemory > exportedMaxMemory) {
    throw new RangeError(
      `layout invalid: configured maxMemory (${resolvedMaxMemory}) exceeds guest ff_max_memory() (${exportedMaxMemory})`,
    );
  }
  if (guestByteLen > resolvedMaxMemory) {
    throw new RangeError(
      `layout invalid: guest linear memory (${guestByteLen}) exceeds maxMemory (${resolvedMaxMemory})`,
    );
  }
  const activePages = resolvedMaxMemory / PAGE;

  // 3) Resolve & validate shadow stack [0, stackTop)
  const exportedStackTop = typeof guest.ff_stack_top === 'function' ? (guest.ff_stack_top() >>> 0) : undefined;
  const resolvedStackTop = stackTop ?? exportedStackTop;
  if (!isAlignedPage(resolvedStackTop) || resolvedStackTop < PAGE) {
    throw new RangeError(
      `layout invalid: stackTop (${resolvedStackTop}) must be a positive ${PAGE}-byte aligned integer`,
    );
  }
  if (exportedStackTop !== undefined && resolvedStackTop !== exportedStackTop) {
    throw new RangeError(
      `layout invalid: explicit stackTop (${resolvedStackTop}) disagrees with ff_stack_top() (${exportedStackTop})`,
    );
  }
  const stackPages = resolvedStackTop / PAGE;

  // 4) Resolve & validate heapBase (__heap_base)
  const exportedHeapBase = typeof guest.ff_heap_base === 'function' ? (guest.ff_heap_base() >>> 0) : undefined;
  const resolvedHeapBase = heapBase ?? exportedHeapBase;
  // The true linker address: any byte offset inside a page is valid (never rounded).
  if (!Number.isInteger(resolvedHeapBase) || resolvedHeapBase <= 0) {
    throw new RangeError(
      `layout invalid: heapBase (${resolvedHeapBase}) must be provided (via ff_heap_base() or option) as a positive integer`,
    );
  }
  if (exportedHeapBase !== undefined && resolvedHeapBase !== exportedHeapBase) {
    throw new RangeError(
      `layout invalid: explicit heapBase (${resolvedHeapBase}) disagrees with ff_heap_base() (${exportedHeapBase})`,
    );
  }
  if (resolvedHeapBase <= resolvedStackTop) {
    throw new RangeError(
      `layout invalid: heapBase (${resolvedHeapBase}) must lie strictly above stackTop (${resolvedStackTop})`,
    );
  }
  if (resolvedHeapBase > guestByteLen || resolvedHeapBase > resolvedMaxMemory) {
    throw new RangeError(
      `layout invalid: heapBase (${resolvedHeapBase}) exceeds guest memory (${guestByteLen}) or maxMemory (${resolvedMaxMemory})`,
    );
  }

  // 5) Resolve & validate DIRTY_MAP (reservedMapLen >= activePages; lies inside [stackTop, heapBase))
  const mapAddr = guest.ff_dirty_map() >>> 0;
  if (!isAlignedPage(mapAddr) || mapAddr < resolvedStackTop) {
    throw new RangeError(
      `layout invalid: ff_dirty_map (${mapAddr}) must be ${PAGE}-byte aligned and >= stackTop (${resolvedStackTop})`,
    );
  }
  const exportedMapLen = typeof guest.ff_dirty_map_len === 'function' ? (guest.ff_dirty_map_len() >>> 0) : undefined;
  const resolvedReservedMapLen = reservedMapLen ?? exportedMapLen ?? DEFAULT_RESERVED_MAP_LEN;
  if (!Number.isInteger(resolvedReservedMapLen) || resolvedReservedMapLen < activePages) {
    throw new RangeError(
      `layout invalid: reservedMapLen (${resolvedReservedMapLen}) < activeMapLen (${activePages})`,
    );
  }
  if (exportedMapLen !== undefined && resolvedReservedMapLen > exportedMapLen) {
    throw new RangeError(
      `layout invalid: reservedMapLen (${resolvedReservedMapLen}) exceeds ff_dirty_map_len() (${exportedMapLen})`,
    );
  }
  const mapPageStart = mapAddr / PAGE;
  const mapPageEnd = pageEnd(mapAddr + resolvedReservedMapLen);
  const mapReservedEnd = mapPageEnd * PAGE;
  if (mapReservedEnd > resolvedHeapBase) {
    throw new RangeError(
      `layout invalid: DIRTY_MAP [${mapAddr}..${mapReservedEnd}) overlaps heapBase (${resolvedHeapBase})`,
    );
  }
  if (mapReservedEnd > guestByteLen) {
    throw new RangeError(
      `layout invalid: DIRTY_MAP [${mapAddr}..${mapReservedEnd}) exceeds guest memory (${guestByteLen})`,
    );
  }

  // 6) Collect excluded ranges: shadow stack + full reserved DIRTY_MAP + optional WRITER_MAP + extras
  const excludedRanges = [{ name: 'dirty_map', start: mapAddr, end: mapReservedEnd }];
  if (excludeStack) excludedRanges.unshift({ name: 'stack', start: 0, end: resolvedStackTop });

  let writerAddr = null;
  let writerLen = 0;
  if (typeof guest.ff_writer_map === 'function') {
    writerAddr = guest.ff_writer_map() >>> 0;
    writerLen = typeof guest.ff_writer_map_len === 'function'
      ? (guest.ff_writer_map_len() >>> 0)
      : 4 * resolvedReservedMapLen;
    if (!isAlignedPage(writerAddr) || !isAlignedPage(writerLen) || writerLen === 0) {
      throw new RangeError(`layout invalid: WRITER_MAP [${writerAddr}, +${writerLen}) must be non-empty and ${PAGE}-byte aligned`);
    }
    const writerEnd = writerAddr + writerLen;
    if (writerAddr < resolvedStackTop || writerEnd > resolvedHeapBase || writerEnd > guestByteLen) {
      throw new RangeError(
        `layout invalid: WRITER_MAP [${writerAddr}..${writerEnd}) must lie in [stackTop=${resolvedStackTop}, heapBase=${resolvedHeapBase}] within guest memory (${guestByteLen})`,
      );
    }
    if (rangesOverlap(writerAddr, writerEnd, mapAddr, mapReservedEnd)) {
      throw new RangeError(
        `layout invalid: WRITER_MAP [${writerAddr}..${writerEnd}) overlaps DIRTY_MAP [${mapAddr}..${mapReservedEnd})`,
      );
    }
    excludedRanges.push({ name: 'writer_map', start: writerAddr, end: writerEnd });
  }

  for (let i = 0; i < extraExcludedRanges.length; i++) {
    const [s, e] = extraExcludedRanges[i];
    if (!isAlignedPage(s) || !isAlignedPage(e) || e <= s || e > guestByteLen) {
      throw new RangeError(`layout invalid: extraExcludedRanges[${i}] = [${s}, ${e}) invalid`);
    }
    excludedRanges.push({ name: `extra_${i}`, start: s, end: e });
  }
  // The page holding heapBase carries live statics and the first heap bytes: never exclude it.
  for (const r of excludedRanges) {
    if (r.end > resolvedHeapBase) {
      throw new RangeError(
        `layout invalid: excluded range ${r.name} [${r.start}..${r.end}) reaches past heapBase (${resolvedHeapBase})`,
      );
    }
  }

  // Build O(1) excluded-page mask over [0..activePages)
  const excludedMask = new Uint8Array(activePages);
  let excludedPageCount = 0;
  for (const r of excludedRanges) {
    const p0 = r.start / PAGE;
    const p1 = Math.min(activePages, r.end / PAGE);
    for (let p = p0; p < p1; p++) {
      if (excludedMask[p] === 0) {
        excludedMask[p] = 1;
        excludedPageCount++;
      }
    }
  }

  return {
    stackTop: resolvedStackTop,
    stackPages,
    maxMemory: resolvedMaxMemory,
    maxPages: activePages,
    activeMapLen: activePages,
    reservedMapLen: resolvedReservedMapLen,
    mapAddr,
    mapPageStart,
    mapPageEnd,
    mapPages: mapPageEnd - mapPageStart,
    mapReservedEnd,
    writerAddr,
    writerLen,
    heapBase: resolvedHeapBase,
    excludedRanges,
    excludedMask,
    excludedPageCount,
  };
}

export class FfSimSnapshot {
  constructor(
    guest,
    kind,
    {
      stackTop = undefined,
      reservedMapLen = undefined,
      maxMemory = undefined,
      heapBase = undefined,
      extraExcludedRanges = [],
      requireInstrumented = true,
      excludeStack = true,
      slots = 256,
      slabPages = 16,
      maxSlabs = Infinity,
      baseMaxSlabs = Infinity,
      ringMaxSlabs = Infinity,
      baseMaxPages = undefined,
      poolMaxSlots = undefined,
      allocBuffer = null,
      deferReset = false,
    } = {},
  ) {
    if (kind !== 'copy' && kind !== 'swap') throw new RangeError(`unknown kind: ${kind}`);
    if (!Number.isInteger(slots) || slots <= 0) {
      throw new RangeError(`slots must be a positive integer, got ${slots}`);
    }
    validateMaxSlabs(maxSlabs, 'maxSlabs');
    validateMaxSlabs(baseMaxSlabs, 'baseMaxSlabs');
    validateMaxSlabs(ringMaxSlabs, 'ringMaxSlabs');

    // Validate full ff-sim layout + instrumentation guard BEFORE any allocation or guest mutation.
    const layout = validateFfSimLayout(guest, {
      stackTop,
      reservedMapLen,
      maxMemory,
      heapBase,
      extraExcludedRanges,
      requireInstrumented,
      excludeStack,
    });

    const resolvedBaseMaxPages = baseMaxPages ?? layout.maxPages;
    const resolvedPoolMaxSlots = poolMaxSlots ?? layout.maxPages + slots;
    if (kind === 'copy') {
      if (!Number.isInteger(resolvedBaseMaxPages) || resolvedBaseMaxPages <= 0 || resolvedBaseMaxPages > layout.maxPages) {
        throw new RangeError(`baseMaxPages out of range [1, ${layout.maxPages}]: ${resolvedBaseMaxPages}`);
      }
    } else {
      if (!Number.isInteger(resolvedPoolMaxSlots) || resolvedPoolMaxSlots < slots || resolvedPoolMaxSlots > layout.maxPages + slots) {
        throw new RangeError(`poolMaxSlots out of range [${slots}, ${layout.maxPages + slots}]: ${resolvedPoolMaxSlots}`);
      }
    }

    this.guest = guest;
    this.kind = kind;
    this.stackTop = layout.stackTop;
    this.stackPages = layout.stackPages;
    this.maxBytes = layout.maxMemory;
    this.maxPages = layout.maxPages;
    this.activeMapLen = layout.activeMapLen;
    this.reservedMapLen = layout.reservedMapLen;
    this.mapAddr = layout.mapAddr;
    this.mapPageStart = layout.mapPageStart;
    this.mapPageEnd = layout.mapPageEnd;
    this.mapPages = layout.mapPages;
    this.mapReservedEnd = layout.mapReservedEnd;
    this.writerAddr = layout.writerAddr;
    this.writerLen = layout.writerLen;
    this.heapBase = layout.heapBase;
    this.excludedRanges = layout.excludedRanges;
    this.excludedMask = layout.excludedMask;
    this.excludedPageCount = layout.excludedPageCount;

    this.cap = slots;
    this.slabPages = slabPages;
    this._maxSlabs = maxSlabs;
    this.valid = false;
    this.peakCombinedSlabBytes = 0;

    this._guestBuf = null;
    this._guestBytes = null;
    this._guestU32 = null;
    this.viewRefreshes = 0;

    this.latest = new Uint32Array(this.maxPages * 2);
    this.start = new Uint32Array(FRAMES);
    this.count = new Uint32Array(FRAMES);
    this.heapEnd = new Uint32Array(FRAMES);

    const self = this;
    if (kind === 'copy') {
      const sharedBudget = {
        get maxSlabs() { return self._maxSlabs; },
        allocatedSlabs() { return self.basePool.allocatedSlabs + self.ringPool.allocatedSlabs; },
      };
      this.meta = new Uint32Array(this.cap * 3);
      this.basePool = new LazySlabPool({ slabPages, maxSlots: this.maxPages, maxSlabs: baseMaxSlabs, sharedBudget, allocBuffer });
      this.ringPool = new LazySlabPool({ slabPages, maxSlots: this.cap, maxSlabs: ringMaxSlabs, sharedBudget, allocBuffer });
      this.baseMaxPages = resolvedBaseMaxPages;
    } else {
      const sharedBudget = {
        get maxSlabs() { return self._maxSlabs; },
        allocatedSlabs() { return self.pool.allocatedSlabs; },
      };
      this.log = new Uint32Array(this.cap * 4);
      this.free = new Uint32Array(this.cap);
      this.freeLen = 0;
      this.pool = new LazySlabPool({ slabPages, maxSlots: this.maxPages + this.cap, maxSlabs: Infinity, sharedBudget, allocBuffer });
      this.poolUsedTotal = 0;
      this.poolMaxSlots = resolvedPoolMaxSlots;
      for (let p = 0; p < this.maxPages; p++) {
        this.latest[p * 2] = ZERO_SLOT;
        this.latest[p * 2 + 1] = 0;
      }
    }

    this.head = 0;
    this.used = 0;
    this.peak = 0;
    this.frame = 0;
    this.confirmed = 0;
    this.confirmedHeapEnd = 0;
    this.confirmedPages = 0;
    this.highWaterEnd = 0;
    this._dirtyTailEnd = 0;

    if (!deferReset) {
      const res = this.reset();
      if (res < 0) throw new Error(`initial reset failed with code ${res}`);
    }
  }

  get maxSlabs() { return this._maxSlabs; }
  set maxSlabs(v) { validateMaxSlabs(v, 'maxSlabs'); this._maxSlabs = v; }
  setMaxSlabs(v) { this.maxSlabs = v; }

  _updatePeakSlabBytes() {
    const cur = this.kind === 'copy'
      ? this.basePool.allocatedBytes + this.ringPool.allocatedBytes
      : this.pool.allocatedBytes;
    if (cur > this.peakCombinedSlabBytes) this.peakCombinedSlabBytes = cur;
  }

  refreshGuestViews() {
    const buf = this.guest.memory.buffer;
    if (this._guestBuf !== buf) {
      this._guestBuf = buf;
      this._guestBytes = new Uint8Array(buf);
      this._guestU32 = new Uint32Array(buf);
      this.viewRefreshes++;
    }
    return { g: this._guestBytes, gU32: this._guestU32 };
  }

  /**
   * Verified host write + dirty-map mark (shared by direct hostWrite, sim-abi `withStr`, and `read_file`).
   * Rejects negative, out-of-bounds, above-heap-end (when valid), or excluded-range (stack /
   * DIRTY_MAP / WRITER_MAP) writes strictly BEFORE mutating guest memory or DIRTY_MAP.
   */
  verifiedHostWrite(addr, data, { allowAboveHeapEnd = false } = {}) {
    const { g } = this.refreshGuestViews();
    if (!Number.isInteger(addr) || addr < 0) {
      throw new RangeError(`hostWrite invalid addr: ${addr}`);
    }
    let bytes;
    if (typeof data === 'string') {
      bytes = Buffer.from(data, 'utf8');
    } else if (data instanceof Uint8Array) {
      bytes = data;
    } else if (ArrayBuffer.isView(data)) {
      bytes = new Uint8Array(data.buffer, data.byteOffset, data.byteLength);
    } else {
      throw new TypeError('hostWrite data must be a string or TypedArray/ArrayBufferView');
    }

    const end = addr + bytes.length;
    if (end > g.byteLength || end > this.maxBytes) {
      throw new RangeError(`hostWrite [${addr}..${end}) exceeds guest memory (${g.byteLength}) or maxBytes (${this.maxBytes})`);
    }
    if (this.mapReservedEnd > g.byteLength) {
      throw new RangeError('hostWrite aborted: guest memory smaller than reserved dirty map');
    }
    if (!allowAboveHeapEnd && this.valid) {
      const curEnd = this.guest.ff_heap_end() >>> 0;
      if (end > curEnd) {
        throw new RangeError(`hostWrite [${addr}..${end}) exceeds live ff_heap_end (${curEnd})`);
      }
    }
    if (bytes.length === 0) return;

    const p0 = Math.floor(addr / PAGE);
    const p1 = Math.floor((end - 1) / PAGE);
    if (p1 >= this.activeMapLen) {
      throw new RangeError(`hostWrite page ${p1} exceeds activeMapLen (${this.activeMapLen})`);
    }
    for (let p = p0; p <= p1; p++) {
      if (this.excludedMask[p]) {
        throw new RangeError(`hostWrite [${addr}..${end}) overlaps excluded page ${p} (stack, dirty_map, or writer_map)`);
      }
    }

    g.set(bytes, addr);
    g.fill(1, this.mapAddr + p0, this.mapAddr + p1 + 1);
  }

  /**
   * Mirrors `tools/sim-runner/sim-abi.mjs` `withStr` (`ff_alloc` -> write -> markDirty -> fn -> `ff_free`),
   * routed through `verifiedHostWrite`.
   */
  withStr(text, fn) {
    const bytes = Buffer.from(text, 'utf8');
    const ptr = this.guest.ff_alloc(bytes.length) >>> 0;
    if (ptr === 0xffffffff) throw new Error('ff_alloc failed');
    this.verifiedHostWrite(ptr, bytes);
    try {
      return fn(ptr, bytes.length);
    } finally {
      this.guest.ff_free(ptr, bytes.length);
    }
  }

  _currentHeadEnd() {
    return this.frame === this.confirmed ? this.confirmedHeapEnd : this.heapEnd[this.frame % FRAMES];
  }

  _hasOobMarks(g, startPage) {
    if (this.mapAddr + this.activeMapLen > g.byteLength) return true;
    for (let p = startPage; p < this.activeMapLen; p++) {
      if (this.excludedMask[p]) continue;
      if (g[this.mapAddr + p] !== 0) return true;
    }
    return false;
  }

  reset() {
    const { g, gU32 } = this.refreshGuestViews();
    if (this.mapReservedEnd > g.byteLength || this.heapBase > g.byteLength) return -4;
    const curEnd = this.guest.ff_heap_end() >>> 0;
    if (curEnd < this.heapBase || curEnd > this.maxBytes || curEnd > g.byteLength) return -4;
    const cp = pageEnd(curEnd);
    if (cp > this.maxPages || cp > this.activeMapLen) return -4;
    if (this.kind === 'copy' && cp > this.baseMaxPages) return -5;

    // Phase 1: scan active pages [0..cp), skipping ALL excluded pages (1 MiB stack, 1 MiB DIRTY_MAP, optional 4 MiB WRITER_MAP)
    const partialTail = curEnd & (PAGE - 1);
    const nonZeroPages = [];
    for (let p = 0; p < cp; p++) {
      if (this.excludedMask[p]) continue;
      const isLastPartial = p === cp - 1 && partialTail !== 0;
      const zero = isLastPartial ? isGuestRangeZero(g, p * PAGE, curEnd) : isGuestPageZero(gU32, p);
      if (!zero) nonZeroPages.push(p);
    }

    if (this.kind === 'copy') {
      let neededSlabs = 0;
      let prevSlab = -1;
      const shift = this.basePool.slabShift;
      for (let i = 0; i < nonZeroPages.length; i++) {
        const s = nonZeroPages[i] >>> shift;
        if (s !== prevSlab) { neededSlabs++; prevSlab = s; }
      }
      if (neededSlabs > this._maxSlabs || neededSlabs > this.basePool.maxSlabs) return -5;
    } else {
      if (nonZeroPages.length + this.cap > this.poolMaxSlots) return -5;
      const neededSlabs = Math.ceil(nonZeroPages.length / this.slabPages);
      if (neededSlabs > this._maxSlabs || neededSlabs > this.pool.maxSlabs) return -5;
    }

    // Phase 2: release-first transactional baseline allocation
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

    if (this.kind === 'copy') {
      this.latest.fill(0);
      this.meta.fill(0);
      this.basePool.clear();
      this.ringPool.clear();
      this.basePool.beginTransaction();
      for (let i = 0; i < nonZeroPages.length; i++) {
        if (!this.basePool.ensureSlot(nonZeroPages[i])) {
          this.basePool.abortTransaction();
          return -5;
        }
      }
      this.basePool.commitTransaction();
      this._updatePeakSlabBytes();
      for (let i = 0; i < nonZeroPages.length; i++) {
        const p = nonZeroPages[i];
        const validBytes = p === cp - 1 && partialTail !== 0 ? partialTail : PAGE;
        this.basePool.writeFromGuestPartialPage(p, g, p, validBytes);
      }
    } else {
      this.log.fill(0);
      this.free.fill(0);
      this.freeLen = 0;
      this.pool.clear();
      this.poolUsedTotal = 0;
      for (let p = 0; p < this.maxPages; p++) {
        this.latest[p * 2] = ZERO_SLOT;
        this.latest[p * 2 + 1] = 0;
      }
      this.pool.beginTransaction();
      for (let i = 0; i < nonZeroPages.length; i++) {
        if (!this.pool.ensureSlot(i)) {
          this.pool.abortTransaction();
          return -5;
        }
      }
      this.pool.commitTransaction();
      this._updatePeakSlabBytes();
      for (let i = 0; i < nonZeroPages.length; i++) {
        const p = nonZeroPages[i];
        const validBytes = p === cp - 1 && partialTail !== 0 ? partialTail : PAGE;
        this.pool.writeFromGuestPartialPage(i, g, p, validBytes);
        this.latest[p * 2] = i;
        this.latest[p * 2 + 1] = 0;
      }
      this.poolUsedTotal = nonZeroPages.length;
    }

    // Phase 3: zero guest tail + clear FULL reserved 1 MiB DIRTY_MAP
    if (curEnd < g.byteLength) g.fill(0, curEnd, g.byteLength);
    g.fill(0, this.mapAddr, this.mapAddr + this.reservedMapLen);

    this.confirmedHeapEnd = curEnd;
    this.confirmedPages = cp;
    this.highWaterEnd = curEnd;
    this._dirtyTailEnd = curEnd;
    this.heapEnd[0] = curEnd;
    this.valid = true;
    return nonZeroPages.length;
  }

  _copyVersionEqualsGuest(page, slot, frame, gU32) {
    if (frame > this.confirmed) return this.ringPool.equalsGuestPage(slot, gU32, page);
    if (page < this.confirmedPages) return this.basePool.equalsGuestPage(page, gU32, page);
    return isGuestPageZero(gU32, page);
  }

  _copyVersionToGuest(page, slot, frame, g) {
    if (frame > this.confirmed) this.ringPool.readToGuestPage(slot, g, page);
    else if (page < this.confirmedPages) this.basePool.readToGuestPage(page, g, page);
    else g.fill(0, page * PAGE, (page + 1) * PAGE);
  }

  save(mode = 1) {
    if (!this.valid) return -6;
    const { g, gU32 } = this.refreshGuestViews();
    if (this.mapReservedEnd > g.byteLength) return -4;
    const curEnd = this.guest.ff_heap_end() >>> 0;
    if (this.frame >= 0xffffffff || this.frame - this.confirmed >= FRAMES) return -2;
    const prevEnd = this._currentHeadEnd();
    if (curEnd < prevEnd || curEnd < this.heapBase || curEnd > this.maxBytes || curEnd > g.byteLength) return -4;
    const activePages = pageEnd(curEnd);
    if (activePages > this.maxPages || activePages > this.activeMapLen) return -4;
    if (this._hasOobMarks(g, activePages)) return -3;

    const partialTail = curEnd & (PAGE - 1);
    const oldHead = this.head;
    const oldUsed = this.used;
    const f = this.frame + 1;
    let kept = 0;

    if (this.kind === 'copy') {
      this.ringPool.beginTransaction();
      for (let p = 0; p < activePages; p++) {
        if (this.excludedMask[p] || g[this.mapAddr + p] === 0) continue;
        const ps = this.latest[p * 2];
        const pf = this.latest[p * 2 + 1];
        if (mode === 1 && this._copyVersionEqualsGuest(p, ps, pf, gU32)) continue;
        if (this.used === this.cap) {
          this._rollbackCopySave(oldHead, oldUsed, kept);
          this.ringPool.abortTransaction();
          return -1;
        }
        const slot = this.head;
        if (!this.ringPool.ensureSlot(slot)) {
          this._rollbackCopySave(oldHead, oldUsed, kept);
          this.ringPool.abortTransaction();
          return -5;
        }
        this.head = slot + 1 === this.cap ? 0 : slot + 1;
        this.used++;
        const validBytes = p === activePages - 1 && partialTail !== 0 ? partialTail : PAGE;
        this.ringPool.writeFromGuestPartialPage(slot, g, p, validBytes);
        const mOff = slot * 3;
        this.meta[mOff] = p;
        this.meta[mOff + 1] = ps;
        this.meta[mOff + 2] = pf;
        this.latest[p * 2] = slot;
        this.latest[p * 2 + 1] = f;
        kept++;
      }
      this.ringPool.commitTransaction();
      this._updatePeakSlabBytes();
    } else {
      const oldPoolUsedTotal = this.poolUsedTotal;
      this.pool.beginTransaction();
      for (let p = 0; p < activePages; p++) {
        if (this.excludedMask[p] || g[this.mapAddr + p] === 0) continue;
        const ps = this.latest[p * 2];
        const pf = this.latest[p * 2 + 1];
        if (mode === 1 && this.pool.equalsGuestPage(ps, gU32, p)) continue;
        if (this.used === this.cap) {
          this._rollbackSwapSave(oldHead, oldUsed, oldPoolUsedTotal, kept);
          this.pool.abortTransaction();
          return -1;
        }
        let slot;
        if (this.freeLen > 0) {
          slot = this.free[--this.freeLen];
        } else {
          if (this.poolUsedTotal >= this.poolMaxSlots || !this.pool.ensureSlot(this.poolUsedTotal)) {
            this._rollbackSwapSave(oldHead, oldUsed, oldPoolUsedTotal, kept);
            this.pool.abortTransaction();
            return -5;
          }
          slot = this.poolUsedTotal++;
        }
        const e = this.head * 4;
        this.head = this.head + 1 === this.cap ? 0 : this.head + 1;
        this.used++;
        const validBytes = p === activePages - 1 && partialTail !== 0 ? partialTail : PAGE;
        this.pool.writeFromGuestPartialPage(slot, g, p, validBytes);
        this.log[e] = p;
        this.log[e + 1] = slot;
        this.log[e + 2] = ps;
        this.log[e + 3] = pf;
        this.latest[p * 2] = slot;
        this.latest[p * 2 + 1] = f;
        kept++;
      }
      this.pool.commitTransaction();
      this._updatePeakSlabBytes();
    }

    // Clear active map length (<= reservedMapLen) on save
    g.fill(0, this.mapAddr, this.mapAddr + this.activeMapLen);
    const rec = f % FRAMES;
    this.frame = f;
    this.start[rec] = oldHead;
    this.count[rec] = kept;
    this.heapEnd[rec] = curEnd;
    if (curEnd > this.highWaterEnd) this.highWaterEnd = curEnd;
    const activeBound = Math.min(g.byteLength, activePages * PAGE);
    if (activeBound > this._dirtyTailEnd) this._dirtyTailEnd = activeBound;
    if (this.used > this.peak) this.peak = this.used;
    return kept;
  }

  _rollbackCopySave(oldHead, oldUsed, kept) {
    while (kept > 0) {
      kept--;
      const slot = (oldHead + kept) % this.cap;
      const mOff = slot * 3;
      const page = this.meta[mOff];
      this.latest[page * 2] = this.meta[mOff + 1];
      this.latest[page * 2 + 1] = this.meta[mOff + 2];
    }
    this.head = oldHead;
    this.used = oldUsed;
  }

  _rollbackSwapSave(oldHead, oldUsed, oldPoolUsedTotal, kept) {
    while (kept > 0) {
      kept--;
      const e = ((oldHead + kept) % this.cap) * 4;
      const page = this.log[e];
      const slot = this.log[e + 1];
      const ps = this.log[e + 2];
      const pf = this.log[e + 3];
      if (slot >= oldPoolUsedTotal) this.poolUsedTotal--;
      else this.free[this.freeLen++] = slot;
      this.latest[page * 2] = ps;
      this.latest[page * 2 + 1] = pf;
    }
    this.head = oldHead;
    this.used = oldUsed;
    this.poolUsedTotal = oldPoolUsedTotal;
  }

  fold() {
    if (!this.valid) return -6;
    if (this.confirmed >= this.frame) return -1;
    const rec = (this.confirmed + 1) % FRAMES;
    const newEnd = this.heapEnd[rec];
    const newCp = pageEnd(newEnd);
    const n = this.count[rec];

    if (this.kind === 'copy') {
      if (newCp > this.baseMaxPages) return -5;
      this.basePool.beginTransaction();
      for (let i = 0; i < n; i++) {
        const slot = (this.start[rec] + i) % this.cap;
        const page = this.meta[slot * 3];
        if (!this.basePool.hasSlot(page) && this.ringPool.isSlotZero(slot)) continue;
        if (!this.basePool.ensureSlot(page)) {
          this.basePool.abortTransaction();
          return -5;
        }
      }
      for (let i = 0; i < n; i++) {
        const slot = (this.start[rec] + i) % this.cap;
        const page = this.meta[slot * 3];
        if (!this.basePool.hasSlot(page) && this.ringPool.isSlotZero(slot)) continue;
        this.basePool.copyFromPoolSlot(page, this.ringPool, slot);
      }
      this.basePool.commitTransaction();
      this._updatePeakSlabBytes();
      this.used -= n;
      this.confirmed++;
      this.confirmedHeapEnd = newEnd;
      this.confirmedPages = newCp;
      return n;
    } else {
      let zeroPromotions = 0;
      for (let i = 0; i < n; i++) {
        const e = ((this.start[rec] + i) % this.cap) * 4;
        if (this.log[e + 2] === ZERO_SLOT) zeroPromotions++;
      }
      const currentConfirmedNonZero = this.poolUsedTotal - this.used - this.freeLen;
      if (currentConfirmedNonZero + zeroPromotions + this.cap > this.poolMaxSlots) return -5;
      for (let i = 0; i < n; i++) {
        const e = ((this.start[rec] + i) % this.cap) * 4;
        const ps = this.log[e + 2];
        if (ps !== ZERO_SLOT) this.free[this.freeLen++] = ps;
      }
      this.used -= n;
      this.confirmed++;
      this.confirmedHeapEnd = newEnd;
      this.confirmedPages = newCp;
      return n;
    }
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
    if (this._hasOobMarks(g, hwPages)) return -3;

    const targetEnd = t === this.confirmed ? this.confirmedHeapEnd : this.heapEnd[t % FRAMES];
    const targetPages = pageEnd(targetEnd);
    let copied = 0;

    if (this.kind === 'copy') {
      while (this.frame > t) {
        const rec = this.frame % FRAMES;
        const cnt = this.count[rec];
        for (let i = 0; i < cnt; i++) {
          const slot = (this.start[rec] + i) % this.cap;
          const mOff = slot * 3;
          const page = this.meta[mOff];
          const ps = this.meta[mOff + 1];
          const pf = this.meta[mOff + 2];
          this.latest[page * 2] = ps;
          this.latest[page * 2 + 1] = pf;
          if (pf <= t && page < targetPages && !this.excludedMask[page]) {
            this._copyVersionToGuest(page, ps, pf, g);
            g[this.mapAddr + page] = 0;
            copied++;
          }
        }
        this.used -= cnt;
        this.head = this.start[rec];
        this.frame--;
      }
      for (let p = 0; p < targetPages; p++) {
        if (this.excludedMask[p] || g[this.mapAddr + p] === 0) continue;
        this._copyVersionToGuest(p, this.latest[p * 2], this.latest[p * 2 + 1], g);
        g[this.mapAddr + p] = 0;
        copied++;
      }
    } else {
      while (this.frame > t) {
        const rec = this.frame % FRAMES;
        const cnt = this.count[rec];
        for (let i = 0; i < cnt; i++) {
          const e = ((this.start[rec] + i) % this.cap) * 4;
          const page = this.log[e];
          const slot = this.log[e + 1];
          const ps = this.log[e + 2];
          const pf = this.log[e + 3];
          this.free[this.freeLen++] = slot;
          this.latest[page * 2] = ps;
          this.latest[page * 2 + 1] = pf;
          if (pf <= t && page < targetPages && !this.excludedMask[page]) {
            this.pool.readToGuestPage(ps, g, page);
            g[this.mapAddr + page] = 0;
            copied++;
          }
        }
        this.used -= cnt;
        this.head = this.start[rec];
        this.frame--;
      }
      for (let p = 0; p < targetPages; p++) {
        if (this.excludedMask[p] || g[this.mapAddr + p] === 0) continue;
        this.pool.readToGuestPage(this.latest[p * 2], g, p);
        g[this.mapAddr + p] = 0;
        copied++;
      }
    }

    const activeBound = Math.min(g.byteLength, hwPages * PAGE);
    if (activeBound > this._dirtyTailEnd) this._dirtyTailEnd = activeBound;
    if (!keepStale) {
      const fillEnd = Math.min(g.byteLength, this._dirtyTailEnd);
      if (targetEnd < fillEnd) g.fill(0, targetEnd, fillEnd);
      this._dirtyTailEnd = targetEnd;
    }
    g.fill(0, this.mapAddr, this.mapAddr + this.activeMapLen);
    this.highWaterEnd = targetEnd;
    return copied;
  }

  /** Oracle copy of `[0, end)` with ALL excluded ranges (stack, DIRTY_MAP, WRITER_MAP) zeroed. */
  guestOracleCopy(limitBytes = undefined) {
    const { g } = this.refreshGuestViews();
    const len = limitBytes === undefined ? g.byteLength : Math.min(limitBytes, g.byteLength);
    const out = g.subarray(0, len).slice();
    for (const r of this.excludedRanges) {
      if (r.start < len) out.fill(0, r.start, Math.min(r.end, len));
    }
    return out;
  }

  checkSwapOwners(expectedUnconfirmed) {
    if (this.kind !== 'swap') return;
    if (this.used !== expectedUnconfirmed) {
      throw new Error(`swap used mismatch: used=${this.used}, expected=${expectedUnconfirmed}`);
    }
    const confirmedOwners = new Uint32Array(this.maxPages);
    for (let p = 0; p < this.maxPages; p++) confirmedOwners[p] = this.latest[p * 2];
    const unconfirmedSlots = [];
    for (let f = this.frame; f > this.confirmed; f--) {
      const rec = f % FRAMES;
      for (let i = 0; i < this.count[rec]; i++) {
        const e = ((this.start[rec] + i) % this.cap) * 4;
        unconfirmedSlots.push(this.log[e + 1]);
        confirmedOwners[this.log[e]] = this.log[e + 2];
      }
    }
    const nonZeroBase = [];
    for (let p = 0; p < this.maxPages; p++) {
      if (confirmedOwners[p] !== ZERO_SLOT) nonZeroBase.push(confirmedOwners[p]);
    }
    const freeSlots = Array.from(this.free.subarray(0, this.freeLen));
    const all = [...nonZeroBase, ...unconfirmedSlots, ...freeSlots];
    if (new Set(all).size !== all.length) throw new Error('duplicate swap slot owner');
    for (const s of all) {
      if (s >= this.poolUsedTotal) throw new Error(`slot ${s} >= poolUsedTotal ${this.poolUsedTotal}`);
    }
    if (all.length !== this.poolUsedTotal) {
      throw new Error(`partition mismatch: ${all.length} != ${this.poolUsedTotal}`);
    }
  }

  memoryStats() {
    const frameMetaBytes = this.start.byteLength + this.count.byteLength + this.heapEnd.byteLength;
    const base = {
      kind: this.kind,
      valid: this.valid,
      stackTop: this.stackTop,
      mapAddr: this.mapAddr,
      activeMapLen: this.activeMapLen,
      reservedMapLen: this.reservedMapLen,
      writerAddr: this.writerAddr,
      writerLen: this.writerLen,
      heapBase: this.heapBase,
      excludedPageCount: this.excludedPageCount,
      guestLiveBytes: this.guest.memory.buffer.byteLength,
    };
    if (this.kind === 'copy') {
      const metadataBytes = this.latest.byteLength + this.meta.byteLength + frameMetaBytes;
      const slabAllocatedBytes = this.basePool.allocatedBytes + this.ringPool.allocatedBytes;
      return {
        ...base,
        metadataBytes,
        slabAllocatedBytes,
        peakSlabBytes: this.peakCombinedSlabBytes,
        baseSlabs: this.basePool.allocatedSlabs,
        ringSlabs: this.ringPool.allocatedSlabs,
        totalAllocatedBytes: metadataBytes + slabAllocatedBytes,
      };
    }
    const metadataBytes = this.latest.byteLength + this.log.byteLength + this.free.byteLength + frameMetaBytes;
    const slabAllocatedBytes = this.pool.allocatedBytes;
    return {
      ...base,
      metadataBytes,
      slabAllocatedBytes,
      peakSlabBytes: Math.max(this.peakCombinedSlabBytes, this.pool.peakBytes),
      poolSlabs: this.pool.allocatedSlabs,
      poolUsedTotal: this.poolUsedTotal,
      totalAllocatedBytes: metadataBytes + slabAllocatedBytes,
    };
  }
}
