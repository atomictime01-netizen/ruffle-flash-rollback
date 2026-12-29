// Experimental only. The browser lab inlines this function into its private worker.
export function guardedStretch(state, depth, lead, localLag, remoteLag, slackMs) {
    state.pressure = Math.min(12, state.pressure * 0.92 + Math.max(0, depth - 1));
    if (state.pressure < 2 || localLag <= remoteLag || slackMs <= 0) return 0;
    return Math.min(8, Math.max(0, (lead - 0.5) * 4));
}
