//! TASK-008 Part C: Post-link instrumentation pass that ORs a 4-bit writer-category mask into
//! `DIRTY_MAP[page]` on every store / `memory.copy` / `memory.fill`, so a frame inspection can
//! distinguish pages written *exclusively* by GC from pages shared with non-GC mutator code.
//!
//!   wasm-gc-mask IN.wasm OUT.wasm
//!
//! Bit layout in each `DIRTY_MAP[page]` byte (non-zero iff the page was written):
//!   0x01  NON_GC      All other functions (AS3/AVM2, display list, renderer, sim, etc.)
//!   0x02  GC_MARK     GC marking / tracing / write-barrier functions (`trace_gc`, `trace_gc_weak`,
//!                     `Collect::trace`, `CollectVtable::vtable_for::{closure#0}`, `backward_barrier`)
//!   0x04  GC_SWEEP    GC driver / sweep / finalizer (`do_collection`, `sweep_one`, `finish_cycle`,
//!                     `CollectVtable::vtable_for::{closure#1}`)
//!   0x08  ALLOC       Heap allocator (`dlmalloc::*`, `ff_sim::arena::*`)
//!
//! Emits `OUT.gc-mask.json` listing every function classified into `GC_MARK`, `GC_SWEEP`, and
//! `ALLOC` so the classification is 100% auditable.

use std::collections::HashMap;

use anyhow::{Context, Result, bail};
use walrus::ir::{BinaryOp, Instr, InstrSeqId, LoadKind, LoadSimdKind, MemArg, StoreKind, Value};
use walrus::{
    ConstExpr, ExportItem, FunctionBuilder, FunctionId, FunctionKind, GlobalId, InstrLocId,
    LocalFunction, LocalId, MemoryId, Module, ModuleLocals, ValType,
};

const PAGE_SHIFT: i32 = 12;
const BIT_NON_GC: i32 = 0x01;
const BIT_GC_MARK: i32 = 0x02;
const BIT_GC_SWEEP: i32 = 0x04;
const BIT_ALLOC: i32 = 0x08;

fn classify(demangled: &str) -> i32 {
    if demangled.contains("dlmalloc::") || demangled.contains("ff_sim::arena::") {
        return BIT_ALLOC;
    }
    if demangled.contains("gc_arena::collect::Trace>::trace_gc")
        || demangled.contains("gc_arena::collect::Trace>::trace::")
        || demangled.contains("as gc_arena::collect::Collect>::trace")
        || (demangled.contains("gc_arena::types::CollectVtable>::vtable_for")
            && demangled.contains("{closure#0}"))
        || demangled.contains("gc_arena::context::Context>::backward_barrier")
    {
        return BIT_GC_MARK;
    }
    if demangled.contains("gc_arena::context::Context>::do_collection")
        || demangled.contains("gc_arena::context::Context>::sweep_one")
        || demangled.contains("gc_arena::metrics::Metrics>::finish_cycle")
        || (demangled.contains("gc_arena::types::CollectVtable>::vtable_for")
            && demangled.contains("{closure#1}"))
    {
        return BIT_GC_SWEEP;
    }
    BIT_NON_GC
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [input, output] = args.as_slice() else {
        bail!("usage: wasm-gc-mask IN.wasm OUT.wasm");
    };
    let mut module = Module::from_file(input).with_context(|| format!("reading {input}"))?;
    let report = instrument(&mut module)?;
    module
        .emit_wasm_file(output)
        .with_context(|| format!("writing {output}"))?;

    let fmt_list = |v: &[String]| {
        format!(
            "[{}]",
            v.iter().map(|s| format!("{s:?}")).collect::<Vec<_>>().join(",\n  ")
        )
    };
    let meta_json = format!(
        "{{\n  \"bits\": {{\"non_gc\": 1, \"gc_mark\": 2, \"gc_sweep\": 4, \"alloc\": 8}},\n  \"counts\": {{\"non_gc\": {}, \"gc_mark\": {}, \"gc_sweep\": {}, \"alloc\": {}}},\n  \"gc_mark_funcs\": {},\n  \"gc_sweep_funcs\": {},\n  \"alloc_funcs\": {}\n}}\n",
        report.non_gc_funcs,
        report.gc_mark_funcs.len(),
        report.gc_sweep_funcs.len(),
        report.alloc_funcs.len(),
        fmt_list(&report.gc_mark_funcs),
        fmt_list(&report.gc_sweep_funcs),
        fmt_list(&report.alloc_funcs),
    );
    std::fs::write(format!("{output}.gc-mask.json"), meta_json)?;
    eprintln!(
        "wasm-gc-mask: {} stores ({} wide), {} copy, {} fill | funcs: non_gc={}, gc_mark={}, gc_sweep={}, alloc={}",
        report.stores,
        report.wide,
        report.copies,
        report.fills,
        report.non_gc_funcs,
        report.gc_mark_funcs.len(),
        report.gc_sweep_funcs.len(),
        report.alloc_funcs.len(),
    );
    Ok(())
}

#[derive(Default)]
struct Report {
    stores: usize,
    wide: usize,
    copies: usize,
    fills: usize,
    non_gc_funcs: usize,
    gc_mark_funcs: Vec<String>,
    gc_sweep_funcs: Vec<String>,
    alloc_funcs: Vec<String>,
}

struct Ctx {
    memory: MemoryId,
    base: u64,
    mark_range: FunctionId,
    current_bit: GlobalId,
}

fn exported_address(module: &Module, name: &str) -> Result<u64> {
    let export = module
        .exports
        .iter()
        .find(|e| e.name == name)
        .with_context(|| format!("module exports no {name}"))?;
    let ExportItem::Function(f) = export.item else {
        bail!("{name} is not a function");
    };
    let FunctionKind::Local(func) = &module.funcs.get(f).kind else {
        bail!("{name} is imported");
    };
    let body = &func.block(func.entry_block()).instrs;
    match body.as_slice() {
        [(Instr::Const(c), _)] | [(Instr::Const(c), _), (Instr::Return(_), _)] => match c.value {
            Value::I32(v) => Ok(v as u32 as u64),
            _ => bail!("{name} returns a non-i32 constant"),
        },
        _ => bail!("{name} is not a single i32.const"),
    }
}

fn instrument(module: &mut Module) -> Result<Report> {
    const MARKER: &str = "ff_dirty_instrumented";
    if module.exports.iter().any(|e| e.name == MARKER) {
        bail!("input already exports {MARKER}; pass a plain uninstrumented module");
    }
    let base = exported_address(module, "ff_dirty_map")?;
    let memories: Vec<_> = module.memories.iter().map(|m| (m.id(), m.memory64)).collect();
    let [(memory, false)] = memories[..] else {
        bail!("module must have exactly one 32-bit memory");
    };
    let current_bit = module
        .globals
        .add_local(ValType::I32, true, false, ConstExpr::Value(Value::I32(BIT_NON_GC)));
    let mark_range = add_mark_range_or(module, memory, base, current_bit);
    let ctx = Ctx { memory, base, mark_range, current_bit };

    let mut report = Report::default();
    let ids: Vec<FunctionId> = module.funcs.iter_local().map(|(id, _)| id).collect();
    for id in ids {
        if id == mark_range {
            continue;
        }
        let raw_name = module
            .funcs
            .get(id)
            .name
            .clone()
            .unwrap_or_else(|| format!("func{}", id.index()));
        let demangled = format!("{:#}", rustc_demangle::demangle(&raw_name));
        let bit = classify(&demangled);

        let FunctionKind::Local(func) = &mut module.funcs.get_mut(id).kind else {
            continue;
        };
        let mut temps = Temps::default();
        let mut seqs = Vec::new();
        collect_seqs(func, func.entry_block(), &mut seqs);
        let before = (report.stores, report.copies, report.fills);
        for seq in seqs {
            let old = std::mem::take(&mut func.block_mut(seq).instrs);
            if let Some(what) = old.iter().find_map(|(instr, _)| untracked_write(instr)) {
                bail!("cannot track {what} (in {demangled})");
            }
            let mut new = Vec::with_capacity(old.len() * 3);
            for (instr, loc) in old {
                rewrite(instr, loc, &mut new, &mut temps, &mut module.locals, &ctx, bit, &mut report);
            }
            func.block_mut(seq).instrs = new;
        }
        if (report.stores, report.copies, report.fills) != before {
            match bit {
                BIT_GC_MARK => report.gc_mark_funcs.push(demangled),
                BIT_GC_SWEEP => report.gc_sweep_funcs.push(demangled),
                BIT_ALLOC => report.alloc_funcs.push(demangled),
                _ => report.non_gc_funcs += 1,
            }
        }
    }

    let mut marker = FunctionBuilder::new(&mut module.types, &[], &[ValType::I32]);
    marker.func_body().i32_const(1);
    let id = marker.finish(vec![], &mut module.funcs);
    module.exports.add(MARKER, id);
    Ok(report)
}

fn untracked_write(instr: &Instr) -> Option<&'static str> {
    match instr {
        Instr::MemoryInit(_) => Some("memory.init"),
        Instr::MemoryDiscard(_) => Some("memory.discard"),
        Instr::AtomicRmw(_) => Some("atomic read-modify-write"),
        Instr::Cmpxchg(_) => Some("atomic compare-exchange"),
        Instr::Try(_) => Some("try"),
        Instr::TryTable(_) => Some("try_table"),
        _ => None,
    }
}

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

/// `dirty[page(a + offset)] |= bit`
fn push_mark_or(
    out: &mut Vec<(Instr, InstrLocId)>,
    a: LocalId,
    p_tmp: LocalId,
    offset: u64,
    ctx: &Ctx,
    bit: i32,
) {
    let loc = InstrLocId::default();
    push_page(out, a, offset);
    out.push((Instr::LocalTee(walrus::ir::LocalTee { local: p_tmp }), loc));
    out.push((Instr::LocalGet(walrus::ir::LocalGet { local: p_tmp }), loc));
    out.push((
        Instr::Load(walrus::ir::Load {
            memory: ctx.memory,
            kind: LoadKind::I32_8 { kind: walrus::ir::ExtendedLoad::ZeroExtend },
            arg: MemArg { align: 1, offset: ctx.base },
        }),
        loc,
    ));
    out.push((i32c(bit), loc));
    out.push((binop(BinaryOp::I32Or), loc));
    out.push((
        Instr::Store(walrus::ir::Store {
            memory: ctx.memory,
            kind: StoreKind::I32_8 { atomic: false },
            arg: MemArg { align: 1, offset: ctx.base },
        }),
        loc,
    ));
}

#[allow(clippy::too_many_arguments)]
fn rewrite(
    instr: Instr,
    loc: InstrLocId,
    out: &mut Vec<(Instr, InstrLocId)>,
    temps: &mut Temps,
    locals: &mut ModuleLocals,
    ctx: &Ctx,
    bit: i32,
    report: &mut Report,
) {
    use walrus::ir::{LocalGet, LocalSet};
    let set = |l| Instr::LocalSet(LocalSet { local: l });
    let get = |l| Instr::LocalGet(LocalGet { local: l });

    let store = match &instr {
        Instr::Store(s) if s.memory == ctx.memory => {
            Some((store_type(s.kind), s.kind.width() as u64, s.arg))
        }
        Instr::LoadSimd(l) if l.memory == ctx.memory => match l.kind {
            LoadSimdKind::V128Store8Lane(_) => Some((ValType::V128, 1, l.arg)),
            LoadSimdKind::V128Store16Lane(_) => Some((ValType::V128, 2, l.arg)),
            LoadSimdKind::V128Store32Lane(_) => Some((ValType::V128, 4, l.arg)),
            LoadSimdKind::V128Store64Lane(_) => Some((ValType::V128, 8, l.arg)),
            _ => None,
        },
        _ => None,
    };
    if let Some((ty, width, arg)) = store {
        let v = temps.get(locals, ty, 0);
        let a = temps.get(locals, ValType::I32, 3);
        let p = temps.get(locals, ValType::I32, 4);
        out.push((set(v), loc));
        out.push((set(a), loc));
        push_mark_or(out, a, p, arg.offset, ctx, bit);
        if width > 1 {
            report.wide += 1;
            push_mark_or(out, a, p, arg.offset + width - 1, ctx, bit);
        }
        out.push((get(a), loc));
        out.push((get(v), loc));
        out.push((instr, loc));
        report.stores += 1;
        return;
    }
    let range = match &instr {
        Instr::MemoryCopy(c) if c.dst == ctx.memory => {
            report.copies += 1;
            true
        }
        Instr::MemoryFill(f) if f.memory == ctx.memory => {
            report.fills += 1;
            true
        }
        _ => false,
    };
    if range {
        let d = temps.get(locals, ValType::I32, 0);
        let s = temps.get(locals, ValType::I32, 1);
        let n = temps.get(locals, ValType::I32, 2);
        out.push((set(n), loc));
        out.push((set(s), loc));
        out.push((set(d), loc));
        out.push((i32c(bit), loc));
        out.push((Instr::GlobalSet(walrus::ir::GlobalSet { global: ctx.current_bit }), loc));
        out.push((get(d), loc));
        out.push((get(n), loc));
        out.push((Instr::Call(walrus::ir::Call { func: ctx.mark_range }), loc));
        out.push((get(d), loc));
        out.push((get(s), loc));
        out.push((get(n), loc));
    }
    out.push((instr, loc));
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

fn add_mark_range_or(module: &mut Module, memory: MemoryId, base: u64, current_bit: GlobalId) -> FunctionId {
    use walrus::ir::BinaryOp::*;
    let mut b = FunctionBuilder::new(&mut module.types, &[ValType::I32, ValType::I32], &[]);
    b.name("ff_mark_range_or".into());
    let dst = module.locals.add(ValType::I32);
    let len = module.locals.add(ValType::I32);
    let page = module.locals.add(ValType::I32);
    let last = module.locals.add(ValType::I32);
    let arg = MemArg { align: 1, offset: base };
    let load8 = LoadKind::I32_8 { kind: walrus::ir::ExtendedLoad::ZeroExtend };
    let store8 = StoreKind::I32_8 { atomic: false };
    let mut body = b.func_body();
    body.local_get(len).unop(walrus::ir::UnaryOp::I32Eqz).if_else(None, |t| { t.return_(); }, |_| {});
    body.local_get(dst).i32_const(PAGE_SHIFT).binop(I32ShrU).local_set(page);
    body.local_get(dst).local_get(len).binop(I32Add).i32_const(1).binop(I32Sub)
        .i32_const(PAGE_SHIFT).binop(I32ShrU).local_set(last);
    body.loop_(None, |l| {
        let top = l.id();
        l.local_get(page)
            .local_get(page)
            .load(memory, load8, arg)
            .global_get(current_bit)
            .binop(I32Or)
            .store(memory, store8, arg);
        l.local_get(page).i32_const(1).binop(I32Add).local_tee(page)
            .local_get(last).binop(I32LeU)
            .br_if(top);
    });
    b.finish(vec![dst, len], &mut module.funcs)
}
