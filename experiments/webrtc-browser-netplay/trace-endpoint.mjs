// Stands in for the GGRS endpoint and plays a fixed script instead of a network: every fifth tick
// corrects 2 or 3 frames, in turn. Everything else of a match runs unchanged, so one browser alone
// does exactly the same corrections in every run and with every build of the engine.
//
// The frames a correction replays were first played with a guess, like GGRS makes it: the other
// player goes on holding what the last known input held. The match ends in the same state as one
// without any guess.

export const EVERY = 5, DEPTHS = [2, 3];
const LOAD = 1, ADVANCE = 2, CONFIRMED = 0, PREDICTED = 1;

export class TraceEndpoint {
    /** @param inputs (i) => input, for each of the two players; `count` inputs, then 0 */
    constructor(inputs, count) {
        const at = (player, f) => (f < count ? inputs[player](f) : 0);
        this.at = at;
        this.frame = 0;
        this.confirmed = -1;
        this.rows = [];
    }

    /** How many frames the tick that plays frame `f` corrects first. */
    static depthAt(f) { return f > 0 && f % EVERY === 0 ? DEPTHS[(f / EVERY - 1) % DEPTHS.length] : 0; }

    advance() {
        const f = this.frame++, next = Math.floor(f / EVERY) * EVERY + EVERY;
        this.rows = [];
        const depth = TraceEndpoint.depthAt(f);
        if (depth) {
            this.rows.push(LOAD, f - depth, f - depth, 0, 0);
            for (let i = f - depth; i < f; i++) this.rows.push(ADVANCE, this.at(0, i), this.at(1, i), CONFIRMED, CONFIRMED);
        }
        const known = Math.min(f, next - TraceEndpoint.depthAt(next) - 1); // newest input that is there in time
        this.rows.push(ADVANCE, this.at(0, f), this.at(1, known), CONFIRMED, known === f ? CONFIRMED : PREDICTED);
        this.confirmed = known;
    }

    requests() { return Int32Array.from(this.rows); }
    confirmed_frame() { return this.confirmed; }
    confirm() { return true; }
    running() { return true; }
    receive() {}
    poll() {}
    take_packet() {}
    events() { return ''; }
    unacknowledged() { return 0; }
}
