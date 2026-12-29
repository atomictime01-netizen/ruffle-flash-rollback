// One peer of a rollback match: one GGRS endpoint, one local game, one tick at a time.
//
// Knows nothing about browsers, workers or WebRTC. `tick(now)` never waits: it uses what has
// arrived, advances or does not, and returns. Both the fixture and SSF2 run through this file.
//
// Frame numbers: game frame 0 is the agreed starting state. The input used at frame f takes the game
// to frame f + 1, so frame f is final once the inputs before f are confirmed and applied. With an
// input delay of d, a player's input i is used at frame i + d and frames 0 to d - 1 use input 0.
// GGRS does that; it is separate from any delay of the connection.

const SAVE = 0, LOAD = 1, ADVANCE = 2;
const DISCONNECTED = 2; // input status

export class Netplay {
    /**
     * @param game { frame, watch, step(input0, input1), restore(frame), checksum(), pcm(), fold(frame) }
     * @param receive (now) => the GGRS packets that have arrived, never waits
     * @param send (Uint8Array) => void, puts a packet on the data channel
     * @param inputAt (i) => this player's input i, for i below `inputs`
     * @param inputs how many inputs each player gives; the match ends when the last one has counted
     * @param inputDelay must be the delay the endpoint was made with
     */
    constructor({ endpoint, stride, game, receive, send, inputAt, inputs, inputDelay, maxPrediction, onConfirmed = () => {} }) {
        Object.assign(this, { endpoint, stride, game, receive, send, inputAt, inputs, inputDelay, maxPrediction, onConfirmed });
        /** The frame to compare. Play goes on until nothing can change it any more. */
        this.lastFrame = inputs + inputDelay;
        // GGRS never lets the game run more than maxPrediction frames ahead of the confirmed inputs.
        this.stopFrame = this.lastFrame + maxPrediction + 1;
        this.sums = [game.checksum()]; // newest checksum of every frame
        this.used = []; // newest inputs of every frame: [input0, input1]
        this.pcm = new Map(); // sound of frames that are not final yet
        this.final = 0;
        this.skip = 0;
        this.stall = null;
        this.depth = 0; // frames replayed in the last tick
        this.failure = null; // 'desync' or 'disconnected'; the match never goes on after either
        this.events = [];
        this.stats = {
            packetsOut: 0, packetsIn: 0, advances: 0, saves: 0, loads: 0,
            depths: [], rolledBackTo: [], correctedFrames: 0, wrongPredictions: 0, soundsDropped: 0,
            stalls: [], thresholdTicks: 0, skippedTicks: 0,
            steps: [], // [frame, 1 if replayed, ms of simulation]
        };
    }

    get frame() { return this.game.frame; }
    /** Every frame up to `lastFrame` is final, and the other side has all our inputs. */
    get complete() { return this.final >= this.lastFrame && this.frame >= this.stopFrame; }

    _flush() {
        for (let p; (p = this.endpoint.take_packet());) {
            this.stats.packetsOut++;
            this.send(p);
        }
    }

    /** Take in what has arrived and answer. Returns the new GGRS events. */
    poll(now) {
        for (const packet of this.receive(now)) {
            this.stats.packetsIn++;
            this.endpoint.receive(packet);
        }
        this.endpoint.poll();
        this._flush();
        const text = this.endpoint.events();
        const events = text ? text.trimEnd().split('\n').map((l) => ({ ...JSON.parse(l), atFrame: this.frame, now })) : [];
        for (const e of events) {
            if (e.type === 'WaitRecommendation') this.skip = Math.min(e.skipFrames, this.maxPrediction);
            if (e.type === 'DesyncDetected') this.failure ??= 'desync';
            if (e.type === 'Disconnected') this.failure ??= 'disconnected';
        }
        this.events.push(...events);
        return events;
    }

    /** One tick. Returns 'advanced', 'synchronizing', 'stalled', 'skipped', 'complete' or 'failed'. */
    tick(now) {
        this.depth = 0;
        this.poll(now);
        if (this.failure) return 'failed';
        if (!this.endpoint.running()) return 'synchronizing';
        if (this.frame >= this.stopFrame) return 'complete';
        if (this.skip > 0) { // GGRS asked the peer that is ahead to give up some ticks
            this.skip--;
            this.stats.skippedTicks++;
            return 'skipped';
        }
        // When GGRS refuses a frame it also throws away the corrections it has just decided on. That
        // takes a new input and a refusal in the same call, which happens only at the very first
        // limit, when input 0 has arrived and nothing after it. So GGRS is not asked then. With an
        // input delay the first packet confirms frame 1 or more, and this cannot happen. But GGRS then
        // drops all further packets until the sender has its first acknowledgement, so on a slow
        // connection a match with an input delay waits up to one round trip at its first limit.
        const wouldLoseCorrections = this.frame === this.maxPrediction && this.endpoint.confirmed_frame() < 1;
        const input = this.frame < this.inputs ? this.inputAt(this.frame) : 0;
        const refusal = wouldLoseCorrections ? 'PredictionThreshold' : this.endpoint.advance(input);
        this._flush();
        if (refusal === 'PredictionThreshold') {
            this.stats.thresholdTicks++;
            this.stall ??= { frame: this.frame, from: now, ticks: 0 };
            this.stall.ticks++;
            return 'stalled';
        }
        if (refusal) throw new Error(`GGRS refused to advance: ${refusal}`);
        if (this.stall) {
            this.stats.stalls.push({ frame: this.stall.frame, ticks: this.stall.ticks, ms: now - this.stall.from });
            this.stall = null;
        }
        const requests = this.endpoint.requests();
        if (this._playsWithoutPeer(requests)) {
            this.failure = 'disconnected';
            return 'failed';
        }
        this._execute(requests);
        this._confirm(this.endpoint.confirmed_frame());
        return 'advanced';
    }

    /**
     * GGRS would go on alone with made-up inputs once it counts a player as gone: after a time-out
     * inside `advance`, or because the other side says so in a packet, which raises no event.
     */
    _playsWithoutPeer(rows) {
        for (let i = 0; i < rows.length; i += this.stride) {
            if (rows[i] === ADVANCE && (rows[i + 3] === DISCONNECTED || rows[i + 4] === DISCONNECTED)) return true;
        }
        return false;
    }

    _execute(rows) {
        const { game, stats } = this;
        const target = game.frame + 1;
        for (let i = 0; i < rows.length; i += this.stride) {
            const [kind, a, b] = rows.subarray(i, i + 3);
            if (kind === SAVE) {
                if (a !== game.frame) throw new Error(`GGRS saves frame ${a} but the game is at ${game.frame}`);
                this.endpoint.saved(b, a, game.frame);
                stats.saves++;
            } else if (kind === LOAD) {
                if (a !== b) throw new Error(`the cell of frame ${a} holds frame ${b}`);
                if (a < this.final) throw new Error(`rollback to ${a}, but frame ${this.final} was already final`);
                this.depth = game.frame - a;
                stats.depths.push(this.depth);
                stats.rolledBackTo.push(a);
                stats.loads++;
                game.watch.time('restore', () => game.restore(a));
            } else if (kind === ADVANCE) {
                const before = this.used[game.frame];
                const replayed = before !== undefined;
                if (replayed && (before[0] !== a || before[1] !== b)) stats.wrongPredictions++;
                this.used[game.frame] = [a, b];
                const simulated = game.watch.parts.simulation ?? 0;
                game.step(a, b);
                stats.steps.push([game.frame, Number(replayed), game.watch.parts.simulation - simulated]);
                const sum = game.watch.time('checksum', () => game.checksum());
                if (replayed && this.sums[game.frame] !== sum) stats.correctedFrames++;
                this.sums[game.frame] = sum;
                if (this.pcm.has(game.frame)) stats.soundsDropped++;
                this.pcm.set(game.frame, game.pcm());
                stats.advances++;
            }
        }
        if (game.frame !== target) throw new Error(`a tick ended at frame ${game.frame} instead of ${target}`);
    }

    /** Frames that can no longer change: hand over their sound once and let the ring forget them. */
    _confirm(confirmedInput) {
        // The newest frame has not been saved by GGRS yet; it becomes final in the next tick.
        const final = Math.min(confirmedInput + 1, this.game.frame - 1);
        while (this.final < final) {
            const f = ++this.final;
            if (!this.endpoint.confirm(f, this.sums[f])) throw new Error(`GGRS no longer has final frame ${f}`);
            const pcm = this.pcm.get(f);
            if (!pcm) throw new Error(`no sound for final frame ${f}`);
            this.pcm.delete(f);
            if (f <= this.lastFrame) this.onConfirmed(f, pcm);
        }
        // Keep lastFrame for the comparison.
        this.game.watch.time('fold', () => this.game.fold(Math.min(this.final, this.lastFrame)));
    }
}
