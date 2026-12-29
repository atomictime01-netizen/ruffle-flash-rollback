// Turns the raw records of one peer into the numbers of the report. Pure functions, also used by
// the tests and by the two-computer runner, so every run is measured the same way.

export const TICK_MS = 1000 / 30;
/** The first second is kept out: the peers do not start at the same moment. */
export const STARTUP_FRAMES = 30;
/** Parts of a tick in the Worker. They never overlap; `other` is what remains of the whole tick. */
export const PARTS = ['simulation', 'sound', 'save', 'restore', 'checksum', 'fold', 'present', 'pack', 'undo'];

const round = (n) => Number(n.toFixed(3));
const sum = (list) => list.reduce((a, b) => a + b, 0);

export function spread(values) {
    if (!values.length) return { n: 0 };
    const s = [...values].sort((a, b) => a - b);
    const at = (q) => round(s[Math.floor((s.length - 1) * q)]);
    return { n: s.length, mean: round(sum(s) / s.length), p50: at(0.5), p95: at(0.95), max: at(1) };
}

/** Mean cost of each part over these ticks. The parts and `other` add up to `total`. */
function meanParts(ticks) {
    const mean = (of) => round(sum(ticks.map(of)) / ticks.length);
    const out = { total: mean((t) => t.ms) };
    for (const p of PARTS) out[p] = mean((t) => t.parts[p] ?? 0);
    out.other = mean((t) => t.ms - sum(Object.values(t.parts)));
    return out;
}

const DEPTHS = [['0', (d) => d === 0], ['1', (d) => d === 1], ['2', (d) => d === 2], ['3', (d) => d === 3], ['4+', (d) => d >= 4]];

function costs(ticks) {
    const over = ticks.filter((t) => t.ms > TICK_MS);
    const advanced = ticks.filter((t) => t.outcome === 'advanced');
    const byDepth = {};
    for (const [name, has] of DEPTHS) {
        const some = advanced.filter((t) => has(t.depth));
        if (some.length) byDepth[name] = { ms: spread(some.map((t) => t.ms)), over: some.filter((t) => t.ms > TICK_MS).length, mean: meanParts(some) };
    }
    return {
        ticks: ticks.length,
        waits: ticks.filter((t) => t.outcome === 'stalled').length,
        ms: spread(ticks.map((t) => t.ms)),
        overBudget: over.length,
        overBudgetPercent: ticks.length ? round(100 * over.length / ticks.length) : 0,
        overrunMs: round(sum(over.map((t) => t.ms - TICK_MS))),
        byDepth,
        slowTicksMean: over.length ? meanParts(over) : null,
    };
}

/**
 * The costs of the frames after the first second and up to `lastFrame`. `whole` has the same
 * numbers with the first second and with the frames a peer plays while it waits for the other to finish.
 * @param ticks { frame, at, ms, outcome, depth, parts } of every tick; `frame` is the frame after
 *   the tick, `at` its start in ms, `depth` how many frames it replayed
 */
export function tickReport(ticks, lastFrame) {
    for (const t of ticks) for (const p of Object.keys(t.parts)) if (!PARTS.includes(p)) throw new Error(`unknown part '${p}'`);
    // How far each frame started behind an ideal 30 per second, counted from the first frame.
    const startOf = new Map(ticks.filter((t) => t.outcome === 'advanced').map((t) => [t.frame, t.at]));
    const behind = (frame) => (startOf.has(frame) && startOf.has(1) ? round(startOf.get(frame) - startOf.get(1) - (frame - 1) * TICK_MS) : null);
    const marks = [STARTUP_FRAMES, ...[0.25, 0.5, 0.75, 1].map((q) => Math.round(lastFrame * q))];
    const behindMs = Object.fromEntries(marks.map((f) => [f, behind(f)]));
    return {
        ...costs(ticks.filter((t) => t.frame > STARTUP_FRAMES && t.frame <= lastFrame)),
        whole: costs(ticks),
        behindMs,
        driftMs: behind(lastFrame),
        driftAfterStartupMs: behind(lastFrame) === null ? null : round(behind(lastFrame) - (behind(STARTUP_FRAMES) ?? 0)),
    };
}

/**
 * Silence while the audio thread waited for the next confirmed sound. `count` leaves out gaps below
 * 1 ms: after a longer one the player often runs dry again for a few samples. `ms` has them all.
 * @param gaps { after, samples }: waited after having played `after` blocks (one per game frame)
 * @param stall [from, to]: a gap in these frames belongs to the stall the test forced
 */
export function audioGaps(gaps, sampleRate, stall = null) {
    const kind = ({ after }) => {
        if (stall && after >= stall[0] && after <= stall[1]) return 'stall';
        return after < STARTUP_FRAMES ? 'startup' : 'steady';
    };
    const out = {};
    for (const k of ['startup', 'stall', 'steady']) {
        const ms = gaps.filter((g) => kind(g) === k).map((g) => 1000 * g.samples / sampleRate);
        out[k] = { count: ms.filter((n) => n >= 1).length, ms: round(sum(ms)), longestMs: round(Math.max(0, ...ms)) };
    }
    return out;
}

/** Round trips measured one after the other; jitter is the mean change from one to the next. */
export function connectionReport(roundTrips) {
    const changes = roundTrips.slice(1).map((ms, i) => Math.abs(ms - roundTrips[i]));
    return { roundTripMs: spread(roundTrips), jitterMs: changes.length ? round(sum(changes) / changes.length) : null };
}

/** Input i counts for frame i + delay, so this is what each frame of a match must have used. */
export function appliedInputs(inputs, count, delay) {
    return Array.from({ length: count + delay }, (_, f) => inputs.map((at) => (f < delay ? 0 : at(f - delay))));
}

// A refused input hasn't consumed a simulation frame. Retry within a quarter
// frame, retaining at most one frame of debt. Honour explicit peer skips.
export function nextDeadline(next, now, outcome) {
    if (outcome === 'stalled') return Math.max(next, now - TICK_MS);
    return Math.max(next + TICK_MS, now - 2 * TICK_MS);
}

export function deferPicture(now, deadline, previousDeferred) {
    return !previousDeferred && now >= deadline + TICK_MS;
}
