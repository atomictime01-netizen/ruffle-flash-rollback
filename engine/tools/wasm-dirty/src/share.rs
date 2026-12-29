//! `--share-marks`: which stores can use the page marks of an earlier store.
//!
//! The compiler writes a struct field by field, and each of those stores would mark the page of its
//! first and of its last byte. Stores that use the same address local, with the same value in it, are
//! put in a group while their bytes span at most one page. The first store of the group marks the
//! page of the group's lowest and of its highest byte, which covers all bytes between, and the others
//! mark nothing.
//!
//! Exactly the same pages are marked as without sharing:
//! - a group only takes in a store that always runs when the group's first store runs. After a
//!   branch, or a nested block that may hold one, a group is closed: a later store can still leave
//!   out its marks when its bytes lie inside the group, but it cannot widen it;
//! - a store in a nested block never widens a group of an outer one.
//!
//! The order of marks and stores inside one call into the module does not matter: the host reads and
//! clears the map only between calls. If a call traps half-way, the simulation is lost anyway.

use std::collections::HashMap;

use anyhow::{Result, ensure};
use walrus::ir::{Instr, InstrSeqId, InstrSeqType, LoadSimdKind};
use walrus::{FunctionId, FunctionKind, LocalFunction, LocalId, MemoryId, Module};

use crate::{PAGE_SHIFT, store_of};

const PAGE: u64 = 1 << PAGE_SHIFT;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Marks {
    /// Mark the pages of the first and the last byte of `[from, to)`, relative to the address.
    Range(u64, u64),
    /// An earlier store has marked these bytes.
    Shared,
}

/// What each store of a function marks, by its instruction sequence and its place in it.
pub type Plan = HashMap<(InstrSeqId, usize), Marks>;

/// A local and which of its values: every assignment makes a new one.
type Address = (LocalId, u32);

#[derive(Clone)]
struct Group {
    address: Address,
    from: u64,
    to: u64,
    /// The store that marks for the group; `None` once it cannot be widened any more.
    first: Option<usize>,
}

struct Planner<'a> {
    module: &'a Module,
    func: &'a LocalFunction,
    memory: MemoryId,
    plan: Plan,
    values: u32,
}

pub fn plan(module: &Module, id: FunctionId, memory: MemoryId) -> Result<Plan> {
    let FunctionKind::Local(func) = &module.funcs.get(id).kind else {
        return Ok(Plan::new());
    };
    let mut planner = Planner {
        module,
        func,
        memory,
        plan: Plan::new(),
        values: 0,
    };
    planner.sequence(func.entry_block(), HashMap::new(), &[])?;
    Ok(planner.plan)
}

impl Planner<'_> {
    fn new_value(&mut self, current: &mut HashMap<LocalId, u32>, local: LocalId) {
        self.values += 1;
        current.insert(local, self.values);
    }

    /// `current`: the value each local holds at the start. `outer`: closed groups of the sequences
    /// around this one, whose marks have been made whenever this sequence runs.
    fn sequence(
        &mut self,
        seq: InstrSeqId,
        mut current: HashMap<LocalId, u32>,
        outer: &[Group],
    ) -> Result<()> {
        let block = self.func.block(seq);
        let mut groups = outer.to_vec();
        // The top of the operand stack, as far as it is known. `None` is any other value.
        let mut stack: Vec<Option<Address>> = Vec::new();
        let mut complete = true; // `stack` is all that this sequence has pushed
        for (i, (instr, _)) in block.instrs.iter().enumerate() {
            if let Some((_, width, arg)) = store_of(instr, self.memory) {
                stack.pop();
                if let Some(address) = stack.pop().flatten() {
                    self.store(seq, i, address, arg.offset, arg.offset + width, &mut groups);
                }
                continue;
            }
            match instr {
                Instr::LocalGet(get) => {
                    let value = current.get(&get.local).copied().unwrap_or(0);
                    stack.push(Some((get.local, value)));
                }
                Instr::LocalSet(set) => {
                    stack.pop();
                    self.new_value(&mut current, set.local);
                }
                Instr::LocalTee(tee) => {
                    stack.pop();
                    self.new_value(&mut current, tee.local);
                    stack.push(Some((tee.local, current[&tee.local])));
                }
                Instr::Block(_) | Instr::Loop(_) | Instr::IfElse(_) => {
                    for group in &mut groups {
                        group.first = None;
                    }
                    let (inner, ty): (Vec<InstrSeqId>, _) = match instr {
                        Instr::Block(b) => (vec![b.seq], self.func.block(b.seq).ty),
                        Instr::Loop(l) => (vec![l.seq], self.func.block(l.seq).ty),
                        Instr::IfElse(e) => (
                            vec![e.consequent, e.alternative],
                            self.func.block(e.consequent).ty,
                        ),
                        _ => unreachable!(),
                    };
                    let mut assigned = Vec::new();
                    for &seq in &inner {
                        self.assigned_in(seq, &mut assigned);
                    }
                    // A loop comes back to its start with whatever its body has assigned.
                    if matches!(instr, Instr::Loop(_)) {
                        for &local in &assigned {
                            self.new_value(&mut current, local);
                        }
                    }
                    for &seq in &inner {
                        self.sequence(seq, current.clone(), &groups)?;
                    }
                    for &local in &assigned {
                        self.new_value(&mut current, local);
                    }
                    let (pops, pushes) = self.arity(ty);
                    let condition = usize::from(matches!(instr, Instr::IfElse(_)));
                    change(&mut stack, pops + condition, pushes);
                }
                Instr::BrIf(_) => {
                    for group in &mut groups {
                        group.first = None;
                    }
                    stack.pop();
                }
                // Nothing after these runs.
                Instr::Br(_)
                | Instr::BrTable(_)
                | Instr::Return(_)
                | Instr::Unreachable(_)
                | Instr::ReturnCall(_)
                | Instr::ReturnCallIndirect(_) => return Ok(()),
                _ => match self.effect(instr) {
                    Some((pops, pushes)) => change(&mut stack, pops, pushes),
                    None => {
                        stack.clear();
                        complete = false;
                    }
                },
            }
        }
        // Checks the operand counts in `effect`: an error there would mix up addresses.
        let (params, results) = self.arity(block.ty);
        ensure!(
            !complete || params > 0 || stack.len() == results,
            "share-marks: a sequence ends with {} values instead of {results}",
            stack.len()
        );
        Ok(())
    }

    fn store(
        &mut self,
        seq: InstrSeqId,
        i: usize,
        address: Address,
        from: u64,
        to: u64,
        groups: &mut Vec<Group>,
    ) {
        let mut same = groups.iter_mut().filter(|g| g.address == address);
        if same.any(|g| g.from <= from && to <= g.to) {
            self.plan.insert((seq, i), Marks::Shared);
            return;
        }
        let open = groups.iter_mut().find(|g| {
            g.address == address && g.first.is_some() && to.max(g.to) - from.min(g.from) <= PAGE
        });
        if let Some(group) = open {
            (group.from, group.to) = (from.min(group.from), to.max(group.to));
            self.plan.insert(
                (seq, group.first.unwrap()),
                Marks::Range(group.from, group.to),
            );
            self.plan.insert((seq, i), Marks::Shared);
            return;
        }
        groups.push(Group {
            address,
            from,
            to,
            first: Some(i),
        });
        self.plan.insert((seq, i), Marks::Range(from, to));
    }

    fn assigned_in(&self, seq: InstrSeqId, out: &mut Vec<LocalId>) {
        let mut all = Vec::new();
        crate::collect_seqs(self.func, seq, &mut all);
        for seq in all {
            for (instr, _) in &self.func.block(seq).instrs {
                match instr {
                    Instr::LocalSet(set) => out.push(set.local),
                    Instr::LocalTee(tee) => out.push(tee.local),
                    _ => {}
                }
            }
        }
        out.sort_unstable();
        out.dedup();
    }

    /// Operands taken and results left by a sequence.
    fn arity(&self, ty: InstrSeqType) -> (usize, usize) {
        match ty {
            InstrSeqType::Simple(result) => (0, usize::from(result.is_some())),
            InstrSeqType::MultiValue(ty) => {
                let ty = self.module.types.get(ty);
                (ty.params().len(), ty.results().len())
            }
        }
    }

    /// Operands taken and results left by an instruction, `None` for one that is not known here.
    fn effect(&self, instr: &Instr) -> Option<(usize, usize)> {
        Some(match instr {
            Instr::Const(_)
            | Instr::GlobalGet(_)
            | Instr::MemorySize(_)
            | Instr::RefNull(_)
            | Instr::RefFunc(_) => (0, 1),
            Instr::GlobalSet(_) | Instr::Drop(_) => (1, 0),
            Instr::Unop(_) | Instr::Load(_) | Instr::MemoryGrow(_) => (1, 1),
            Instr::Binop(_) | Instr::I8x16Swizzle(_) | Instr::I8x16Shuffle(_) => (2, 1),
            Instr::Select(_) | Instr::V128Bitselect(_) => (3, 1),
            Instr::MemoryCopy(_) | Instr::MemoryFill(_) => (3, 0),
            Instr::LoadSimd(load) => match load.kind {
                LoadSimdKind::V128Load8Lane(_)
                | LoadSimdKind::V128Load16Lane(_)
                | LoadSimdKind::V128Load32Lane(_)
                | LoadSimdKind::V128Load64Lane(_) => (2, 1),
                LoadSimdKind::V128Store8Lane(_)
                | LoadSimdKind::V128Store16Lane(_)
                | LoadSimdKind::V128Store32Lane(_)
                | LoadSimdKind::V128Store64Lane(_) => (2, 0),
                _ => (1, 1),
            },
            Instr::Call(call) => {
                let ty = self.module.types.get(self.module.funcs.get(call.func).ty());
                (ty.params().len(), ty.results().len())
            }
            Instr::CallIndirect(call) => {
                let ty = self.module.types.get(call.ty);
                (ty.params().len() + 1, ty.results().len())
            }
            _ => return None,
        })
    }
}

fn change(stack: &mut Vec<Option<Address>>, pops: usize, pushes: usize) {
    stack.truncate(stack.len().saturating_sub(pops));
    stack.extend(std::iter::repeat_n(None, pushes));
}
