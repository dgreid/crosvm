// Copyright 2026 The ChromiumOS Authors
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Fixed-capacity slab of futures polled by a single task.

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::task::Context;
use std::task::Poll;
use std::task::Wake;
use std::task::Waker;

use futures::stream::FusedStream;
use futures::task::AtomicWaker;
use futures::Stream;

/// Number of slots tracked per u64.
const SLOTS_PER_U64: usize = u64::BITS as usize;

/// Number of slots allocated per segment as concurrency grows.
const SLOTS_PER_SEGMENT: usize = 16;

/// Maximum passes over the ready bitmap at once. Keeps a self-waking future from starving others.
const MAX_SWEEPS: u32 = 8;

/// Wake state shared by all slots.
struct SlabWake {
    ready_bitmap: Box<[AtomicU64]>,
    parent: AtomicWaker,
}

impl SlabWake {
    fn set_ready(&self, slot_idx: usize, order: Ordering) {
        let ready_idx = slot_idx / SLOTS_PER_U64;
        let slot_shift = slot_idx % SLOTS_PER_U64;
        self.ready_bitmap[ready_idx].fetch_or(1 << slot_shift, order);
    }
}

/// Waker for one slot.
struct SlotWaker {
    wake: Arc<SlabWake>,
    slot_idx: usize,
}

impl Wake for SlotWaker {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref()
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.wake.set_ready(self.slot_idx, Ordering::Release);
        self.wake.parent.wake();
    }
}

/// One slot in the slab.
struct Slot<F> {
    future: Option<F>,
    waker: Waker,
}

/// Fixed-capacity set of futures polled by one task, similar to `FuturesUnordered`.
///
/// Slots and their wakers are allocated lazily in fixed-size segments and reused once futures
/// complete, avoiding per-request allocation in steady state.
///
/// As a `Stream`, yields once per sweep that completes at least one future, and returns
/// `Poll::Ready(None)` when empty (like `FuturesUnordered`), resuming once another future is
/// pushed.
pub(super) struct FutureSlab<F> {
    capacity: usize,
    slot_segments: Vec<Box<[Slot<F>]>>,
    wake: Arc<SlabWake>,
    free_slots: Vec<usize>,
    num_allocated_slots: usize,
}

impl<F> FutureSlab<F> {
    /// Creates a slab with room for up to `max_futures` futures.
    pub(super) fn new(max_futures: usize) -> Self {
        let wake = Arc::new(SlabWake {
            ready_bitmap: (0..max_futures.div_ceil(SLOTS_PER_U64))
                .map(|_| AtomicU64::new(0))
                .collect(),
            parent: AtomicWaker::new(),
        });
        FutureSlab {
            capacity: max_futures,
            slot_segments: Vec::new(),
            wake,
            free_slots: Vec::new(),
            num_allocated_slots: 0,
        }
    }

    fn len(&self) -> usize {
        self.num_allocated_slots - self.free_slots.len()
    }

    /// Returns true if there are no active futures.
    pub(super) fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns true if the slab is at capacity.
    pub(super) fn is_full(&self) -> bool {
        self.len() == self.capacity
    }

    /// Allocates another segment and returns its first slot index, or `None` if at capacity.
    #[cold]
    fn alloc_slot_segment(&mut self) -> Option<usize> {
        let remaining = self.capacity - self.num_allocated_slots;
        if remaining == 0 {
            return None;
        }
        let start = self.num_allocated_slots;
        let count = SLOTS_PER_SEGMENT.min(remaining);
        let segment = (start..start + count)
            .map(|slot_idx| Slot {
                future: None,
                waker: Waker::from(Arc::new(SlotWaker {
                    wake: self.wake.clone(),
                    slot_idx,
                })),
            })
            .collect();
        self.slot_segments.push(segment);
        // Push the rest in reverse so slots are handed out in order, and return `start` directly.
        self.free_slots.extend((start + 1..start + count).rev());
        self.num_allocated_slots += count;
        Some(start)
    }
}

impl<F: Future<Output = ()>> FutureSlab<F> {
    /// Adds a future to the slab. It will be polled on the next sweep.
    ///
    /// Returns `Err(f)` if the slab is full.
    pub(super) fn push(&mut self, f: F) -> Result<(), F> {
        let Some(slot_idx) = self.free_slots.pop().or_else(|| self.alloc_slot_segment()) else {
            return Err(f);
        };
        self.slot_segments[slot_idx / SLOTS_PER_SEGMENT][slot_idx % SLOTS_PER_SEGMENT].future =
            Some(f);
        self.wake.set_ready(slot_idx, Ordering::Relaxed);
        Ok(())
    }

    /// Polls futures that were woken or added since the last sweep.
    fn sweep(&mut self, cx: &mut Context) {
        self.wake.parent.register(cx.waker());

        let allocated_words = self.num_allocated_slots.div_ceil(SLOTS_PER_U64);
        // Futures can be woken from other threads while polling, so loop until a pass finds
        // nothing ready. Any wake after the last swap notifies `cx` via `parent`.
        for _ in 0..MAX_SWEEPS {
            let mut found_ready = false;
            for word in 0..allocated_words {
                let mut ready = self.wake.ready_bitmap[word].swap(0, Ordering::Acquire);
                while ready != 0 {
                    let slot_idx = word * SLOTS_PER_U64 + ready.trailing_zeros() as usize;
                    ready &= ready - 1;
                    found_ready = true;
                    self.poll_slot(slot_idx);
                }
            }
            if !found_ready {
                return;
            }
        }
        if self.wake.ready_bitmap[..allocated_words]
            .iter()
            .any(|w| w.load(Ordering::Relaxed) != 0)
        {
            cx.waker().wake_by_ref();
        }
    }

    fn poll_slot(&mut self, slot_idx: usize) {
        let slot =
            &mut self.slot_segments[slot_idx / SLOTS_PER_SEGMENT][slot_idx % SLOTS_PER_SEGMENT];
        let Some(future) = slot.future.as_mut() else {
            return;
        };
        // SAFETY: Segments are boxed slices that are never resized or removed, and futures are
        // dropped in place, so they never move while pinned.
        let future = unsafe { Pin::new_unchecked(future) };
        if future
            .poll(&mut Context::from_waker(&slot.waker))
            .is_pending()
        {
            return;
        }
        slot.future = None;
        self.free_slots.push(slot_idx);
    }
}

impl<F: Future<Output = ()>> Stream for FutureSlab<F> {
    type Item = ();

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context) -> Poll<Option<()>> {
        let slab = self.get_mut();
        let before = slab.len();
        if before == 0 {
            return Poll::Ready(None);
        }
        slab.sweep(cx);
        if slab.len() < before {
            Poll::Ready(Some(()))
        } else {
            Poll::Pending
        }
    }
}

impl<F: Future<Output = ()>> FusedStream for FutureSlab<F> {
    fn is_terminated(&self) -> bool {
        self.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::future::poll_fn;
    use std::rc::Rc;

    use futures::channel::oneshot;
    use futures::StreamExt;

    use super::*;

    struct CountingWaker(AtomicU64);

    impl CountingWaker {
        fn count(&self) -> u64 {
            self.0.load(Ordering::Relaxed)
        }
    }

    impl Wake for CountingWaker {
        fn wake(self: Arc<Self>) {
            self.wake_by_ref()
        }

        fn wake_by_ref(self: &Arc<Self>) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn counting_waker() -> (Arc<CountingWaker>, Waker) {
        let woken = Arc::new(CountingWaker(AtomicU64::new(0)));
        let waker = Waker::from(woken.clone());
        (woken, waker)
    }

    fn run<F: Future<Output = ()>>(slab: &mut FutureSlab<F>) {
        cros_async::block_on(async { while slab.next().await.is_some() {} });
    }

    #[test]
    fn runs_ready_futures() {
        let count = Rc::new(Cell::new(0));
        let mut slab = FutureSlab::new(200);
        for _ in 0..200 {
            let count = count.clone();
            assert!(slab
                .push(async move {
                    count.set(count.get() + 1);
                })
                .is_ok());
        }
        assert_eq!(slab.len(), 200);
        assert!(slab.is_full());
        run(&mut slab);
        assert_eq!(count.get(), 200);
        assert!(slab.is_empty());
    }

    #[test]
    fn wakes_parent_across_threads() {
        let (tx, rx) = oneshot::channel::<()>();
        let done = Rc::new(Cell::new(false));
        let mut slab = FutureSlab::new(1);
        {
            let done = done.clone();
            assert!(slab
                .push(async move {
                    let _ = rx.await;
                    done.set(true);
                })
                .is_ok());
        }

        let (woken, waker) = counting_waker();
        let mut cx = Context::from_waker(&waker);
        assert!(slab.poll_next_unpin(&mut cx).is_pending());
        assert_eq!(slab.len(), 1);
        assert_eq!(woken.count(), 0);

        std::thread::spawn(move || tx.send(()).unwrap())
            .join()
            .unwrap();
        assert_eq!(woken.count(), 1);

        assert_eq!(slab.poll_next_unpin(&mut cx), Poll::Ready(Some(())));
        assert!(done.get());
        assert!(slab.is_empty());
    }

    #[test]
    fn push_past_capacity_returns_err() {
        let mut slab = FutureSlab::new(1);
        assert!(slab.push(std::future::pending::<()>()).is_ok());
        assert!(slab.push(std::future::pending::<()>()).is_err());
    }

    #[test]
    fn bounds_a_self_waking_future() {
        struct SelfWake(u32, Arc<CountingWaker>);
        impl Future for SelfWake {
            type Output = ();
            fn poll(mut self: Pin<&mut Self>, cx: &mut Context) -> Poll<()> {
                self.0 += 1;
                cx.waker().wake_by_ref();
                if self.0 == MAX_SWEEPS {
                    // Clear the pass-0 parent wake to verify `sweep` itself re-wakes `cx`.
                    self.1 .0.store(0, Ordering::Relaxed);
                }
                Poll::Pending
            }
        }

        let (woken, waker) = counting_waker();
        let mut slab = FutureSlab::new(1);
        assert!(slab.push(SelfWake(0, woken.clone())).is_ok());
        assert!(slab
            .poll_next_unpin(&mut Context::from_waker(&waker))
            .is_pending());

        assert_eq!(
            slab.slot_segments[0][0].future.as_ref().unwrap().0,
            MAX_SWEEPS
        );
        assert_eq!(woken.count(), 1);
    }

    #[test]
    fn spans_several_ready_words() {
        let mut slab = FutureSlab::new(SLOTS_PER_U64 * 3 + 1);
        let (txs, rxs): (Vec<_>, Vec<_>) = (0..SLOTS_PER_U64 * 3 + 1)
            .map(|_| oneshot::channel::<()>())
            .unzip();
        for rx in rxs {
            assert!(slab
                .push(async move {
                    let _ = rx.await;
                })
                .is_ok());
        }
        assert!(slab.is_full());

        let (woken, waker) = counting_waker();
        let mut cx = Context::from_waker(&waker);
        assert!(slab.poll_next_unpin(&mut cx).is_pending());
        assert_eq!(slab.len(), SLOTS_PER_U64 * 3 + 1);
        assert_eq!(woken.count(), 0);

        for tx in txs {
            tx.send(()).unwrap();
        }
        assert!(woken.count() >= 1);
        assert_eq!(slab.poll_next_unpin(&mut cx), Poll::Ready(Some(())));
        assert!(slab.is_empty());
    }

    #[test]
    fn allocates_lazily_in_segments() {
        let mut slab = FutureSlab::new(SLOTS_PER_SEGMENT * 4);
        assert!(slab.slot_segments.is_empty());
        assert_eq!(slab.num_allocated_slots, 0);
        assert!(slab.is_empty());
        assert!(!slab.is_full());

        let (_, waker) = counting_waker();
        assert!(slab.is_terminated());
        assert_eq!(
            slab.poll_next_unpin(&mut Context::from_waker(&waker)),
            Poll::Ready(None)
        );
        assert!(slab.slot_segments.is_empty());

        // Sequential requests reuse the first segment without growing.
        for _ in 0..(SLOTS_PER_SEGMENT * 3) {
            assert!(slab.push(std::future::ready(())).is_ok());
            run(&mut slab);
        }
        assert_eq!(slab.slot_segments.len(), 1);
        assert_eq!(slab.num_allocated_slots, SLOTS_PER_SEGMENT);

        // Concurrent requests past one segment grow only as needed.
        for _ in 0..(SLOTS_PER_SEGMENT + 1) {
            assert!(slab.push(std::future::ready(())).is_ok());
        }
        assert_eq!(slab.slot_segments.len(), 2);
        assert_eq!(slab.num_allocated_slots, SLOTS_PER_SEGMENT * 2);
        assert!(!slab.is_full());
        run(&mut slab);
        assert!(slab.is_empty());
    }

    #[test]
    fn zero_capacity_is_full() {
        let mut slab = FutureSlab::<std::future::Ready<()>>::new(0);
        assert!(slab.is_empty());
        assert!(slab.is_full());
        assert!(slab.is_terminated());
        assert!(slab.slot_segments.is_empty());
        assert!(slab.push(std::future::ready(())).is_err());
        let (_, waker) = counting_waker();
        assert_eq!(
            slab.poll_next_unpin(&mut Context::from_waker(&waker)),
            Poll::Ready(None)
        );
    }

    #[test]
    fn stale_waker_after_free_and_reuse() {
        fn capture_waker(
            saved: Rc<Cell<Option<Waker>>>,
            complete: bool,
        ) -> impl Future<Output = ()> {
            poll_fn(move |cx| {
                saved.set(Some(cx.waker().clone()));
                if complete {
                    Poll::Ready(())
                } else {
                    Poll::Pending
                }
            })
        }

        let saved = Rc::new(Cell::new(None));
        let mut slab = FutureSlab::new(1);
        let (_, waker) = counting_waker();
        let mut cx = Context::from_waker(&waker);

        assert!(slab.push(capture_waker(saved.clone(), true)).is_ok());
        assert_eq!(slab.poll_next_unpin(&mut cx), Poll::Ready(Some(())));
        let stale = saved.take().unwrap();

        // Waking an empty slot is a no-op.
        stale.wake_by_ref();
        assert_eq!(slab.poll_next_unpin(&mut cx), Poll::Ready(None));

        // Waking after the slot is reused just causes a harmless poll.
        assert!(slab.push(capture_waker(saved.clone(), false)).is_ok());
        assert!(slab.poll_next_unpin(&mut cx).is_pending());
        stale.wake();
        assert!(slab.poll_next_unpin(&mut cx).is_pending());
        assert_eq!(slab.len(), 1);
    }

    #[test]
    fn pinned_address_stable_across_growth() {
        async fn wait(rx: oneshot::Receiver<()>) {
            let _ = rx.await;
        }

        let mut slab = FutureSlab::new(SLOTS_PER_SEGMENT * 8);
        let (tx, rx) = oneshot::channel::<()>();
        assert!(slab.push(wait(rx)).is_ok());

        let (_, waker) = counting_waker();
        let mut cx = Context::from_waker(&waker);
        assert!(slab.poll_next_unpin(&mut cx).is_pending());
        let slot0 = &slab.slot_segments[0][0] as *const _ as usize;

        // Grow `slot_segments` across several reallocations while slot 0 stays pinned.
        let _txs: Vec<_> = (1..(SLOTS_PER_SEGMENT * 8))
            .map(|_| {
                let (t, r) = oneshot::channel::<()>();
                assert!(slab.push(wait(r)).is_ok());
                t
            })
            .collect();
        assert!(slab.is_full());
        assert_eq!(&slab.slot_segments[0][0] as *const _ as usize, slot0);

        tx.send(()).unwrap();
        assert_eq!(slab.poll_next_unpin(&mut cx), Poll::Ready(Some(())));
    }
}
