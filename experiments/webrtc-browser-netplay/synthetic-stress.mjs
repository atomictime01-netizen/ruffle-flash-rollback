// Reproducible cost model, independent of hardware and private recordings.
import { fixtureInputs } from './fixture-game.mjs';
import { simulate } from './virtual-match.mjs';

const [a,b] = [0,1].map(fixtureInputs);
const inputs = [[0,0]];
for (let i=0; i<3600; i++) inputs.push([a(Math.floor(i/5)),b(Math.floor(i/7))]);

function workload(slow) {
    const costs = new Map();
    // Include speculative ticks while final inputs are in flight (prediction cap 8 plus final flush).
    for (let f=0; f<=inputs.length+8+1; f++) {
        // Brief over-budget burst and recurring spikes on just one peer.
        const burst = slow && f>=1450 && f<1550 ? 24 : 0;
        const spike = slow && f%211===0 ? 42 : 0;
        const replay = (slow ? 12 : 8) + burst + spike;
        costs.set(f,{ordinary:replay+3,replay});
    }
    return costs;
}

const run = simulate(inputs);
const rows = [];
for (const slow of [false,true]) for (const latency of [5,12,45]) {
    const totals = {slow,latency,pairs:0,replayDelta:0,finishDeltaMs:0,deepDelta:0};
    for (const reverse of [false,true]) for (const seed of [3,31,97]) for (const stalls of [false,true]) {
        const loads = [workload(false),workload(slow)];
        if (reverse) loads.reverse();
        const trial = mode => run(loads,mode,latency,latency===5?8:36,seed,stalls);
        const baseline = trial('current'), candidate = trial('proactive');
        const finish = peers => Math.max(...peers.map(p=>p.finishMs));
        totals.pairs++;
        totals.finishDeltaMs += finish(candidate)-finish(baseline);
        for (const id of [0,1]) {
            totals.replayDelta += candidate[id].replayed-baseline[id].replayed;
            totals.deepDelta += candidate[id].deep-baseline[id].deep;
        }
    }
    rows.push(totals);
}
console.log(JSON.stringify(rows,null,2));
