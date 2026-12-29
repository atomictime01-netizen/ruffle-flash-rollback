//! The sim's only source of "random" bytes: a seeded xorshift32 stream whose state is a static
//! in linear memory, so a memory snapshot captures it and every peer draws the same bytes.
//!
//! `getrandom` calls `__getrandom_v03_custom` because .cargo/config.toml selects
//! `getrandom_backend="custom"` for wasm32. Upstream Ruffle's only caller is AS3
//! `flash.crypto.generateRandomBytes`. The stream is the one tools/sim-runner/det-host.mjs used
//! to fake `crypto.getRandomValues`, so results match runs made with that shim.

use std::sync::atomic::{AtomicU32, Ordering};

/// The sim-runner's default seed.
pub const DEFAULT_SEED: u32 = 1_592_922_676;

static STATE: AtomicU32 = AtomicU32::new(DEFAULT_SEED);

/// Restart the stream (0 is not a valid xorshift state, so it becomes 1).
pub fn set_seed(seed: u32) {
    STATE.store(if seed == 0 { 1 } else { seed }, Ordering::Relaxed);
}

fn next() -> u32 {
    let mut s = STATE.load(Ordering::Relaxed);
    s ^= s << 13;
    s ^= s >> 17;
    s ^= s << 5;
    STATE.store(s, Ordering::Relaxed);
    s
}

/// # Safety
/// `getrandom` passes a valid, writable buffer of `len` bytes.
#[unsafe(no_mangle)]
unsafe extern "Rust" fn __getrandom_v03_custom(dest: *mut u8, len: usize) -> Result<(), getrandom::Error> {
    // SAFETY: see above.
    let out = unsafe { std::slice::from_raw_parts_mut(dest, len) };
    for b in out {
        *b = next() as u8;
    }
    Ok(())
}
