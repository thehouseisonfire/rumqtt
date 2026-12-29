//! A manual delivery has one identity from receipt through PUBACK or PUBREC.
//! The protocol state owns the pending table. The client reads that same table
//! only to bind raw ACKs, which carry no receipt, before waiting for admission.

use std::collections::HashMap;
use std::num::NonZeroU64;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;
use tokio::time::Instant;

const WARM_CAPACITY_LIMIT: usize = 128;
const IDLE_GRACE: Duration = Duration::from_secs(30);

/// A local receipt. Packet IDs alone are reusable, even within a read batch.
pub type AckDelivery = NonZeroU64;

// Standalone states can be installed in any event loop. Allocate from one
// namespace so their receipts never alias another client's receipts.
#[cfg(target_has_atomic = "64")]
fn next_delivery() -> AckDelivery {
    use std::sync::atomic::AtomicU64;
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NonZeroU64::new(NEXT.fetch_add(1, Ordering::Relaxed)).expect("manual delivery IDs exhausted")
}

#[cfg(not(target_has_atomic = "64"))]
fn next_delivery() -> AckDelivery {
    static LAST: Mutex<u64> = Mutex::new(0);
    let mut last = LAST.lock().unwrap();
    *last = last.checked_add(1).expect("manual delivery IDs exhausted");
    NonZeroU64::new(*last).unwrap()
}

#[derive(Clone, Debug)]
struct Delivery {
    id: AckDelivery,
    qos2: bool,
    // Direct receives share one adoption decision across snapshots. The first
    // adoption records the owner. Earlier completion seals it with an empty Weak.
    adoption: Option<Arc<OnceLock<Weak<AckSubmissions>>>>,
}

#[derive(Clone, Debug, Default)]
struct Pending {
    entries: HashMap<u16, Delivery>,
    connection: u64,
}

impl Pending {
    fn release_if_empty(&mut self) {
        if self.entries.is_empty() && self.entries.capacity() > WARM_CAPACITY_LIMIT {
            self.entries = HashMap::new();
        }
    }

    fn retain_qos2(&mut self) {
        self.entries.retain(|_, delivery| delivery.qos2);
        self.release_if_empty();
    }
}

#[derive(Debug, Default)]
struct Table {
    pending: Mutex<Pending>,
    active: AtomicBool,
}

impl Clone for Table {
    fn clone(&self) -> Self {
        Self {
            pending: Mutex::new(self.pending.lock().unwrap().clone()),
            active: AtomicBool::new(false),
        }
    }
}

/// Whether an acknowledgement is an explicit decision or a protocol response.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AckSource {
    Request,
    IncomingPublish,
}

/// Manual receives belonging to this MQTT state. Direct receives detach until
/// adoption. Explicit completion retires the same receipt across snapshots.
#[derive(Debug, Default)]
pub struct AckTracking {
    table: Arc<Table>,
    owner: Option<Weak<AckSubmissions>>,
    has_deliveries: bool,
    reclaim_at: Option<Instant>,
}

impl Clone for AckTracking {
    fn clone(&self) -> Self {
        Self {
            table: Arc::new((*self.table).clone()),
            owner: self.owner.clone(),
            has_deliveries: self.has_deliveries,
            reclaim_at: self.reclaim_at,
        }
    }
}

type ParkedReceipts = Mutex<HashMap<u16, AckDelivery>>;

/// Redirect hops share the remaining receipts for the same parked origin.
#[derive(Clone, Debug)]
pub struct PendingManualQos2(Arc<ParkedReceipts>);

impl AckTracking {
    /// Installs the state's table, returning whether this is the same connection.
    pub fn attach(&mut self, owner: &Arc<AckSubmissions>) -> bool {
        let same_owner = self
            .owner
            .as_ref()
            .is_some_and(|previous| previous.as_ptr() == Arc::as_ptr(owner));
        if same_owner && self.table.active.load(Ordering::Relaxed) {
            return true;
        }
        if !same_owner {
            if self.owner.is_some() {
                // A state moved from another client cannot install its receipts.
                *self = Self::default();
            }
            self.owner = Some(Arc::downgrade(owner));
        }

        let mut active = owner.0.lock().unwrap();
        let pending = Arc::make_mut(&mut self.table).pending.get_mut().unwrap();
        let mut old = active.table.pending.lock().unwrap();
        let same_connection = same_owner && pending.connection == old.connection;
        if !same_owner {
            old.connection += 1;
        }
        // Never revive a completed receipt by installing an older snapshot.
        // A detached receive may introduce a new delivery exactly once.
        pending.entries.retain(|pkid, delivery| {
            let current = old.entries.get(pkid).map(|entry| entry.id);
            let adoption = delivery.adoption.take();
            current == Some(delivery.id)
                || ((!same_owner || (same_connection && current.is_none_or(|id| delivery.id > id)))
                    && adoption.is_some_and(|slot| slot.set(Arc::downgrade(owner)).is_ok()))
        });
        pending.release_if_empty();
        self.reclaim_at = None;
        pending.connection = old.connection;
        self.has_deliveries = !pending.entries.is_empty();
        // complete() checks this flag under the same lock. Once the receipts
        // have been copied, a late completion must follow the registry.
        active.table.active.store(false, Ordering::Relaxed);
        drop(old);
        self.table.active.store(true, Ordering::Relaxed);
        active.table = Arc::clone(&self.table);
        same_connection
    }

    pub fn make_local(&mut self) {
        Arc::make_mut(&mut self.table);
    }

    #[must_use]
    pub fn receive(&mut self, pkid: u16, retry: bool, qos2: bool) -> AckDelivery {
        let mut pending = self.table.pending.lock().unwrap();
        let active = self.table.active.load(Ordering::Relaxed);
        if retry
            && let Some(delivery) = pending.entries.get(&pkid)
            && delivery.qos2 == qos2
        {
            let id = delivery.id;
            if active {
                return id;
            }

            // A snapshot may still contain a receipt retired by another copy.
            // An unclaimed direct receive is still pending locally.
            let owner = match &delivery.adoption {
                Some(slot) => slot.get(),
                None => self.owner.as_ref(),
            };
            let Some(owner) = owner else { return id };
            let owner = owner.upgrade();
            // Registry operations acquire the registry lock before the table.
            drop(pending);
            if owner.is_some_and(|owner| owner.is_outstanding(pkid, id)) {
                return id;
            }
            pending = self.table.pending.lock().unwrap();
        }
        let id = next_delivery();
        let adoption = (!active).then(|| Arc::new(OnceLock::new()));
        pending
            .entries
            .insert(pkid, Delivery { id, qos2, adoption });
        drop(pending);
        self.reclaim_at = None;
        self.has_deliveries = true;
        id
    }

    pub fn complete(&mut self, pkid: u16, source: AckSource) {
        if !self.has_deliveries {
            return;
        }

        let mut pending = self.table.pending.lock().unwrap();
        let completed = pending.entries.remove(&pkid);
        self.has_deliveries = !pending.entries.is_empty();
        if self.table.active.load(Ordering::Relaxed) {
            if !self.has_deliveries && pending.entries.capacity() > WARM_CAPACITY_LIMIT {
                self.reclaim_at = Some(Instant::now() + IDLE_GRACE);
            }
            return;
        }

        // Detached tables have no idle timer. Drop the table lock before
        // retiring a receipt, since registry operations lock the registry first.
        pending.release_if_empty();
        drop(pending);
        // An automatic reply generated by a detached receive belongs only to
        // that copy, even when it used the live delivery's packet ID.
        if source == AckSource::IncomingPublish {
            return;
        }
        let Some(delivery) = completed else { return };
        let owner = match &delivery.adoption {
            Some(slot) => slot.get_or_init(Weak::new).upgrade(),
            None => self.owner.as_ref().and_then(Weak::upgrade),
        };
        if let Some(owner) = owner {
            owner.retire(pkid, delivery.id);
        }
    }

    /// Keep burst capacity warm across short gaps. The deadline lives on the
    /// tracker so unrelated I/O and cancelled polls cannot restart the wait.
    pub async fn reclaim_idle(&mut self) {
        if let Some(deadline) = self.reclaim_at {
            tokio::time::sleep_until(deadline).await;
            self.table.pending.lock().unwrap().release_if_empty();
            self.reclaim_at = None;
        }
    }

    #[must_use]
    pub const fn has_deliveries(&self) -> bool {
        self.has_deliveries
    }

    /// Replacing protocol state also replaces its local receipts. A checkpoint
    /// cannot authorize ACKs prepared for deliveries outside that checkpoint.
    pub fn reset_session(&mut self) {
        if self.table.active.load(Ordering::Relaxed)
            && let Some(owner) = self.owner.as_ref().and_then(Weak::upgrade)
        {
            owner.invalidate(false);
        } else {
            *self = Self::default();
        }
        self.has_deliveries = false;
        self.reclaim_at = None;
    }

    pub fn connection_lost(&mut self) {
        let pending = Arc::make_mut(&mut self.table).pending.get_mut().unwrap();
        pending.retain_qos2();
        self.reclaim_at = None;
        self.has_deliveries = !pending.entries.is_empty();
    }

    #[must_use]
    pub fn pending_qos2(&self, awaiting_pubrec: impl Fn(u16) -> bool) -> Option<PendingManualQos2> {
        // Serialize capture with retirement so a detached completion cannot
        // fall between copying the IDs and registering the parked origin.
        let owner = self.owner.as_ref()?.upgrade()?;
        let mut active = owner.0.lock().unwrap();
        let pending = self.table.pending.lock().unwrap();
        let ids: HashMap<_, _> = pending
            .entries
            .iter()
            .filter_map(|(&pkid, entry)| {
                (entry.qos2 && awaiting_pubrec(pkid)).then_some((pkid, entry.id))
            })
            .collect();
        drop(pending);
        if ids.is_empty() {
            return None;
        }
        let parked = Arc::new(Mutex::new(ids));
        active.parked = Arc::downgrade(&parked);
        drop(active);
        Some(PendingManualQos2(parked))
    }

    pub fn restore_pending_qos2(
        &mut self,
        saved: PendingManualQos2,
        mut restore_receive: impl FnMut(u16) -> bool,
    ) {
        let mut pending = self.table.pending.lock().unwrap();
        // Lock the live table before the parked receipts, as in retire().
        // Consume the saved set once, including any copies held by earlier hops.
        let remaining = std::mem::take(&mut *saved.0.lock().unwrap());
        drop(saved);
        for (pkid, id) in remaining {
            if let std::collections::hash_map::Entry::Vacant(entry) = pending.entries.entry(pkid)
                && restore_receive(pkid)
            {
                entry.insert(Delivery {
                    id,
                    qos2: true,
                    adoption: None,
                });
            }
        }
        self.has_deliveries = !pending.entries.is_empty();
        drop(pending);
        if self.has_deliveries {
            self.reclaim_at = None;
        }
    }
}

#[derive(Default, Debug)]
struct Active {
    table: Arc<Table>,
    // Only the redirect owns this storage. Dropping it discards the receipts.
    parked: Weak<ParkedReceipts>,
    epoch: u64,
}

/// The event loop owns the registry. Clients and queued submissions hold
/// weak references so they cannot keep receipts alive after the driver exits.
#[derive(Default, Debug)]
pub struct AckSubmissions(Mutex<Active>);

impl AckSubmissions {
    pub fn register(self: &Arc<Self>, pkid: u16, delivery: Option<AckDelivery>) -> AckSubmission {
        let active = self.0.lock().unwrap();
        // A raw ACK can bind only to an already adopted delivery. A detached
        // snapshot may contain an unrelated receive with the same packet ID.
        let expected = delivery.or_else(|| {
            let pending = active.table.pending.lock().unwrap();
            pending.entries.get(&pkid).map(|entry| entry.id)
        });
        AckSubmission {
            owner: Arc::downgrade(self),
            epoch: active.epoch,
            pkid,
            expected,
        }
    }

    fn is_outstanding(&self, pkid: u16, id: AckDelivery) -> bool {
        let active = self.0.lock().unwrap();
        // Keep the live table locked while checking for a parked receipt so
        // rollback cannot move it between the two lookups.
        let pending = active.table.pending.lock().unwrap();
        let found = pending
            .entries
            .get(&pkid)
            .is_some_and(|entry| entry.id == id)
            || active
                .parked
                .upgrade()
                .is_some_and(|parked| parked.lock().unwrap().get(&pkid) == Some(&id));
        drop(pending);
        drop(active);
        found
    }

    fn retire(&self, pkid: u16, id: AckDelivery) {
        let active = self.0.lock().unwrap();
        let mut pending = active.table.pending.lock().unwrap();
        // A detached copy can outlive packet ID reuse on the live connection.
        if let std::collections::hash_map::Entry::Occupied(entry) = pending.entries.entry(pkid)
            && entry.get().id == id
        {
            entry.remove();
            pending.release_if_empty();
        }
        if let Some(parked) = active.parked.upgrade() {
            let mut receipts = parked.lock().unwrap();
            if receipts.get(&pkid) == Some(&id) {
                receipts.remove(&pkid);
            }
        }
        // Keep restoration from moving a receipt between the two checks.
        drop(pending);
        drop(active);
    }

    pub fn discard_submissions(&self) {
        self.0.lock().unwrap().epoch += 1;
    }

    pub fn connection_lost(&self) {
        self.invalidate(true);
    }

    fn invalidate(&self, resume: bool) {
        let mut active = self.0.lock().unwrap();
        active.epoch += 1;
        let mut pending = active.table.pending.lock().unwrap();
        pending.connection += 1;
        if resume {
            pending.retain_qos2();
        } else {
            pending.entries = HashMap::new();
        }
        drop(pending);
        drop(active);
    }
}

#[derive(Debug)]
pub struct AckSubmission {
    owner: Weak<AckSubmissions>,
    epoch: u64,
    pkid: u16,
    expected: Option<AckDelivery>,
}

impl AckSubmission {
    #[must_use]
    pub fn is_stale(&self) -> bool {
        let (Some(expected), Some(owner)) = (self.expected, self.owner.upgrade()) else {
            return true;
        };
        let active = owner.0.lock().unwrap();
        if self.epoch != active.epoch {
            return true;
        }
        let pending = active.table.pending.lock().unwrap();
        let current = pending.entries.get(&self.pkid).map(|entry| entry.id);
        drop(pending);
        drop(active);
        current != Some(expected)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn capacity(tracking: &AckTracking) -> usize {
        tracking.table.pending.lock().unwrap().entries.capacity()
    }

    #[tokio::test(start_paused = true)]
    async fn recurring_bursts_reuse_storage_until_the_table_stays_empty() {
        let registry = Arc::new(AckSubmissions::default());
        let mut tracking = AckTracking::default();
        tracking.attach(&registry);
        for _ in 0..2 {
            for id in 1..=1024 {
                let _ = tracking.receive(id, false, false);
            }
            assert!(tracking.reclaim_at.is_none());
            for id in 1..=1024 {
                tracking.complete(id, AckSource::Request);
            }
            assert!(
                tokio::time::timeout(IDLE_GRACE / 2, tracking.reclaim_idle())
                    .await
                    .is_err()
            );
            assert!(capacity(&tracking) > WARM_CAPACITY_LIMIT);
        }

        let deadline = tracking.reclaim_at.unwrap();
        tracking.reclaim_idle().await;
        assert_eq!(Instant::now(), deadline);
        assert_eq!(capacity(&tracking), 0);
    }

    #[test]
    fn standalone_state_releases_oversized_storage_without_a_runtime() {
        let mut tracking = AckTracking::default();
        for id in 1..=1024 {
            let _ = tracking.receive(id, false, false);
        }
        for id in 1..=1024 {
            tracking.complete(id, AckSource::Request);
        }
        assert_eq!(capacity(&tracking), 0);
    }

    #[test]
    fn cleanup_preserves_live_receipts_and_reset_releases_the_table() {
        let registry = Arc::new(AckSubmissions::default());
        let mut tracking = AckTracking::default();
        tracking.attach(&registry);
        for id in 1..=1024 {
            let _ = tracking.receive(id, false, false);
        }
        registry.connection_lost();
        assert_eq!(capacity(&tracking), 0);

        for id in 1..=1024 {
            let _ = tracking.receive(id, false, true);
        }
        registry.connection_lost();
        let ack = registry.register(7, None);
        assert!(!ack.is_stale());
        assert!(capacity(&tracking) > WARM_CAPACITY_LIMIT);
        tracking.reset_session();
        assert!(ack.is_stale());
        assert_eq!(capacity(&tracking), 0);
        let fresh = tracking.receive(7, false, false);
        assert!(!registry.register(7, Some(fresh)).is_stale());
    }

    #[test]
    fn a_retry_shares_the_receipt_but_a_reused_id_does_not() {
        let registry = Arc::new(AckSubmissions::default());
        let mut tracking = AckTracking::default();
        tracking.attach(&registry);
        let handle = tracking.receive(7, false, false);
        let retry = tracking.receive(7, true, false);
        assert_eq!(retry, handle);
        assert!(!registry.register(7, Some(handle)).is_stale());
        let raw = registry.register(7, None);

        let fresh = tracking.receive(7, false, false);

        assert!(registry.register(7, Some(handle)).is_stale());
        assert!(raw.is_stale());
        assert!(!registry.register(7, Some(fresh)).is_stale());
    }

    #[test]
    fn standalone_retry_observes_completion_before_or_after_adoption() {
        for adopted in [false, true] {
            let registry = Arc::new(AckSubmissions::default());
            let mut original = AckTracking::default();
            let old = original.receive(7, false, false);
            let mut copy = original.clone();
            if adopted {
                original.attach(&registry);
            }
            assert_eq!(copy.receive(7, true, false), old);
            let stale = registry.register(7, Some(old));
            original.complete(7, AckSource::Request);

            let fresh = copy.receive(7, true, false);
            assert_ne!(fresh, old);
            assert_eq!(copy.receive(7, true, false), fresh);
            let current = registry.register(7, Some(fresh));
            copy.attach(&registry);
            assert!(stale.is_stale());
            assert!(registry.register(7, Some(old)).is_stale());
            assert!(!current.is_stale());
        }
    }

    #[test]
    fn adopting_a_snapshot_preserves_live_deliveries() {
        let registry = Arc::new(AckSubmissions::default());
        let mut tracking = AckTracking::default();
        tracking.attach(&registry);
        let handle = tracking.receive(7, false, false);

        let mut snapshot = tracking.clone();
        tracking.connection_lost();
        let ack = registry.register(7, Some(handle));
        assert!(!ack.is_stale());
        snapshot.attach(&registry);
        assert!(!ack.is_stale());

        let mut replacement = AckTracking::default();
        replacement.attach(&registry);
        assert!(ack.is_stale());
    }

    #[test]
    fn adopting_an_outdated_snapshot_invalidates_live_deliveries() {
        let registry = Arc::new(AckSubmissions::default());
        let mut tracking = AckTracking::default();
        tracking.attach(&registry);
        let mut snapshot = tracking.clone();

        let handle = tracking.receive(7, false, true);
        snapshot.attach(&registry);
        assert!(registry.register(7, Some(handle)).is_stale());
    }

    #[test]
    fn adopting_a_cleaned_snapshot_invalidates_its_qos1_deliveries() {
        let registry = Arc::new(AckSubmissions::default());
        let mut tracking = AckTracking::default();
        tracking.attach(&registry);
        let handle = tracking.receive(7, false, false);
        let ack = registry.register(7, Some(handle));

        let mut snapshot = tracking.clone();
        snapshot.connection_lost();
        assert!(!ack.is_stale());
        snapshot.attach(&registry);
        assert!(ack.is_stale());
    }

    #[test]
    fn adopting_a_snapshot_cannot_restore_a_completed_delivery() {
        let registry = Arc::new(AckSubmissions::default());
        let mut tracking = AckTracking::default();
        tracking.attach(&registry);
        let handle = tracking.receive(7, false, false);
        let mut snapshot = tracking.clone();

        tracking.complete(7, AckSource::Request);
        snapshot.attach(&registry);
        assert!(registry.register(7, Some(handle)).is_stale());
    }

    #[test]
    fn completion_racing_with_snapshot_adoption_retires_the_queued_ack() {
        let registry = Arc::new(AckSubmissions::default());
        let mut original = AckTracking::default();
        original.attach(&registry);
        let completed = original.receive(7, false, false);
        let pending = original.receive(8, false, true);
        let queued = registry.register(7, Some(completed));
        let mut replacement = original.clone();

        let start = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                start.wait();
                original.complete(7, AckSource::Request);
            });
            start.wait();
            replacement.attach(&registry);
        });

        assert!(queued.is_stale());
        assert!(registry.register(7, None).is_stale());
        assert!(!registry.register(8, Some(pending)).is_stale());
    }

    #[test]
    fn standalone_completion_retires_only_that_receipt_across_snapshots() {
        let registry = Arc::new(AckSubmissions::default());
        let mut tracking = AckTracking::default();
        let completed = tracking.receive(7, false, false);
        let pending = tracking.receive(8, false, true);
        let mut snapshot = tracking.clone();

        tracking.complete(7, AckSource::Request);
        snapshot.attach(&registry);

        assert!(registry.register(7, Some(completed)).is_stale());
        assert!(!registry.register(8, Some(pending)).is_stale());
    }

    #[test]
    fn detached_completion_retires_only_the_matching_live_receipt() {
        let registry = Arc::new(AckSubmissions::default());
        let mut tracking = AckTracking::default();
        tracking.attach(&registry);
        let first = tracking.receive(7, false, false);
        let other = tracking.receive(8, false, true);
        let queued = registry.register(7, None);
        let mut snapshot = tracking.clone();
        let mut stale = snapshot.clone();

        // An intervening direct receive has already detached the state.
        tracking.make_local();
        let _ = tracking.receive(9, false, false);
        tracking.complete(7, AckSource::Request);
        snapshot.attach(&registry);
        assert!(queued.is_stale());
        assert!(registry.register(7, Some(first)).is_stale());
        assert!(!registry.register(8, Some(other)).is_stale());

        let next = snapshot.receive(7, false, false);
        stale.complete(7, AckSource::Request);
        assert!(!registry.register(7, Some(next)).is_stale());
    }

    #[test]
    fn standalone_snapshot_can_complete_a_receipt_adopted_by_another_copy() {
        let registry = Arc::new(AckSubmissions::default());
        let mut standalone = AckTracking::default();
        let id = standalone.receive(7, false, true);
        let mut installed = standalone.clone();
        installed.attach(&registry);
        let ack = registry.register(7, Some(id));
        assert!(!ack.is_stale());

        standalone.complete(7, AckSource::Request);
        assert!(ack.is_stale());
    }

    #[test]
    fn automatic_reply_on_a_clone_preserves_the_original_receipt() {
        let registry = Arc::new(AckSubmissions::default());
        let mut original = AckTracking::default();
        let id = original.receive(7, false, false);
        let mut copy = original.clone();
        copy.complete(7, AckSource::IncomingPublish);
        assert!(!copy.has_deliveries());

        original.attach(&registry);
        assert!(!registry.register(7, Some(id)).is_stale());
        original.complete(7, AckSource::IncomingPublish);
        assert!(registry.register(7, Some(id)).is_stale());
    }

    #[test]
    fn parked_receipts_share_retirements_without_affecting_the_target() {
        let registry = Arc::new(AckSubmissions::default());
        let mut state = AckTracking::default();
        state.attach(&registry);
        let completed = state.receive(7, false, true);
        let pending = state.receive(8, false, true);
        let mut snapshot = state.clone();
        let mut retry = state.clone();
        let parked = state.pending_qos2(|_| true).unwrap();
        let next_hop = parked.clone();

        state.reset_session();
        let target = state.receive(7, false, true);
        assert_eq!(retry.receive(7, true, true), completed);
        snapshot.complete(7, AckSource::Request);
        assert_ne!(retry.receive(7, true, true), completed);
        snapshot.complete(8, AckSource::IncomingPublish);
        assert!(!registry.register(7, Some(target)).is_stale());

        state.reset_session();
        state.restore_pending_qos2(next_hop, |pkid| {
            assert_eq!(pkid, 8);
            true
        });
        assert!(registry.register(7, Some(completed)).is_stale());
        assert!(!registry.register(8, Some(pending)).is_stale());
        state.reset_session();
        state.restore_pending_qos2(parked, |_| panic!("restored a receipt twice"));
        assert!(!state.has_deliveries());
    }

    #[test]
    fn only_delivery_bound_acks_can_precede_adoption_of_a_direct_receive() {
        let registry = Arc::new(AckSubmissions::default());
        let mut tracking = AckTracking::default();
        tracking.attach(&registry);
        tracking.make_local();

        let early = registry.register(7, None);
        let id = tracking.receive(7, false, false);
        let raw = registry.register(7, None);
        let bound = registry.register(7, Some(id));
        tracking.attach(&registry);
        assert!(early.is_stale());
        assert!(raw.is_stale());
        assert!(!bound.is_stale());
        assert!(!registry.register(7, None).is_stale());
    }

    #[test]
    fn standalone_adoption_keeps_only_submissions_bound_to_its_delivery() {
        let registry = Arc::new(AckSubmissions::default());
        let mut current = AckTracking::default();
        current.attach(&registry);
        let original = current.receive(7, false, false);

        let mut replacement = AckTracking::default();
        let fresh = replacement.receive(7, false, false);

        let original_ack = registry.register(7, Some(original));
        let fresh_ack = registry.register(7, Some(fresh));
        let raw = registry.register(8, None);
        let mut snapshot = replacement.clone();

        replacement.attach(&registry);
        assert!(original_ack.is_stale());
        assert!(raw.is_stale());
        assert!(!fresh_ack.is_stale());

        replacement.complete(7, AckSource::Request);
        snapshot.attach(&registry);
        assert!(fresh_ack.is_stale());
    }

    #[test]
    fn disconnected_submissions_stay_stale_after_standalone_adoption() {
        let registry = Arc::new(AckSubmissions::default());
        let mut tracking = AckTracking::default();
        let handle = tracking.receive(7, false, true);
        let ack = registry.register(7, Some(handle));

        registry.connection_lost();
        tracking.attach(&registry);
        assert!(ack.is_stale());
        assert!(!registry.register(7, Some(handle)).is_stale());
    }

    #[test]
    fn adoption_does_not_restore_direct_deliveries_from_a_previous_connection() {
        let registry = Arc::new(AckSubmissions::default());
        let mut tracking = AckTracking::default();
        tracking.attach(&registry);
        let mut snapshot = tracking.clone();
        let handle = snapshot.receive(7, false, true);

        registry.connection_lost();
        snapshot.attach(&registry);
        assert!(registry.register(7, Some(handle)).is_stale());
    }

    #[test]
    fn disconnect_invalidates_submissions_and_keeps_only_session_deliveries() {
        let registry = Arc::new(AckSubmissions::default());
        let mut tracking = AckTracking::default();
        tracking.attach(&registry);
        let qos1 = tracking.receive(6, false, false);
        let qos2 = tracking.receive(7, false, true);

        let old_ack = registry.register(7, Some(qos2));

        registry.connection_lost();
        assert!(old_ack.is_stale());
        assert!(registry.register(6, Some(qos1)).is_stale());
        assert!(!registry.register(7, Some(qos2)).is_stale());
    }
}
