import test from 'node:test';
import assert from 'node:assert/strict';
import { nextDeadline, deferPicture, TICK_MS as tick } from './metrics.mjs';

test('short network stalls retain the frame deadline but long ones limit catch-up', () => {
    assert.equal(nextDeadline(100, 108, 'stalled'), 100);
    assert.equal(nextDeadline(100, 1400, 'stalled'), 1400 - tick);
});
test('honour wait recommendations and keep at most two frames of replay debt', () => {
    assert.equal(nextDeadline(100, 100, 'skipped'), 100 + tick);
    assert.equal(nextDeadline(100, 400, 'advanced'), 400 - 2*tick);
});
test('defer an overdue picture at most once in a row', () => {
    assert.equal(deferPicture(120, 100, false), false);
    assert.equal(deferPicture(140, 100, false), true);
    assert.equal(deferPicture(180, 120, true), false);
});
