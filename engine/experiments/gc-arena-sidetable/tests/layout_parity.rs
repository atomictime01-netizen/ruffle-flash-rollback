//! One random program, run on whichever layout of the collector is compiled in. What a program can
//! see (which objects are dropped, when and in what order, which weak pointers are dead, how much work
//! is owed) must not depend on where the colors and the list are kept, so every layout has to give the
//! same digest. `EXPECTED` comes from gc-arena 0.7.0 as published.

use std::{
    cell::{RefCell, RefMut},
    rc::Rc,
};

use gc_arena::{Arena, Collect, Gc, GcWeak, Mutation, Rootable, barrier::unlock, collect::Trace, lock::RefLock};

const EXPECTED: u64 = 0x877d_809a_a408_8563;

struct Digest(u64);
impl Digest {
    fn add(&mut self, value: u64) {
        for byte in value.to_le_bytes() {
            self.0 = (self.0 ^ u64::from(byte)).wrapping_mul(0x100_0000_01b3);
        }
    }
}

struct Noted(u64, Rc<RefCell<Digest>>);
impl Drop for Noted {
    fn drop(&mut self) {
        self.1.borrow_mut().add(self.0);
    }
}
unsafe impl<'gc> Collect<'gc> for Noted {
    const NEEDS_TRACE: bool = false;
    fn trace<C: Trace<'gc>>(&self, _cc: &mut C) {}
}

#[derive(Collect)]
#[collect(no_drop)]
struct Node<'gc> {
    noted: Noted,
    edges: RefLock<Vec<Gc<'gc, Node<'gc>>>>,
    weak: RefLock<Vec<GcWeak<'gc, Node<'gc>>>>,
}

#[derive(Collect)]
#[collect(no_drop)]
struct Root<'gc> {
    slots: Vec<Option<Gc<'gc, Node<'gc>>>>,
}

fn run(seed: u64, steps: usize) -> (u64, u64, u32) {
    let digest = Rc::new(RefCell::new(Digest(0xcbf2_9ce4_8422_2325)));
    let mut arena = Arena::<Rootable![Root<'_>]>::new(|_mc| Root { slots: vec![None; 64] });
    let mut state = seed;
    let mut random = move |n: usize| {
        // xorshift64
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state % n as u64) as usize
    };
    let mut next_id = 0;
    let mut dead_weak = 0;
    let mut phases = 0;
    for step in 0..steps {
        arena.mutate_root(|mc, root| {
            for _ in 0..random(12) {
                let slot = random(64);
                match random(8) {
                    0..=3 => {
                        next_id += 1;
                        let node = Gc::new(mc, Node { noted: Noted(next_id, digest.clone()), edges: RefLock::default(), weak: RefLock::default() });
                        if let Some(old) = root.slots[slot] {
                            if random(3) != 0 {
                                edges(mc, node).push(old);
                            }
                        }
                        root.slots[slot] = Some(node);
                    }
                    4 => root.slots[slot] = None,
                    5 => {
                        // an edge from an object that may be black already
                        if let (Some(a), Some(b)) = (root.slots[slot], root.slots[random(64)]) {
                            edges(mc, a).push(b);
                        }
                    }
                    6 => {
                        if let (Some(a), Some(b)) = (root.slots[slot], root.slots[random(64)]) {
                            weaks(mc, a).push(Gc::downgrade(b));
                        }
                    }
                    _ => {
                        if let Some(a) = root.slots[slot] {
                            let weak = a.weak.borrow().clone();
                            for w in weak {
                                match w.upgrade(mc) {
                                    Some(b) if random(4) == 0 => edges(mc, a).push(b),
                                    Some(b) => digest.borrow_mut().add(b.noted.0),
                                    None => dead_weak += 1,
                                }
                            }
                            edges(mc, a).truncate(3);
                        }
                    }
                }
            }
        });
        match random(200) {
            0 => arena.finish_cycle(),
            1 => {
                if let Some(marked) = arena.finish_marking() {
                    marked.start_sweeping();
                }
            }
            _ => arena.collect_debt(),
        }
        let mut d = digest.borrow_mut();
        d.add(step as u64);
        phases |= 1 << arena.collection_phase() as u32;
        d.add(arena.collection_phase() as u64);
        d.add(arena.metrics().total_gc_count() as u64);
        d.add(arena.metrics().allocation_debt().to_bits());
    }
    drop(arena);
    let result = digest.borrow().0;
    (result, dead_weak, phases)
}

fn edges<'gc>(mc: &Mutation<'gc>, node: Gc<'gc, Node<'gc>>) -> RefMut<'gc, Vec<Gc<'gc, Node<'gc>>>> {
    unlock!(Gc::write(mc, node), Node, edges).borrow_mut()
}
fn weaks<'gc>(mc: &Mutation<'gc>, node: Gc<'gc, Node<'gc>>) -> RefMut<'gc, Vec<GcWeak<'gc, Node<'gc>>>> {
    unlock!(Gc::write(mc, node), Node, weak).borrow_mut()
}

#[test]
fn every_layout_runs_the_same_program_the_same_way() {
    let mut all = Digest(0xcbf2_9ce4_8422_2325);
    let mut dead_weak = 0;
    for seed in 1..=20 {
        let (d, w, phases) = run(0x9e37_79b9_7f4a_7c15_u64.wrapping_mul(seed), 3000);
        all.add(d);
        dead_weak += w;
        assert_eq!(phases & 0b1011, 0b1011, "steps ended while sleeping, marking and sweeping");
    }
    assert!(dead_weak > 100, "weak pointers to dropped objects were met: {dead_weak}");
    assert_eq!(all.0, EXPECTED, "digest {:#x}", all.0);
}
