//! wasm-dirty: instrument ff_sim.wasm so every write to linear memory marks its 4 KiB page.
//!
//!   wasm-dirty [--writers] [--share-marks] IN.wasm OUT.wasm
//!
//! Snapshots copy only the pages a frame wrote (SNAPSHOT_RFC §4, GAMEPLAN Phase 2 step 2), and a
//! browser gives no way to ask which those were, so the module records them itself. The sim
//! exports `ff_dirty_map()`, the address of a 1 MiB byte map (one byte per 4 KiB page of the
//! 4 GiB address space). This pass rewrites every store in memory 0 to also write 1 into the
//! map byte of its page:
//!
//! - plain and SIMD-lane stores: the page of the first byte and, for stores wider than one byte,
//!   the page of the last byte. The store's alignment immediate is only a hint, and a misaligned
//!   address is legal whatever it says, so it cannot be used to skip the second mark;
//! - `memory.copy` and `memory.fill`: every page of the destination range, through an injected
//!   helper (`$ff_mark_range`).
//!
//! Anything else that could write memory unmarked (`memory.init`, `memory.discard`, atomic
//! read-modify-writes, a second or 64-bit memory) is an error. So are exception blocks (`try`,
//! `try_table`): the pass does not walk into them. Tests: `tests/marks.test.mjs`.
//!
//! The marking stores themselves are not instrumented. The host clears the map after reading
//! it, and marks pages it writes itself (file reads and strings, in `sim-abi.mjs`).
//!
//! `--writers` (diagnostics; needs ff-sim's `writer-map` feature) also records, per page, which
//! function wrote it last: a u32 id in the map at `ff_writer_map()`. The ids' function names go
//! to `OUT.writers.json` (index = id; 0 = none).
//!
//! `--share-marks` (TASK-018, off by default) leaves out marks that repeat an earlier one, see
//! `share.rs`. Exactly the same pages are marked.

mod share;

use std::collections::HashMap;

use anyhow::{Context, Result, bail};
use walrus::ir::{BinaryOp, Instr, InstrSeqId, LoadSimdKind, MemArg, StoreKind, Value};
use walrus::{
    ConstExpr, ExportItem, FunctionBuilder, FunctionId, FunctionKind, GlobalId, InstrLocId,
    LocalFunction, LocalId, MemoryId, Module, ModuleLocals, ValType,
};

const PAGE_SHIFT: i32 = 12;

fn main() -> Result<()> {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let mut flag = |name| match args.iter().position(|a| a == name) {
        Some(i) => {
            args.remove(i);
            true
        }
        None => false,
    };
    let (writers, share_marks) = (flag("--writers"), flag("--share-marks"));
    if writers && share_marks {
        bail!("--share-marks leaves out marks, so --writers could not name the last writer");
    }
    let [input, output] = args.as_slice() else {
        bail!("usage: wasm-dirty [--writers] [--share-marks] IN.wasm OUT.wasm");
    };
    let mut module = Module::from_file(input).with_context(|| format!("reading {input}"))?;
    let (stats, names) = instrument(&mut module, writers, share_marks)?;
    module.emit_wasm_file(output).with_context(|| format!("writing {output}"))?;
    if let Some(names) = names {
        let json = format!(
            "[{}]",
            names.iter().map(|n| format!("{n:?}")).collect::<Vec<_>>().join(",\n")
        );
        std::fs::write(format!("{output}.writers.json"), json)?;
    }
    eprintln!(
        "wasm-dirty: {} functions, {} stores ({} wider than a byte, both ends marked), {} memory.copy, {} memory.fill{}",
        stats.functions,
        stats.stores,
        stats.wide,
        stats.copies,
        stats.fills,
        if writers { ", with writer ids" } else { "" }
    );
    if share_marks {
        eprintln!("wasm-dirty: {} stores share the marks of an earlier one", stats.shared);
    }
    Ok(())
}

#[derive(Default)]
struct Stats {
    functions: usize,
    stores: usize,
    wide: usize,
    copies: usize,
    fills: usize,
    shared: usize,
}

/// What the rewrite needs to know about the module.
struct Ctx {
    memory: MemoryId,
    /// Address of the dirty byte map.
    base: u64,
    mark_range: FunctionId,
    writers: Option<Writers>,
}

struct Writers {
    /// Address of the u32 writer map.
    base: u64,
    /// Writer id for `ff_mark_range`, set before each call.
    current: GlobalId,
}

/// The address an exported function returns: it must compile to `i32.const ADDR`.
fn exported_address(module: &Module, name: &str) -> Result<u64> {
    let export = module
        .exports
        .iter()
        .find(|e| e.name == name)
        .with_context(|| format!("module exports no {name}"))?;
    let ExportItem::Function(f) = export.item else { bail!("{name} is not a function") };
    let FunctionKind::Local(func) = &module.funcs.get(f).kind else { bail!("{name} is imported") };
    let body = &func.block(func.entry_block()).instrs;
    match body.as_slice() {
        [(Instr::Const(c), _)] | [(Instr::Const(c), _), (Instr::Return(_), _)] => match c.value {
            Value::I32(v) => Ok(v as u32 as u64),
            _ => bail!("{name} returns a non-i32 constant"),
        },
        _ => bail!("{name} is not a single i32.const"),
    }
}

fn instrument(module: &mut Module, with_writers: bool, share_marks: bool) -> Result<(Stats, Option<Vec<String>>)> {
    const MARKER: &str = "ff_dirty_instrumented";
    if module.exports.iter().any(|e| e.name == MARKER) {
        bail!("input already exports {MARKER}; use a fresh plain module");
    }
    let base = exported_address(module, "ff_dirty_map")?;
    let memories: Vec<_> = module.memories.iter().map(|m| (m.id(), m.memory64)).collect();
    let [(memory, false)] = memories[..] else {
        bail!("cannot track writes: the module must have exactly one memory, and a 32-bit one");
    };
    let writers = if with_writers {
        let wbase = exported_address(module, "ff_writer_map")
            .context("--writers needs ff-sim built with the writer-map feature")?;
        let current = module.globals.add_local(ValType::I32, true, false, ConstExpr::Value(Value::I32(0)));
        Some(Writers { base: wbase, current })
    } else {
        None
    };
    let mark_range = add_mark_range(module, memory, base, writers.as_ref());
    let ctx = Ctx { memory, base, mark_range, writers };

    let mut names = vec!["(none)".to_string()];
    let mut stats = Stats::default();
    let ids: Vec<FunctionId> = module.funcs.iter_local().map(|(id, _)| id).collect();
    for id in ids {
        if id == mark_range {
            continue;
        }
        let writer = names.len() as i32;
        let name = module.funcs.get(id).name.clone().unwrap_or_else(|| format!("func{}", id.index()));
        let plan = if share_marks {
            share::plan(module, id, memory).with_context(|| format!("in {name}"))?
        } else {
            share::Plan::default()
        };
        let FunctionKind::Local(func) = &mut module.funcs.get_mut(id).kind else { continue };
        let mut temps = Temps::default();
        let mut seqs = Vec::new();
        collect_seqs(func, func.entry_block(), &mut seqs);
        let before = (stats.stores, stats.copies, stats.fills);
        for seq in seqs {
            let old = std::mem::take(&mut func.block_mut(seq).instrs);
            if let Some(what) = old.iter().find_map(|(instr, _)| untracked_write(instr)) {
                bail!("cannot track {what} (in {name})");
            }
            let mut new = Vec::with_capacity(old.len() * 2);
            for (i, (instr, loc)) in old.into_iter().enumerate() {
                let marks = plan.get(&(seq, i)).copied();
                rewrite(instr, loc, &mut new, &mut temps, &mut module.locals, &ctx, writer, &mut stats, marks);
            }
            func.block_mut(seq).instrs = new;
        }
        if (stats.stores, stats.copies, stats.fills) != before {
            stats.functions += 1;
            names.push(format!("{:#}", rustc_demangle::demangle(&name)));
        }
    }
    // A plain build exports ff_dirty_map too, so hosts tell a tracked build by this export
    // returning 1. Added only here, after every original function passed the rewrite.
    let mut marker = FunctionBuilder::new(&mut module.types, &[], &[ValType::I32]);
    marker.func_body().i32_const(1);
    let id = marker.finish(vec![], &mut module.funcs);
    module.exports.add(MARKER, id);
    Ok((stats, ctx.writers.is_some().then_some(names)))
}

/// Instructions that write memory but that `rewrite` does not instrument, and blocks that
/// `collect_seqs` does not enter, where a store would go unseen.
fn untracked_write(instr: &Instr) -> Option<&'static str> {
    match instr {
        Instr::MemoryInit(_) => Some("memory.init"),
        Instr::MemoryDiscard(_) => Some("memory.discard"),
        Instr::AtomicRmw(_) => Some("atomic read-modify-write"),
        Instr::Cmpxchg(_) => Some("atomic compare-exchange"),
        Instr::Try(_) => Some("stores in an exception block (try)"),
        Instr::TryTable(_) => Some("stores in an exception block (try_table)"),
        _ => None,
    }
}

/// Every instruction sequence of a function (blocks, loops, if arms). Any other instruction that
/// holds a sequence must be rejected by `untracked_write`.
fn collect_seqs(func: &LocalFunction, seq: InstrSeqId, out: &mut Vec<InstrSeqId>) {
    out.push(seq);
    for (instr, _) in &func.block(seq).instrs {
        match instr {
            Instr::Block(b) => collect_seqs(func, b.seq, out),
            Instr::Loop(l) => collect_seqs(func, l.seq, out),
            Instr::IfElse(i) => {
                collect_seqs(func, i.consequent, out);
                collect_seqs(func, i.alternative, out);
            }
            _ => {}
        }
    }
}

/// Scratch locals for one function, one per value type and slot.
#[derive(Default)]
struct Temps(HashMap<ValType, Vec<LocalId>>);

impl Temps {
    fn get(&mut self, locals: &mut ModuleLocals, ty: ValType, n: usize) -> LocalId {
        let v = self.0.entry(ty).or_default();
        while v.len() <= n {
            v.push(locals.add(ty));
        }
        v[n]
    }
}

fn i32c(v: i32) -> Instr {
    Instr::Const(walrus::ir::Const { value: Value::I32(v) })
}

fn binop(op: BinaryOp) -> Instr {
    Instr::Binop(walrus::ir::Binop { op })
}

/// Push `page = (a + offset) >> 12` onto the stack.
fn push_page(out: &mut Vec<(Instr, InstrLocId)>, a: LocalId, offset: u64) {
    let loc = InstrLocId::default();
    out.push((Instr::LocalGet(walrus::ir::LocalGet { local: a }), loc));
    if offset != 0 {
        out.push((i32c(offset as u32 as i32), loc));
        out.push((binop(BinaryOp::I32Add), loc));
    }
    out.push((i32c(PAGE_SHIFT), loc));
    out.push((binop(BinaryOp::I32ShrU), loc));
}

/// `dirty[page(a + offset)] = 1`, and with writers `writer[page] = id`.
fn push_mark(out: &mut Vec<(Instr, InstrLocId)>, a: LocalId, offset: u64, ctx: &Ctx, writer: i32) {
    let loc = InstrLocId::default();
    push_page(out, a, offset);
    out.push((i32c(1), loc));
    out.push((
        Instr::Store(walrus::ir::Store {
            memory: ctx.memory,
            kind: StoreKind::I32_8 { atomic: false },
            arg: MemArg { align: 1, offset: ctx.base },
        }),
        loc,
    ));
    if let Some(w) = &ctx.writers {
        push_page(out, a, offset);
        out.push((i32c(2), loc));
        out.push((binop(BinaryOp::I32Shl), loc));
        out.push((i32c(writer), loc));
        out.push((
            Instr::Store(walrus::ir::Store {
                memory: ctx.memory,
                kind: StoreKind::I32 { atomic: false },
                arg: MemArg { align: 4, offset: w.base },
            }),
            loc,
        ));
    }
}

#[allow(clippy::too_many_arguments)]
fn rewrite(
    instr: Instr,
    loc: InstrLocId,
    out: &mut Vec<(Instr, InstrLocId)>,
    temps: &mut Temps,
    locals: &mut ModuleLocals,
    ctx: &Ctx,
    writer: i32,
    stats: &mut Stats,
    marks: Option<share::Marks>,
) {
    use walrus::ir::{LocalGet, LocalSet};
    let set = |l| Instr::LocalSet(LocalSet { local: l });
    let get = |l| Instr::LocalGet(LocalGet { local: l });

    if let Some((ty, width, arg)) = store_of(&instr, ctx.memory) {
        if marks == Some(share::Marks::Shared) {
            out.push((instr, loc));
            stats.stores += 1;
            stats.shared += 1;
            return;
        }
        // The bytes to mark: this store's own, or also those of later stores that share the marks.
        let (from, to) = match marks {
            Some(share::Marks::Range(from, to)) => (from, to),
            _ => (arg.offset, arg.offset + width),
        };
        // [addr, value] -> mark -> [addr, value]. The address gets its own slot (3), so an i32
        // value (slot 0) cannot clobber it.
        let v = temps.get(locals, ty, 0);
        let a = temps.get(locals, ValType::I32, 3);
        out.push((set(v), loc));
        out.push((set(a), loc));
        push_mark(out, a, from, ctx, writer);
        if to - from > 1 {
            stats.wide += 1;
            push_mark(out, a, to - 1, ctx, writer);
        }
        out.push((get(a), loc));
        out.push((get(v), loc));
        out.push((instr, loc));
        stats.stores += 1;
        return;
    }
    let range = match &instr {
        Instr::MemoryCopy(c) if c.dst == ctx.memory => {
            stats.copies += 1;
            true
        }
        Instr::MemoryFill(f) if f.memory == ctx.memory => {
            stats.fills += 1;
            true
        }
        _ => false,
    };
    if range {
        // [dst, src|value, len] -> ff_mark_range(dst, len) -> [dst, src|value, len]
        let d = temps.get(locals, ValType::I32, 0);
        let s = temps.get(locals, ValType::I32, 1);
        let n = temps.get(locals, ValType::I32, 2);
        out.push((set(n), loc));
        out.push((set(s), loc));
        out.push((set(d), loc));
        if let Some(w) = &ctx.writers {
            out.push((i32c(writer), loc));
            out.push((Instr::GlobalSet(walrus::ir::GlobalSet { global: w.current }), loc));
        }
        out.push((get(d), loc));
        out.push((get(n), loc));
        out.push((Instr::Call(walrus::ir::Call { func: ctx.mark_range }), loc));
        out.push((get(d), loc));
        out.push((get(s), loc));
        out.push((get(n), loc));
    }
    out.push((instr, loc));
}

/// (value type, bytes written, memarg) for single-address stores.
fn store_of(instr: &Instr, memory: MemoryId) -> Option<(ValType, u64, MemArg)> {
    match instr {
        Instr::Store(s) if s.memory == memory => Some((store_type(s.kind), s.kind.width() as u64, s.arg)),
        Instr::LoadSimd(l) if l.memory == memory => match l.kind {
            LoadSimdKind::V128Store8Lane(_) => Some((ValType::V128, 1, l.arg)),
            LoadSimdKind::V128Store16Lane(_) => Some((ValType::V128, 2, l.arg)),
            LoadSimdKind::V128Store32Lane(_) => Some((ValType::V128, 4, l.arg)),
            LoadSimdKind::V128Store64Lane(_) => Some((ValType::V128, 8, l.arg)),
            _ => None,
        },
        _ => None,
    }
}

fn store_type(kind: StoreKind) -> ValType {
    match kind {
        StoreKind::I32 { .. } | StoreKind::I32_8 { .. } | StoreKind::I32_16 { .. } => ValType::I32,
        StoreKind::I64 { .. }
        | StoreKind::I64_8 { .. }
        | StoreKind::I64_16 { .. }
        | StoreKind::I64_32 { .. } => ValType::I64,
        StoreKind::F32 => ValType::F32,
        StoreKind::F64 => ValType::F64,
        StoreKind::V128 => ValType::V128,
    }
}

/// `$ff_mark_range(dst, len)`: mark every page in `[dst, dst + len)` (and record the writer).
fn add_mark_range(module: &mut Module, memory: MemoryId, base: u64, writers: Option<&Writers>) -> FunctionId {
    use walrus::ir::BinaryOp::*;
    let mut b = FunctionBuilder::new(&mut module.types, &[ValType::I32, ValType::I32], &[]);
    b.name("ff_mark_range".into());
    let dst = module.locals.add(ValType::I32);
    let len = module.locals.add(ValType::I32);
    let page = module.locals.add(ValType::I32);
    let last = module.locals.add(ValType::I32);
    let store8 = StoreKind::I32_8 { atomic: false };
    let arg = MemArg { align: 1, offset: base };
    let mut body = b.func_body();
    body.local_get(len).unop(walrus::ir::UnaryOp::I32Eqz).if_else(None, |t| { t.return_(); }, |_| {});
    body.local_get(dst).i32_const(PAGE_SHIFT).binop(I32ShrU).local_set(page);
    body.local_get(dst).local_get(len).binop(I32Add).i32_const(1).binop(I32Sub)
        .i32_const(PAGE_SHIFT).binop(I32ShrU).local_set(last);
    body.loop_(None, |l| {
        let top = l.id();
        l.local_get(page).i32_const(1).store(memory, store8, arg);
        if let Some(w) = writers {
            l.local_get(page).i32_const(2).binop(I32Shl).global_get(w.current).store(
                memory,
                StoreKind::I32 { atomic: false },
                MemArg { align: 4, offset: w.base },
            );
        }
        l.local_get(page).i32_const(1).binop(I32Add).local_tee(page)
            .local_get(last).binop(I32LeU)
            .br_if(top);
    });
    b.finish(vec![dst, len], &mut module.funcs)
}
