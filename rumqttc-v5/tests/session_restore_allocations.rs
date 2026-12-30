use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rumqttc::{
    AsyncClient, ConnectionError, Event, EventLoop, Incoming, MqttOptions, PersistedAckMode,
    PersistedPublish, PersistedQoS, PersistedRequest, PersistedSession, SessionRestoreError,
    SessionStore, SessionStoreError, SessionStoreKey,
};
use tokio::io::{AsyncWriteExt, DuplexStream};

const PAYLOAD_SIZE: usize = 1 << 20;

thread_local! {
    static PAYLOAD_ALLOCATIONS: Cell<usize> = const { Cell::new(0) };
}

struct CountingAllocator;

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if layout.size() >= PAYLOAD_SIZE {
            let _ = PAYLOAD_ALLOCATIONS.try_with(|count| count.set(count.get() + 1));
        }
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        unsafe { System.dealloc(pointer, layout) }
    }
}

type StoreFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, SessionStoreError>> + Send + 'a>>;

#[derive(Clone, Debug)]
struct LoadedCheckpoint(Arc<Mutex<Option<PersistedSession>>>);

impl SessionStore for LoadedCheckpoint {
    fn load<'a>(&'a self, _: &'a SessionStoreKey) -> StoreFuture<'a, Option<PersistedSession>> {
        // Move the loaded checkpoint so the measurement isolates recovery allocations.
        Box::pin(async { Ok(self.0.lock().unwrap().take()) })
    }

    fn save<'a>(
        &'a self,
        _: &'a SessionStoreKey,
        session: &'a PersistedSession,
    ) -> StoreFuture<'a, ()> {
        Box::pin(async {
            *self.0.lock().unwrap() = Some(session.clone());
            Ok(())
        })
    }

    fn clear<'a>(&'a self, _: &'a SessionStoreKey) -> StoreFuture<'a, ()> {
        Box::pin(async { panic!("rejected restore must not clear the checkpoint") })
    }
}

fn checkpoint(window: Option<u16>, payload_sizes: [usize; 2]) -> LoadedCheckpoint {
    let checkpoint = PersistedSession {
        format_version: 2,
        client_id: "restore-limits".into(),
        clean_start: false,
        session_expiry_interval: Some(60),
        outgoing_inflight_upper_limit: window,
        ack_mode: PersistedAckMode::Automatic,
        replay: [1, 2]
            .into_iter()
            .zip(payload_sizes)
            .map(|(pkid, size)| {
                PersistedRequest::Publish(PersistedPublish {
                    dup: true,
                    qos: PersistedQoS::AtLeastOnce,
                    retain: false,
                    topic: b"replay/window".to_vec(),
                    pkid,
                    payload: vec![0; size],
                    properties: None,
                })
            })
            .collect(),
        incoming_qos2: Vec::new(),
    };
    LoadedCheckpoint(Arc::new(Mutex::new(Some(checkpoint))))
}

fn client_for_checkpoint(
    window: Option<u16>,
    store: impl SessionStore,
) -> (AsyncClient, EventLoop) {
    let mut options = MqttOptions::new("restore-limits", "localhost");
    options
        .set_clean_start(false)
        .set_session_expiry_interval(Some(60))
        .set_session_store(store)
        .set_socket_connector(|_, _| async {
            Err::<DuplexStream, _>(std::io::Error::other("unexpected connection attempt"))
        });
    if let Some(window) = window {
        options.set_outgoing_inflight_upper_limit(window);
    }
    let builder = AsyncClient::builder(options).capacity(4);
    #[cfg(feature = "bounded-publish")]
    let builder = if window.is_none() {
        builder.publish_budget(rumqttc::PublishBudgetLimits {
            max_outstanding: 4,
            max_bytes: 512,
        })
    } else {
        builder
    };
    builder.build()
}

async fn resume_session(eventloop: &mut EventLoop) -> Result<Event, ConnectionError> {
    let (socket, mut peer) = tokio::io::duplex(1024);
    let socket = Mutex::new(Some(socket));
    eventloop.options.set_socket_connector(move |_, _| {
        let socket = socket.lock().unwrap().take().unwrap();
        async move { Ok(socket) }
    });
    peer.write_all(&[0x20, 3, 1, 0, 0]).await.unwrap();
    tokio::time::timeout(Duration::from_secs(3), eventloop.poll())
        .await
        .unwrap()
}

#[derive(Debug)]
struct FilteredCheckpoint {
    loaded: LoadedCheckpoint,
    fail_save: bool,
}

impl SessionStore for FilteredCheckpoint {
    fn load<'a>(&'a self, key: &'a SessionStoreKey) -> StoreFuture<'a, Option<PersistedSession>> {
        self.loaded.load(key)
    }

    fn save<'a>(
        &'a self,
        _: &'a SessionStoreKey,
        session: &'a PersistedSession,
    ) -> StoreFuture<'a, ()> {
        Box::pin(async move {
            let [PersistedRequest::Publish(publish)] = session.replay.as_slice() else {
                panic!("only the surviving publish should be saved");
            };
            assert_eq!(publish.pkid, 2);
            assert_eq!(publish.payload.len(), PAYLOAD_SIZE);
            assert_eq!(PAYLOAD_ALLOCATIONS.get(), 0, "payload copied before save");
            if self.fail_save {
                return Err(std::io::Error::other("failed save").into());
            }
            Ok(())
        })
    }

    fn clear<'a>(&'a self, key: &'a SessionStoreKey) -> StoreFuture<'a, ()> {
        self.loaded.clear(key)
    }
}

#[tokio::test]
async fn recovery_reuses_loaded_payloads_and_waits_for_the_filtered_checkpoint() {
    for (filter, fail_save) in [(false, false), (true, false), (true, true)] {
        let loaded = checkpoint(Some(2), [1, PAYLOAD_SIZE]);
        if filter {
            let mut session = loaded.0.lock().unwrap();
            let PersistedRequest::Publish(first) = &mut session.as_mut().unwrap().replay[0] else {
                unreachable!()
            };
            first.topic = b"invalid/#".to_vec();
        }
        let (_client, mut eventloop) =
            client_for_checkpoint(Some(2), FilteredCheckpoint { loaded, fail_save });
        PAYLOAD_ALLOCATIONS.set(0);
        let result = resume_session(&mut eventloop).await;
        assert_eq!(
            PAYLOAD_ALLOCATIONS.get(),
            0,
            "payload copied during recovery"
        );
        if fail_save {
            assert!(matches!(result, Err(ConnectionError::SessionStore(_))));
            assert!(eventloop.pending_is_empty());
            assert_eq!(
                eventloop.diagnostics().outbound.packet_identifiers_in_use,
                0
            );
        } else {
            assert!(
                matches!(result, Ok(Event::Incoming(Incoming::ConnAck(ack))) if ack.session_present)
            );
            assert_eq!(eventloop.pending_len(), if filter { 1 } else { 2 });
        }
    }
}

#[tokio::test]
async fn replay_limits_reject_loaded_checkpoints_without_copying_payloads() {
    let limits = [
        (
            Some(1),
            SessionRestoreError::OutgoingPublishWindowExceeded {
                count: 2,
                max_inflight: 1,
            },
        ),
        #[cfg(feature = "bounded-publish")]
        (None, SessionRestoreError::PublishBudgetExceeded),
    ];
    for (window, expected) in limits {
        let store = checkpoint(window, [PAYLOAD_SIZE; 2]);
        let (_client, mut eventloop) = client_for_checkpoint(window, store.clone());
        PAYLOAD_ALLOCATIONS.set(0);
        let result = tokio::time::timeout(Duration::from_secs(3), eventloop.poll())
            .await
            .unwrap();
        let allocations = PAYLOAD_ALLOCATIONS.get();
        let Err(ConnectionError::SessionRestore(error)) = result else {
            panic!("expected replay limit error, received {result:?}");
        };
        assert_eq!(error, expected);
        assert_eq!(allocations, 0);
        assert!(eventloop.pending_is_empty());
        assert!(store.0.lock().unwrap().is_none());
    }
}

#[tokio::test]
async fn recovery_removes_publishes_that_exceed_the_protocol_limit_before_charging_capacity() {
    for window in [
        Some(1),
        #[cfg(feature = "bounded-publish")]
        None,
    ] {
        let store = checkpoint(window, [268_435_455, 1]);
        let (client, mut eventloop) = client_for_checkpoint(window, store.clone());
        #[cfg(not(feature = "bounded-publish"))]
        let _client = client;

        PAYLOAD_ALLOCATIONS.set(0);
        let result = resume_session(&mut eventloop).await;
        let allocations = PAYLOAD_ALLOCATIONS.get();
        assert!(
            matches!(result, Ok(Event::Incoming(Incoming::ConnAck(ack))) if ack.session_present)
        );
        assert_eq!(allocations, 0);
        assert_eq!(eventloop.pending_len(), 1);
        assert_eq!(
            eventloop.diagnostics().outbound.packet_identifiers_in_use,
            1
        );
        let checkpoint = store.0.lock().unwrap();
        let [PersistedRequest::Publish(publish)] = &checkpoint.as_ref().unwrap().replay[..] else {
            panic!("expected the checkpoint to contain only the surviving PUBLISH");
        };
        assert_eq!(publish.pkid, 2);
        #[cfg(feature = "bounded-publish")]
        if window.is_none() {
            let budget = client.publish_budget_snapshot().unwrap();
            assert_eq!(budget.outstanding, 1);
            assert_eq!(budget.retained_bytes, b"replay/window".len() + 1);
        }
    }
}
