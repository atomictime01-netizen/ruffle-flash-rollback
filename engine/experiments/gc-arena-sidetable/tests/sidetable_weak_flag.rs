#![cfg(feature = "sidetable-weak-flag")]

use std::cell::RefCell;
use std::rc::Rc;

use gc_arena::{Arena, Collect, Gc, GcWeak, Lock, Rootable, arena::CollectionPhase};

struct DropTrack {
    id: usize,
    log: Rc<RefCell<Vec<usize>>>,
}

impl Drop for DropTrack {
    fn drop(&mut self) {
        self.log.borrow_mut().push(self.id);
    }
}

unsafe impl<'gc> Collect<'gc> for DropTrack {
    const NEEDS_TRACE: bool = false;
    fn trace<C: gc_arena::collect::Trace<'gc>>(&self, _cc: &mut C) {}
}

/// 1. Weak-first then strong: object is traced via `GcWeak` before `Gc` in the same Mark cycle.
/// Must NOT be marked WhiteWeak at Mark->Sweep and MUST upgrade successfully during Phase::Sweep.
#[test]
fn weak_first_then_strong_upgrades_during_sweep() {
    // Field order matters: `weak_first` is traced BEFORE `strong_second`.
    #[derive(Collect)]
    #[collect(no_drop)]
    struct Root<'gc> {
        weak_first: Vec<GcWeak<'gc, u64>>,
        strong_second: Vec<Gc<'gc, u64>>,
    }

    let mut arena = Arena::<Rootable![Root<'_>]>::new(|mc| {
        let mut weak_first = Vec::new();
        let mut strong_second = Vec::new();
        for i in 0..200u64 {
            let g = Gc::new(mc, i);
            weak_first.push(Gc::downgrade(g));
            strong_second.push(g);
        }
        Root {
            weak_first,
            strong_second,
        }
    });

    // Mark completely and enter Sweep without finishing Sweep.
    arena.finish_marking().unwrap().start_sweeping();
    assert_eq!(arena.collection_phase(), CollectionPhase::Sweeping);

    // Every weak pointer whose target was traced weak-first then strong MUST upgrade in Sweep.
    arena.mutate(|mc, root| {
        for (i, w) in root.weak_first.iter().enumerate() {
            let up = w.upgrade(mc).expect("strong ref kept object alive");
            assert_eq!(*up, i as u64);
        }
    });

    // Finish sweep and repeat another cycle to ensure clean White reset.
    arena.finish_cycle();
    arena.finish_marking().unwrap().start_sweeping();
    arena.mutate(|mc, root| {
        for (i, w) in root.weak_first.iter().enumerate() {
            let up = w.upgrade(mc).expect("still alive in cycle 2");
            assert_eq!(*up, i as u64);
        }
    });
    arena.finish_cycle();
}

/// 2. Weak-only death: objects reachable only via `GcWeak` must fail `upgrade()` IMMEDIATELY
/// upon entering `Phase::Sweep` (before `sweep_one` visits them), stay dropped after `sweep_one`,
/// survive a second cycle as dead weak stubs without resurrecting, and recycle their slots cleanly
/// once the weak references are dropped.
#[test]
fn weak_only_death_sweep_rejection_and_slot_reuse() {
    #[derive(Collect)]
    #[collect(no_drop)]
    struct Root<'gc> {
        strong: Vec<Gc<'gc, DropTrack>>,
        weak: Vec<GcWeak<'gc, DropTrack>>,
    }

    let dropped = Rc::new(RefCell::new(Vec::new()));
    let mut arena = Arena::<Rootable![Root<'_>]>::new(|mc| {
        let mut strong = Vec::new();
        let mut weak = Vec::new();
        // Use > 64 objects so both SWAR u64 chunks and trailing bytes are exercised!
        for i in 0..100 {
            let g = Gc::new(mc, DropTrack { id: i, log: dropped.clone() });
            weak.push(Gc::downgrade(g));
            strong.push(g);
        }
        Root { strong, weak }
    });

    arena.finish_cycle();
    assert!(dropped.borrow().is_empty());

    // Drop strong references for even indices (0, 2, ..., 98) across all SWAR lanes & tail bytes.
    arena.mutate_root(|_mc, root| {
        root.strong.retain(|g| g.id % 2 == 1);
    });

    // Enter Sweep WITHOUT sweeping any object yet!
    arena.finish_marking().unwrap().start_sweeping();
    assert_eq!(arena.collection_phase(), CollectionPhase::Sweeping);
    assert!(dropped.borrow().is_empty(), "sweep has not dropped values yet");

    // Even indices MUST reject upgrade() immediately in Phase::Sweep; odd indices MUST succeed.
    arena.mutate(|mc, root| {
        for i in 0..100 {
            let up = root.weak[i].upgrade(mc);
            if i % 2 == 0 {
                assert!(up.is_none(), "WhiteWeak object {i} must not upgrade in Phase::Sweep");
            } else {
                assert_eq!(up.expect("Black object must upgrade").id, i);
            }
        }
    });

    // Finish Sweep: all 50 even objects are dropped (`is_live` cleared, `white_weak` cleared).
    arena.finish_cycle();
    assert_eq!(dropped.borrow().len(), 50);

    // Next cycle with the 50 dead weak stubs STILL held in `root.weak`:
    // they become WhiteWeak again while `!is_live()`, must stay dead in Mark & Sweep,
    // and must NOT double-drop!
    arena.finish_marking().unwrap().start_sweeping();
    arena.mutate(|mc, root| {
        for i in 0..100 {
            let up = root.weak[i].upgrade(mc);
            if i % 2 == 0 {
                assert!(up.is_none(), "already-dropped stub {i} must stay None in cycle 2");
            } else {
                assert_eq!(up.expect("live odd object must upgrade in cycle 2").id, i);
            }
        }
    });
    arena.finish_cycle();
    assert_eq!(dropped.borrow().len(), 50, "must never double-drop dead weak stubs");

    // Now drop the dead weak pointers so their slots are freed and recycled!
    arena.mutate_root(|_mc, root| {
        root.weak.clear();
    });
    arena.finish_cycle();
    let stats_freed = arena.sidetable_stats();
    assert!(stats_freed.free_list_len >= 50);

    // Reallocate into the recycled slots and enter Sweep: new objects MUST have white_weak = false!
    arena.mutate_root(|mc, root| {
        for i in 1000..1080 {
            let g = Gc::new(mc, DropTrack { id: i, log: dropped.clone() });
            root.weak.push(Gc::downgrade(g));
            root.strong.push(g);
        }
    });
    arena.finish_marking().unwrap().start_sweeping();
    arena.mutate(|mc, root| {
        for (idx, w) in root.weak.iter().enumerate() {
            let up = w.upgrade(mc).expect("reused slot object must upgrade in Sweep");
            assert_eq!(up.id, 1000 + idx);
        }
    });
    arena.finish_cycle();
}

/// 3. Finalization resurrection: a weak-only object resurrected during `Finalization` (between
/// `finish_marking` and `start_sweeping`) must re-enter marking, turn Black, NOT get the
/// `WhiteWeak` flag on `Mark -> Sweep`, and MUST upgrade during `Phase::Sweep`!
#[test]
fn resurrection_prevents_white_weak_flag_on_sweep() {
    #[derive(Collect)]
    #[collect(no_drop)]
    struct Root<'gc> {
        resurrected_holder: Gc<'gc, Lock<Option<Gc<'gc, u64>>>>,
        weak_resurrect: GcWeak<'gc, u64>,
        weak_die: GcWeak<'gc, u64>,
    }

    let mut arena = Arena::<Rootable![Root<'_>]>::new(|mc| {
        let a = Gc::new(mc, 42);
        let b = Gc::new(mc, 99);
        Root {
            resurrected_holder: Gc::new(mc, Lock::new(Some(a))),
            weak_resurrect: Gc::downgrade(a),
            weak_die: Gc::downgrade(b),
        }
    });

    // Drop strong ref to `a` (`b` already had no strong ref).
    arena.mutate_root(|mc, root| {
        Gc::unlock(root.resurrected_holder, mc).set(None);
    });

    // Mark to `Marked` -> both `a` and `b` are `WhiteWeak`!
    let marked = arena.finish_marking().unwrap();
    marked.finalize(|fc, root| {
        assert!(root.weak_resurrect.is_dead(fc));
        assert!(root.weak_die.is_dead(fc));
        // Resurrect `a` and store it back into the root!
        let a = root.weak_resurrect.resurrect(fc).expect("a should resurrect");
        Gc::unlock(root.resurrected_holder, fc).set(Some(a));
    });

    // Now finish marking (re-marks resurrected `a` as Black!) and enter Sweep.
    arena.finish_marking().unwrap().start_sweeping();
    assert_eq!(arena.collection_phase(), CollectionPhase::Sweeping);

    arena.mutate(|mc, root| {
        let up_a = root.weak_resurrect.upgrade(mc).expect("resurrected object must upgrade in Sweep");
        assert_eq!(*up_a, 42);
        assert!(root.weak_die.upgrade(mc).is_none(), "unresurrected object must be rejected in Sweep");
    });

    arena.finish_cycle();
}

/// 4. Allocation during `Phase::Sweep`: objects allocated after `Mark -> Sweep` are `White` (NOT
/// `WhiteWeak`) and MUST upgrade cleanly during the rest of `Phase::Sweep` and subsequent cycles.
#[test]
fn allocation_during_sweep_upgrades_cleanly() {
    #[derive(Collect)]
    #[collect(no_drop)]
    struct Root<'gc> {
        dead_weak: GcWeak<'gc, u64>,
        sweep_allocs: Vec<GcWeak<'gc, u64>>,
        sweep_strong: Vec<Gc<'gc, u64>>,
    }

    let mut arena = Arena::<Rootable![Root<'_>]>::new(|mc| {
        let doomed = Gc::new(mc, 7);
        Root {
            dead_weak: Gc::downgrade(doomed),
            sweep_allocs: Vec::new(),
            sweep_strong: Vec::new(),
        }
    });

    arena.finish_marking().unwrap().start_sweeping();
    assert_eq!(arena.collection_phase(), CollectionPhase::Sweeping);

    // Allocate new objects (both strongly held and weak-only!) right in the middle of Sweep!
    arena.mutate_root(|mc, root| {
        assert!(root.dead_weak.upgrade(mc).is_none());
        for i in 0..50u64 {
            let g = Gc::new(mc, 500 + i);
            root.sweep_allocs.push(Gc::downgrade(g));
            if i % 2 == 0 {
                root.sweep_strong.push(g);
            }
        }
        // ALL newly allocated objects during Sweep must upgrade immediately (even weak-only ones,
        // matching stock gc-arena where sweep-time allocations start White and are not swept this cycle!).
        for (i, w) in root.sweep_allocs.iter().enumerate() {
            let up = w.upgrade(mc).expect("sweep-allocated object must upgrade during current Sweep");
            assert_eq!(*up, 500 + i as u64);
        }
    });

    arena.finish_cycle();
    // Next cycle: the odd sweep-allocated weak-only objects must now be rejected in Sweep,
    // while the even strongly-held ones must still upgrade!
    arena.finish_marking().unwrap().start_sweeping();
    arena.mutate(|mc, root| {
        for (i, w) in root.sweep_allocs.iter().enumerate() {
            let up = w.upgrade(mc);
            if i % 2 == 0 {
                assert_eq!(*up.expect("strong survives"), 500 + i as u64);
            } else {
                assert!(up.is_none(), "weak-only sweep-alloc dies on next cycle");
            }
        }
    });
    arena.finish_cycle();
}
