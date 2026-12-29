// TASK-027B. Shared by the fixture and private browser worker only.
// Estimate how many inputs the next tick would predict if nothing arrives.
// Both lag counters include ordinary transit time. Only react to an asymmetry.
export function proactiveStretch(local, remote, lead, ageMs, slackMs) {
    if (![local, remote, lead, ageMs, slackMs].every(Number.isFinite)) return 0;
    if (ageMs < 0 || ageMs >= 150 || slackMs <= 0 || local <= remote || lead <= 0.35) return 0;
    const predicted = local + 1;
    if (predicted < 3) return 0;
    // Do not extend an already late tick. Reserve more time for a sustained
    // lead or a missed update, without changing GGRS's hard prediction limit.
    const risk = Math.min(1, (predicted - 2) / 2 + ageMs / 100);
    return Math.min(6, slackMs, (lead - 0.35) * 4 * risk);
}
