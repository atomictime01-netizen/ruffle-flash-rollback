// Test conditions for one direction: every received packet waits here before GGRS sees it.
// This is injected delay. The time a packet really spends in WebRTC is measured by the page
// (page.mjs) and reported separately.

export class DelayLine {
    /** `delayMs` for every packet plus 0 to `jitterMs` more, from a fixed seed. */
    constructor({ delayMs = 0, jitterMs = 0, seed = 1 } = {}) {
        this.delayMs = delayMs;
        this.jitterMs = jitterMs;
        this.stalled = false;
        this.queue = []; // { packet, arrived, due }, in arrival order
        this.highWater = 0;
        this.waits = [];
        this._state = seed >>> 0 || 1;
    }

    _random() {
        let s = this._state;
        s ^= s << 13; s >>>= 0; s ^= s >>> 17; s ^= s << 5; s >>>= 0;
        this._state = s;
        return s / 2 ** 32;
    }

    push(packet, now) {
        // The channel is ordered, so jitter may bunch packets up but never swaps them.
        const due = Math.max(now + this.delayMs + this.jitterMs * this._random(), this.queue.at(-1)?.due ?? 0);
        this.queue.push({ packet, arrived: now, due });
        this.highWater = Math.max(this.highWater, this.queue.length);
    }

    /** The packets that are due. Returns at once; there may be none. */
    release(now) {
        const out = [];
        while (!this.stalled && this.queue.length && this.queue[0].due <= now) {
            const { packet, arrived } = this.queue.shift();
            this.waits.push(now - arrived);
            out.push(packet);
        }
        return out;
    }
}
