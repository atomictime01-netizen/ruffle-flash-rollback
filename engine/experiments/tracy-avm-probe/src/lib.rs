//! TASK-011 diagnostic-only `tracy-client` shim for Ruffle's built-in `tracy_avm` feature.
//!
//! Zero edits to `vendor/ruffle/**`. Activated ONLY when building with `--features avm2-profile`.
//! Records per-method AVM2 invocation counts, non-double-counted inclusive time, exclusive self
//! time, and pre-span gap time (which directly exposes `Activation::init_from_method` /
//! `verify_method` right before `span_alloc` fires in `vendor/ruffle/core/src/avm2/function.rs`).

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::fmt::Write;
use std::sync::atomic::{AtomicU32, Ordering};

static MODE: AtomicU32 = AtomicU32::new(0);

#[cfg(target_family = "wasm")]
#[link(wasm_import_module = "avm_prof")]
extern "C" {
    fn now_ns() -> f64;
}

#[inline(always)]
fn timestamp_ns() -> u64 {
    #[cfg(target_family = "wasm")]
    {
        unsafe { now_ns() as u64 }
    }
    #[cfg(not(target_family = "wasm"))]
    {
        use std::sync::OnceLock;
        use std::time::Instant;
        static EPOCH: OnceLock<Instant> = OnceLock::new();
        let epoch = EPOCH.get_or_init(Instant::now);
        epoch.elapsed().as_nanos() as u64
    }
}

#[derive(Clone, Hash, Eq, PartialEq)]
struct MethodKey {
    func: String,
    file: String,
}

#[derive(Default)]
struct MethodStats {
    func: String,
    file: String,
    kind: &'static str,
    calls: u64,
    incl_ns: u64,
    self_ns: u64,
    pre_gap_sum_ns: u64,
    pre_gap_max_ns: u64,
    first_seen_here: bool,
    first_call_pre_gap_ns: u64,
    first_call_parent: String,
    active_depth: u32,
}

struct ActiveFrame {
    id: usize,
    enter_ns: u64,
    child_ns: u64,
    was_top_for_fn: bool,
}

#[derive(Default)]
struct State {
    seen_before: HashSet<MethodKey>,
    id_by_key: HashMap<MethodKey, usize>,
    stats: Vec<MethodStats>,
    stack: Vec<ActiveFrame>,
    window_start_ns: u64,
    last_event_ns: u64,
    total_calls: u64,
}

thread_local! {
    static STATE: RefCell<State> = RefCell::new(State::default());
}

#[derive(Copy, Clone, Debug)]
pub struct Client;

#[derive(Debug)]
pub struct Span {
    active: bool,
    id: usize,
}

impl Client {
    #[inline(always)]
    pub fn running() -> Option<Client> {
        Some(Client)
    }

    #[inline]
    pub fn span_alloc(
        &self,
        _name: Option<&str>,
        function: &str,
        file: &str,
        _line: u32,
        _callstack_depth: u16,
    ) -> Span {
        let mode = MODE.load(Ordering::Relaxed);
        if mode == 0 {
            return Span { active: false, id: 0 };
        }
        if mode == 1 {
            STATE.with(|c| {
                let mut s = c.borrow_mut();
                let key = MethodKey {
                    func: function.to_owned(),
                    file: file.to_owned(),
                };
                s.seen_before.insert(key);
            });
            return Span { active: false, id: 0 };
        }

        let t_enter = timestamp_ns();
        let id = STATE.with(|c| {
            let mut s = c.borrow_mut();
            let gap = if s.last_event_ns == 0 {
                0
            } else {
                t_enter.saturating_sub(s.last_event_ns)
            };
            s.last_event_ns = t_enter;
            s.total_calls += 1;

            let parent_name = s
                .stack
                .last()
                .map(|f| s.stats[f.id].func.clone())
                .unwrap_or_else(|| "(root)".to_owned());

            let key = MethodKey {
                func: function.to_owned(),
                file: file.to_owned(),
            };
            let is_new_ever = !s.seen_before.contains(&key);
            let id = if let Some(&existing) = s.id_by_key.get(&key) {
                existing
            } else {
                let next_id = s.stats.len();
                s.stats.push(MethodStats {
                    func: key.func.clone(),
                    file: key.file.clone(),
                    kind: "unknown",
                    first_seen_here: is_new_ever,
                    first_call_pre_gap_ns: if is_new_ever { gap } else { 0 },
                    first_call_parent: if is_new_ever { parent_name } else { String::new() },
                    ..MethodStats::default()
                });
                s.id_by_key.insert(key, next_id);
                next_id
            };

            let st = &mut s.stats[id];
            st.pre_gap_sum_ns += gap;
            if gap > st.pre_gap_max_ns {
                st.pre_gap_max_ns = gap;
            }
            let was_top = st.active_depth == 0;
            st.active_depth += 1;
            s.stack.push(ActiveFrame {
                id,
                enter_ns: t_enter,
                child_ns: 0,
                was_top_for_fn: was_top,
            });
            id
        });
        Span { active: true, id }
    }
}

impl Span {
    #[inline(always)]
    pub fn emit_color(&self, color: u32) {
        if !self.active {
            return;
        }
        let kind = match color {
            0x425fa1 => "bytecode",
            0x2c4980 => "native",
            0x49802c => "avm1",
            _ => "other",
        };
        STATE.with(|c| {
            let mut s = c.borrow_mut();
            if let Some(st) = s.stats.get_mut(self.id) {
                st.kind = kind;
            }
        });
    }
}

impl Drop for Span {
    #[inline]
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        let t_exit = timestamp_ns();
        STATE.with(|c| {
            let mut s = c.borrow_mut();
            let Some(frame) = s.stack.pop() else {
                return;
            };
            let dur = t_exit.saturating_sub(frame.enter_ns);
            let self_dur = dur.saturating_sub(frame.child_ns);
            if let Some(st) = s.stats.get_mut(frame.id) {
                st.calls += 1;
                st.self_ns += self_dur;
                if frame.was_top_for_fn {
                    st.incl_ns += dur;
                }
                st.active_depth = st.active_depth.saturating_sub(1);
            }
            if let Some(parent) = s.stack.last_mut() {
                parent.child_ns += dur;
            }
            s.last_event_ns = t_exit;
        });
    }
}

/// Control profiler mode:
/// - `0`: disabled (no-op)
/// - `1`: track seen methods only (zero timer calls)
/// - `2`: full timing window (resets current window stats and sets `window_start_ns`)
pub fn set_mode(mode: u32) {
    MODE.store(mode, Ordering::Relaxed);
    if mode == 2 {
        let t = timestamp_ns();
        STATE.with(|c| {
            let mut s = c.borrow_mut();
            s.id_by_key.clear();
            s.stats.clear();
            s.stack.clear();
            s.total_calls = 0;
            s.window_start_ns = t;
            s.last_event_ns = t;
        });
    }
}

fn escape_json(out: &mut String, s: &str) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

fn write_row(out: &mut String, st: &MethodStats) {
    out.push('{');
    out.push_str("\"name\":");
    escape_json(out, &st.func);
    out.push_str(",\"file\":");
    escape_json(out, &st.file);
    out.push_str(",\"kind\":");
    escape_json(out, st.kind);
    let _ = write!(
        out,
        ",\"calls\":{},\"incl_ms\":{:.4},\"self_ms\":{:.4},\"pre_gap_max_ms\":{:.4},\"pre_gap_sum_ms\":{:.4},\"first_seen\":{},\"first_gap_ms\":{:.4}",
        st.calls,
        st.incl_ns as f64 / 1e6,
        st.self_ns as f64 / 1e6,
        st.pre_gap_max_ns as f64 / 1e6,
        st.pre_gap_sum_ns as f64 / 1e6,
        if st.first_seen_here { "true" } else { "false" },
        st.first_call_pre_gap_ns as f64 / 1e6,
    );
    if st.first_seen_here {
        out.push_str(",\"first_parent\":");
        escape_json(out, &st.first_call_parent);
    }
    out.push('}');
}

/// Drain the active profiling window as JSON. If `commit_seen` is true, newly seen methods
/// are added to `seen_before`.
pub fn take_window_json(commit_seen: bool) -> String {
    let t_end = timestamp_ns();
    STATE.with(|c| {
        let mut s = c.borrow_mut();
        let window_ms = t_end.saturating_sub(s.window_start_ns) as f64 / 1e6;
        let seen_before_count = s.seen_before.len();
        let total_calls = s.total_calls;
        let total_self_ns: u64 = s.stats.iter().map(|x| x.self_ns).sum();
        let unique_methods = s.stats.len();

        let mut first_seen_idx: Vec<usize> = (0..s.stats.len())
            .filter(|&i| s.stats[i].first_seen_here)
            .collect();
        first_seen_idx.sort_by(|&a, &b| {
            s.stats[b]
                .first_call_pre_gap_ns
                .cmp(&s.stats[a].first_call_pre_gap_ns)
                .then_with(|| s.stats[b].incl_ns.cmp(&s.stats[a].incl_ns))
        });

        let mut by_incl: Vec<usize> = (0..s.stats.len()).collect();
        by_incl.sort_by(|&a, &b| s.stats[b].incl_ns.cmp(&s.stats[a].incl_ns));
        by_incl.truncate(40);

        let mut by_self: Vec<usize> = (0..s.stats.len()).collect();
        by_self.sort_by(|&a, &b| s.stats[b].self_ns.cmp(&s.stats[a].self_ns));
        by_self.truncate(40);

        let mut by_gap: Vec<usize> = (0..s.stats.len()).collect();
        by_gap.sort_by(|&a, &b| s.stats[b].pre_gap_max_ns.cmp(&s.stats[a].pre_gap_max_ns));
        by_gap.truncate(25);

        let mut json = String::new();
        let _ = write!(
            json,
            "{{\"window_ms\":{:.4},\"total_calls\":{},\"unique_methods\":{},\"seen_before_count\":{},\"first_seen_count\":{},\"total_avm_self_ms\":{:.4},\"first_seen\":[",
            window_ms,
            total_calls,
            unique_methods,
            seen_before_count,
            first_seen_idx.len(),
            total_self_ns as f64 / 1e6,
        );
        for (i, &idx) in first_seen_idx.iter().enumerate() {
            if i > 0 {
                json.push(',');
            }
            write_row(&mut json, &s.stats[idx]);
        }
        json.push_str("],\"top_by_incl\":[");
        for (i, &idx) in by_incl.iter().enumerate() {
            if i > 0 {
                json.push(',');
            }
            write_row(&mut json, &s.stats[idx]);
        }
        json.push_str("],\"top_by_self\":[");
        for (i, &idx) in by_self.iter().enumerate() {
            if i > 0 {
                json.push(',');
            }
            write_row(&mut json, &s.stats[idx]);
        }
        json.push_str("],\"top_by_gap\":[");
        for (i, &idx) in by_gap.iter().enumerate() {
            if i > 0 {
                json.push(',');
            }
            write_row(&mut json, &s.stats[idx]);
        }
        json.push_str("]}");

        if commit_seen {
            let keys: Vec<MethodKey> = s.id_by_key.keys().cloned().collect();
            for k in keys {
                s.seen_before.insert(k);
            }
        }
        s.id_by_key.clear();
        s.stats.clear();
        s.stack.clear();
        s.total_calls = 0;
        s.window_start_ns = t_end;
        s.last_event_ns = t_end;

        json
    })
}
