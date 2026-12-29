// The keys a person holds down, as the input bits of versus.mjs. The page listens to the keyboard and
// tells the Worker about every change; the Worker takes one input per game frame.

import { GAME_KEYS } from './versus.mjs';

/** Each player sits at their own computer, so both may use either layout of the game. */
const BIT = new Map(GAME_KEYS.flatMap((keys) => keys.map((code, i) => [code, 1 << i])));

/**
 * Follows the keyboard of `view`, a browser window. A window that loses the focus gets no more key
 * releases, so everything is let go then. A key that is still down when the focus comes back only
 * counts once it is pressed again.
 * @param tell ({ held, reason }) => void, after every change
 */
export function followKeyboard(view, tell, bindings = BIT) {
    const down = new Set();
    const change = (reason) => tell({ held: [...down].reduce((mask, code) => mask | bindings.get(code), 0), reason });
    const release = (reason) => { if (down.size) { down.clear(); change(reason); } };
    view.addEventListener('keydown', (event) => {
        if (!bindings.has(event.code) || event.ctrlKey || event.altKey || event.metaKey) return; // a shortcut of the browser
        event.preventDefault(); // arrow keys would scroll the page
        if (event.repeat || down.has(event.code)) return;
        down.add(event.code);
        change('down');
    });
    view.addEventListener('keyup', (event) => { if (down.delete(event.code)) change('up'); });
    view.addEventListener('blur', () => release('blur'));
    view.addEventListener('pagehide', () => release('pagehide'));
    view.document.addEventListener('visibilitychange', () => { if (view.document.visibilityState === 'hidden') release('hidden'); });
}

/** What the player holds, one input per game frame. */
export class LiveInput {
    constructor() {
        this.held = 0;
        this.tapped = 0; // pressed since the last question, perhaps already let go
        this.given = 0; // taps that input `asked` contains
        this.asked = -1; // number of the input GGRS got last
        this.inputs = []; // every input given
        this.log = []; // every change, with the number of the input asked for before it
    }

    change({ held, reason }) {
        // A tap shorter than a frame still counts for one. After a loss of focus nothing does.
        if (reason === 'down' || reason === 'up') this.tapped |= held & ~this.held;
        else this.tapped = this.given = 0;
        this.held = held;
        this.log.push({ after: this.asked, held, reason });
    }

    /** Input number i. When GGRS refuses it at its prediction limit, it is asked for again. */
    at(i) {
        if (this.asked < 0) this.tapped = 0; // keys tapped before the match started
        if (i !== this.asked) this.given = 0;
        this.asked = i;
        this.given |= this.tapped;
        this.tapped = 0;
        return this.inputs[i] = this.held | this.given;
    }
}
