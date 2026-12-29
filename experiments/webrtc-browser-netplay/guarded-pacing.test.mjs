import test from 'node:test';
import assert from 'node:assert/strict';
import { guardedStretch } from './guarded-pacing.mjs';

test('ordinary latency and shallow corrections do not request extra waiting', () => {
    const state = {pressure: 0};
    for (let i=0;i<60;i++) assert.equal(guardedStretch(state,1,3,6,0,20),0);
    assert.equal(guardedStretch(state,2,2,4,0,10),0);
});

test('waits require current and smoothed lead plus spare time', () => {
    for (const args of [[3,2,2,10],[3,1,2,10],[0.5,6,1,10],[3,6,1,0],[3,6,1,-10]]) {
        assert.equal(guardedStretch({pressure:8},0,...args),0);
    }
});

test('wait is bounded and fades after corrections stop', () => {
    const state={pressure:0};
    assert.equal(guardedStretch(state,7,5,6,0,15),8);
    assert.equal(guardedStretch(state,0,1.5,3,0,10),4);
    for(let i=0;i<30;i++)guardedStretch(state,0,3,5,0,12);
    assert.equal(guardedStretch(state,0,3,5,0,12),0);
});
