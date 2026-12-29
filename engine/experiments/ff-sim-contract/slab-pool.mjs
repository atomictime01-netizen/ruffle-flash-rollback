// HAG-55: Isolated patched copy of HAG-47 lazy chunked host ArrayBuffer slab allocator.
// Addresses HAG-53 P1-2 & P1-3:
//  - Validates `maxSlabs` (must be Infinity or positive integer).
//  - Supports a `sharedBudget` ({ maxSlabs, allocatedSlabs() }) so `copy` mode enforces a
//    single combined slab cap across `basePool + ringPool` instead of 2x `maxSlabs`.
//  - Supports an optional `allocBuffer` hook (defaulting to `new ArrayBuffer`) so tests can
//    deterministically verify the `try { new ArrayBuffer(...) } catch` OOM rollback path.

export const PAGE = 4096;
export const ZERO_SLOT = 0xffffffff;
const ZERO_PAGE = new Uint8Array(PAGE);
const ZERO_PAGE_U32 = new Uint32Array(ZERO_PAGE.buffer);

export function validateMaxSlabs(value, label = 'maxSlabs') {
  if (value !== Infinity && (!Number.isInteger(value) || value <= 0)) {
    throw new RangeError(`${label} must be Infinity or a positive integer, got ${value}`);
  }
}

export class LazySlabPool {
  constructor({
    slabPages = 4,
    maxSlots,
    maxSlabs = Infinity,
    sharedBudget = null,
    allocBuffer = null,
  }) {
    if (!Number.isInteger(slabPages) || slabPages <= 0 || (slabPages & (slabPages - 1)) !== 0) {
      throw new RangeError(`slabPages must be a positive power of two, got ${slabPages}`);
    }
    if (!Number.isInteger(maxSlots) || maxSlots <= 0) {
      throw new RangeError(`maxSlots must be a positive integer, got ${maxSlots}`);
    }
    validateMaxSlabs(maxSlabs, 'maxSlabs');
    if (allocBuffer !== null && typeof allocBuffer !== 'function') {
      throw new TypeError('allocBuffer must be a function or null');
    }

    this.slabPages = slabPages;
    this.slabShift = Math.log2(slabPages) | 0;
    this.slabMask = slabPages - 1;
    this.slabBytes = slabPages * PAGE;
    this.maxSlots = maxSlots;
    this.maxSlabCount = Math.ceil(maxSlots / slabPages);
    this._maxSlabs = maxSlabs;
    this.sharedBudget = sharedBudget;
    this._allocBuffer = allocBuffer ?? ((bytes) => new ArrayBuffer(bytes));

    this.slabs = new Array(this.maxSlabCount);
    this.slabsU32 = new Array(this.maxSlabCount);

    this.allocatedSlabs = 0;
    this.allocatedBytes = 0;
    this.peakSlabs = 0;
    this.peakBytes = 0;
    this.allocAttempts = 0;
    this.failedAllocs = 0;
    this.rolledBackSlabs = 0;

    this._txCreated = null;
    this.failPredicate = null;
  }

  get maxSlabs() {
    return this._maxSlabs;
  }

  set maxSlabs(value) {
    validateMaxSlabs(value, 'maxSlabs');
    this._maxSlabs = value;
  }

  clear() {
    this.slabs.fill(undefined);
    this.slabsU32.fill(undefined);
    this.allocatedSlabs = 0;
    this.allocatedBytes = 0;
    this._txCreated = null;
  }

  hasSlab(slabIndex) {
    return this.slabs[slabIndex] !== undefined;
  }

  hasSlot(slot) {
    if (slot === ZERO_SLOT || slot < 0 || slot >= this.maxSlots) return false;
    return this.slabs[slot >>> this.slabShift] !== undefined;
  }

  beginTransaction() {
    if (this._txCreated !== null) throw new Error('nested slab transaction not supported');
    this._txCreated = [];
  }

  commitTransaction() {
    if (this._txCreated === null) throw new Error('no active slab transaction');
    this._txCreated = null;
  }

  abortTransaction() {
    if (this._txCreated === null) return;
    for (let i = this._txCreated.length - 1; i >= 0; i--) {
      const idx = this._txCreated[i];
      if (this.slabs[idx] !== undefined) {
        this.slabs[idx] = undefined;
        this.slabsU32[idx] = undefined;
        this.allocatedSlabs--;
        this.allocatedBytes -= this.slabBytes;
        this.rolledBackSlabs++;
      }
    }
    this._txCreated = null;
  }

  ensureSlot(slot) {
    if (slot < 0 || slot >= this.maxSlots) return false;
    const slabIdx = slot >>> this.slabShift;
    if (this.slabs[slabIdx] !== undefined) return true;

    this.allocAttempts++;
    if (this.allocatedSlabs >= this._maxSlabs) {
      this.failedAllocs++;
      return false;
    }
    if (this.sharedBudget && this.sharedBudget.allocatedSlabs() >= this.sharedBudget.maxSlabs) {
      this.failedAllocs++;
      return false;
    }
    if (this.failPredicate) {
      let shouldFail = false;
      try {
        shouldFail = Boolean(this.failPredicate(slabIdx, this.allocatedSlabs));
      } catch {
        shouldFail = true;
      }
      if (shouldFail) {
        this.failedAllocs++;
        return false;
      }
    }

    let buf;
    try {
      buf = this._allocBuffer(this.slabBytes);
      if (!(buf instanceof ArrayBuffer) || buf.byteLength !== this.slabBytes) {
        this.failedAllocs++;
        return false;
      }
    } catch {
      this.failedAllocs++;
      return false;
    }

    this.slabs[slabIdx] = new Uint8Array(buf);
    this.slabsU32[slabIdx] = new Uint32Array(buf);
    this.allocatedSlabs++;
    this.allocatedBytes += this.slabBytes;
    if (this.allocatedSlabs > this.peakSlabs) this.peakSlabs = this.allocatedSlabs;
    if (this.allocatedBytes > this.peakBytes) this.peakBytes = this.allocatedBytes;
    if (this._txCreated !== null) this._txCreated.push(slabIdx);
    return true;
  }

  equalsGuestPage(slot, guestU32, guestPage) {
    const gOff = guestPage << 10;
    if (slot === ZERO_SLOT) {
      for (let i = 0; i < 1024; i++) {
        if (guestU32[gOff + i] !== 0) return false;
      }
      return true;
    }
    const slabU32 = this.slabsU32[slot >>> this.slabShift];
    if (slabU32 === undefined) {
      for (let i = 0; i < 1024; i++) {
        if (guestU32[gOff + i] !== 0) return false;
      }
      return true;
    }
    const sOff = (slot & this.slabMask) << 10;
    for (let i = 0; i < 1024; i++) {
      if (guestU32[gOff + i] !== slabU32[sOff + i]) return false;
    }
    return true;
  }

  isSlotZero(slot) {
    if (slot === ZERO_SLOT) return true;
    const slabU32 = this.slabsU32[slot >>> this.slabShift];
    if (slabU32 === undefined) return true;
    const sOff = (slot & this.slabMask) << 10;
    for (let i = 0; i < 1024; i++) {
      if (slabU32[sOff + i] !== 0) return false;
    }
    return true;
  }

  writeFromGuestPage(slot, guestBytes, guestPage) {
    const slab = this.slabs[slot >>> this.slabShift];
    if (slab === undefined) throw new Error(`writeFromGuestPage on unallocated slot ${slot}`);
    const gStart = guestPage * PAGE;
    slab.set(guestBytes.subarray(gStart, gStart + PAGE), (slot & this.slabMask) * PAGE);
  }

  /** Copy `[0..validBytes)` of `guestPage` into `slot` and zero `[validBytes..PAGE)`. */
  writeFromGuestPartialPage(slot, guestBytes, guestPage, validBytes) {
    const slab = this.slabs[slot >>> this.slabShift];
    if (slab === undefined) throw new Error(`writeFromGuestPartialPage on unallocated slot ${slot}`);
    const gStart = guestPage * PAGE;
    const sStart = (slot & this.slabMask) * PAGE;
    if (validBytes >= PAGE) {
      slab.set(guestBytes.subarray(gStart, gStart + PAGE), sStart);
    } else {
      if (validBytes > 0) slab.set(guestBytes.subarray(gStart, gStart + validBytes), sStart);
      slab.fill(0, sStart + validBytes, sStart + PAGE);
    }
  }

  readToGuestPage(slot, guestBytes, guestPage) {
    const gStart = guestPage * PAGE;
    if (slot === ZERO_SLOT) {
      guestBytes.fill(0, gStart, gStart + PAGE);
      return;
    }
    const slab = this.slabs[slot >>> this.slabShift];
    if (slab === undefined) {
      guestBytes.fill(0, gStart, gStart + PAGE);
      return;
    }
    const sStart = (slot & this.slabMask) * PAGE;
    guestBytes.set(slab.subarray(sStart, sStart + PAGE), gStart);
  }

  copyFromPoolSlot(dstSlot, srcPool, srcSlot) {
    const dstSlab = this.slabs[dstSlot >>> this.slabShift];
    if (dstSlab === undefined) throw new Error(`copyFromPoolSlot on unallocated dstSlot ${dstSlot}`);
    const dStart = (dstSlot & this.slabMask) << 12;
    const srcSlab = srcSlot === ZERO_SLOT ? undefined : srcPool.slabs[srcSlot >>> srcPool.slabShift];
    if (srcSlab === undefined) {
      dstSlab.fill(0, dStart, dStart + PAGE);
      return;
    }
    const sStart = (srcSlot & srcPool.slabMask) << 12;
    dstSlab.set(srcSlab.subarray(sStart, sStart + PAGE), dStart);
  }

  viewSlot(slot) {
    if (slot === ZERO_SLOT) return ZERO_PAGE;
    const slab = this.slabs[slot >>> this.slabShift];
    if (slab === undefined) return ZERO_PAGE;
    const sStart = (slot & this.slabMask) << 12;
    return slab.subarray(sStart, sStart + PAGE);
  }
}

export function isGuestPageZero(guestU32, guestPage) {
  const gOff = guestPage << 10;
  for (let i = 0; i < 1024; i++) {
    if (guestU32[gOff + i] !== 0) return false;
  }
  return true;
}

export function isGuestRangeZero(guestBytes, start, end) {
  for (let i = start; i < end; i++) {
    if (guestBytes[i] !== 0) return false;
  }
  return true;
}

export { ZERO_PAGE, ZERO_PAGE_U32 };
