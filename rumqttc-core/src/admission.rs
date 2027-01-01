//! Managed request admission. Each lane serializes insertion with closure.
//! Ordered shutdown also serializes admission across lanes to establish the
//! publish fence. Capacity waits never hold an admission lock.

use std::collections::VecDeque;
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::time::{Duration, Instant};
use tokio::sync::Notify;

/// A request could not be admitted because its receiver is unavailable.
#[derive(Debug, thiserror::Error)]
#[error("admission receiver disconnected")]
pub struct SendError<T>(pub T);
impl<T> SendError<T> {
    pub fn into_inner(self) -> T {
        self.0
    }
}
#[derive(Debug, thiserror::Error)]
pub enum TrySendError<T> {
    #[error("admission queue full")]
    Full(T),
    #[error("admission receiver disconnected")]
    Disconnected(T),
}
impl<T> TrySendError<T> {
    pub fn into_inner(self) -> T {
        match self {
            Self::Full(item) | Self::Disconnected(item) => item,
        }
    }
}
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum RecvError {
    #[error("admission senders disconnected")]
    Disconnected,
}
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum TryRecvError {
    #[error("admission queue empty")]
    Empty,
    #[error("admission senders disconnected")]
    Disconnected,
}

pub trait Item {
    // Ordinary managed requests only need lane-local capacity and closure.
    // Ordered requests additionally share the lifecycle lock across lanes.
    const ORDERED: bool = true;
    fn fence(&self) -> Option<Option<Duration>> {
        None
    }
    fn admitted(&mut self, _sequence: u64, _deadline: Option<Instant>) {}
    fn closing(&mut self) {}
    fn invalid_timeout(&mut self) {}
}

#[derive(Debug, Default)]
struct Lifecycle {
    sequence: u64,
    fence: Option<u64>,
    deadline: Option<Instant>,
    terminated: bool,
}

#[derive(Debug, Default)]
pub struct Gate {
    state: Mutex<Lifecycle>,
    changed: Notify,
    fenced: AtomicBool,
    terminated: AtomicBool,
    lanes: Mutex<Vec<Weak<SendWake>>>,
}

impl Gate {
    /// Permanently close every admission lane.
    ///
    /// This shares the lifecycle mutex with queue admission, so a sender either
    /// commits before termination or observes the closed gate.
    pub fn terminate(&self) {
        let mut state = self.state.lock().unwrap();
        if state.terminated {
            return;
        }
        state.terminated = true;
        self.terminated.store(true, Ordering::Release);
        drop(state);
        self.close_lanes();
    }
    pub fn clear_deadline(&self) {
        self.state.lock().unwrap().deadline = None;
        self.changed.notify_waiters();
    }
    pub async fn expired(&self) {
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if let Some(deadline) = self.snapshot().1 {
                // Tokio timers have millisecond resolution. An already-expired
                // fence must win even if transport work completes in this poll.
                if Instant::now() >= deadline {
                    return;
                }
                tokio::select! {
                    () = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)) => return,
                    () = &mut changed => continue,
                }
            }
            changed.await;
        }
    }
    pub fn has_fence(&self) -> bool {
        self.fenced.load(Ordering::Acquire)
    }
    pub fn is_terminated(&self) -> bool {
        self.terminated.load(Ordering::Acquire)
    }
    fn close_lanes(&self) {
        self.changed.notify_waiters();
        // Do not run task wakers under the registry lock.
        let lanes: Vec<_> = self
            .lanes
            .lock()
            .unwrap()
            .iter()
            .filter_map(Weak::upgrade)
            .collect();
        for lane in lanes {
            lane.wake();
        }
    }
    pub fn snapshot(&self) -> (Option<u64>, Option<Instant>) {
        if !self.has_fence() {
            return (None, None);
        }
        let state = self.state.lock().unwrap();
        (state.fence, state.deadline)
    }
}

struct Queue<T> {
    items: VecDeque<T>,
    // Unmatched senders on ordinary bounded lanes still own their
    // requests. They are neither buffered work nor part of a shutdown drain.
    offers: VecDeque<(Arc<Offer>, T)>,
    senders: usize,
    closed: bool,
    waiting_receivers: usize,
}

// Offers include the entire request. Reuse a small FIFO for recurring
// contention without retaining a burst's peak allocation on an idle lane.
const RETAINED_OFFER_CAPACITY: usize = 32;

impl<T> Queue<T> {
    fn has_capacity(&self, capacity: Option<usize>) -> bool {
        match capacity {
            None => true,
            Some(0) => self.offers.is_empty() && self.waiting_receivers > self.items.len(),
            Some(limit) => self.items.len() < limit,
        }
    }

    fn trim_idle_offers(&mut self) {
        if self.offers.is_empty() {
            if self.closed {
                self.offers = VecDeque::new();
            } else if self.offers.capacity() > RETAINED_OFFER_CAPACITY {
                self.offers.shrink_to(RETAINED_OFFER_CAPACITY);
            }
        }
    }

    // Freeing a buffered slot and admitting the oldest waiting sender
    // are one operation. A new try_send cannot claim the slot in between.
    fn promote(&mut self) -> Option<Arc<Offer>> {
        let (offer, item) = self.take_offer()?;
        self.items.push_back(item);
        Some(offer)
    }

    fn take_offer(&mut self) -> Option<(Arc<Offer>, T)> {
        if self.closed {
            return None;
        }
        let (offer, item) = self.offers.pop_front()?;
        self.trim_idle_offers();
        offer.settled.store(true, Ordering::Release);
        Some((offer, item))
    }

    #[inline]
    fn receive(&mut self, capacity: Option<usize>) -> Option<(T, Option<Arc<Offer>>)> {
        if let Some(item) = self.items.pop_front() {
            let offer = if capacity == Some(0) {
                None
            } else {
                self.promote()
            };
            return Some((item, offer));
        }
        let (offer, item) = self.take_offer()?;
        Some((item, Some(offer)))
    }
}

/// Lane-local sender notifications. Blocking registration uses the same mutex
/// as wakeup, avoiding a lost wake between checking progress and sleeping.
#[derive(Debug, Default)]
struct SendWake {
    changed: Notify,
    progress: Mutex<u64>,
    blocking: Condvar,
    blocking_waiters: AtomicUsize,
}
impl SendWake {
    fn version(&self) -> u64 {
        *self.progress.lock().expect("sender progress poisoned")
    }

    fn wait_for_progress(&self, version: u64) {
        let progress = self.progress.lock().expect("sender progress poisoned");
        let _progress = self
            .blocking
            .wait_while(progress, |current| *current == version)
            .expect("sender progress poisoned");
    }

    fn wake(&self) {
        // A registering sender retries admission before sleeping. If this
        // precedes registration, that retry observes the newly available slot.
        if self.blocking_waiters.load(Ordering::SeqCst) != 0 {
            let mut progress = self.progress.lock().unwrap();
            *progress = progress.wrapping_add(1);
            drop(progress);
            self.blocking.notify_all();
        }
        self.changed.notify_waiters();
    }
}

struct BlockingSender<'a>(&'a SendWake);
impl Drop for BlockingSender<'_> {
    fn drop(&mut self) {
        self.0.blocking_waiters.fetch_sub(1, Ordering::SeqCst);
    }
}
struct Shared<T> {
    queue: Mutex<Queue<T>>,
    // Published under the queue lock. The driver probes multiple lanes for
    // every request, so checking an idle lane must not acquire that lock.
    // Only admitted items count towards the buffered length.
    buffered: AtomicUsize,
    disconnected: AtomicBool,
    capacity: Option<usize>,
    priority: bool,
    gate: Option<Arc<Gate>>,
    readable: Notify,
    writable: Arc<SendWake>,
}

impl<T> Shared<T> {
    // A buffered receiver can sleep only on an empty queue. Wake all such
    // receivers on the transition to nonempty, after releasing the locks.
    fn push(&self, queue: &mut Queue<T>, item: T) -> bool {
        queue.items.push_back(item);
        self.publish_len(queue);
        queue.items.len() == 1
    }

    fn publish_len(&self, queue: &Queue<T>) {
        self.buffered.store(queue.items.len(), Ordering::Release);
    }

    fn lock_queue(&self) -> std::sync::MutexGuard<'_, Queue<T>> {
        self.queue.lock().expect("admission queue poisoned")
    }
}

pub struct Sender<T>(Arc<Shared<T>>);
pub struct Receiver<T>(Arc<Shared<T>>);

// Client and driver diagnostics must never lock or format the request queue.
impl<T> fmt::Debug for Sender<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Sender(..)")
    }
}

impl<T> fmt::Debug for Receiver<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Receiver(..)")
    }
}

pub fn channel<T: Item>(
    capacity: Option<usize>,
    gate: Arc<Gate>,
    priority: bool,
) -> (Sender<T>, Receiver<T>) {
    new_lane(capacity, T::ORDERED.then_some(gate), priority)
}

fn new_lane<T>(
    capacity: Option<usize>,
    gate: Option<Arc<Gate>>,
    priority: bool,
) -> (Sender<T>, Receiver<T>) {
    let writable = Arc::new(SendWake::default());
    if let Some(gate) = &gate
        && !priority
    {
        let mut lanes = gate.lanes.lock().unwrap();
        lanes.retain(|lane| lane.strong_count() != 0);
        lanes.push(Arc::downgrade(&writable));
    }
    let shared = Arc::new(Shared {
        buffered: AtomicUsize::new(0),
        disconnected: AtomicBool::new(false),
        queue: Mutex::new(Queue {
            items: VecDeque::new(),
            offers: VecDeque::new(),
            senders: 1,
            closed: false,
            waiting_receivers: 0,
        }),
        capacity,
        priority,
        gate,
        readable: Notify::new(),
        writable,
    });
    (Sender(Arc::clone(&shared)), Receiver(shared))
}

#[must_use]
pub fn bounded<T: Item>(capacity: usize) -> (Sender<T>, Receiver<T>) {
    new_lane(Some(capacity), T::ORDERED.then(Arc::default), false)
}

#[must_use]
pub fn unbounded<T: Item>() -> (Sender<T>, Receiver<T>) {
    new_lane(None, T::ORDERED.then(Arc::default), false)
}

impl<T> Clone for Sender<T> {
    fn clone(&self) -> Self {
        self.0.lock_queue().senders += 1;
        Self(Arc::clone(&self.0))
    }
}

impl<T> Drop for Sender<T> {
    fn drop(&mut self) {
        let mut queue = self.0.lock_queue();
        queue.senders -= 1;
        if queue.senders == 0 {
            self.0.disconnected.store(true, Ordering::Release);
            drop(queue);
            self.0.readable.notify_waiters();
        }
    }
}

impl<T> Drop for Receiver<T> {
    fn drop(&mut self) {
        self.close();
        drop(self.drain());
    }
}

// Each ordinary offer has exactly one waiter. The queue lock protects
// both the match and the blocking wait. Notify retains a permit if the
// receive wins before the async sender starts waiting.
struct Offer {
    // Assigned only at closure. All slot accesses hold the queue lock.
    return_slot: AtomicUsize,
    settled: AtomicBool,
    wake: OfferWake,
}

enum OfferWake {
    Async(Notify),
    Blocking(Condvar),
}

impl Offer {
    fn wake(&self) {
        match &self.wake {
            OfferWake::Async(ready) => ready.notify_one(),
            OfferWake::Blocking(ready) => ready.notify_one(),
        }
    }

    fn wait_for_match_or_close<T>(&self, shared: &Shared<T>) {
        let OfferWake::Blocking(ready) = &self.wake else {
            unreachable!("blocking send registers a condition variable")
        };
        let _queue = ready
            .wait_while(shared.lock_queue(), |queue| {
                !queue.closed && !self.settled.load(Ordering::Acquire)
            })
            .expect("admission queue poisoned");
    }
}

// Matching, cancellation and closure all linearize under the queue lock.
// The sender can observe a match without searching the other waiters.
struct PendingOffer<'a, T> {
    shared: &'a Shared<T>,
    signal: Arc<Offer>,
}

impl<'a, T> PendingOffer<'a, T> {
    #[inline]
    fn register(
        shared: &'a Shared<T>,
        item: T,
        wake: impl FnOnce() -> OfferWake,
    ) -> Result<Option<Self>, SendError<T>> {
        let mut queue = shared.lock_queue();
        if queue.closed {
            return Err(SendError(item));
        }
        if queue.has_capacity(shared.capacity) {
            let wake = shared.push(&mut queue, item);
            drop(queue);
            if wake {
                shared.readable.notify_waiters();
            }
            return Ok(None);
        }
        let signal = Arc::new(Offer {
            return_slot: AtomicUsize::new(0),
            settled: AtomicBool::new(false),
            wake: wake(),
        });
        queue.offers.push_back((Arc::clone(&signal), item));
        drop(queue);
        if shared.capacity == Some(0) {
            shared.readable.notify_waiters();
        }
        Ok(Some(Self { shared, signal }))
    }

    fn withdraw(&self, queue: &mut Queue<T>) -> T {
        if queue.closed {
            // FIFO order no longer matters. Keep the slots dense and repair
            // the one moved sender's index before releasing the queue lock.
            let slot = self.signal.return_slot.load(Ordering::Relaxed);
            let (offer, item) = queue
                .offers
                .swap_remove_back(slot)
                .expect("registered offer");
            debug_assert!(Arc::ptr_eq(&offer, &self.signal));
            if let Some((moved, _)) = queue.offers.get(slot) {
                moved.return_slot.store(slot, Ordering::Relaxed);
            }
            queue.trim_idle_offers();
            return item;
        }
        // Cancellation on an open lane preserves the order of live waiters.
        let index = queue
            .offers
            .iter()
            .position(|(id, _)| Arc::ptr_eq(id, &self.signal))
            .expect("unmatched sender is registered");
        let (_, item) = queue.offers.remove(index).expect("registered offer");
        queue.trim_idle_offers();
        item
    }

    async fn wait_async(self) -> Result<(), SendError<T>> {
        let OfferWake::Async(ready) = &self.signal.wake else {
            unreachable!("async send registers a notification")
        };
        ready.notified().await;
        self.finish()
    }

    fn wait(self) -> Result<(), SendError<T>> {
        self.signal.wait_for_match_or_close(self.shared);
        self.finish()
    }

    fn finish(self) -> Result<(), SendError<T>> {
        if self.signal.settled.load(Ordering::Acquire) {
            return Ok(());
        }
        // Only closure can wake an unmatched sender. Closed queues never
        // accept further offers, so the sender still owns the request.
        let mut queue = self.shared.lock_queue();
        debug_assert!(queue.closed);
        let item = self.withdraw(&mut queue);
        drop(queue);
        self.signal.settled.store(true, Ordering::Release);
        Err(SendError(item))
    }
}

impl<T> Drop for PendingOffer<'_, T> {
    fn drop(&mut self) {
        if !self.signal.settled.load(Ordering::Acquire) {
            let mut queue = self.shared.lock_queue();
            if !self.signal.settled.load(Ordering::Acquire) {
                let item = self.withdraw(&mut queue);
                drop(queue);
                drop(item);
            }
        }
    }
}

impl<T: Item> Sender<T> {
    #[must_use]
    pub fn is_closing(&self) -> bool {
        self.0.gate.as_ref().is_some_and(|gate| gate.has_fence()) && !self.0.priority
    }
    pub fn try_send(&self, mut item: T) -> Result<(), TrySendError<T>> {
        let mut lifecycle = self
            .0
            .gate
            .as_ref()
            .map(|gate| (gate, gate.state.lock().unwrap()));
        let mut queue = self.0.lock_queue();
        if queue.closed {
            return Err(TrySendError::Disconnected(item));
        }
        if let Some((_, state)) = &lifecycle {
            if state.terminated {
                return Err(TrySendError::Disconnected(item));
            }
            if state.fence.is_some() && !self.0.priority {
                item.closing();
                return Err(TrySendError::Disconnected(item));
            }
        }
        if !queue.has_capacity(self.0.capacity) {
            return Err(TrySendError::Full(item));
        }
        let fenced = if let Some((gate, lifecycle)) = &mut lifecycle {
            let fence = item.fence();
            let deadline = fence
                .flatten()
                .and_then(|duration| Instant::now().checked_add(duration));
            if fence.flatten().is_some() && deadline.is_none() {
                item.invalid_timeout();
                return Err(TrySendError::Disconnected(item));
            }
            lifecycle.sequence = lifecycle
                .sequence
                .checked_add(1)
                .expect("admission sequence exhausted");
            let sequence = lifecycle.sequence;
            item.admitted(sequence, deadline);
            if fence.is_some() {
                lifecycle.fence = Some(sequence);
                lifecycle.deadline = deadline;
                gate.fenced.store(true, Ordering::Release);
            }
            fence.map(|_| *gate)
        } else {
            None
        };
        let wake = self.0.push(&mut queue, item);
        drop(queue);
        drop(lifecycle);
        if wake {
            self.0.readable.notify_waiters();
        }
        if let Some(gate) = fenced {
            gate.close_lanes();
        }
        Ok(())
    }

    // Ordered sends retry under the gate so a waiting sender cannot
    // commit a sequence number until it has capacity.
    fn try_admit(&self, item: T) -> Result<Option<T>, SendError<T>> {
        match self.try_send(item) {
            Ok(()) => Ok(None),
            Err(TrySendError::Disconnected(value)) => Err(SendError(value)),
            Err(TrySendError::Full(value)) => Ok(Some(value)),
        }
    }

    pub async fn send_async(&self, item: T) -> Result<(), SendError<T>> {
        if !T::ORDERED {
            return match PendingOffer::register(&self.0, item, || OfferWake::Async(Notify::new()))?
            {
                Some(offer) => offer.wait_async().await,
                None => Ok(()),
            };
        }
        let Some(mut item) = self.try_admit(item)? else {
            return Ok(());
        };
        loop {
            let changed = self.0.writable.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            let Some(unsent) = self.try_admit(item)? else {
                return Ok(());
            };
            item = unsent;
            changed.await;
        }
    }

    pub fn send(&self, item: T) -> Result<(), SendError<T>> {
        if !T::ORDERED {
            return PendingOffer::register(&self.0, item, || OfferWake::Blocking(Condvar::new()))?
                .map_or(Ok(()), PendingOffer::wait);
        }
        let Some(mut item) = self.try_admit(item)? else {
            return Ok(());
        };
        self.0
            .writable
            .blocking_waiters
            .fetch_add(1, Ordering::SeqCst);
        let _registration = BlockingSender(&self.0.writable);
        loop {
            let version = self.0.writable.version();
            let Some(unsent) = self.try_admit(item)? else {
                return Ok(());
            };
            item = unsent;
            self.0.writable.wait_for_progress(version);
        }
    }

    #[must_use]
    pub fn capacity(&self) -> Option<usize> {
        self.0.capacity
    }
    #[must_use]
    pub fn len(&self) -> usize {
        self.0.buffered.load(Ordering::Acquire)
    }
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    #[must_use]
    pub fn is_disconnected(&self) -> bool {
        self.0.disconnected.load(Ordering::Acquire)
    }
}

struct WaitingReceiver<'a, T> {
    shared: &'a Shared<T>,
    active: bool,
}
impl<T> Drop for WaitingReceiver<'_, T> {
    fn drop(&mut self) {
        if self.active {
            self.shared.lock_queue().waiting_receivers -= 1;
        }
    }
}

impl<T> Receiver<T> {
    /// Close admission under the same lock as insertion. Retain accepted
    /// items for the driver to drain with the appropriate notice outcome.
    pub fn close(&self) {
        let mut queue = self.0.lock_queue();
        if !queue.closed {
            queue.closed = true;
            self.0.disconnected.store(true, Ordering::Release);
            queue.trim_idle_offers();
            let offers: Vec<_> = queue
                .offers
                .iter()
                .enumerate()
                .map(|(slot, (offer, _))| {
                    offer.return_slot.store(slot, Ordering::Relaxed);
                    Arc::clone(offer)
                })
                .collect();
            drop(queue);
            for offer in offers {
                offer.wake();
            }
            self.0.writable.wake();
            self.0.readable.notify_waiters();
        }
    }

    #[must_use]
    pub fn capacity(&self) -> Option<usize> {
        self.0.capacity
    }
    /// # Panics
    /// Only ordered channels have a shared gate.
    #[must_use]
    pub fn gate(&self) -> &Arc<Gate> {
        self.0.gate.as_ref().expect("ordered gate")
    }
    #[must_use]
    pub fn len(&self) -> usize {
        self.0.buffered.load(Ordering::Acquire)
    }
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    #[must_use]
    pub fn is_disconnected(&self) -> bool {
        self.0.disconnected.load(Ordering::Acquire)
    }
    #[inline]
    pub fn try_recv(&self) -> Result<T, TryRecvError> {
        self.try_recv_inner(None)
    }

    fn try_recv_inner(
        &self,
        waiter: Option<&mut WaitingReceiver<'_, T>>,
    ) -> Result<T, TryRecvError> {
        // A rendezvous lane can have waiting senders despite a zero length.
        let rendezvous = self.0.capacity == Some(0);
        if !rendezvous && self.is_empty() && !self.is_disconnected() {
            return Err(TryRecvError::Empty);
        }
        let mut queue = self.0.lock_queue();
        if let Some((item, offer)) = queue.receive(self.0.capacity) {
            self.0.publish_len(&queue);
            // Retire a rendezvous slot before releasing the lock so a
            // second send cannot use this completed receive.
            if let Some(waiter) = waiter
                && waiter.active
            {
                queue.waiting_receivers -= 1;
                waiter.active = false;
            }
            drop(queue);
            self.wake_sender(offer);
            return Ok(item);
        }
        if queue.closed || queue.senders == 0 {
            return Err(TryRecvError::Disconnected);
        }
        if rendezvous
            && let Some(waiter) = waiter
            && !waiter.active
        {
            queue.waiting_receivers += 1;
            waiter.active = true;
            drop(queue);
            if self.0.gate.is_some() {
                self.0.writable.wake();
            }
        }
        Err(TryRecvError::Empty)
    }

    // Run task wakers only after releasing the queue lock.
    fn wake_sender(&self, offer: Option<Arc<Offer>>) {
        if let Some(offer) = offer {
            offer.wake();
        } else if self.0.gate.is_some() && self.0.capacity.is_some() {
            self.0.writable.wake();
        }
    }
    #[must_use]
    pub fn drain(&self) -> std::collections::vec_deque::IntoIter<T> {
        let mut queue = self.0.lock_queue();
        let items = std::mem::take(&mut queue.items);
        // The drain covers only previously admitted items. Fill the newly
        // available slots for the next receive unless admission has closed.
        let mut admitted = Vec::new();
        if self.0.capacity != Some(0) {
            for _ in 0..items.len() {
                let Some(offer) = queue.promote() else { break };
                admitted.push(offer);
            }
        }
        self.0.publish_len(&queue);
        drop(queue);
        for offer in admitted {
            offer.wake();
        }
        if !items.is_empty() && self.0.gate.is_some() && self.0.capacity.is_some() {
            self.0.writable.wake();
        }
        items.into_iter()
    }
    pub async fn recv_async(&self) -> Result<T, RecvError> {
        let mut waiting = WaitingReceiver {
            shared: &self.0,
            active: false,
        };
        loop {
            // notify_waiters covers every Notified created before it, even
            // if the future has not been polled yet. Subscribe before checking.
            let changed = self.0.readable.notified();
            match self.try_recv_inner(Some(&mut waiting)) {
                Ok(item) => return Ok(item),
                Err(TryRecvError::Disconnected) => return Err(RecvError::Disconnected),
                Err(TryRecvError::Empty) => changed.await,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::Future;
    use std::task::{Context, Poll, Waker};

    #[derive(Default)]
    struct WakeCount(AtomicUsize);
    impl std::task::Wake for WakeCount {
        fn wake(self: Arc<Self>) {
            self.wake_by_ref();
        }
        fn wake_by_ref(self: &Arc<Self>) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[test]
    fn queue_activity_does_not_wake_lifecycle_or_other_lanes() {
        let gate = Arc::default();
        let (normal, rx) = channel(Some(2), Arc::clone(&gate), false);
        let (control, _control_rx) = channel(Some(1), Arc::clone(&gate), false);
        control.try_send(Message::publish()).unwrap();
        let lifecycle_wakes = Arc::new(WakeCount::default());
        let lifecycle_waker = Waker::from(Arc::clone(&lifecycle_wakes));
        let mut changed = Box::pin(gate.changed.notified());
        assert!(
            changed
                .as_mut()
                .poll(&mut Context::from_waker(&lifecycle_waker))
                .is_pending()
        );
        let lane_wakes = Arc::new(WakeCount::default());
        let lane_waker = Waker::from(Arc::clone(&lane_wakes));
        let mut blocked = Box::pin(control.send_async(Message::publish()));
        assert!(
            blocked
                .as_mut()
                .poll(&mut Context::from_waker(&lane_waker))
                .is_pending()
        );
        normal.try_send(Message::publish()).unwrap();
        rx.try_recv().unwrap();
        drop(normal.clone());
        assert_eq!(lifecycle_wakes.0.load(Ordering::Relaxed), 0);
        assert_eq!(lane_wakes.0.load(Ordering::Relaxed), 0);
        normal.try_send(Message::fence()).unwrap();
        assert!(lifecycle_wakes.0.load(Ordering::Relaxed) > 0);
        assert!(lane_wakes.0.load(Ordering::Relaxed) > 0);
        assert!(matches!(
            poll(blocked.as_mut()),
            Poll::Ready(Err(SendError(Message { closing: true, .. })))
        ));
    }

    #[test]
    fn fast_paths_do_not_register_rendezvous_or_blocking_waiters() {
        let (tx, rx) = bounded(1);
        let mut send = Box::pin(tx.send_async(Message::publish()));
        assert!(poll(send.as_mut()).is_ready());
        let mut recv = Box::pin(rx.recv_async());
        assert!(poll(recv.as_mut()).is_ready());
        tx.send(Message::publish()).unwrap();
        assert_eq!(rx.0.queue.lock().unwrap().waiting_receivers, 0);
        assert_eq!(tx.0.writable.blocking_waiters.load(Ordering::SeqCst), 0);
        assert_eq!(*tx.0.writable.progress.lock().unwrap(), 0);
        // Even a pending buffered receive must not advertise rendezvous capacity.
        rx.try_recv().unwrap();
        let mut recv = Box::pin(rx.recv_async());
        assert!(poll(recv.as_mut()).is_pending());
        assert_eq!(rx.0.queue.lock().unwrap().waiting_receivers, 0);
    }

    #[test]
    fn registered_waiters_retry_after_capacity_and_data_become_available() {
        let (tx, rx) = bounded(1);
        tx.try_send(Message::publish()).unwrap();
        let mut send = Box::pin(tx.send_async(Message::publish()));
        assert!(poll(send.as_mut()).is_pending());
        rx.try_recv().unwrap();
        assert!(poll(send.as_mut()).is_ready());
        rx.try_recv().unwrap();
        let mut recv = Box::pin(rx.recv_async());
        assert!(poll(recv.as_mut()).is_pending());
        tx.try_send(Message::publish()).unwrap();
        assert!(poll(recv.as_mut()).is_ready());
    }

    #[test]
    fn fence_wakes_registered_blocking_sender_on_other_lane() {
        let gate = Arc::default();
        let (normal, _rx) = channel(Some(1), Arc::clone(&gate), false);
        let (control, _control_rx) = channel(Some(1), gate, false);
        control.try_send(Message::publish()).unwrap();
        let wake = Arc::clone(&control.0.writable);
        let (done, result) = std::sync::mpsc::channel();
        let worker =
            std::thread::spawn(move || done.send(control.send(Message::publish())).unwrap());
        let limit = Instant::now() + Duration::from_secs(2);
        while wake.blocking_waiters.load(Ordering::SeqCst) == 0 {
            assert!(Instant::now() < limit, "sender did not register");
            std::thread::yield_now();
        }
        normal.try_send(Message::fence()).unwrap();
        assert!(
            result
                .recv_timeout(Duration::from_secs(2))
                .unwrap()
                .unwrap_err()
                .0
                .closing
        );
        worker.join().unwrap();
    }

    #[test]
    fn capacity_and_receiver_loss_wake_registered_blocking_senders() {
        for disconnect in [false, true] {
            let (tx, rx) = bounded(1);
            tx.try_send(Message::publish()).unwrap();
            let wake = Arc::clone(&tx.0.writable);
            let (done, result) = std::sync::mpsc::channel();
            let worker =
                std::thread::spawn(move || done.send(tx.send(Message::publish())).unwrap());
            let limit = Instant::now() + Duration::from_secs(2);
            while wake.blocking_waiters.load(Ordering::SeqCst) == 0 {
                assert!(Instant::now() < limit, "sender did not register");
                std::thread::yield_now();
            }
            if disconnect {
                drop(rx);
            } else {
                rx.try_recv().unwrap();
            }
            assert_eq!(
                result
                    .recv_timeout(Duration::from_secs(2))
                    .unwrap()
                    .is_err(),
                disconnect
            );
            worker.join().unwrap();
        }
    }

    #[test]
    fn only_final_sender_loss_wakes_an_empty_receiver() {
        let (tx, rx) = bounded::<Message>(1);
        let other = tx.clone();
        let wakes = Arc::new(WakeCount::default());
        let waker = Waker::from(Arc::clone(&wakes));
        let mut receive = Box::pin(rx.recv_async());
        assert!(
            receive
                .as_mut()
                .poll(&mut Context::from_waker(&waker))
                .is_pending()
        );
        drop(other);
        assert_eq!(wakes.0.load(Ordering::Relaxed), 0);
        drop(tx);
        assert!(wakes.0.load(Ordering::Relaxed) > 0);
        assert!(matches!(
            poll(receive.as_mut()),
            Poll::Ready(Err(RecvError::Disconnected))
        ));
    }

    #[tokio::test]
    async fn already_expired_fence_is_ready_before_polling_transport_work() {
        let (tx, rx) = bounded(1);
        tx.try_send(Message {
            timeout: Some(Duration::ZERO),
            ..Message::fence()
        })
        .unwrap();
        let mut expired = Box::pin(rx.gate().expired());
        assert!(poll(expired.as_mut()).is_ready());
    }

    #[tokio::test]
    async fn active_deadline_waiter_observes_new_fence_and_deadline_clear() {
        let (tx, rx) = bounded(1);
        let mut expired = Box::pin(rx.gate().expired());
        assert!(poll(expired.as_mut()).is_pending());
        tx.try_send(Message {
            timeout: Some(Duration::ZERO),
            ..Message::fence()
        })
        .unwrap();
        tokio::time::timeout(Duration::from_secs(1), &mut expired)
            .await
            .unwrap();
        rx.gate().clear_deadline();
        let mut expired = Box::pin(rx.gate().expired());
        assert!(poll(expired.as_mut()).is_pending());
    }

    #[derive(Debug)]
    struct Message {
        fence: bool,
        timeout: Option<Duration>,
        sequence: u64,
        closing: bool,
    }
    impl Message {
        fn publish() -> Self {
            Self {
                fence: false,
                timeout: None,
                sequence: 0,
                closing: false,
            }
        }
        fn fence() -> Self {
            Self {
                fence: true,
                ..Self::publish()
            }
        }
    }
    impl Item for Message {
        fn fence(&self) -> Option<Option<Duration>> {
            self.fence.then_some(self.timeout)
        }
        fn admitted(&mut self, sequence: u64, _: Option<Instant>) {
            self.sequence = sequence;
        }
        fn closing(&mut self) {
            self.closing = true;
        }
    }
    fn poll<F: Future>(future: std::pin::Pin<&mut F>) -> Poll<F::Output> {
        future.poll(&mut Context::from_waker(Waker::noop()))
    }

    #[test]
    fn failed_try_fence_leaves_admission_open() {
        let (tx, rx) = bounded(1);
        tx.try_send(Message::publish()).unwrap();
        assert!(matches!(
            tx.try_send(Message::fence()),
            Err(TrySendError::Full(_))
        ));
        assert_eq!(rx.gate().snapshot().0, None);
        rx.try_recv().unwrap();
        tx.try_send(Message::publish()).unwrap();
    }

    #[tokio::test]
    async fn deadline_starts_after_capacity_wait() {
        let (tx, rx) = bounded(1);
        tx.try_send(Message::publish()).unwrap();
        let timeout = Duration::from_millis(10);
        let mut send = Box::pin(tx.send_async(Message {
            timeout: Some(timeout),
            ..Message::fence()
        }));
        assert!(poll(send.as_mut()).is_pending());
        tokio::time::sleep(timeout * 2).await;
        assert_eq!(rx.gate().snapshot(), (None, None));
        rx.try_recv().unwrap();
        let before_admission = Instant::now();
        send.await.unwrap();
        assert!(rx.gate().snapshot().1.unwrap() >= before_admission + timeout);
    }

    #[test]
    fn completed_rendezvous_cannot_be_reused() {
        let (tx, rx) = bounded(0);
        let mut receive = Box::pin(rx.recv_async());
        assert!(poll(receive.as_mut()).is_pending());
        tx.try_send(Message::publish()).unwrap();
        assert!(poll(receive.as_mut()).is_ready());
        assert!(matches!(
            tx.try_send(Message::fence()),
            Err(TrySendError::Full(_))
        ));
        assert_eq!(rx.gate().snapshot().0, None);
    }

    #[test]
    fn cancelled_capacity_wait_does_not_install_fence() {
        let (tx, rx) = bounded(1);
        tx.try_send(Message::publish()).unwrap();
        let mut send = Box::pin(tx.send_async(Message::fence()));
        assert!(poll(send.as_mut()).is_pending());
        drop(send);
        assert_eq!(rx.gate().snapshot().0, None);
        rx.try_recv().unwrap();
        tx.try_send(Message::publish()).unwrap();
    }

    #[test]
    fn fence_closes_both_lanes_and_first_admission_wins() {
        let gate = Arc::default();
        let (normal, rx) = channel(Some(2), Arc::clone(&gate), false);
        let (control, _control_rx) = channel(Some(2), Arc::clone(&gate), false);
        let (immediate, _immediate_rx) = channel(None, gate, true);
        normal.try_send(Message::publish()).unwrap();
        normal.try_send(Message::fence()).unwrap();
        for tx in [&normal, &control] {
            assert!(matches!(
                tx.try_send(Message::publish()),
                Err(TrySendError::Disconnected(Message { closing: true, .. }))
            ));
        }
        assert!(normal.try_send(Message::fence()).is_err());
        assert_eq!(rx.try_recv().unwrap().sequence, 1);
        assert_eq!(rx.try_recv().unwrap().sequence, 2);
        immediate.try_send(Message::publish()).unwrap();
    }

    #[test]
    fn termination_closes_every_lane() {
        let gate = Arc::default();
        let (normal, _rx) = channel(Some(1), Arc::clone(&gate), false);
        let (control, _control_rx) = channel(Some(1), Arc::clone(&gate), false);
        let (immediate, _immediate_rx) = channel(None, Arc::clone(&gate), true);

        gate.terminate();

        assert!(gate.is_terminated());
        for sender in [&normal, &control, &immediate] {
            assert!(matches!(
                sender.try_send(Message::publish()),
                Err(TrySendError::Disconnected(Message { closing: false, .. }))
            ));
        }
    }

    #[derive(Debug)]
    struct Ordinary(u8);

    impl Item for Ordinary {
        const ORDERED: bool = false;
    }

    #[test]
    fn buffered_lengths_follow_admission_promotion_and_closure() {
        let (tx, rx) = bounded(2);
        let check_len = |expected| {
            assert_eq!(tx.len(), expected);
            assert_eq!(rx.len(), expected);
        };
        check_len(0);
        tx.send(Ordinary(1)).unwrap();
        check_len(1);
        tx.try_send(Ordinary(2)).unwrap();
        let mut third = Box::pin(tx.send_async(Ordinary(3)));
        let mut fourth = Box::pin(tx.send_async(Ordinary(4)));
        assert!(poll(third.as_mut()).is_pending());
        assert!(poll(fourth.as_mut()).is_pending());
        check_len(2);
        assert_eq!(rx.try_recv().unwrap().0, 1);
        assert!(matches!(poll(third.as_mut()), Poll::Ready(Ok(()))));
        check_len(2);
        assert_eq!(rx.drain().map(|item| item.0).collect::<Vec<_>>(), [2, 3]);
        assert!(matches!(poll(fourth.as_mut()), Poll::Ready(Ok(()))));
        check_len(1);
        rx.close();
        assert!(tx.is_disconnected() && rx.is_disconnected());
        check_len(1);
        assert_eq!(rx.try_recv().unwrap().0, 4);
        check_len(0);
        assert!(matches!(rx.try_recv(), Err(TryRecvError::Disconnected)));
    }

    #[test]
    fn cancelling_a_woken_receiver_does_not_strand_a_burst() {
        for (tx, rx) in [bounded(2), unbounded()] {
            for _ in 0..2 {
                let mut cancelled = Box::pin(rx.recv_async());
                let mut live = Box::pin(rx.recv_async());
                assert!(poll(cancelled.as_mut()).is_pending());
                let wakes = Arc::new(WakeCount::default());
                let waker = Waker::from(Arc::clone(&wakes));
                assert!(
                    live.as_mut()
                        .poll(&mut Context::from_waker(&waker))
                        .is_pending()
                );
                tx.try_send(Ordinary(1)).unwrap();
                tx.send(Ordinary(2)).unwrap();
                drop(cancelled);
                assert_eq!(wakes.0.load(Ordering::Relaxed), 1);
                assert!(matches!(poll(live.as_mut()), Poll::Ready(Ok(Ordinary(1)))));
                assert_eq!(rx.try_recv().unwrap().0, 2);
                assert!(rx.is_empty());
            }
            tx.try_send(Ordinary(3)).unwrap();
            drop(rx);
            assert!(tx.is_empty() && tx.is_disconnected());
        }
    }

    #[test]
    fn receiver_first_rendezvous_retires_only_the_consumed_slot() {
        let (tx, rx) = bounded(0);
        let mut first = Box::pin(rx.recv_async());
        let mut second = Box::pin(rx.recv_async());
        assert!(poll(first.as_mut()).is_pending());
        assert!(poll(second.as_mut()).is_pending());
        tx.send(Ordinary(1)).unwrap();
        let mut send = Box::pin(tx.send_async(Ordinary(2)));
        assert!(matches!(poll(send.as_mut()), Poll::Ready(Ok(()))));
        assert_eq!(rx.len(), 2);
        assert!(matches!(
            poll(second.as_mut()),
            Poll::Ready(Ok(Ordinary(1)))
        ));
        assert!(matches!(
            tx.try_send(Ordinary(3)),
            Err(TrySendError::Full(_))
        ));
        drop(first);
        assert_eq!(rx.try_recv().unwrap().0, 2);
        assert!(matches!(
            tx.try_send(Ordinary(4)),
            Err(TrySendError::Full(_))
        ));
    }

    #[tokio::test]
    async fn blocking_and_async_producers_make_progress_across_empty_transitions() {
        for capacity in [0, 1, 8] {
            let (tx, rx) = bounded(capacity);
            let blocking = tx.clone();
            let worker = tokio::task::spawn_blocking(move || {
                for i in 0..128 {
                    blocking.send(Ordinary(i)).unwrap();
                }
            });
            let task = tokio::spawn(async move {
                for i in 128..=255 {
                    tx.send_async(Ordinary(i)).await.unwrap();
                }
            });
            let mut seen = [false; 256];
            tokio::time::timeout(Duration::from_secs(5), async {
                while let Ok(Ordinary(i)) = rx.recv_async().await {
                    assert!(!std::mem::replace(&mut seen[usize::from(i)], true));
                }
            })
            .await
            .expect("receiver stalled");
            worker.await.unwrap();
            task.await.unwrap();
            assert!(seen.into_iter().all(|received| received));
            assert!(rx.is_empty() && rx.is_disconnected());
        }
    }

    #[test]
    fn channel_debug_omits_buffered_requests_and_rendezvous_offers() {
        for capacity in [1, 0] {
            let (tx, rx) = bounded(capacity);
            let mut send = Box::pin(tx.send_async(Ordinary(42)));
            assert_eq!(poll(send.as_mut()).is_ready(), capacity == 1);
            assert!(!format!("{tx:?}").contains("Ordinary(42)"));
            assert!(!format!("{rx:?}").contains("Ordinary(42)"));
        }
    }

    #[test]
    fn ordinary_rendezvous_matches_waiting_senders_without_repolling_them() {
        let (tx, rx) = bounded(0);
        let mut cancelled = Box::pin(tx.send_async(Ordinary(1)));
        let mut first = Box::pin(tx.send_async(Ordinary(2)));
        let mut second = Box::pin(tx.send_async(Ordinary(3)));
        let mut rejected = Box::pin(tx.send_async(Ordinary(4)));
        for send in [&mut cancelled, &mut first, &mut second, &mut rejected] {
            assert!(poll(send.as_mut()).is_pending());
        }
        assert!(rx.is_empty());
        assert_eq!(rx.drain().count(), 0);
        drop(cancelled);
        assert_eq!(rx.try_recv().unwrap().0, 2);
        assert!(matches!(
            poll(Box::pin(rx.recv_async()).as_mut()),
            Poll::Ready(Ok(Ordinary(3)))
        ));
        rx.close();
        assert!(matches!(poll(first.as_mut()), Poll::Ready(Ok(()))));
        assert!(matches!(poll(second.as_mut()), Poll::Ready(Ok(()))));
        assert!(matches!(rx.try_recv(), Err(TryRecvError::Disconnected)));
        assert!(matches!(
            poll(rejected.as_mut()),
            Poll::Ready(Err(SendError(Ordinary(4))))
        ));
    }

    #[test]
    fn ordinary_bounded_handoff_prevents_new_senders_from_bypassing_waiters() {
        use futures_util::FutureExt;
        let (tx, rx) = bounded(1);
        tx.try_send(Ordinary(0)).unwrap();
        let mut sends: Vec<_> = (1..=8)
            .map(|i| Box::pin(tx.send_async(Ordinary(i))))
            .collect();
        let counts: Vec<_> = sends
            .iter()
            .map(|_| Arc::new(WakeCount::default()))
            .collect();
        for (send, count) in sends.iter_mut().zip(&counts) {
            let waker = Waker::from(count.clone());
            assert!(
                send.as_mut()
                    .poll(&mut Context::from_waker(&waker))
                    .is_pending()
            );
        }
        for (i, send) in sends.iter_mut().enumerate() {
            let item = if i % 2 == 0 {
                rx.try_recv().unwrap()
            } else {
                rx.recv_async().now_or_never().unwrap().unwrap()
            };
            assert_eq!(usize::from(item.0), i);
            assert!(matches!(
                tx.try_send(Ordinary(9)),
                Err(TrySendError::Full(_))
            ));
            for (id, count) in counts.iter().enumerate() {
                assert_eq!(count.0.load(Ordering::Relaxed), usize::from(id <= i));
            }
            assert!(matches!(poll(send.as_mut()), Poll::Ready(Ok(()))));
        }
        assert_eq!(rx.try_recv().unwrap().0, 8);
    }

    #[test]
    fn ordinary_bounded_drain_admits_only_live_waiters_after_the_snapshot() {
        let (tx, rx) = bounded(2);
        tx.try_send(Ordinary(1)).unwrap();
        tx.try_send(Ordinary(2)).unwrap();
        let mut cancelled = Box::pin(tx.send_async(Ordinary(3)));
        let mut first = Box::pin(tx.send_async(Ordinary(4)));
        let mut second = Box::pin(tx.send_async(Ordinary(5)));
        let mut last = Box::pin(tx.send_async(Ordinary(6)));
        for send in [&mut cancelled, &mut first, &mut second, &mut last] {
            assert!(poll(send.as_mut()).is_pending());
        }
        drop(cancelled);
        assert_eq!(rx.drain().map(|item| item.0).collect::<Vec<_>>(), [1, 2]);
        rx.close();
        assert!(matches!(poll(first.as_mut()), Poll::Ready(Ok(()))));
        assert!(matches!(poll(second.as_mut()), Poll::Ready(Ok(()))));
        assert!(matches!(
            poll(last.as_mut()),
            Poll::Ready(Err(SendError(Ordinary(6))))
        ));
        assert_eq!(rx.drain().map(|item| item.0).collect::<Vec<_>>(), [4, 5]);
    }

    #[test]
    fn ordinary_rendezvous_wakes_only_the_matched_sender() {
        use futures_util::FutureExt;
        let (tx, rx) = bounded(0);
        let mut sends: Vec<_> = (0..32)
            .map(|i| Box::pin(tx.send_async(Ordinary(i))))
            .collect();
        let counts: Vec<_> = sends
            .iter()
            .map(|_| Arc::new(WakeCount::default()))
            .collect();
        for (send, count) in sends.iter_mut().zip(&counts) {
            let waker = Waker::from(count.clone());
            assert!(
                send.as_mut()
                    .poll(&mut Context::from_waker(&waker))
                    .is_pending()
            );
        }
        for (index, send) in sends.iter_mut().enumerate() {
            let item = if index % 2 == 0 {
                rx.try_recv().unwrap()
            } else {
                rx.recv_async().now_or_never().unwrap().unwrap()
            };
            assert_eq!(usize::from(item.0), index);
            for (id, count) in counts.iter().enumerate() {
                assert_eq!(count.0.load(Ordering::Relaxed), usize::from(id <= index));
            }
            assert!(matches!(poll(send.as_mut()), Poll::Ready(Ok(()))));
        }
        assert!(rx.is_empty());
    }

    #[test]
    fn ordinary_queues_match_or_return_blocking_and_async_waiters_on_receiver_loss() {
        for (capacity, receive) in [(0, false), (0, true), (1, false), (1, true)] {
            let (tx, rx) = bounded(capacity);
            if capacity == 1 {
                tx.try_send(Ordinary(0)).unwrap();
            }
            let worker = {
                let tx = tx.clone();
                std::thread::spawn(move || tx.send(Ordinary(1)))
            };
            let limit = Instant::now() + Duration::from_secs(2);
            while rx.0.queue.lock().unwrap().offers.is_empty() {
                assert!(Instant::now() < limit);
                std::thread::yield_now();
            }
            let mut send = Box::pin(tx.send_async(Ordinary(2)));
            let count = Arc::new(WakeCount::default());
            let waker = Waker::from(count.clone());
            assert!(
                send.as_mut()
                    .poll(&mut Context::from_waker(&waker))
                    .is_pending()
            );
            if receive {
                let expected = if capacity == 0 { 1 } else { 0 };
                assert_eq!(rx.try_recv().unwrap().0, expected);
                assert_eq!(count.0.load(Ordering::Relaxed), 0);
                rx.close();
                if capacity == 1 {
                    assert_eq!(rx.try_recv().unwrap().0, 1);
                }
            } else {
                drop(rx);
            }
            assert_eq!(count.0.load(Ordering::Relaxed), 1);
            assert!(matches!(
                poll(send.as_mut()),
                Poll::Ready(Err(SendError(Ordinary(2))))
            ));
            let result = worker.join().unwrap();
            if receive {
                result.unwrap();
            } else {
                assert!(matches!(result, Err(SendError(Ordinary(1)))));
            }
        }
    }

    #[test]
    fn empty_lanes_bound_waiter_storage_after_matching_or_cancellation() {
        for capacity in [0, 1] {
            for cancel in [false, true] {
                let (tx, rx) = bounded(capacity);
                if capacity == 1 {
                    tx.try_send(Ordinary(0)).unwrap();
                }
                let mut sends: Vec<_> = (0..4 * RETAINED_OFFER_CAPACITY)
                    .map(|_| Box::pin(tx.send_async(Ordinary(1))))
                    .collect();
                for send in &mut sends {
                    assert!(poll(send.as_mut()).is_pending());
                }
                assert!(rx.0.lock_queue().offers.capacity() > RETAINED_OFFER_CAPACITY);
                for mut send in sends {
                    if !cancel {
                        rx.try_recv().unwrap();
                        assert!(matches!(poll(send.as_mut()), Poll::Ready(Ok(()))));
                    }
                }
                assert!(rx.0.lock_queue().offers.capacity() <= RETAINED_OFFER_CAPACITY);

                // A small burst can reuse its slots while the receiver is live.
                let mut send = Box::pin(tx.send_async(Ordinary(2)));
                assert!(poll(send.as_mut()).is_pending());
                let warm = rx.0.lock_queue().offers.capacity();
                drop(send);
                assert_eq!(rx.0.lock_queue().offers.capacity(), warm);
                rx.close();
                assert_eq!(rx.0.lock_queue().offers.capacity(), 0);
            }
        }
    }

    #[test]
    fn closed_lanes_return_requests_in_reverse_order_after_cancellation() {
        for capacity in [0, 1] {
            let (tx, rx) = bounded(capacity);
            if capacity == 1 {
                tx.try_send(Ordinary(0)).unwrap();
            }
            let mut sends: Vec<_> = (1..=128)
                .map(|id| {
                    let mut send = Box::pin(tx.send_async(Ordinary(id)));
                    assert!(poll(send.as_mut()).is_pending());
                    (id, send)
                })
                .collect();
            rx.close();
            // Each of the last senders moves into the cancelled sender's slot
            // just before it reclaims its own request.
            drop(sends.remove(sends.len() / 2));
            rx.close();
            for (expected, mut send) in sends.into_iter().rev() {
                assert!(matches!(
                    poll(send.as_mut()),
                    Poll::Ready(Err(SendError(Ordinary(id)))) if id == expected
                ));
            }
            assert_eq!(rx.drain().count(), capacity);
            assert_eq!(tx.0.queue.lock().unwrap().offers.capacity(), 0);
        }
    }

    #[test]
    fn closing_an_ordinary_lane_rejects_blocked_sends_and_preserves_accepted_work() {
        let (tx, rx) = bounded(1);
        tx.try_send(Ordinary(1)).unwrap();
        let mut send = Box::pin(tx.send_async(Ordinary(2)));
        assert!(poll(send.as_mut()).is_pending());
        let mut cancelled = Box::pin(tx.send_async(Ordinary(4)));
        assert!(poll(cancelled.as_mut()).is_pending());
        let worker = {
            let tx = tx.clone();
            std::thread::spawn(move || tx.send(Ordinary(3)))
        };
        let limit = Instant::now() + Duration::from_secs(2);
        while tx.0.queue.lock().unwrap().offers.len() != 3 {
            assert!(Instant::now() < limit);
            std::thread::yield_now();
        }
        rx.close();
        drop(cancelled);
        assert!(matches!(
            poll(send.as_mut()),
            Poll::Ready(Err(SendError(Ordinary(2))))
        ));
        assert!(matches!(
            worker.join().unwrap(),
            Err(SendError(Ordinary(3)))
        ));
        assert_eq!(rx.try_recv().unwrap().0, 1);
        assert!(matches!(rx.try_recv(), Err(TryRecvError::Disconnected)));
        assert!(tx.is_disconnected());
    }

    #[test]
    fn termination_wakes_capacity_waiters() {
        let (tx, rx) = bounded(1);
        tx.try_send(Message::publish()).unwrap();
        let mut send = Box::pin(tx.send_async(Message::publish()));
        assert!(poll(send.as_mut()).is_pending());

        rx.gate().terminate();

        assert!(matches!(
            poll(send.as_mut()),
            Poll::Ready(Err(SendError(Message { closing: false, .. })))
        ));
    }

    #[test]
    fn zero_capacity_requires_a_live_receiver_wait() {
        let (tx, rx) = bounded(0);
        assert!(matches!(
            tx.try_send(Message::fence()),
            Err(TrySendError::Full(_))
        ));
        let mut receive = Box::pin(rx.recv_async());
        assert!(poll(receive.as_mut()).is_pending());
        drop(receive);
        assert!(matches!(
            tx.try_send(Message::fence()),
            Err(TrySendError::Full(_))
        ));
        let mut receive = Box::pin(rx.recv_async());
        assert!(poll(receive.as_mut()).is_pending());
        tx.try_send(Message::fence()).unwrap();
        assert!(matches!(
            poll(receive.as_mut()),
            Poll::Ready(Ok(Message { fence: true, .. }))
        ));
        assert_eq!(rx.gate().snapshot().0, Some(1));
    }

    #[tokio::test]
    async fn fence_wakes_a_sender_waiting_on_another_full_lane() {
        let gate = Arc::default();
        let (normal, _rx) = channel(Some(1), Arc::clone(&gate), false);
        let (control, _control_rx) = channel(Some(1), gate, false);
        control.try_send(Message::publish()).unwrap();
        let mut send = Box::pin(control.send_async(Message::publish()));
        assert!(poll(send.as_mut()).is_pending());
        normal.try_send(Message::fence()).unwrap();
        assert!(send.await.unwrap_err().0.closing);
    }

    #[test]
    fn blocking_rendezvous_and_receiver_loss_wake_senders() {
        let (tx, rx) = bounded(0);
        let worker = std::thread::spawn(move || tx.send(Message::publish()));
        drop(rx);
        assert!(worker.join().unwrap().is_err());
    }
}
