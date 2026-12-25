use std::collections::VecDeque;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RequestClass {
    FlowControlledPublish,
    Publish,
    Control,
    /// An ordering boundary. Only selectable at the front of the queue.
    Fence,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RequestReadiness {
    Ready,
    Blocked,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ScheduledRequest {
    pub class: RequestClass,
    pub readiness: RequestReadiness,
}

/// Scan position while new requests are appended to a blocked scheduler.
///
/// Start a new scan after changing readiness or modifying the queue other than by
/// appending requests or selecting one with `pop_next_from`.
pub struct SchedulerScan(Option<usize>);

impl Default for SchedulerScan {
    fn default() -> Self {
        Self(Some(0))
    }
}

#[derive(Debug)]
pub struct OutboundScheduler<T> {
    queue: VecDeque<T>,
}

impl<T> Default for OutboundScheduler<T> {
    fn default() -> Self {
        Self {
            queue: VecDeque::new(),
        }
    }
}

impl<T> OutboundScheduler<T> {
    pub fn push_back(&mut self, item: T) {
        self.queue.push_back(item);
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.queue.len()
    }

    pub fn clear(&mut self) {
        self.queue.clear();
    }

    pub fn drain(&mut self) -> impl Iterator<Item = T> {
        self.queue.drain(..)
    }

    pub fn iter(&self) -> impl Iterator<Item = &T> {
        self.queue.iter()
    }

    pub fn has_ready<F>(&self, classify: F) -> bool
    where
        F: Fn(&T) -> ScheduledRequest,
    {
        self.next_ready_index(&mut SchedulerScan::default(), classify)
            .is_some()
    }

    pub fn pop_next<F>(&mut self, classify: F) -> Option<T>
    where
        F: Fn(&T) -> ScheduledRequest,
    {
        self.pop_next_from(&mut SchedulerScan::default(), classify)
    }

    /// Look for a ready request, reusing a scan of the preceding blocked requests.
    pub fn pop_next_from<F>(&mut self, scan: &mut SchedulerScan, classify: F) -> Option<T>
    where
        F: Fn(&T) -> ScheduledRequest,
    {
        let index = self.next_ready_index(scan, classify)?;
        *scan = SchedulerScan::default();
        self.queue.remove(index)
    }

    fn next_ready_index<F>(&self, scan: &mut SchedulerScan, classify: F) -> Option<usize>
    where
        F: Fn(&T) -> ScheduledRequest,
    {
        let start = scan.0?;
        for (offset, item) in self.queue.range(start..).enumerate() {
            let index = start + offset;
            let request = classify(item);
            // Stop searching at the boundary, including when it is blocked at
            // the front. No later application control may cross it.
            if request.class == RequestClass::Fence {
                scan.0 = None;
                return (index == 0 && request.readiness == RequestReadiness::Ready)
                    .then_some(index);
            }
            match (request.class, request.readiness) {
                (_, RequestReadiness::Ready) if index == 0 => {
                    return Some(index);
                }
                (RequestClass::Control, RequestReadiness::Ready) => {
                    return Some(index);
                }
                (RequestClass::FlowControlledPublish, RequestReadiness::Blocked) => {}
                _ => {
                    scan.0 = None;
                    return None;
                }
            }
        }

        scan.0 = Some(self.queue.len());
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn scanning_appended_requests_visits_each_blocked_publish_once() {
        let mut scheduler = OutboundScheduler::default();
        let mut scan = SchedulerScan::default();
        let checks = Cell::new(0);
        let classify_once = |item: &Item| {
            checks.set(checks.get() + 1);
            classify(item)
        };

        for _ in 0..1024 {
            scheduler.push_back(Item::BlockedFlowPublish);
            assert!(scheduler.pop_next_from(&mut scan, classify_once).is_none());
        }
        scheduler.push_back(Item::ReadyControl);
        assert!(matches!(
            scheduler.pop_next_from(&mut scan, classify_once),
            Some(Item::ReadyControl)
        ));
        assert_eq!(checks.get(), 1025);
        assert_eq!(scheduler.len(), 1024);
    }

    #[derive(Clone, Copy)]
    enum Item {
        BlockedFlowPublish,
        ReadyFlowPublish,
        ReadyPublish,
        ReadyControl,
        Fence,
    }

    fn classify(item: &Item) -> ScheduledRequest {
        match item {
            Item::Fence => ScheduledRequest {
                class: RequestClass::Fence,
                readiness: RequestReadiness::Ready,
            },
            Item::BlockedFlowPublish => ScheduledRequest {
                class: RequestClass::FlowControlledPublish,
                readiness: RequestReadiness::Blocked,
            },
            Item::ReadyFlowPublish => ScheduledRequest {
                class: RequestClass::FlowControlledPublish,
                readiness: RequestReadiness::Ready,
            },
            Item::ReadyPublish => ScheduledRequest {
                class: RequestClass::Publish,
                readiness: RequestReadiness::Ready,
            },
            Item::ReadyControl => ScheduledRequest {
                class: RequestClass::Control,
                readiness: RequestReadiness::Ready,
            },
        }
    }

    #[test]
    fn ready_front_request_wins() {
        let mut scheduler = OutboundScheduler::default();
        scheduler.push_back(Item::ReadyFlowPublish);
        scheduler.push_back(Item::ReadyControl);

        assert!(matches!(
            scheduler.pop_next(classify),
            Some(Item::ReadyFlowPublish)
        ));
    }

    #[test]
    fn fence_and_later_control_cannot_pass_blocked_publishes() {
        for count in [1, 3] {
            let mut scheduler = OutboundScheduler::default();
            for _ in 0..count {
                scheduler.push_back(Item::BlockedFlowPublish);
            }
            scheduler.push_back(Item::Fence);
            scheduler.push_back(Item::ReadyControl);
            assert!(!scheduler.has_ready(classify));
            assert!(scheduler.pop_next(classify).is_none());
        }
    }

    #[test]
    fn preceding_control_can_progress_before_fence() {
        let mut scheduler = OutboundScheduler::default();
        scheduler.push_back(Item::BlockedFlowPublish);
        scheduler.push_back(Item::ReadyControl);
        scheduler.push_back(Item::Fence);
        assert!(matches!(
            scheduler.pop_next(classify),
            Some(Item::ReadyControl)
        ));
        assert!(scheduler.pop_next(classify).is_none());
    }

    #[test]
    fn fences_preserve_fifo_as_publishes_become_ready() {
        let mut scheduler = OutboundScheduler::default();
        scheduler.push_back(Item::BlockedFlowPublish);
        scheduler.push_back(Item::BlockedFlowPublish);
        scheduler.push_back(Item::Fence);
        scheduler.push_back(Item::Fence);
        assert!(scheduler.pop_next(classify).is_none());
        let ready = |item: &Item| {
            let mut request = classify(item);
            request.readiness = RequestReadiness::Ready;
            request
        };
        for _ in 0..2 {
            assert!(matches!(
                scheduler.pop_next(ready),
                Some(Item::BlockedFlowPublish)
            ));
        }
        for _ in 0..2 {
            assert!(matches!(scheduler.pop_next(classify), Some(Item::Fence)));
        }
        assert!(scheduler.is_empty());
    }

    #[test]
    fn control_can_pass_blocked_flow_controlled_publish() {
        let mut scheduler = OutboundScheduler::default();
        scheduler.push_back(Item::BlockedFlowPublish);
        scheduler.push_back(Item::ReadyControl);

        assert!(matches!(
            scheduler.pop_next(classify),
            Some(Item::ReadyControl)
        ));
    }

    #[test]
    fn publish_does_not_pass_blocked_flow_controlled_publish() {
        let mut scheduler = OutboundScheduler::default();
        scheduler.push_back(Item::BlockedFlowPublish);
        scheduler.push_back(Item::ReadyPublish);

        assert!(scheduler.pop_next(classify).is_none());
    }

    #[test]
    fn control_does_not_pass_ready_publish() {
        let mut scheduler = OutboundScheduler::default();
        scheduler.push_back(Item::ReadyPublish);
        scheduler.push_back(Item::ReadyControl);

        assert!(matches!(
            scheduler.pop_next(classify),
            Some(Item::ReadyPublish)
        ));
    }

    #[test]
    fn has_ready_matches_pop_next_readiness() {
        let mut scheduler = OutboundScheduler::default();
        scheduler.push_back(Item::BlockedFlowPublish);

        assert!(!scheduler.has_ready(classify));

        scheduler.push_back(Item::ReadyControl);

        assert!(scheduler.has_ready(classify));
        assert!(matches!(
            scheduler.pop_next(classify),
            Some(Item::ReadyControl)
        ));
    }
}
