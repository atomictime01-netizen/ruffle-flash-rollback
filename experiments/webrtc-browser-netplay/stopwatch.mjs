// Splits the time of one tick into named parts that never overlap: a part cannot be timed inside
// another one, so the parts plus the rest always add up to the whole tick.

export class Stopwatch {
    constructor() {
        this.parts = {};
        this.running = null;
    }

    time(name, fn) {
        if (this.running) throw new Error(`'${name}' timed inside '${this.running}'`);
        this.running = name;
        const from = performance.now();
        try { return fn(); } finally {
            this.parts[name] = (this.parts[name] ?? 0) + performance.now() - from;
            this.running = null;
        }
    }

    /** The parts since the last call. */
    take() {
        const { parts } = this;
        this.parts = {};
        return parts;
    }
}
