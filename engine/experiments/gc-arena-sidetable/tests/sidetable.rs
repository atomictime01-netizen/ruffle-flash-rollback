#![cfg(feature = "sidetable")]

use std::cell::RefCell;
use std::rc::Rc;

use gc_arena::{Arena, Collect, Gc, GcWeak, Rootable, lock::RefLock};

#[derive(Collect)]
#[collect(no_drop)]
struct Node<'gc> {
    id: usize,
    child: RefLock<Option<Gc<'gc, Node<'gc>>>>,
}

#[test]
fn sidetable_growth_and_freelist_recycling() {
    #[derive(Collect)]
    #[collect(no_drop)]
    struct Root<'gc> {
        items: Vec<Gc<'gc, u64>>,
    }

    let mut arena = Arena::<Rootable![Root<'_>]>::new(|_mc| Root {
        items: Vec::new(),
    });

    // Wave 1: allocate 2000 objects -> forces multiple colors & links growths
    arena.mutate_root(|mc, root| {
        for i in 0..2000u64 {
            root.items.push(Gc::new(mc, i));
        }
    });
    arena.finish_cycle();
    let s1 = arena.sidetable_stats();
    assert_eq!(s1.header_size, core::mem::size_of::<usize>() * 2);
    assert_eq!(s1.live_slots, 2000);
    assert_eq!(s1.total_gc_count, 2000);
    assert_eq!(s1.free_list_len, 0);
    assert!(s1.colors_grows > 0 && s1.links_grows > 0);
    assert_eq!(s1.live_slots as usize + s1.free_list_len as usize, s1.links_len);

    // Drop half -> sweep frees 1000 slots into free list
    arena.mutate_root(|_mc, root| {
        root.items.truncate(1000);
    });
    arena.finish_cycle();
    let s2 = arena.sidetable_stats();
    assert_eq!(s2.live_slots, 1000);
    assert_eq!(s2.total_gc_count, 1000);
    assert_eq!(s2.free_list_len, 1000);
    assert_eq!(s2.total_frees, 1000);

    // Wave 2: allocate 1500 objects -> must reuse all 1000 freed slots and grow by 500
    arena.mutate_root(|mc, root| {
        for i in 0..1500u64 {
            root.items.push(Gc::new(mc, 10_000 + i));
        }
    });
    arena.finish_cycle();
    let s3 = arena.sidetable_stats();
    assert_eq!(s3.live_slots, 2500);
    assert_eq!(s3.total_gc_count, 2500);
    assert_eq!(s3.reused_slots, 1000);
    assert_eq!(s3.free_list_len, 0);
    assert_eq!(s3.links_len, 2500);
    assert_eq!(s3.live_slots as usize + s3.free_list_len as usize, s3.links_len);
}

#[test]
fn sidetable_weak_only_objects_drop_and_later_recycle() {
    struct DropTrack(usize, Rc<RefCell<Vec<usize>>>);
    impl Drop for DropTrack {
        fn drop(&mut self) {
            self.1.borrow_mut().push(self.0);
        }
    }
    unsafe impl<'gc> Collect<'gc> for DropTrack {
        const NEEDS_TRACE: bool = false;
        fn trace<C: gc_arena::collect::Trace<'gc>>(&self, _cc: &mut C) {}
    }

    #[derive(Collect)]
    #[collect(no_drop)]
    struct Root<'gc> {
        strong: Vec<Gc<'gc, DropTrack>>,
        weak: Vec<GcWeak<'gc, DropTrack>>,
    }

    let dropped = Rc::new(RefCell::new(Vec::new()));
    let mut arena = Arena::<Rootable![Root<'_>]>::new(|_mc| Root {
        strong: Vec::new(),
        weak: Vec::new(),
    });

    arena.mutate_root(|mc, root| {
        for i in 0..10 {
            let g = Gc::new(mc, DropTrack(i, dropped.clone()));
            root.weak.push(Gc::downgrade(g));
            root.strong.push(g);
        }
    });
    arena.finish_cycle();
    assert!(dropped.borrow().is_empty());

    // Drop strong refs to 0..5 while keeping weak refs alive -> WhiteWeak path!
    arena.mutate_root(|_mc, root| {
        root.strong.drain(0..5);
    });

    // Mark to Marked, start sweeping, verify WhiteWeak cannot upgrade during Sweep!
    let marked = arena.finish_marking().expect("marked");
    marked.finalize(|fc, root| {
        for i in 0..5 {
            assert!(root.weak[i].is_dead(fc));
        }
        for i in 5..10 {
            assert!(!root.weak[i].is_dead(fc));
        }
    });
    arena.finish_marking().unwrap().start_sweeping();
    arena.mutate(|mc, root| {
        for i in 0..5 {
            assert!(root.weak[i].upgrade(mc).is_none(), "WhiteWeak must not upgrade during Sweep");
        }
        for i in 5..10 {
            assert!(root.weak[i].upgrade(mc).is_some());
        }
    });
    arena.finish_cycle();

    // Inner values 0..5 dropped in LIFO order (4,3,2,1,0), slots still retained while weak refs exist!
    assert_eq!(*dropped.borrow(), vec![4, 3, 2, 1, 0]);
    let s_after_weak_drop = arena.sidetable_stats();
    assert_eq!(s_after_weak_drop.weak_only_drops, 5);
    assert_eq!(s_after_weak_drop.live_slots, 10); // allocations stay alive for weak refs
    assert_eq!(s_after_weak_drop.free_list_len, 0);
    arena.mutate(|mc, root| {
        for i in 0..5 {
            assert!(root.weak[i].is_dropped());
            assert!(root.weak[i].upgrade(mc).is_none());
        }
    });

    // Now drop the dead weak refs -> next cycle must dealloc & recycle those 5 slots without double-drop!
    arena.mutate_root(|_mc, root| {
        root.weak.drain(0..5);
    });
    arena.finish_cycle();
    assert_eq!(*dropped.borrow(), vec![4, 3, 2, 1, 0]); // no double drop!
    let s_final = arena.sidetable_stats();
    assert_eq!(s_final.live_slots, 5);
    assert_eq!(s_final.free_list_len, 5);
    assert_eq!(s_final.total_frees, 5);
}

#[test]
fn sidetable_alloc_during_sweep_barriers_and_resurrection() {
    #[derive(Collect)]
    #[collect(no_drop)]
    struct Root<'gc> {
        head: Gc<'gc, RefLock<Option<Gc<'gc, Node<'gc>>>>>,
        weak: Option<GcWeak<'gc, Node<'gc>>>,
        sweep_allocs: Vec<Gc<'gc, u32>>,
    }

    let mut arena = Arena::<Rootable![Root<'_>]>::new(|mc| Root {
        head: Gc::new(mc, RefLock::new(None)),
        weak: None,
        sweep_allocs: Vec::new(),
    });

    arena.mutate_root(|mc, root| {
        let n1 = Gc::new(mc, Node { id: 1, child: RefLock::new(None) });
        let n2 = Gc::new(mc, Node { id: 2, child: RefLock::new(Some(n1)) });
        root.weak = Some(Gc::downgrade(n2));
        *root.head.borrow_mut(mc) = None; // only weak ref to n2->n1
    });

    // Resurrect n2 during finalization -> both n2 and n1 must survive!
    arena.finish_marking().unwrap().finalize(|fc, root| {
        let w = root.weak.unwrap();
        assert!(w.is_dead(fc));
        let resurrected = w.resurrect(fc).expect("resurrect live weak");
        *root.head.borrow_mut(fc) = Some(resurrected);
    });

    // Finish marking again, enter Sweep, allocate multiple objects BEFORE any sweep step
    arena.finish_marking().unwrap().start_sweeping();
    arena.mutate_root(|mc, root| {
        for i in 0..50u32 {
            root.sweep_allocs.push(Gc::new(mc, i));
        }
    });
    arena.finish_cycle();

    // Everything allocated during Sweep AND resurrected n2->n1 must be intact
    arena.mutate(|_mc, root| {
        let n2 = root.head.borrow().unwrap();
        assert_eq!(n2.id, 2);
        assert_eq!(n2.child.borrow().unwrap().id, 1);
        assert_eq!(root.sweep_allocs.len(), 50);
        for (i, g) in root.sweep_allocs.iter().enumerate() {
            assert_eq!(**g, i as u32);
        }
    });
    let st = arena.sidetable_stats();
    assert_eq!(st.live_slots, 53); // head + n1 + n2 + 50 sweep_allocs
    assert_eq!(st.total_gc_count, 53);
}
