use alloc::vec::Vec;
use core::{
    cell::{Cell, UnsafeCell},
    mem,
    ops::{ControlFlow, Deref, DerefMut},
};

use crate::{
    collect::{Collect, Trace},
    gc::Gc,
    gc_weak::GcWeak,
    metrics::Metrics,
    types::{GcColor, GcPtr, Invariant},
};

/// Handle value given by arena callbacks during construction and mutation. Allows allocating new
/// `Gc` pointers and internally mutating values held by `Gc` pointers.
#[repr(transparent)]
pub struct Mutation<'gc> {
    context: Context,
    _invariant: Invariant<'gc>,
}

impl<'gc> Mutation<'gc> {
    #[inline]
    pub fn metrics(&self) -> &Metrics {
        self.context.metrics()
    }

    /// IF we are in the marking phase AND the `parent` pointer is colored black AND the `child` (if
    /// given) is colored white, then change the `parent` color to gray and enqueue it for tracing.
    ///
    /// This operation is known as a "backwards write barrier". Calling this method is one of the
    /// safe ways for the value in the `parent` pointer to use internal mutability to adopt the
    /// `child` pointer without invalidating the color invariant.
    ///
    /// If the `child` parameter is given, then calling this method ensures that the `parent`
    /// pointer may safely adopt the `child` pointer. If no `child` is given, then calling this
    /// method is more general, and it ensures that the `parent` pointer may adopt *any* child
    /// pointer(s) before collection is next triggered.
    #[inline]
    pub fn backward_barrier(&self, parent: Gc<'gc, ()>, child: Option<Gc<'gc, ()>>) {
        self.context
            .backward_barrier(parent.ptr.erase(), child.map(|p| p.ptr.erase()))
    }

    /// A version of [`Mutation::backward_barrier`] that allows adopting a [`GcWeak`] child.
    #[inline]
    pub fn backward_barrier_weak(&self, parent: Gc<'gc, ()>, child: GcWeak<'gc, ()>) {
        self.context
            .backward_barrier_weak(parent.ptr.erase(), child.inner.ptr.erase())
    }

    /// IF we are in the marking phase AND the `parent` pointer (if given) is colored black, AND
    /// the `child` is colored white, then immediately change the `child` to gray and enqueue it
    /// for tracing.
    ///
    /// This operation is known as a "forwards write barrier". Calling this method is one of the
    /// safe ways for the value in the `parent` pointer to use internal mutability to adopt the
    /// `child` pointer without invalidating the color invariant.
    ///
    /// If the `parent` parameter is given, then calling this method ensures that the `parent`
    /// pointer may safely adopt the `child` pointer. If no `parent` is given, then calling this
    /// method is more general, and it ensures that the `child` pointer may be adopted by *any*
    /// parent pointer(s) before collection is next triggered.
    #[inline]
    pub fn forward_barrier(&self, parent: Option<Gc<'gc, ()>>, child: Gc<'gc, ()>) {
        self.context
            .forward_barrier(parent.map(|p| p.ptr.erase()), child.ptr.erase())
    }

    /// A version of [`Mutation::forward_barrier`] that allows adopting a [`GcWeak`] child.
    #[inline]
    pub fn forward_barrier_weak(&self, parent: Option<Gc<'gc, ()>>, child: GcWeak<'gc, ()>) {
        self.context
            .forward_barrier_weak(parent.map(|p| p.ptr.erase()), child.inner.ptr.erase())
    }

    #[inline]
    pub(crate) fn allocate<T: Collect<'gc> + 'gc>(&self, t: T) -> GcPtr<T> {
        self.context.allocate(t)
    }

    #[inline]
    pub(crate) fn upgrade(&self, gc_ptr: GcPtr) -> bool {
        self.context.upgrade(gc_ptr)
    }
}

/// Handle value given to finalization callbacks in `MarkedArena`.
///
/// Derefs to `Mutation<'gc>` to allow for arbitrary mutation, but adds additional powers to examine
/// the state of the fully marked arena.
#[repr(transparent)]
pub struct Finalization<'gc> {
    context: Context,
    _invariant: Invariant<'gc>,
}

impl<'gc> Deref for Finalization<'gc> {
    type Target = Mutation<'gc>;

    fn deref(&self) -> &Self::Target {
        // SAFETY: Finalization and Mutation are #[repr(transparent)]
        unsafe { mem::transmute::<&Self, &Mutation>(&self) }
    }
}

impl<'gc> Finalization<'gc> {
    #[inline]
    pub(crate) fn resurrect(&self, gc_ptr: GcPtr) {
        self.context.resurrect(gc_ptr)
    }

    #[inline]
    pub(crate) fn is_dead(&self, gc_ptr: GcPtr) -> bool {
        self.context.is_dead(gc_ptr)
    }
}

impl<'gc> Trace<'gc> for Context {
    fn trace_gc(&mut self, gc: Gc<'gc, ()>) {
        Context::trace(self, gc.ptr)
    }

    fn trace_gc_weak(&mut self, gc: GcWeak<'gc, ()>) {
        Context::trace_weak(self, gc.inner.ptr)
    }
}

#[derive(Debug, Copy, Clone, Eq, PartialEq)]
pub(crate) enum Phase {
    Mark,
    Sweep,
    Sleep,
    Drop,
}

#[derive(Debug, Copy, Clone, Eq, PartialEq)]
pub(crate) enum RunUntil {
    // Run collection until we reach the stop condition *or* debt is zero.
    PayDebt,
    // Run collection until we reach our stop condition.
    Stop,
}

#[derive(Debug, Copy, Clone, Eq, PartialEq, Ord, PartialOrd)]
pub(crate) enum Stop {
    // Don't proceed past the end of marking, *just* before the sweep phase
    FullyMarked,
    // Don't proceed past the very beginning of the sweep phase
    AtSweep,
    // Stop once we reach the end of the current cycle and are in `Phase::Sleep`.
    FinishCycle,
    // Stop once we have done an entire cycle as a single atomic unit. This is the maximum amount
    // of work that a call to `Context::do_collection` will do, since a full collection as a single
    // atomic unit means that all unreachable values *must* already be freed.
    Full,
}

pub(crate) struct Context {
    metrics: Metrics,
    phase: Phase,
    #[cfg(feature = "tracing")]
    phase_span: tracing::Span,

    // A linked list of all allocated `GcPtr`s.
    #[cfg(not(feature = "sidetable"))]
    all: Cell<Option<GcPtr>>,
    #[cfg(feature = "sidetable")]
    all: Cell<u32>,

    // A copy of the head of `all` at the end of `Phase::Mark`.
    // During `Phase::Sweep`, we free all white allocations on this list.
    // Any allocations created *during* `Phase::Sweep` will be added to `all`,
    // but `sweep` will *not* be updated. This ensures that we keep allocations
    // alive until we've had a chance to trace them.
    #[cfg(not(feature = "sidetable"))]
    sweep: Option<GcPtr>,
    #[cfg(feature = "sidetable")]
    sweep: u32,

    // The most recent black object that we encountered during `Phase::Sweep`.
    // When we free objects, we update this `GcPtr.next` to remove them from
    // the linked list.
    #[cfg(not(feature = "sidetable"))]
    sweep_prev: Cell<Option<GcPtr>>,
    #[cfg(feature = "sidetable")]
    sweep_prev: Cell<u32>,

    #[cfg(feature = "sidetable")]
    side_table: SideTable,

    #[cfg(feature = "color-bitmap")]
    color_bitmap: ColorBitmap,

    /// Does the root needs to be traced?
    /// This should be `true` at the beginning of `Phase::Mark`.
    root_needs_trace: bool,

    /// A queue of gray objects, used during `Phase::Mark`.
    /// This holds traceable objects that have yet to be traced.
    gray: Queue<GcPtr>,

    // A queue of gray objects that became gray as a result
    // of a write barrier.
    gray_again: Queue<GcPtr>,
}

impl Drop for Context {
    fn drop(&mut self) {
        #[cfg(not(feature = "sidetable"))]
        {
            #[cfg(not(feature = "color-bitmap"))]
            type Colors = ();
            #[cfg(feature = "color-bitmap")]
            type Colors = ColorBitmap;

            struct DropAll<'a>(&'a Metrics, Option<GcPtr>, &'a Colors);

            impl<'a> Drop for DropAll<'a> {
                fn drop(&mut self) {
                    if let Some(gc_ptr) = self.1.take() {
                        let mut drop_resume = DropAll(self.0, Some(gc_ptr), self.2);
                        while let Some(mut gc_ptr) = drop_resume.1.take() {
                            let header = gc_ptr.header();
                            drop_resume.1 = header.next();
                            // SAFETY: the context owns its GC'd objects
                            unsafe {
                                if header.is_live() {
                                    gc_ptr.drop_in_place();
                                    self.0.mark_gc_dropped(1);
                                }
                                #[cfg(feature = "color-bitmap")]
                                self.2.unregister(gc_ptr);
                                gc_ptr.dealloc();
                                self.0.mark_gc_freed(1);
                            }
                        }
                    }
                }
            }

            let cx = PhaseGuard::enter(self, Some(Phase::Drop));
            #[cfg(not(feature = "color-bitmap"))]
            let colors = &();
            #[cfg(feature = "color-bitmap")]
            let colors = &cx.color_bitmap;
            DropAll(&cx.metrics, cx.all.get(), colors);
        }

        #[cfg(feature = "sidetable")]
        {
            struct DropAll<'a>(&'a Metrics, &'a SideTable, u32);

            impl<'a> Drop for DropAll<'a> {
                fn drop(&mut self) {
                    if self.2 != NONE_SLOT {
                        let first = self.2;
                        self.2 = NONE_SLOT;
                        let mut drop_resume = DropAll(self.0, self.1, first);
                        while drop_resume.2 != NONE_SLOT {
                            let slot = drop_resume.2;
                            let (mut gc_ptr, next_slot) = drop_resume.1.get_entry(slot);
                            drop_resume.2 = next_slot;
                            let header = gc_ptr.header();
                            // SAFETY: the context owns its GC'd objects
                            unsafe {
                                if header.is_live() {
                                    gc_ptr.drop_in_place();
                                    self.0.mark_gc_dropped(1);
                                }
                                gc_ptr.dealloc();
                                self.0.mark_gc_freed(1);
                            }
                        }
                    }
                }
            }

            let cx = PhaseGuard::enter(self, Some(Phase::Drop));
            DropAll(&cx.metrics, &cx.side_table, cx.all.get());
        }
    }
}

impl Context {
    pub(crate) unsafe fn new() -> Context {
        let metrics = Metrics::new();
        let ctx = Context {
            phase: Phase::Sleep,
            #[cfg(feature = "tracing")]
            phase_span: PhaseGuard::span_for(&metrics, Phase::Sleep),
            metrics: metrics.clone(),
            #[cfg(not(feature = "sidetable"))]
            all: Cell::new(None),
            #[cfg(feature = "sidetable")]
            all: Cell::new(NONE_SLOT),
            #[cfg(not(feature = "sidetable"))]
            sweep: None,
            #[cfg(feature = "sidetable")]
            sweep: NONE_SLOT,
            #[cfg(not(feature = "sidetable"))]
            sweep_prev: Cell::new(None),
            #[cfg(feature = "sidetable")]
            sweep_prev: Cell::new(NONE_SLOT),
            #[cfg(feature = "sidetable")]
            side_table: SideTable::new(),
            #[cfg(feature = "color-bitmap")]
            color_bitmap: ColorBitmap::new(),
            root_needs_trace: true,
            gray: Queue::new(),
            gray_again: Queue::new(),
        };
        #[cfg(any(feature = "sidetable", feature = "color-bitmap"))]
        ctx.publish_stats();
        ctx
    }

    #[cfg(feature = "sidetable")]
    #[inline]
    pub(crate) fn sidetable_stats(&self) -> SideTableStats {
        self.side_table.stats(self.metrics.allocation_debt(), self.metrics.total_gc_count())
    }

    #[cfg(feature = "sidetable")]
    #[inline]
    fn publish_stats(&self) {
        publish_last_sidetable_stats(self.sidetable_stats());
    }

    #[cfg(feature = "color-bitmap")]
    #[inline]
    pub(crate) fn color_bitmap_stats(&self) -> ColorBitmapStats {
        self.color_bitmap
            .stats(self.metrics.allocation_debt(), self.metrics.total_gc_count())
    }

    #[cfg(feature = "color-bitmap")]
    #[inline]
    fn publish_stats(&self) {
        publish_last_color_bitmap_stats(self.color_bitmap_stats());
    }

    #[inline(always)]
    fn color(&self, gc_ptr: GcPtr) -> GcColor {
        #[cfg(not(any(feature = "sidetable", feature = "color-bitmap")))]
        {
            gc_ptr.header().color()
        }
        #[cfg(feature = "color-bitmap")]
        {
            self.color_bitmap.get(gc_ptr)
        }
        #[cfg(feature = "sidetable")]
        {
            self.side_table.get_color(gc_ptr.header().slot())
        }
    }

    #[inline(always)]
    fn set_color(&self, gc_ptr: GcPtr, color: GcColor) {
        #[cfg(not(any(feature = "sidetable", feature = "color-bitmap")))]
        {
            gc_ptr.header().set_color(color);
        }
        #[cfg(feature = "color-bitmap")]
        {
            self.color_bitmap.set(gc_ptr, color);
        }
        #[cfg(feature = "sidetable")]
        {
            self.side_table.set_color(gc_ptr.header().slot(), color);
        }
    }

    #[inline]
    fn is_dead(&self, gc_ptr: GcPtr) -> bool {
        matches!(self.color(gc_ptr), GcColor::White | GcColor::WhiteWeak)
    }

    #[inline]
    pub(crate) unsafe fn mutation_context<'gc>(&self) -> &Mutation<'gc> {
        unsafe { mem::transmute::<&Self, &Mutation>(&self) }
    }

    #[inline]
    pub(crate) unsafe fn finalization_context<'gc>(&self) -> &Finalization<'gc> {
        unsafe { mem::transmute::<&Self, &Finalization>(&self) }
    }

    #[inline]
    pub(crate) fn metrics(&self) -> &Metrics {
        &self.metrics
    }

    #[inline]
    pub(crate) fn root_barrier(&mut self) {
        if self.phase == Phase::Mark {
            self.root_needs_trace = true;
        }
    }

    #[inline]
    pub(crate) fn phase(&self) -> Phase {
        self.phase
    }

    #[inline]
    pub(crate) fn gray_remaining(&self) -> bool {
        !self.gray.is_empty() || !self.gray_again.is_empty() || self.root_needs_trace
    }

    // Do some collection work until either we have achieved our `target` (paying off debt or
    // finishing a full collection) or we have reached the `stop` condition.
    //
    // In order for this to be safe, at the time of call no `Gc` pointers can be live that are not
    // reachable from the given root object.
    //
    // If we are currently in `Phase::Sleep` and have positive debt, this will immediately
    // transition the collector to `Phase::Mark`.
    #[deny(unsafe_op_in_unsafe_fn)]
    pub(crate) unsafe fn do_collection<'gc, R: Collect<'gc> + ?Sized>(
        &mut self,
        root: &R,
        run_until: RunUntil,
        stop: Stop,
    ) {
        let mut cx = PhaseGuard::enter(self, None);

        // On every way out of this function, with the values of that moment.
        #[cfg(feature = "cycle-stats")]
        let _publish = {
            struct Publish(Metrics);
            impl Drop for Publish {
                fn drop(&mut self) {
                    self.0.publish_cycle_stats();
                }
            }
            Publish(cx.metrics.clone())
        };

        if run_until == RunUntil::PayDebt && !(cx.metrics.allocation_debt() > 0.0) {
            #[cfg(any(feature = "sidetable", feature = "color-bitmap"))]
            cx.publish_stats();
            cx.log_progress("GC: paused");
            return;
        }

        let mut has_slept = false;

        loop {
            match cx.phase {
                Phase::Sleep => {
                    has_slept = true;
                    // Immediately enter the mark phase
                    cx.switch(Phase::Mark);
                }
                Phase::Mark => {
                    if cx.mark_one(root).is_break() {
                        if stop <= Stop::FullyMarked {
                            break;
                        } else {
                            // If we have no gray objects left, we enter the sweep phase.
                            #[cfg(feature = "weak-diag")]
                            cx.record_mark_to_sweep_weak();
                            #[cfg(feature = "sidetable-weak-flag")]
                            cx.side_table.publish_sweep_white_weak_flags();
                            cx.switch(Phase::Sweep);

                            // Set `sweep to the current head of our `all` linked list. Any new
                            // allocations during the newly-entered `Phase:Sweep` will update `all`,
                            // but will *not* be reachable from `this.sweep`.
                            cx.sweep = cx.all.get();
                        }
                    }
                }
                Phase::Sweep => {
                    if stop <= Stop::AtSweep {
                        break;
                    } else if cx.sweep_one().is_break() {
                        // Begin a new cycle.
                        //
                        // We reset our debt if we have done an entire collection cycle (marking and
                        // sweeping) as a single atomic unit. This keeps inherited debt from growing
                        // without bound.
                        cx.metrics.finish_cycle(has_slept);
                        #[cfg(feature = "cycle-stats")]
                        Metrics::count_cycle_event(0, 1);
                        cx.root_needs_trace = true;
                        cx.switch(Phase::Sleep);

                        // We treat a stop condition of `Stop::Finish` as special for the purposes
                        // of logging, and log that we finished a cycle.
                        if stop == Stop::FinishCycle {
                            #[cfg(any(feature = "sidetable", feature = "color-bitmap"))]
                            cx.publish_stats();
                            cx.log_progress("GC: finished");
                            return;
                        }

                        // Otherwise we always break if we have performed a full cycle as a single
                        // atomic unit, because there cannot be any more work to do in this case.
                        if has_slept {
                            // We shouldn't be stopping here if the stop condition is something like
                            // `Stop::AtSweep`, but this should be impossible since the only way to
                            // get here is to have gone through the entire cycle.
                            assert!(stop == Stop::Full);
                            break;
                        }
                    }
                }
                Phase::Drop => unreachable!(),
            }

            if run_until == RunUntil::PayDebt && !(cx.metrics.allocation_debt() > 0.0) {
                break;
            }
        }

        #[cfg(any(feature = "sidetable", feature = "color-bitmap"))]
        cx.publish_stats();
        cx.log_progress("GC: yielding...");
    }

    #[inline]
    fn allocate<'gc, T: Collect<'gc>>(&self, t: T) -> GcPtr<T> {
        let gc_ptr = GcPtr::alloc(t);

        let header = gc_ptr.header();
        #[cfg(not(feature = "sidetable"))]
        {
            // Every address on the `all` list has an entry in the bitmap, so make the entry first.
            #[cfg(feature = "color-bitmap")]
            self.color_bitmap.register(gc_ptr.erase());

            header.set_next(self.all.get());
            header.set_live(true);
            header.set_needs_trace(T::NEEDS_TRACE);

            self.all.set(Some(gc_ptr.erase()));
            if self.phase == Phase::Sweep && self.sweep_prev.get().is_none() {
                self.sweep_prev.set(self.all.get());
            }
        }
        #[cfg(feature = "sidetable")]
        {
            let next_all = self.all.get();
            let slot = self.side_table.alloc_slot(gc_ptr.erase(), next_all);
            header.set_slot(slot);
            header.set_live(true);
            header.set_needs_trace(T::NEEDS_TRACE);
            #[cfg(feature = "sidetable-weak-flag")]
            debug_assert!(!header.is_white_weak());

            self.all.set(slot);
            if self.phase == Phase::Sweep && self.sweep_prev.get() == NONE_SLOT {
                self.sweep_prev.set(slot);
            }
        }

        self.metrics.mark_gc_allocated(1);

        gc_ptr
    }

    #[inline]
    fn backward_barrier(&self, parent: GcPtr, child: Option<GcPtr>) {
        // During the marking phase, if we are mutating a black object, we may add a white object to
        // it and invalidate the invariant that black objects may not point to white objects. Turn
        // the black parent object gray to prevent this.
        //
        // NOTE: This also adds the pointer to the gray_again queue even if `header.needs_trace()`
        // is false, but this is not harmful (just wasteful). There's no reason to call a barrier on
        // a pointer that can't adopt other pointers, so we skip the check.
        if self.phase == Phase::Mark
            && self.color(parent) == GcColor::Black
            && child
                .map(|c| matches!(self.color(c), GcColor::White | GcColor::WhiteWeak))
                .unwrap_or(true)
        {
            // Outline the actual barrier code (which is somewhat expensive and won't be executed
            // often) to promote the inlining of the write barrier.
            #[cold]
            fn barrier(this: &Context, parent: GcPtr) {
                this.make_gray_again(parent);
            }
            barrier(&self, parent);
        }
    }

    #[inline]
    fn backward_barrier_weak(&self, parent: GcPtr, child: GcPtr) {
        if self.phase == Phase::Mark
            && self.color(parent) == GcColor::Black
            && self.color(child) == GcColor::White
        {
            // Outline the actual barrier code (which is somewhat expensive and won't be executed
            // often) to promote the inlining of the write barrier.
            #[cold]
            fn barrier(this: &Context, parent: GcPtr) {
                this.make_gray_again(parent);
            }
            barrier(&self, parent);
        }
    }

    #[inline]
    fn forward_barrier(&self, parent: Option<GcPtr>, child: GcPtr) {
        // During the marking phase, if we are mutating a black object, we may add a white object to
        // it and invalidate the invariant that black objects may not point to white objects.
        // Immediately trace the child white object to turn it gray (or black) to prevent this.
        if self.phase == Phase::Mark
            && parent
                .map(|p| self.color(p) == GcColor::Black)
                .unwrap_or(true)
        {
            // Outline the actual barrier code (which is somewhat expensive and won't be executed
            // often) to promote the inlining of the write barrier.
            #[cold]
            fn barrier(this: &Context, child: GcPtr) {
                this.trace(child);
            }
            barrier(&self, child);
        }
    }

    #[inline]
    fn forward_barrier_weak(&self, parent: Option<GcPtr>, child: GcPtr) {
        // During the marking phase, if we are mutating a black object, we may add a white object to
        // it and invalidate the invariant that black objects may not point to white objects.
        // Immediately trace the child white object to turn it gray (or black) to prevent this.
        if self.phase == Phase::Mark
            && parent
                .map(|p| self.color(p) == GcColor::Black)
                .unwrap_or(true)
        {
            // Outline the actual barrier code (which is somewhat expensive and won't be executed
            // often) to promote the inlining of the write barrier.
            #[cold]
            fn barrier(this: &Context, child: GcPtr) {
                this.trace_weak(child);
            }
            barrier(&self, child);
        }
    }

    #[inline]
    fn trace(&self, gc_ptr: GcPtr) {
        let header = gc_ptr.header();
        let color = self.color(gc_ptr);
        match color {
            GcColor::Black | GcColor::Gray => {}
            GcColor::White | GcColor::WhiteWeak => {
                #[cfg(feature = "weak-diag")]
                if color == GcColor::WhiteWeak {
                    weak_diag::record_exit_strong(gc_ptr);
                }
                if header.needs_trace() {
                    // A white traceable object is not in the gray queue, becomes gray and enters
                    // the normal gray queue.
                    self.set_color(gc_ptr, GcColor::Gray);
                    debug_assert!(header.is_live());
                    self.gray.push(gc_ptr);
                } else {
                    // A white object that doesn't need tracing simply becomes black.
                    self.set_color(gc_ptr, GcColor::Black);
                }

                // Only marking the *first* time counts as a mark metric.
                if color == GcColor::White {
                    self.metrics.mark_gc_marked(1);
                }
            }
        }
    }

    #[inline]
    fn trace_weak(&self, gc_ptr: GcPtr) {
        if self.color(gc_ptr) == GcColor::White {
            self.set_color(gc_ptr, GcColor::WhiteWeak);
            #[cfg(feature = "weak-diag")]
            weak_diag::record_entry(gc_ptr);
            self.metrics.mark_gc_marked(1);
        }
    }

    /// Determines whether or not a Gc pointer is safe to be upgraded.
    /// This is used by weak pointers to determine if it can safely upgrade to a strong pointer.
    #[inline]
    fn upgrade(&self, gc_ptr: GcPtr) -> bool {
        let header = gc_ptr.header();

        // This object has already been freed, definitely not safe to upgrade.
        if !header.is_live() {
            #[cfg(feature = "weak-diag")]
            weak_diag::record_upgrade(self.phase == Phase::Sweep, false, false);
            return false;
        }

        if self.phase == Phase::Sweep {
            #[cfg(feature = "sidetable-weak-flag")]
            {
                let is_ww = header.is_white_weak();
                #[cfg(feature = "weak-flag-assert")]
                assert_eq!(
                    is_ww,
                    self.color(gc_ptr) == GcColor::WhiteWeak,
                    "sidetable-weak-flag header bit disagreed with authoritative side-table color during Phase::Sweep"
                );
                #[cfg(feature = "weak-diag")]
                weak_diag::record_upgrade(true, true, is_ww);
                return !is_ww;
            }
            #[cfg(not(feature = "sidetable-weak-flag"))]
            {
                let is_ww = self.color(gc_ptr) == GcColor::WhiteWeak;
                #[cfg(feature = "weak-diag")]
                weak_diag::record_upgrade(true, true, is_ww);
                if is_ww {
                    return false;
                }
                return true;
            }
        }
        #[cfg(feature = "weak-diag")]
        weak_diag::record_upgrade(false, true, false);
        true
    }

    #[inline]
    fn resurrect(&self, gc_ptr: GcPtr) {
        let header = gc_ptr.header();
        debug_assert_eq!(self.phase, Phase::Mark);
        debug_assert!(header.is_live());
        let color = self.color(gc_ptr);
        if matches!(color, GcColor::White | GcColor::WhiteWeak) {
            #[cfg(feature = "weak-diag")]
            if color == GcColor::WhiteWeak {
                weak_diag::record_exit_resurrect(gc_ptr);
            }
            self.set_color(gc_ptr, GcColor::Gray);
            self.gray.push(gc_ptr);
            // Only marking the *first* time counts as a mark metric.
            if color == GcColor::White {
                self.metrics.mark_gc_marked(1);
            }
        }
    }

    fn mark_one<'gc, R: Collect<'gc> + ?Sized>(&mut self, root: &R) -> ControlFlow<()> {
        // We look for an object first in the normal gray queue, then the "gray again" queue.
        // Processing "gray again" objects later gives them more time to be mutated again without
        // triggering another write barrier.
        let next_gray = if let Some(gc_ptr) = self.gray.pop() {
            Some(gc_ptr)
        } else if let Some(gc_ptr) = self.gray_again.pop() {
            Some(gc_ptr)
        } else {
            None
        };

        if let Some(gc_ptr) = next_gray {
            // We always mark work for objects processed from both the gray and "gray again" queue.
            // When objects are placed into the "gray again" queue due to a write barrier, the
            // original work is *undone*, so we do it again here.
            self.metrics.mark_gc_traced(1);
            self.set_color(gc_ptr, GcColor::Black);

            // If we have an object in the gray queue, take one, trace it, and turn it black.

            // Our `Collect::trace` call may panic, and if it does the object will be lost from
            // the gray queue but potentially incompletely traced. By catching a panic during
            // `Arena::collect()`, this could lead to memory unsafety.
            //
            // So, if the `Collect::trace` call panics, we need to add the popped object back to the
            // `gray_again` queue. If the panic is caught, this will maybe give some time for its
            // trace method to not panic before attempting to collect it again.
            struct DropGuard<'a> {
                context: &'a mut Context,
                gc_ptr: GcPtr,
            }

            impl<'a> Drop for DropGuard<'a> {
                fn drop(&mut self) {
                    self.context.make_gray_again(self.gc_ptr);
                }
            }

            let guard = DropGuard {
                context: self,
                gc_ptr,
            };
            debug_assert!(gc_ptr.header().is_live());
            unsafe { gc_ptr.trace_value(guard.context) }
            mem::forget(guard);

            ControlFlow::Continue(())
        } else if self.root_needs_trace {
            // We treat the root object as gray if `root_needs_trace` is set, and we process it at
            // the end of the gray queue for the same reason as the "gray again" objects.
            root.trace(self);
            self.root_needs_trace = false;
            ControlFlow::Continue(())
        } else {
            ControlFlow::Break(())
        }
    }

    #[cfg(not(feature = "sidetable"))]
    fn sweep_one(&mut self) -> ControlFlow<()> {
        let Some(mut sweep) = self.sweep else {
            self.sweep_prev.set(None);
            return ControlFlow::Break(());
        };

        let sweep_header = sweep.header();

        let next_ptr = sweep_header.next();
        self.sweep = next_ptr;

        match self.color(sweep) {
            GcColor::White => {
                if let Some(sweep_prev) = self.sweep_prev.get() {
                    sweep_prev.header().set_next(next_ptr);
                } else {
                    debug_assert!(self.all.get().is_some_and(|f| f.addr_eq(sweep)));
                    self.all.set(next_ptr);
                }

                unsafe {
                    if sweep_header.is_live() {
                        sweep.drop_in_place();
                        self.metrics.mark_gc_dropped(1);
                    }
                    #[cfg(feature = "color-bitmap")]
                    self.color_bitmap.unregister(sweep);
                    sweep.dealloc();
                    self.metrics.mark_gc_freed(1);
                }
            }
            GcColor::WhiteWeak => {
                self.sweep_prev.set(Some(sweep));
                self.set_color(sweep, GcColor::White);
                if sweep_header.is_live() {
                    sweep_header.set_live(false);
                    #[cfg(feature = "color-bitmap")]
                    self.color_bitmap.record_weak_drop();
                    unsafe { sweep.drop_in_place() }
                    self.metrics.mark_gc_dropped(1);
                }
                self.metrics.mark_gc_remembered(1);
            }
            GcColor::Black => {
                self.sweep_prev.set(Some(sweep));
                self.set_color(sweep, GcColor::White);
                self.metrics.mark_gc_remembered(1);
            }
            GcColor::Gray => {
                debug_assert!(false, "unexpected gray object in sweep list")
            }
        }

        ControlFlow::Continue(())
    }

    #[cfg(feature = "sidetable")]
    fn sweep_one(&mut self) -> ControlFlow<()> {
        let sweep_slot = self.sweep;
        if sweep_slot == NONE_SLOT {
            self.sweep_prev.set(NONE_SLOT);
            return ControlFlow::Break(());
        }

        let (mut sweep, next_slot) = self.side_table.get_entry(sweep_slot);
        self.sweep = next_slot;

        match self.side_table.get_color(sweep_slot) {
            GcColor::White => {
                let sweep_prev = self.sweep_prev.get();
                if sweep_prev != NONE_SLOT {
                    self.side_table.set_next(sweep_prev, next_slot);
                } else {
                    debug_assert_eq!(self.all.get(), sweep_slot);
                    self.all.set(next_slot);
                }

                unsafe {
                    if sweep.header().is_live() {
                        sweep.drop_in_place();
                        self.metrics.mark_gc_dropped(1);
                    }
                    sweep.dealloc();
                    self.side_table.free_slot(sweep_slot);
                    self.metrics.mark_gc_freed(1);
                }
            }
            GcColor::WhiteWeak => {
                self.sweep_prev.set(sweep_slot);
                self.side_table.set_color(sweep_slot, GcColor::White);
                let sweep_header = sweep.header();
                let was_live = sweep_header.is_live();
                #[cfg(feature = "weak-diag")]
                weak_diag::record_exit_sweep(sweep, was_live);
                if was_live {
                    #[cfg(feature = "sidetable-weak-flag")]
                    sweep_header.clear_live_and_white_weak();
                    #[cfg(not(feature = "sidetable-weak-flag"))]
                    sweep_header.set_live(false);
                    self.side_table.record_weak_drop();
                    unsafe { sweep.drop_in_place() }
                    self.metrics.mark_gc_dropped(1);
                } else {
                    #[cfg(feature = "sidetable-weak-flag")]
                    debug_assert!(!sweep_header.is_white_weak());
                }
                self.metrics.mark_gc_remembered(1);
            }
            GcColor::Black => {
                self.sweep_prev.set(sweep_slot);
                self.side_table.set_color(sweep_slot, GcColor::White);
                self.metrics.mark_gc_remembered(1);
            }
            GcColor::Gray => {
                debug_assert!(false, "unexpected gray object in sweep list")
            }
        }

        ControlFlow::Continue(())
    }

    // Take a black pointer and turn it gray and put it in the `gray_again` queue.
    fn make_gray_again(&self, gc_ptr: GcPtr) {
        debug_assert_eq!(self.color(gc_ptr), GcColor::Black);
        self.set_color(gc_ptr, GcColor::Gray);
        self.gray_again.push(gc_ptr);
        #[cfg(feature = "cycle-stats")]
        Metrics::count_cycle_event(1, 0);
        self.metrics.mark_gc_untraced(1);
    }
}

/// Helper type for managing phase transitions.
struct PhaseGuard<'a> {
    cx: &'a mut Context,
    #[cfg(feature = "tracing")]
    span: tracing::span::EnteredSpan,
}

impl<'a> Drop for PhaseGuard<'a> {
    fn drop(&mut self) {
        #[cfg(feature = "tracing")]
        {
            let span = mem::replace(&mut self.span, tracing::Span::none().entered());
            self.cx.phase_span = span.exit();
        }
    }
}

impl<'a> Deref for PhaseGuard<'a> {
    type Target = Context;

    #[inline(always)]
    fn deref(&self) -> &Context {
        &self.cx
    }
}

impl<'a> DerefMut for PhaseGuard<'a> {
    #[inline(always)]
    fn deref_mut(&mut self) -> &mut Context {
        &mut self.cx
    }
}

impl<'a> PhaseGuard<'a> {
    fn enter(cx: &'a mut Context, phase: Option<Phase>) -> Self {
        if let Some(phase) = phase {
            cx.phase = phase;
        }

        Self {
            #[cfg(feature = "tracing")]
            span: {
                let mut span = mem::replace(&mut cx.phase_span, tracing::Span::none());
                if let Some(phase) = phase {
                    span = Self::span_for(&cx.metrics, phase);
                }
                span.entered()
            },
            cx,
        }
    }

    fn switch(&mut self, phase: Phase) {
        self.cx.phase = phase;

        #[cfg(feature = "tracing")]
        {
            let _ = mem::replace(&mut self.span, tracing::Span::none().entered());
            self.span = Self::span_for(&self.cx.metrics, phase).entered();
        }
    }

    fn log_progress(&mut self, #[allow(unused)] message: &str) {
        // TODO: add more infos here
        #[cfg(feature = "tracing")]
        tracing::debug!(
            target: "gc_arena",
            parent: &self.span,
            message,
            phase = tracing::field::debug(self.cx.phase),
            allocated_gcs = self.cx.metrics.total_gc_count(),
        );
    }

    #[cfg(feature = "tracing")]
    fn span_for(metrics: &Metrics, phase: Phase) -> tracing::Span {
        tracing::debug_span!(
            target: "gc_arena",
            "gc_arena",
            id = metrics.arena_id(),
            ?phase,
        )
    }
}

// A shared, internally mutable `Vec<T>` that avoids the overhead of `RefCell`. Used for the "gray"
// and "gray again" queues.
//
// SAFETY: We do not return any references at all to the contents of the internal `UnsafeCell`, nor
// do we provide any methods with callbacks. Since this type is `!Sync`, only one reference to the
// `UnsafeCell` contents can be alive at any given time, thus we cannot violate aliasing rules.
#[derive(Default)]
struct Queue<T> {
    vec: UnsafeCell<Vec<T>>,
}

impl<T> Queue<T> {
    fn new() -> Self {
        Self {
            vec: UnsafeCell::new(Vec::new()),
        }
    }

    fn is_empty(&self) -> bool {
        unsafe { (*self.vec.get().cast_const()).is_empty() }
    }

    fn push(&self, val: T) {
        unsafe {
            (*self.vec.get()).push(val);
        }
    }

    fn pop(&self) -> Option<T> {
        unsafe { (*self.vec.get()).pop() }
    }
}

#[cfg(feature = "sidetable")]
const NONE_SLOT: u32 = u32::MAX;

#[cfg(feature = "sidetable")]
#[derive(Debug, Copy, Clone, Default)]
pub struct SideTableStats {
    pub header_size: usize,
    pub header_align: usize,
    pub slot_entry_size: usize,
    pub colors_len_bytes: usize,
    pub colors_cap_bytes: usize,
    pub links_len: usize,
    pub links_cap: usize,
    pub live_slots: u32,
    pub free_list_len: u32,
    pub peak_slots: u32,
    pub total_allocs: u64,
    pub reused_slots: u64,
    pub total_frees: u64,
    pub colors_grows: u64,
    pub links_grows: u64,
    pub weak_only_drops: u64,
    pub total_gc_count: usize,
    pub allocation_debt: f64,
}

#[cfg(all(feature = "sidetable", feature = "std"))]
std::thread_local! {
    static LAST_SIDETABLE_STATS: Cell<SideTableStats> = const { Cell::new(SideTableStats {
        header_size: 0,
        header_align: 0,
        slot_entry_size: 0,
        colors_len_bytes: 0,
        colors_cap_bytes: 0,
        links_len: 0,
        links_cap: 0,
        live_slots: 0,
        free_list_len: 0,
        peak_slots: 0,
        total_allocs: 0,
        reused_slots: 0,
        total_frees: 0,
        colors_grows: 0,
        links_grows: 0,
        weak_only_drops: 0,
        total_gc_count: 0,
        allocation_debt: 0.0,
    }) };
}

#[cfg(feature = "sidetable")]
fn publish_last_sidetable_stats(stats: SideTableStats) {
    #[cfg(feature = "std")]
    LAST_SIDETABLE_STATS.with(|s| s.set(stats));
    #[cfg(not(feature = "std"))]
    let _ = stats;
}

#[cfg(feature = "sidetable")]
pub fn last_sidetable_stats() -> SideTableStats {
    #[cfg(feature = "std")]
    {
        LAST_SIDETABLE_STATS.with(|s| s.get())
    }
    #[cfg(not(feature = "std"))]
    {
        SideTableStats::default()
    }
}

#[cfg(feature = "sidetable")]
#[derive(Copy, Clone)]
struct SlotEntry {
    ptr: Option<GcPtr>,
    next: u32,
}

#[cfg(feature = "sidetable")]
struct SideTableInner {
    colors: Vec<u8>,
    links: Vec<SlotEntry>,
    free_head: u32,
    live_slots: u32,
    free_list_len: u32,
    peak_slots: u32,
    total_allocs: u64,
    reused_slots: u64,
    total_frees: u64,
    colors_grows: u64,
    links_grows: u64,
    weak_only_drops: u64,
}

/// Out-of-band mark-state and object-list side table for `Context` (`feature = "sidetable"`).
///
/// SAFETY: Identical invariant to `Queue<T>`: `!Sync`, never exposes references across callbacks,
/// and borrows `UnsafeCell<SideTableInner>` only for non-reentrant leaf reads/writes.
#[cfg(feature = "sidetable")]
struct SideTable {
    inner: UnsafeCell<SideTableInner>,
}

#[cfg(feature = "sidetable")]
impl SideTable {
    fn new() -> Self {
        Self {
            inner: UnsafeCell::new(SideTableInner {
                colors: Vec::new(),
                links: Vec::new(),
                free_head: NONE_SLOT,
                live_slots: 0,
                free_list_len: 0,
                peak_slots: 0,
                total_allocs: 0,
                reused_slots: 0,
                total_frees: 0,
                colors_grows: 0,
                links_grows: 0,
                weak_only_drops: 0,
            }),
        }
    }

    #[inline(always)]
    fn color_to_bits(color: GcColor) -> u8 {
        match color {
            GcColor::White => 0x0,
            GcColor::WhiteWeak => 0x1,
            GcColor::Gray => 0x2,
            GcColor::Black => 0x3,
        }
    }

    #[inline(always)]
    fn bits_to_color(bits: u8) -> GcColor {
        match bits & 0x3 {
            0x0 => GcColor::White,
            0x1 => GcColor::WhiteWeak,
            0x2 => GcColor::Gray,
            _ => GcColor::Black,
        }
    }

    #[inline(always)]
    fn get_color(&self, slot: u32) -> GcColor {
        unsafe {
            let inner = &*self.inner.get();
            let idx = (slot >> 2) as usize;
            let shift = (slot & 3) * 2;
            Self::bits_to_color(inner.colors[idx] >> shift)
        }
    }

    #[inline(always)]
    fn set_color(&self, slot: u32, color: GcColor) {
        unsafe {
            let inner = &mut *self.inner.get();
            let idx = (slot >> 2) as usize;
            let shift = (slot & 3) * 2;
            let old = inner.colors[idx];
            let new = (old & !(0x3u8 << shift)) | (Self::color_to_bits(color) << shift);
            if new != old {
                inner.colors[idx] = new;
            }
        }
    }

    #[inline(always)]
    fn alloc_slot(&self, ptr: GcPtr, next_all: u32) -> u32 {
        unsafe {
            let inner = &mut *self.inner.get();
            let slot = if inner.free_head != NONE_SLOT {
                let s = inner.free_head;
                let entry = &mut inner.links[s as usize];
                debug_assert!(entry.ptr.is_none());
                inner.free_head = entry.next;
                entry.ptr = Some(ptr);
                entry.next = next_all;
                inner.free_list_len -= 1;
                inner.reused_slots += 1;
                // Ensure color is White (already cleared on free, double-safe).
                let idx = (s >> 2) as usize;
                let shift = (s & 3) * 2;
                let old = inner.colors[idx];
                let new = old & !(0x3u8 << shift);
                if new != old {
                    inner.colors[idx] = new;
                }
                s
            } else {
                let s = inner.links.len();
                assert!(s < (NONE_SLOT as usize), "gc-arena side table exceeded u32::MAX slots");
                let s_u32 = s as u32;
                let old_lcap = inner.links.capacity();
                inner.links.push(SlotEntry {
                    ptr: Some(ptr),
                    next: next_all,
                });
                if inner.links.capacity() != old_lcap {
                    inner.links_grows += 1;
                }
                let need_byte = (s_u32 >> 2) as usize;
                if need_byte >= inner.colors.len() {
                    let old_ccap = inner.colors.capacity();
                    inner.colors.push(0);
                    if inner.colors.capacity() != old_ccap {
                        inner.colors_grows += 1;
                    }
                }
                s_u32
            };
            inner.live_slots += 1;
            inner.total_allocs += 1;
            if inner.live_slots > inner.peak_slots {
                inner.peak_slots = inner.live_slots;
            }
            slot
        }
    }

    #[inline(always)]
    fn free_slot(&self, slot: u32) {
        unsafe {
            let inner = &mut *self.inner.get();
            let entry = &mut inner.links[slot as usize];
            debug_assert!(entry.ptr.is_some());
            entry.ptr = None;
            entry.next = inner.free_head;
            inner.free_head = slot;
            let idx = (slot >> 2) as usize;
            let shift = (slot & 3) * 2;
            let old = inner.colors[idx];
            let new = old & !(0x3u8 << shift);
            if new != old {
                inner.colors[idx] = new;
            }
            inner.live_slots -= 1;
            inner.free_list_len += 1;
            inner.total_frees += 1;
        }
    }

    #[inline(always)]
    fn get_entry(&self, slot: u32) -> (GcPtr, u32) {
        unsafe {
            let inner = &*self.inner.get();
            let entry = inner.links[slot as usize];
            (entry.ptr.expect("live GC slot must hold GcPtr"), entry.next)
        }
    }

    #[inline(always)]
    fn set_next(&self, slot: u32, next: u32) {
        unsafe {
            let inner = &mut *self.inner.get();
            inner.links[slot as usize].next = next;
        }
    }

    #[inline(always)]
    fn record_weak_drop(&self) {
        unsafe {
            (*self.inner.get()).weak_only_drops += 1;
        }
    }

    /// TASK-011 (`sidetable-weak-flag`): called once at `Phase::Mark -> Phase::Sweep` after all
    /// marking and finalization/resurrection has finished. Scans the packed 2-bit `colors` vector
    /// 32 slots per `u64` word and sets `GcHeader` bit 0 (`is_white_weak`) ONLY on live objects
    /// whose authoritative side-table color is `GcColor::WhiteWeak`.
    #[cfg(feature = "sidetable-weak-flag")]
    fn publish_sweep_white_weak_flags(&self) {
        unsafe {
            let inner = &*self.inner.get();
            let colors = inner.colors.as_slice();
            let links = inner.links.as_slice();
            let full_chunks = colors.len() / 8;
            for chunk_idx in 0..full_chunks {
                let off = chunk_idx * 8;
                let w = u64::from_le_bytes([
                    colors[off],
                    colors[off + 1],
                    colors[off + 2],
                    colors[off + 3],
                    colors[off + 4],
                    colors[off + 5],
                    colors[off + 6],
                    colors[off + 7],
                ]);
                let mut ww_mask = w & !(w >> 1) & 0x5555_5555_5555_5555u64;
                while ww_mask != 0 {
                    let bit = ww_mask.trailing_zeros() as usize;
                    ww_mask &= ww_mask - 1;
                    let slot = off * 4 + (bit >> 1);
                    if let Some(gc_ptr) = links.get(slot).and_then(|e| e.ptr) {
                        let header = gc_ptr.header();
                        if header.is_live() {
                            header.set_white_weak(true);
                        }
                    }
                }
            }
            for byte_idx in (full_chunks * 8)..colors.len() {
                let b = colors[byte_idx];
                let mut ww_mask = b & !(b >> 1) & 0x55u8;
                while ww_mask != 0 {
                    let bit = ww_mask.trailing_zeros() as usize;
                    ww_mask &= ww_mask - 1;
                    let slot = byte_idx * 4 + (bit >> 1);
                    if let Some(gc_ptr) = links.get(slot).and_then(|e| e.ptr) {
                        let header = gc_ptr.header();
                        if header.is_live() {
                            header.set_white_weak(true);
                        }
                    }
                }
            }
        }
    }

    fn stats(&self, allocation_debt: f64, total_gc_count: usize) -> SideTableStats {
        unsafe {
            let inner = &*self.inner.get();
            SideTableStats {
                header_size: mem::size_of::<crate::types::GcHeader>(),
                header_align: mem::align_of::<crate::types::GcHeader>(),
                slot_entry_size: mem::size_of::<SlotEntry>(),
                colors_len_bytes: inner.colors.len(),
                colors_cap_bytes: inner.colors.capacity(),
                links_len: inner.links.len(),
                links_cap: inner.links.capacity(),
                live_slots: inner.live_slots,
                free_list_len: inner.free_list_len,
                peak_slots: inner.peak_slots,
                total_allocs: inner.total_allocs,
                reused_slots: inner.reused_slots,
                total_frees: inner.total_frees,
                colors_grows: inner.colors_grows,
                links_grows: inner.links_grows,
                weak_only_drops: inner.weak_only_drops,
                total_gc_count,
                allocation_debt,
            }
        }
    }
}

// ---- `color-bitmap`: the colors, and only the colors, outside of the objects ----
//
// Everything else is the stock collector: `GcHeader` keeps its inline `next` pointer, its size and
// its alignment, so objects get the same layouts and the lists are walked in the same order.
//
// Index. The entry of an object is found from the address of its header, in units of 8 bytes
// (`addr >> 3`). No two live objects can share an entry: a live header occupies
// `[addr, addr + size_of::<GcHeader>())`, live headers do not overlap, and the size is at least 8
// (asserted below), so two header addresses differ by at least 8 and `addr >> 3` differs. This uses
// nothing about the allocator or about alignment, so it holds for zero-sized, small and over-aligned
// values alike, and between arenas (which also have a bitmap each). Units of 16 bytes would need two
// headers to be 16 bytes apart, which their 4 byte alignment on 32-bit targets does not give.
//
// Storage. The address space is divided in chunks of 64 KiB. A chunk that has held an object of this
// arena owns one block of 2 KiB in `blocks` (8192 entries of 2 bits); the directory maps chunk to
// block. Chunks that only hold other data cost one directory entry on 32-bit targets, and nothing on
// 64-bit targets, where the directory is a map because addresses are too far apart for a table.
// Blocks are kept when their chunk empties, and freed with the `Context`.
//
// An entry is `White` whenever its object does not exist: blocks start zeroed (`White` is 0), and
// `unregister` clears the entry before the memory of the object is given back.
#[cfg(feature = "color-bitmap")]
mod color_bitmap {
    use alloc::vec::Vec;
    #[cfg(feature = "std")]
    use core::cell::Cell;
    use core::{cell::UnsafeCell, mem};

    use crate::types::{GcColor, GcHeader, GcPtr};

    const GRANULARITY_SHIFT: usize = 3;
    const CHUNK_SHIFT: usize = 16;
    const CHUNK_BYTES: usize = 1 << CHUNK_SHIFT;
    /// Four entries of 2 bits in a byte.
    const BLOCK_BYTES: usize = CHUNK_BYTES >> (GRANULARITY_SHIFT + 2);
    const NONE_BLOCK: u32 = u32::MAX;

    // The whole proof that entries are unique: see above.
    const _: () = assert!(mem::size_of::<GcHeader>() >= 1 << GRANULARITY_SHIFT);

    /// Sizes and counters of the color bitmap of one arena.
    #[derive(Debug, Copy, Clone, Default)]
    pub struct ColorBitmapStats {
        pub header_size: usize,
        pub header_align: usize,
        pub granularity_bytes: usize,
        pub chunk_bytes: usize,
        pub block_bytes: usize,
        /// Directory entries in use and allocated.
        pub dir_len: usize,
        pub dir_cap: usize,
        pub dir_bytes_committed: usize,
        /// Chunks that own a block.
        pub active_chunks: usize,
        pub blocks_len_bytes: usize,
        pub blocks_cap_bytes: usize,
        /// Directory and blocks: allocated, and in use.
        pub total_reserved_bytes: usize,
        pub total_committed_bytes: usize,
        /// Where the two tables are now.
        pub dir_addr: usize,
        pub blocks_addr: usize,
        /// Lowest and highest header address registered so far.
        pub min_gc_addr: usize,
        pub max_gc_addr: usize,
        pub addr_span_bytes: usize,
        pub dir_grows: u64,
        pub blocks_grows: u64,
        pub alloc_count: u64,
        pub free_count: u64,
        pub weak_only_drops: u64,
        /// New objects whose entry was not `White`. Not 0 means that the collector is broken.
        pub collisions: u64,
        pub total_gc_count: usize,
        pub allocation_debt: f64,
    }

    #[cfg(feature = "std")]
    std::thread_local! {
        static LAST_STATS: Cell<Option<ColorBitmapStats>> = const { Cell::new(None) };
    }

    pub(super) fn publish_last_color_bitmap_stats(stats: ColorBitmapStats) {
        #[cfg(feature = "std")]
        LAST_STATS.with(|s| s.set(Some(stats)));
        #[cfg(not(feature = "std"))]
        let _ = stats;
    }

    /// The statistics of the arena on this thread that was made, or asked to collect, last. All 0
    /// without the `std` feature.
    pub fn last_color_bitmap_stats() -> ColorBitmapStats {
        #[cfg(feature = "std")]
        {
            LAST_STATS.with(|s| s.get()).unwrap_or_default()
        }
        #[cfg(not(feature = "std"))]
        {
            ColorBitmapStats::default()
        }
    }

    #[inline(always)]
    fn color_to_bits(color: GcColor) -> u8 {
        match color {
            GcColor::White => 0x0,
            GcColor::WhiteWeak => 0x1,
            GcColor::Gray => 0x2,
            GcColor::Black => 0x3,
        }
    }

    #[inline(always)]
    fn bits_to_color(bits: u8) -> GcColor {
        match bits & 0x3 {
            0x0 => GcColor::White,
            0x1 => GcColor::WhiteWeak,
            0x2 => GcColor::Gray,
            _ => GcColor::Black,
        }
    }

    /// The address of the header of an object.
    #[inline(always)]
    fn addr_of(gc_ptr: GcPtr) -> usize {
        core::ptr::from_ref(gc_ptr.header()).addr()
    }

    /// The place of an address in its block: byte, and shift in that byte.
    #[inline(always)]
    fn place(addr: usize) -> (usize, usize) {
        let entry = (addr & (CHUNK_BYTES - 1)) >> GRANULARITY_SHIFT;
        (entry >> 2, (entry & 0x3) * 2)
    }

    /// Chunk number to block number.
    #[cfg(target_pointer_width = "64")]
    #[derive(Default)]
    struct Directory {
        map: alloc::collections::BTreeMap<usize, u32>,
    }

    #[cfg(target_pointer_width = "64")]
    impl Directory {
        #[inline(always)]
        fn get(&self, chunk: usize) -> u32 {
            self.map.get(&chunk).copied().unwrap_or(NONE_BLOCK)
        }

        fn insert(&mut self, chunk: usize, block: u32) {
            self.map.insert(chunk, block);
        }

        fn len(&self) -> usize {
            self.map.len()
        }

        fn capacity(&self) -> usize {
            self.map.len()
        }

        fn addr(&self) -> usize {
            0
        }

        const ENTRY_BYTES: usize = mem::size_of::<(usize, u32)>();
    }

    /// Chunk number to block number. At most 65536 entries, for 4 GiB.
    #[cfg(not(target_pointer_width = "64"))]
    #[derive(Default)]
    struct Directory {
        table: Vec<u32>,
    }

    #[cfg(not(target_pointer_width = "64"))]
    impl Directory {
        #[inline(always)]
        fn get(&self, chunk: usize) -> u32 {
            match self.table.get(chunk) {
                Some(&block) => block,
                None => NONE_BLOCK,
            }
        }

        fn insert(&mut self, chunk: usize, block: u32) {
            if chunk >= self.table.len() {
                self.table.resize(chunk + 1, NONE_BLOCK);
            }
            self.table[chunk] = block;
        }

        fn len(&self) -> usize {
            self.table.len()
        }

        fn capacity(&self) -> usize {
            self.table.capacity()
        }

        fn addr(&self) -> usize {
            self.table.as_ptr().addr()
        }

        const ENTRY_BYTES: usize = mem::size_of::<u32>();
    }

    struct Inner {
        dir: Directory,
        blocks: Vec<u8>,
        min_addr: usize,
        max_addr: usize,
        dir_grows: u64,
        blocks_grows: u64,
        alloc_count: u64,
        free_count: u64,
        weak_only_drops: u64,
        collisions: u64,
    }

    impl Inner {
        /// Index in `blocks`, and shift, of the entry of an address. For an address in a chunk
        /// without a block the index is out of range on every target, so its use panics.
        #[inline(always)]
        fn locate(&self, addr: usize) -> (usize, usize) {
            let (byte, shift) = place(addr);
            let block = self.dir.get(addr >> CHUNK_SHIFT) as usize;
            // On 32-bit targets `NONE_BLOCK * BLOCK_BYTES` wraps to 4 GiB - 2 KiB, which is above
            // the largest possible `Vec`; `byte` is below 2 KiB, so the sum does not wrap.
            (block.wrapping_mul(BLOCK_BYTES) + byte, shift)
        }
    }

    /// The colors of all objects of one `Context`.
    ///
    /// SAFETY: as for `Queue<T>`: this type is `!Sync`, gives out no reference to the contents of
    /// the cell, takes no callback, and calls nothing that could come back to the same `Context`
    /// (the tables come from the global allocator, never from `Context::allocate`).
    pub(super) struct ColorBitmap {
        inner: UnsafeCell<Inner>,
    }

    impl ColorBitmap {
        pub(super) fn new() -> Self {
            Self {
                inner: UnsafeCell::new(Inner {
                    dir: Directory::default(),
                    blocks: Vec::new(),
                    min_addr: usize::MAX,
                    max_addr: 0,
                    dir_grows: 0,
                    blocks_grows: 0,
                    alloc_count: 0,
                    free_count: 0,
                    weak_only_drops: 0,
                    collisions: 0,
                }),
            }
        }

        #[inline(always)]
        pub(super) fn get(&self, gc_ptr: GcPtr) -> GcColor {
            let inner = unsafe { &*self.inner.get() };
            let (index, shift) = inner.locate(addr_of(gc_ptr));
            bits_to_color(inner.blocks[index] >> shift)
        }

        /// Writes only if the color changes, so that a page is not dirtied for nothing.
        #[inline(always)]
        pub(super) fn set(&self, gc_ptr: GcPtr, color: GcColor) {
            let inner = unsafe { &mut *self.inner.get() };
            let (index, shift) = inner.locate(addr_of(gc_ptr));
            let entry = &mut inner.blocks[index];
            let new = (*entry & !(0x3 << shift)) | (color_to_bits(color) << shift);
            if new != *entry {
                *entry = new;
            }
        }

        /// Makes the entry of a new object, `White`. Call before the object is on any list.
        #[inline]
        pub(super) fn register(&self, gc_ptr: GcPtr) {
            let addr = addr_of(gc_ptr);
            let inner = unsafe { &mut *self.inner.get() };
            if inner.dir.get(addr >> CHUNK_SHIFT) == NONE_BLOCK {
                Self::add_block(inner, addr >> CHUNK_SHIFT);
            }
            inner.alloc_count += 1;
            if addr < inner.min_addr {
                inner.min_addr = addr;
            }
            if addr > inner.max_addr {
                inner.max_addr = addr;
            }
            let (index, shift) = inner.locate(addr);
            if (inner.blocks[index] >> shift) & 0x3 != 0 {
                inner.collisions += 1;
                debug_assert!(false, "the color entry of a new object is in use");
                inner.blocks[index] &= !(0x3 << shift);
            }
        }

        #[cold]
        fn add_block(inner: &mut Inner, chunk: usize) {
            let block = inner.blocks.len() / BLOCK_BYTES;
            assert!(block < NONE_BLOCK as usize, "too many color blocks");
            let capacity = inner.blocks.capacity();
            inner.blocks.resize(inner.blocks.len() + BLOCK_BYTES, 0);
            inner.blocks_grows += u64::from(inner.blocks.capacity() != capacity);
            // The block exists, zeroed, before the directory points to it.
            let capacity = inner.dir.capacity();
            inner.dir.insert(chunk, block as u32);
            inner.dir_grows += u64::from(inner.dir.capacity() != capacity);
        }

        /// Clears the entry of an object. Call before its memory is given back.
        #[inline(always)]
        pub(super) fn unregister(&self, gc_ptr: GcPtr) {
            self.set(gc_ptr, GcColor::White);
            unsafe { (*self.inner.get()).free_count += 1 };
        }

        #[inline(always)]
        pub(super) fn record_weak_drop(&self) {
            unsafe { (*self.inner.get()).weak_only_drops += 1 };
        }

        pub(super) fn stats(&self, allocation_debt: f64, total_gc_count: usize) -> ColorBitmapStats {
            let inner = unsafe { &*self.inner.get() };
            let entry_bytes = Directory::ENTRY_BYTES;
            let (dir_len, dir_cap) = (inner.dir.len(), inner.dir.capacity());
            let used = inner.alloc_count != 0;
            ColorBitmapStats {
                header_size: mem::size_of::<GcHeader>(),
                header_align: mem::align_of::<GcHeader>(),
                granularity_bytes: 1 << GRANULARITY_SHIFT,
                chunk_bytes: CHUNK_BYTES,
                block_bytes: BLOCK_BYTES,
                dir_len,
                dir_cap,
                dir_bytes_committed: dir_len * entry_bytes,
                active_chunks: inner.blocks.len() / BLOCK_BYTES,
                blocks_len_bytes: inner.blocks.len(),
                blocks_cap_bytes: inner.blocks.capacity(),
                total_reserved_bytes: dir_cap * entry_bytes + inner.blocks.capacity(),
                total_committed_bytes: dir_len * entry_bytes + inner.blocks.len(),
                dir_addr: inner.dir.addr(),
                blocks_addr: inner.blocks.as_ptr().addr(),
                min_gc_addr: if used { inner.min_addr } else { 0 },
                max_gc_addr: inner.max_addr,
                addr_span_bytes: if used { inner.max_addr - inner.min_addr } else { 0 },
                dir_grows: inner.dir_grows,
                blocks_grows: inner.blocks_grows,
                alloc_count: inner.alloc_count,
                free_count: inner.free_count,
                weak_only_drops: inner.weak_only_drops,
                collisions: inner.collisions,
                total_gc_count,
                allocation_debt,
            }
        }
    }
}

#[cfg(feature = "color-bitmap")]
use color_bitmap::{ColorBitmap, publish_last_color_bitmap_stats};
#[cfg(feature = "color-bitmap")]
pub use color_bitmap::{ColorBitmapStats, last_color_bitmap_stats};

#[cfg(feature = "weak-diag")]
impl Context {
    fn record_mark_to_sweep_weak(&self) {
        #[cfg(feature = "sidetable")]
        {
            let mut total = 0u64;
            let mut live = 0u64;
            let mut live_pages = alloc::vec::Vec::new();
            let mut cur = self.all.get();
            while cur != NONE_SLOT {
                let (ptr, next) = self.side_table.get_entry(cur);
                if self.side_table.get_color(cur) == GcColor::WhiteWeak {
                    total += 1;
                    if ptr.header().is_live() {
                        live += 1;
                        let page = (core::ptr::from_ref(ptr.header()).addr() >> 12) as u32;
                        live_pages.push(page);
                    }
                }
                cur = next;
            }
            weak_diag::record_mark_to_sweep(total, live, &live_pages);
        }
        #[cfg(not(feature = "sidetable"))]
        {
            let mut total = 0u64;
            let mut live = 0u64;
            let mut live_pages = alloc::vec::Vec::new();
            let mut cur = self.all.get();
            while let Some(ptr) = cur {
                if self.color(ptr) == GcColor::WhiteWeak {
                    total += 1;
                    if ptr.header().is_live() {
                        live += 1;
                        let page = (core::ptr::from_ref(ptr.header()).addr() >> 12) as u32;
                        live_pages.push(page);
                    }
                }
                cur = ptr.header().next();
            }
            weak_diag::record_mark_to_sweep(total, live, &live_pages);
        }
    }
}

#[cfg(feature = "weak-diag")]
mod weak_diag {
    use alloc::collections::BTreeSet;
    use alloc::vec::Vec;
    use core::cell::RefCell;

    use crate::types::GcPtr;

    #[derive(Debug, Clone, Default)]
    pub struct WeakDiagFrame {
        pub entries: u64,
        pub exits_strong: u64,
        pub exits_resurrect: u64,
        pub exits_sweep_live: u64,
        pub exits_sweep_dead: u64,
        pub distinct_objects: u64,
        pub header_pages: Vec<u32>,
        pub entry_header_pages: Vec<u32>,
        pub exit_strong_header_pages: Vec<u32>,
        pub mark_to_sweep_events: u64,
        pub mark_to_sweep_ww_total: u64,
        pub mark_to_sweep_ww_live: u64,
        pub mark_to_sweep_live_pages: Vec<u32>,
        pub sweep_upgrades_total: u64,
        pub sweep_upgrades_live_ok: u64,
        pub sweep_upgrades_rejected_ww: u64,
        pub sweep_upgrades_rejected_dead: u64,
        pub other_phase_upgrades: u64,
    }

    #[derive(Default)]
    struct Acc {
        entries: u64,
        exits_strong: u64,
        exits_resurrect: u64,
        exits_sweep_live: u64,
        exits_sweep_dead: u64,
        objects: BTreeSet<usize>,
        pages: BTreeSet<u32>,
        entry_pages: BTreeSet<u32>,
        exit_strong_pages: BTreeSet<u32>,
        mark_to_sweep_events: u64,
        mark_to_sweep_ww_total: u64,
        mark_to_sweep_ww_live: u64,
        mark_to_sweep_live_pages: BTreeSet<u32>,
        sweep_upgrades_total: u64,
        sweep_upgrades_live_ok: u64,
        sweep_upgrades_rejected_ww: u64,
        sweep_upgrades_rejected_dead: u64,
        other_phase_upgrades: u64,
    }

    std::thread_local! {
        static ACC: RefCell<Acc> = RefCell::new(Acc::default());
    }

    #[inline]
    fn header_addr(gc_ptr: GcPtr) -> usize {
        core::ptr::from_ref(gc_ptr.header()).addr()
    }

    pub(super) fn record_entry(gc_ptr: GcPtr) {
        let a = header_addr(gc_ptr);
        let p = (a >> 12) as u32;
        ACC.with(|c| {
            let mut s = c.borrow_mut();
            s.entries += 1;
            s.objects.insert(a);
            s.pages.insert(p);
            s.entry_pages.insert(p);
        });
    }

    pub(super) fn record_exit_strong(gc_ptr: GcPtr) {
        let a = header_addr(gc_ptr);
        let p = (a >> 12) as u32;
        ACC.with(|c| {
            let mut s = c.borrow_mut();
            s.exits_strong += 1;
            s.objects.insert(a);
            s.pages.insert(p);
            s.exit_strong_pages.insert(p);
        });
    }

    pub(super) fn record_exit_resurrect(gc_ptr: GcPtr) {
        let a = header_addr(gc_ptr);
        let p = (a >> 12) as u32;
        ACC.with(|c| {
            let mut s = c.borrow_mut();
            s.exits_resurrect += 1;
            s.objects.insert(a);
            s.pages.insert(p);
            s.exit_strong_pages.insert(p);
        });
    }

    pub(super) fn record_exit_sweep(gc_ptr: GcPtr, was_live: bool) {
        let a = header_addr(gc_ptr);
        let p = (a >> 12) as u32;
        ACC.with(|c| {
            let mut s = c.borrow_mut();
            if was_live {
                s.exits_sweep_live += 1;
            } else {
                s.exits_sweep_dead += 1;
            }
            s.objects.insert(a);
            s.pages.insert(p);
        });
    }

    pub(super) fn record_mark_to_sweep(total: u64, live: u64, live_pages: &[u32]) {
        ACC.with(|c| {
            let mut s = c.borrow_mut();
            s.mark_to_sweep_events += 1;
            s.mark_to_sweep_ww_total += total;
            s.mark_to_sweep_ww_live += live;
            for &p in live_pages {
                s.mark_to_sweep_live_pages.insert(p);
            }
        });
    }

    pub(super) fn record_upgrade(in_sweep: bool, is_live: bool, is_ww: bool) {
        ACC.with(|c| {
            let mut s = c.borrow_mut();
            if in_sweep {
                s.sweep_upgrades_total += 1;
                if !is_live {
                    s.sweep_upgrades_rejected_dead += 1;
                } else if is_ww {
                    s.sweep_upgrades_rejected_ww += 1;
                } else {
                    s.sweep_upgrades_live_ok += 1;
                }
            } else {
                s.other_phase_upgrades += 1;
            }
        });
    }

    pub fn take_weak_diag_frame() -> WeakDiagFrame {
        ACC.with(|c| {
            let s = core::mem::take(&mut *c.borrow_mut());
            WeakDiagFrame {
                entries: s.entries,
                exits_strong: s.exits_strong,
                exits_resurrect: s.exits_resurrect,
                exits_sweep_live: s.exits_sweep_live,
                exits_sweep_dead: s.exits_sweep_dead,
                distinct_objects: s.objects.len() as u64,
                header_pages: s.pages.into_iter().collect(),
                entry_header_pages: s.entry_pages.into_iter().collect(),
                exit_strong_header_pages: s.exit_strong_pages.into_iter().collect(),
                mark_to_sweep_events: s.mark_to_sweep_events,
                mark_to_sweep_ww_total: s.mark_to_sweep_ww_total,
                mark_to_sweep_ww_live: s.mark_to_sweep_ww_live,
                mark_to_sweep_live_pages: s.mark_to_sweep_live_pages.into_iter().collect(),
                sweep_upgrades_total: s.sweep_upgrades_total,
                sweep_upgrades_live_ok: s.sweep_upgrades_live_ok,
                sweep_upgrades_rejected_ww: s.sweep_upgrades_rejected_ww,
                sweep_upgrades_rejected_dead: s.sweep_upgrades_rejected_dead,
                other_phase_upgrades: s.other_phase_upgrades,
            }
        })
    }
}

#[cfg(feature = "weak-diag")]
pub use weak_diag::{WeakDiagFrame, take_weak_diag_frame};
