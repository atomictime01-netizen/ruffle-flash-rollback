import test from 'node:test';
import assert from 'node:assert/strict';
import { proactiveStretch } from './proactive-pacing.mjs';

test('reacts before a correction only when the next input would extend a lead',()=>{
    assert.equal(proactiveStretch(1,0,1,0,12),0);
    assert.equal(proactiveStretch(2,0,1,0,12),1.3);
    assert.equal(proactiveStretch(2,2,1,0,12),0);
    assert.equal(proactiveStretch(4,1,0.35,0,12),0);
    assert.equal(proactiveStretch(3,0,1,10,0),0);
});
test('rejects stale or invalid reports and respects the deadline budget',()=>{
    for(const age of [-1,150,Infinity,NaN]) assert.equal(proactiveStretch(5,0,2,age,10),0);
    assert.equal(proactiveStretch(7,0,4,50,10),6);
    assert.equal(proactiveStretch(7,0,4,50,0.25),0.25);
    assert.ok(proactiveStretch(2,0,1,40,10)>proactiveStretch(2,0,1,0,10));
});
test('bounded over all GGRS prediction depths',()=>{
    for(let local=0;local<=8;local++) for(let remote=0;remote<=8;remote++)
        for(const spare of [-50,0,1,33]) for(const age of [0,12,110,151]){
            const wait=proactiveStretch(local,remote,(local-remote)/2,age,spare);
            assert.ok(wait>=0 && wait<=Math.min(6,Math.max(0,spare)));
            if(remote>=local || age>=150)assert.equal(wait,0);
        }
});
