#![cfg(feature = "color-bitmap")]

use std::{cell::RefCell, collections::HashSet, rc::Rc};

use gc_arena::{
    Arena, Collect, Gc, GcWeak, Rootable, arena::CollectionPhase, collect::Trace, lock::RefLock,
};

/// What the index is made of, from the outside: a header lies right before its value.
fn header_addr<T>(gc: Gc<'_, T>) -> usize {
    Gc::as_ptr(gc) as usize - 2 * size_of::<usize>()
}

macro_rules! leaf {
    ($(#[$m:meta])* $name:ident($t:ty)) => {
        $(#[$m])*
        #[allow(dead_code)]
        struct $name($t);
        unsafe impl<'gc> Collect<'gc> for $name {
            const NEEDS_TRACE: bool = false;
            fn trace<C: Trace<'gc>>(&self, _cc: &mut C) {}
        }
    };
}
leaf!(Zero(()));
leaf!(One(u8));
leaf!(Three([u8; 3]));
leaf!(Four(u32));
leaf!(Eight(u64));
leaf!(#[repr(align(16))] Align16(u8));
leaf!(#[repr(align(32))] Align32([u8; 40]));
leaf!(#[repr(align(4096))] Align4096(u8));
leaf!(Large([u8; 100_000]));

#[derive(Collect)]
#[collect(no_drop)]
struct Mixed<'gc> {
    zero: Vec<Gc<'gc, Zero>>,
    one: Vec<Gc<'gc, One>>,
    three: Vec<Gc<'gc, Three>>,
    four: Vec<Gc<'gc, Four>>,
    eight: Vec<Gc<'gc, Eight>>,
    a16: Vec<Gc<'gc, Align16>>,
    a32: Vec<Gc<'gc, Align32>>,
    a4096: Vec<Gc<'gc, Align4096>>,
    large: Vec<Gc<'gc, Large>>,
}

fn mixed_arena() -> Arena<Rootable![Mixed<'_>]> {
    Arena::new(|_mc| Mixed {
        zero: vec![], one: vec![], three: vec![], four: vec![], eight: vec![], a16: vec![], a32: vec![], a4096: vec![], large: vec![],
    })
}

#[test]
fn neighbors_of_every_size_and_alignment_have_their_own_entry() {
    let mut arena = mixed_arena();
    let mut addrs = arena.mutate_root(|mc, root| {
        let mut addrs = Vec::new();
        macro_rules! add {
            ($field:ident, $value:expr) => {{
                let gc = Gc::new(mc, $value);
                addrs.push(header_addr(gc));
                root.$field.push(gc);
            }};
        }
        for i in 0..3000u32 {
            add!(zero, Zero(()));
            add!(one, One(i as u8));
            add!(three, Three([i as u8; 3]));
            add!(four, Four(i));
            add!(eight, Eight(u64::from(i)));
            add!(a16, Align16(i as u8));
            add!(a32, Align32([i as u8; 40]));
            if i % 100 == 0 {
                add!(a4096, Align4096(i as u8));
                add!(large, Large([i as u8; 100_000]));
            }
        }
        addrs
    });
    let n = addrs.len();
    assert_eq!(addrs.iter().map(|a| a >> 3).collect::<HashSet<_>>().len(), n, "one entry each");
    addrs.sort_unstable();
    assert!(addrs.windows(2).all(|w| w[1] - w[0] >= 8), "headers are 8 bytes apart or more");

    let s = arena.color_bitmap_stats();
    assert_eq!((s.header_size, s.header_align), (2 * size_of::<usize>(), align_of::<usize>()), "the stock header");
    assert_eq!((s.granularity_bytes, s.chunk_bytes, s.block_bytes), (8, 65536, 2048));
    assert_eq!((s.collisions, s.alloc_count, s.free_count), (0, n as u64, 0));
    assert_eq!((s.min_gc_addr, s.max_gc_addr), (addrs[0], addrs[n - 1]));
    let chunks = addrs.iter().map(|a| a >> 16).collect::<HashSet<_>>().len();
    assert_eq!(s.active_chunks, chunks, "a block for every chunk with an object, and for no other");
    assert_eq!(s.blocks_len_bytes, chunks * 2048);

    // Two neighbors never share a fate: keep every third object of each kind, then check values.
    arena.mutate_root(|_mc, root| {
        macro_rules! thin {
            ($($field:ident)*) => {$({ let mut i = 0; root.$field.retain(|_| { i += 1; i % 3 == 1 }); })*};
        }
        thin!(zero one three four eight a16 a32 a4096 large);
    });
    arena.finish_cycle();
    let kept = arena.mutate(|_mc, root| {
        assert!(root.one.iter().enumerate().all(|(i, g)| g.0 == (3 * i) as u8));
        assert!(root.three.iter().enumerate().all(|(i, g)| g.0 == [(3 * i) as u8; 3]));
        assert!(root.four.iter().enumerate().all(|(i, g)| g.0 == 3 * i as u32));
        assert!(root.eight.iter().enumerate().all(|(i, g)| g.0 == 3 * i as u64));
        assert!(root.a16.iter().enumerate().all(|(i, g)| g.0 == (3 * i) as u8 && Gc::as_ptr(*g) as usize % 16 == 0));
        assert!(root.a32.iter().enumerate().all(|(i, g)| g.0 == [(3 * i) as u8; 40] && Gc::as_ptr(*g) as usize % 32 == 0));
        assert!(root.a4096.iter().all(|g| Gc::as_ptr(*g) as usize % 4096 == 0));
        root.zero.len() + root.one.len() + root.three.len() + root.four.len() + root.eight.len()
            + root.a16.len() + root.a32.len() + root.a4096.len() + root.large.len()
    });
    let s = arena.color_bitmap_stats();
    assert_eq!((s.total_gc_count, s.free_count, s.collisions), (kept, (n - kept) as u64, 0));
}

#[test]
fn a_reused_address_starts_white() {
    #[derive(Collect)]
    #[collect(no_drop)]
    struct Root<'gc> {
        items: Vec<Gc<'gc, u64>>,
    }
    let mut arena = Arena::<Rootable![Root<'_>]>::new(|_mc| Root { items: vec![] });
    let mut seen = HashSet::new();
    let mut reused = 0;
    for round in 0..20u64 {
        arena.mutate_root(|mc, root| {
            root.items.clear();
            for i in 0..2000 {
                let gc = Gc::new(mc, round * 10_000 + i);
                reused += usize::from(!seen.insert(header_addr(gc)));
                root.items.push(gc);
            }
        });
        // marks the new objects black and, on the way, frees those of the round before
        arena.finish_cycle();
        let s = arena.color_bitmap_stats();
        assert_eq!((s.collisions, s.total_gc_count), (0, 2000));
        arena.mutate(|_mc, root| {
            assert!(root.items.iter().enumerate().all(|(i, g)| **g == round * 10_000 + i as u64));
        });
    }
    assert!(reused > 0, "the allocator gave back at least one address, so that reuse was tested");
}

#[test]
fn freed_while_marking_is_not_seen_as_marked_later() {
    // An object freed in one cycle and one put at the same address during the *mark* phase of the
    // next: if the entry had kept a color, the new object would not be traced and its child freed.
    #[derive(Collect)]
    #[collect(no_drop)]
    struct Node<'gc> {
        id: u64,
        child: Option<Gc<'gc, u64>>,
    }
    #[derive(Collect)]
    #[collect(no_drop)]
    struct Root<'gc> {
        nodes: Gc<'gc, RefLock<Vec<Gc<'gc, Node<'gc>>>>>,
    }
    let mut arena = Arena::<Rootable![Root<'_>]>::new(|mc| Root { nodes: Gc::new(mc, RefLock::new(vec![])) });
    for round in 0..30u64 {
        arena.mutate(|mc, root| {
            root.nodes.borrow_mut(mc).clear();
        });
        arena.finish_cycle();
        assert!(arena.finish_marking().is_some());
        // still in the mark phase: the root object is black, so this goes through the write barrier
        arena.mutate(|mc, root| {
            let mut nodes = root.nodes.borrow_mut(mc);
            for i in 0..500 {
                let child = Gc::new(mc, round * 1000 + i);
                nodes.push(Gc::new(mc, Node { id: i, child: Some(child) }));
            }
        });
        arena.finish_cycle();
        arena.mutate(|_mc, root| {
            for (i, n) in root.nodes.borrow().iter().enumerate() {
                assert_eq!((n.id, *n.child.unwrap()), (i as u64, round * 1000 + i as u64));
            }
        });
        let s = arena.color_bitmap_stats();
        assert_eq!((s.collisions, s.total_gc_count), (0, 1001));
    }
}

/// Notes when it is dropped.
struct Noted(usize, Rc<RefCell<Vec<usize>>>);
impl Drop for Noted {
    fn drop(&mut self) {
        self.1.borrow_mut().push(self.0);
    }
}
unsafe impl<'gc> Collect<'gc> for Noted {
    const NEEDS_TRACE: bool = false;
    fn trace<C: Trace<'gc>>(&self, _cc: &mut C) {}
}

#[derive(Collect)]
#[collect(no_drop)]
struct NotedRoot<'gc> {
    strong: Vec<Gc<'gc, Noted>>,
    weak: Vec<GcWeak<'gc, Noted>>,
}

fn noted_arena(count: usize) -> (Arena<Rootable![NotedRoot<'_>]>, Rc<RefCell<Vec<usize>>>) {
    let dropped = Rc::new(RefCell::new(Vec::new()));
    let mut arena = Arena::<Rootable![NotedRoot<'_>]>::new(|_mc| NotedRoot { strong: vec![], weak: vec![] });
    arena.mutate_root(|mc, root| {
        for i in 0..count {
            let gc = Gc::new(mc, Noted(i, dropped.clone()));
            root.weak.push(Gc::downgrade(gc));
            root.strong.push(gc);
        }
    });
    (arena, dropped)
}

#[test]
fn weak_only_objects_drop_their_value_and_are_freed_later() {
    let (mut arena, dropped) = noted_arena(10);
    arena.finish_cycle();
    assert!(dropped.borrow().is_empty());
    arena.mutate_root(|_mc, root| {
        root.strong.drain(0..5);
    });
    arena.finish_marking().unwrap().finalize(|fc, root| {
        for (i, w) in root.weak.iter().enumerate() {
            assert_eq!(w.is_dead(fc), i < 5);
        }
    });
    arena.finish_marking().unwrap().start_sweeping();
    arena.mutate(|mc, root| {
        for (i, w) in root.weak.iter().enumerate() {
            assert_eq!(w.upgrade(mc).is_some(), i >= 5, "no upgrade while the sweep may drop it");
        }
    });
    arena.finish_cycle();
    // newest first, the order of the stock list
    assert_eq!(*dropped.borrow(), [4, 3, 2, 1, 0]);
    let s = arena.color_bitmap_stats();
    assert_eq!((s.weak_only_drops, s.free_count, s.total_gc_count), (5, 0, 10));
    arena.mutate(|mc, root| {
        for w in &root.weak[..5] {
            assert!(w.is_dropped() && w.upgrade(mc).is_none());
        }
    });
    arena.mutate_root(|_mc, root| {
        root.weak.drain(0..5);
    });
    arena.finish_cycle();
    assert_eq!(*dropped.borrow(), [4, 3, 2, 1, 0], "not dropped twice");
    let s = arena.color_bitmap_stats();
    assert_eq!((s.free_count, s.total_gc_count, s.collisions), (5, 5, 0));
}

#[test]
fn resurrected_objects_and_their_children_survive_the_sweep() {
    #[derive(Collect)]
    #[collect(no_drop)]
    struct Node<'gc> {
        id: u32,
        child: Option<Gc<'gc, Node<'gc>>>,
    }
    #[derive(Collect)]
    #[collect(no_drop)]
    struct Root<'gc> {
        slot: Gc<'gc, RefLock<Option<Gc<'gc, Node<'gc>>>>>,
        weak: Vec<GcWeak<'gc, Node<'gc>>>,
    }
    let mut arena = Arena::<Rootable![Root<'_>]>::new(|mc| {
        let mut weak = vec![];
        for id in [10, 20] {
            let inner = Gc::new(mc, Node { id: id + 1, child: None });
            weak.push(Gc::downgrade(Gc::new(mc, Node { id, child: Some(inner) })));
        }
        Root { slot: Gc::new(mc, RefLock::new(None)), weak }
    });
    arena.finish_marking().unwrap().finalize(|fc, root| {
        assert!(root.weak.iter().all(|w| w.is_dead(fc)));
        let saved = root.weak[0].resurrect(fc).expect("not dropped yet");
        assert!(!root.weak[0].is_dead(fc), "gray now");
        *root.slot.borrow_mut(fc) = Some(saved);
    });
    arena.finish_cycle();
    arena.mutate(|mc, root| {
        let saved = root.slot.borrow().unwrap();
        assert_eq!((saved.id, saved.child.unwrap().id), (10, 11));
        assert!(root.weak[0].upgrade(mc).is_some());
        assert!(root.weak[1].is_dropped(), "the other one was not saved");
    });
    let s = arena.color_bitmap_stats();
    // slot, 10, 11, and the memory of 20 for its weak pointer
    assert_eq!((s.total_gc_count, s.weak_only_drops, s.collisions), (4, 1, 0));
}

#[test]
fn objects_made_during_the_sweep_and_behind_barriers_survive() {
    #[derive(Collect)]
    #[collect(no_drop)]
    struct Root<'gc> {
        backward: Gc<'gc, RefLock<Vec<Gc<'gc, u32>>>>,
        forward: Gc<'gc, RefLock<Option<Gc<'gc, u32>>>>,
        during_sweep: Vec<Gc<'gc, u32>>,
        garbage: Vec<Gc<'gc, u32>>,
    }
    let mut arena = Arena::<Rootable![Root<'_>]>::new(|mc| Root {
        backward: Gc::new(mc, RefLock::new(vec![])),
        forward: Gc::new(mc, RefLock::new(None)),
        during_sweep: vec![],
        garbage: (0..400).map(|i| Gc::new(mc, i)).collect(),
    });
    arena.finish_cycle();
    arena.mutate_root(|_mc, root| root.garbage.clear());
    assert!(arena.finish_marking().is_some());
    arena.mutate(|mc, root| {
        // backward: the black parent goes gray again and is traced once more
        for i in 0..40 {
            root.backward.borrow_mut(mc).push(Gc::new(mc, i));
        }
        // forward: the white child is marked at once, the parent stays black
        let child = Gc::new(mc, 777);
        mc.forward_barrier(Some(Gc::erase(root.forward)), Gc::erase(child));
        unsafe { *root.forward.as_ref_cell().borrow_mut() = Some(child) };
    });
    arena.finish_marking().unwrap().start_sweeping();
    assert_eq!(arena.collection_phase(), CollectionPhase::Sweeping);
    arena.mutate_root(|mc, root| root.during_sweep.extend((0..200).map(|i| Gc::new(mc, 5000 + i))));
    arena.finish_cycle();
    assert_eq!(arena.color_bitmap_stats().total_gc_count, 2 + 40 + 1 + 200, "the garbage went, nothing else");
    for _ in 0..2 {
        arena.mutate(|_mc, root| {
            assert!(root.backward.borrow().iter().enumerate().all(|(i, g)| **g == i as u32));
            assert_eq!(*root.forward.borrow().unwrap(), 777);
            assert!(root.during_sweep.iter().enumerate().all(|(i, g)| **g == 5000 + i as u32));
        });
        arena.finish_cycle();
    }
    let s = arena.color_bitmap_stats();
    assert_eq!((s.total_gc_count, s.free_count, s.collisions), (243, 400, 0));
}

#[test]
fn arenas_do_not_see_each_others_colors() {
    let (mut a, dropped_a) = noted_arena(300);
    let (mut b, dropped_b) = noted_arena(300);
    // objects of both in the same chunks
    a.mutate_root(|mc, root| root.strong.extend((300..600).map(|i| Gc::new(mc, Noted(i, dropped_a.clone())))));
    b.mutate_root(|mc, root| root.strong.extend((300..600).map(|i| Gc::new(mc, Noted(i, dropped_b.clone())))));
    assert!(a.finish_marking().is_some());
    // `a` is fully marked; a whole cycle of `b` in between must not change that
    b.mutate_root(|_mc, root| root.strong.truncate(100));
    b.finish_cycle();
    assert_eq!(dropped_b.borrow().len(), 500);
    a.finish_cycle();
    assert!(dropped_a.borrow().is_empty());
    let (sa, sb) = (a.color_bitmap_stats(), b.color_bitmap_stats());
    assert_eq!((sa.total_gc_count, sa.free_count, sa.collisions), (600, 0, 0));
    // 300 of the 500 had no weak pointer; the memory of the other 200 waits for theirs
    assert_eq!((sb.total_gc_count, sb.free_count, sb.weak_only_drops, sb.collisions), (300, 300, 200, 0));
    drop(b);
    a.finish_cycle();
    a.mutate(|_mc, root| assert!(root.strong.iter().enumerate().all(|(i, g)| g.0 == i)));
    drop(a);
    assert_eq!(dropped_a.borrow().len(), 600);
}

#[test]
fn blocks_follow_the_objects_and_not_the_other_memory() {
    #[derive(Collect)]
    #[collect(no_drop)]
    struct Root<'gc> {
        items: Vec<Gc<'gc, Large>>,
        #[collect(require_static)]
        buffers: Vec<Vec<u8>>,
    }
    let mut arena = Arena::<Rootable![Root<'_>]>::new(|_mc| Root { items: vec![], buffers: vec![] });
    let mut chunks = HashSet::new();
    for i in 0..60usize {
        arena.mutate_root(|mc, root| {
            root.buffers.push(vec![i as u8; 1 << 20]);
            let gc = Gc::new(mc, Large([i as u8; 100_000]));
            chunks.insert(header_addr(gc) >> 16);
            root.items.push(gc);
        });
        let s = arena.color_bitmap_stats();
        assert_eq!(s.active_chunks, chunks.len());
        assert_eq!(s.total_committed_bytes, s.dir_bytes_committed + s.active_chunks * s.block_bytes);
        assert!(s.total_reserved_bytes >= s.total_committed_bytes);
    }
    let s = arena.color_bitmap_stats();
    assert!(s.active_chunks <= 60 && s.blocks_grows >= 1);
    arena.finish_cycle();
    // empty chunks keep their (white) blocks
    arena.mutate_root(|_mc, root| root.items.clear());
    arena.finish_cycle();
    let after = arena.color_bitmap_stats();
    assert_eq!((after.active_chunks, after.total_gc_count, after.collisions), (s.active_chunks, 0, 0));
}

#[test]
fn teardown_in_every_phase_drops_each_value_once() {
    for phase in 0..4 {
        let (mut arena, dropped) = noted_arena(50);
        arena.mutate_root(|_mc, root| {
            root.strong.drain(0..10);
        });
        match phase {
            0 => {}
            1 => assert!(arena.finish_marking().is_some()),
            2 => arena.finish_marking().unwrap().start_sweeping(),
            _ => arena.finish_cycle(),
        }
        assert_eq!(dropped.borrow().len(), if phase == 3 { 10 } else { 0 });
        drop(arena);
        let mut all = dropped.borrow().clone();
        all.sort_unstable();
        assert_eq!(all, (0..50).collect::<Vec<_>>());
    }
}

#[test]
#[cfg(panic = "unwind")]
fn a_panic_in_a_destructor_does_not_stop_the_teardown() {
    struct Bomb(bool, Rc<RefCell<u32>>);
    impl Drop for Bomb {
        fn drop(&mut self) {
            *self.1.borrow_mut() += 1;
            if self.0 {
                panic!("bomb");
            }
        }
    }
    unsafe impl<'gc> Collect<'gc> for Bomb {
        const NEEDS_TRACE: bool = false;
        fn trace<C: Trace<'gc>>(&self, _cc: &mut C) {}
    }
    #[derive(Collect)]
    #[collect(no_drop)]
    struct Root<'gc> {
        items: Vec<Gc<'gc, Bomb>>,
    }
    let count = Rc::new(RefCell::new(0));
    let arena = Arena::<Rootable![Root<'_>]>::new(|mc| Root {
        items: (0..20).map(|i| Gc::new(mc, Bomb(i == 12, count.clone()))).collect(),
    });
    assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(arena))).is_err());
    assert_eq!(*count.borrow(), 20);
}

#[test]
fn the_last_statistics_are_those_of_the_last_collection() {
    let (mut arena, _dropped) = noted_arena(7);
    arena.finish_cycle();
    let (last, own) = (gc_arena::last_color_bitmap_stats(), arena.color_bitmap_stats());
    assert_eq!((last.alloc_count, last.total_gc_count, last.blocks_addr), (7, 7, own.blocks_addr));
}

#[test]
fn colors_survive_growth_of_the_tables_while_marking_and_sweeping() {
    #[derive(Collect)]
    #[collect(no_drop)]
    struct Root<'gc> {
        kept: Vec<Gc<'gc, u64>>,
        weak: Vec<GcWeak<'gc, u64>>,
        late: Gc<'gc, RefLock<Vec<Gc<'gc, Large>>>>,
        gray: Gc<'gc, RefLock<Vec<Gc<'gc, u64>>>>,
    }
    let mut arena = Arena::<Rootable![Root<'_>]>::new(|mc| Root {
        kept: (0..3000).map(|i| Gc::new(mc, i)).collect(),
        weak: (0..3000).map(|i| Gc::downgrade(Gc::new(mc, 10_000 + i))).collect(),
        late: Gc::new(mc, RefLock::new(vec![])),
        gray: Gc::new(mc, RefLock::new(vec![])),
    });
    let grow = |arena: &Arena<Rootable![Root<'_>]>, tag: u8| {
        let before = arena.color_bitmap_stats();
        arena.mutate(|mc, root| {
            for _ in 0..400 {
                root.late.borrow_mut(mc).push(Gc::new(mc, Large([tag; 100_000])));
            }
        });
        let after = arena.color_bitmap_stats();
        assert!(after.blocks_grows > before.blocks_grows, "the blocks were moved");
        assert!(after.active_chunks > before.active_chunks + 100);
    };
    assert!(arena.finish_marking().is_some());
    // now `kept` is black, the weak objects are "white, weakly reached", and the barrier makes two gray
    arena.mutate(|mc, root| {
        for i in 0..100 {
            root.gray.borrow_mut(mc).push(Gc::new(mc, 20_000 + i));
        }
    });
    grow(&arena, 1);
    arena.finish_marking().unwrap().finalize(|fc, root| {
        assert!(root.weak.iter().all(|w| w.is_dead(fc)), "still white");
        assert!(root.kept.iter().all(|g| !Gc::is_dead(fc, *g)), "still black");
    });
    arena.finish_marking().unwrap().start_sweeping();
    grow(&arena, 2);
    assert_eq!(arena.collection_phase(), CollectionPhase::Sweeping);
    arena.finish_cycle();
    let check = |arena: &Arena<Rootable![Root<'_>]>, chunks_of: usize| {
        arena.mutate(|_mc, root| {
            assert!(root.kept.iter().enumerate().all(|(i, g)| **g == i as u64));
            assert!(root.weak.iter().all(|w| w.is_dropped()));
            assert!(root.gray.borrow().iter().enumerate().all(|(i, g)| **g == 20_000 + i as u64));
            assert_eq!(root.late.borrow().len(), chunks_of);
            assert!(root.late.borrow().iter().enumerate().all(|(i, g)| g.0 == [1 + (i / 400) as u8; 100_000]));
        });
        let s = arena.color_bitmap_stats();
        assert_eq!((s.collisions, s.total_gc_count), (0, 3000 + 3000 + 2 + 100 + chunks_of), "the memory of the weak ones stays");
    };
    check(&arena, 800);
    arena.finish_cycle();
    check(&arena, 800);
}

#[test]
#[cfg(panic = "unwind")]
fn a_destructor_that_panics_during_a_sweep_leaves_the_arena_usable() {
    struct Bomb(bool, Rc<RefCell<usize>>);
    impl Drop for Bomb {
        fn drop(&mut self) {
            *self.1.borrow_mut() += 1;
            assert!(!self.0, "bomb");
        }
    }
    unsafe impl<'gc> Collect<'gc> for Bomb {
        const NEEDS_TRACE: bool = false;
        fn trace<C: Trace<'gc>>(&self, _cc: &mut C) {}
    }
    #[derive(Collect)]
    #[collect(no_drop)]
    struct Root<'gc> {
        items: Vec<Gc<'gc, Bomb>>,
        weak: Vec<GcWeak<'gc, Bomb>>,
    }
    for weakly_held in [false, true] {
        let dropped = Rc::new(RefCell::new(0));
        let mut arena = Arena::<Rootable![Root<'_>]>::new(|mc| Root {
            items: vec![],
            weak: (0..100).map(|i| Gc::downgrade(Gc::new(mc, Bomb(i == 50, dropped.clone())))).collect(),
        });
        if !weakly_held {
            arena.mutate_root(|_mc, root| root.weak.clear());
        }
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| arena.finish_cycle()));
        assert!(result.is_err());
        for _ in 0..3 {
            arena.mutate_root(|mc, root| root.items = (0..500).map(|_| Gc::new(mc, Bomb(false, dropped.clone()))).collect());
            arena.finish_cycle();
            assert_eq!(arena.color_bitmap_stats().collisions, 0);
        }
        drop(arena);
        assert_eq!(*dropped.borrow(), 100 + 3 * 500, "every value was dropped exactly once");
    }
}
