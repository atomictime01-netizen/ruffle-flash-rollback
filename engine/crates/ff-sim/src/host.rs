//! Host services: where game files come from and where log lines go.
//!
//! In WASM these are the module's only imports (module `ff`; the allowlist is enforced by
//! tools/sim-runner/check-imports.mjs). Node reads the user's local game folder; the browser
//! will read files the user picked. Natively they read from a game folder on disk. Game files
//! never live inside the repo.

#[cfg(target_family = "wasm")]
mod imp {
    #[link(wasm_import_module = "ff")]
    unsafe extern "C" {
        /// Size in bytes of the game file at `path` (UTF-8, relative to the game folder), or -1
        /// if there is none. Files are limited to 2 GiB.
        #[link_name = "file_size"]
        fn host_file_size(path_ptr: *const u8, path_len: usize) -> i32;
        /// Copy the whole file at `path` to `dst`, which has room for `file_size(path)` bytes.
        #[link_name = "read_file"]
        fn host_read_file(path_ptr: *const u8, path_len: usize, dst: *mut u8);
        /// A diagnostic line (UTF-8). Must not influence the sim.
        #[link_name = "log"]
        fn host_log(ptr: *const u8, len: usize);
    }

    pub fn read_file(path: &str) -> Option<Vec<u8>> {
        // SAFETY: the host reads `path` and writes exactly `size` bytes into `buf`.
        unsafe {
            let size = usize::try_from(host_file_size(path.as_ptr(), path.len())).ok()?;
            let mut buf = Vec::<u8>::with_capacity(size);
            host_read_file(path.as_ptr(), path.len(), buf.as_mut_ptr());
            buf.set_len(size);
            Some(buf)
        }
    }

    pub fn log(line: &str) {
        // SAFETY: the host only reads `len` bytes at `ptr`.
        unsafe { host_log(line.as_ptr(), line.len()) }
    }
}

#[cfg(not(target_family = "wasm"))]
mod imp {
    use std::path::{Component, Path, PathBuf};
    use std::sync::OnceLock;

    static ROOT: OnceLock<PathBuf> = OnceLock::new();

    /// Set the game folder that relative paths resolve against (once per process).
    pub fn set_root(root: PathBuf) {
        let _ = ROOT.set(root);
    }

    pub fn read_file(path: &str) -> Option<Vec<u8>> {
        let root = ROOT.get()?;
        let rel = Path::new(path);
        // Never escape the game folder.
        if rel.components().any(|c| !matches!(c, Component::Normal(_))) {
            return None;
        }
        std::fs::read(root.join(rel)).ok()
    }

    pub fn log(line: &str) {
        eprintln!("  [ruffle] {line}");
    }
}

pub use imp::*;
