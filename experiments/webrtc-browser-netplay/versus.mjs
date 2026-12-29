// Two people, two fighters: which keys belong to whom, and the inputs of the automated match.
//
// An input is one bit per action, the same bits for both players. Inside the game each player has
// their own keys. They are SSF2's defaults, read from its Controls page, and no key is in both sets.

export const ACTIONS = ['right', 'left', 'up', 'down', 'attack', 'special', 'shield', 'grab'];
export const GAME_KEYS = [
    ['KeyD', 'KeyA', 'KeyW', 'KeyS', 'KeyP', 'KeyO', 'KeyI', 'KeyU'],
    ['ArrowRight', 'ArrowLeft', 'ArrowUp', 'ArrowDown', 'Numpad3', 'Numpad2', 'Numpad1', 'Numpad5'],
];
const ALL = (1 << ACTIONS.length) - 1;
/** Both inputs as one number; bit i stands for key i of `GAME_KEYS.flat()`. */
export const combine = (input0, input1) => (input0 & ALL) | (input1 & ALL) << ACTIONS.length;

/** The match script ends its last menu click before this engine step; it is game frame 0. */
export const FIRST_STEP = 1330;

// ---- the automated match. Frames are input numbers.
export const INPUTS = 700;
/** Who acts when. The other player gives no input at all in the first two parts. */
export const PARTS = { onlyPlayer1: [0, 90], onlyPlayer2: [90, 180], both: [180, INPUTS] };

const HELD = [
    [
        [4, 18, 'right'], [24, 27, 'attack'], [34, 40, 'up'], [62, 70, 'left'], [76, 80, 'special'],
        [184, 200, 'right'], [218, 221, 'attack'], [226, 229, 'attack'], [234, 238, 'special'],
        [242, 336, 'left'], [340, 343, 'attack'], [346, 352, 'right'], [357, 361, 'up'],
    ],
    [
        [94, 108, 'left'], [114, 117, 'attack'], [124, 130, 'up'], [152, 160, 'right'], [166, 170, 'special'],
        [182, 212, 'left'], [228, 231, 'attack'], [236, 239, 'attack'], [246, 250, 'special'], [256, 276, 'left'],
        [286, 290, 'attack'], [296, 302, 'shield'], [308, 311, 'grab'], [318, 326, 'right'], [334, 339, 'up'], [343, 350, 'left'], [354, 358, 'attack'], [363, 367, 'right'],
    ],
];
const RANDOM_FROM = 370, RANDOM_TO = 690;

function schedule(player) {
    const masks = new Array(INPUTS).fill(0);
    for (const [from, to, action] of HELD[player]) for (let i = from; i < to; i++) masks[i] |= 1 << ACTIONS.indexOf(action);
    let s = (0x2545f491 ^ (player + 1) * 0x9e3779b1) >>> 0, held = 0;
    const random = (n) => { s ^= s << 13; s >>>= 0; s ^= s >>> 17; s ^= s << 5; s >>>= 0; return s % n; };
    for (let i = RANDOM_FROM; i < RANDOM_TO; i++) {
        if (random(3) === 0) held ^= 1 << random(ACTIONS.length); // a key changes on about one frame in three
        masks[i] = held;
    }
    return masks;
}

/** Input number i of a player in the automated match. */
export function versusInputs(player) {
    const masks = schedule(player);
    return (i) => {
        if (i >= masks.length) throw new Error(`the input schedule has no input ${i}`);
        return masks[i];
    };
}
