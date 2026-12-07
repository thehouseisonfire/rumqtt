use std::future::{Future, poll_fn};
use std::ops::AsyncFnOnce;
use std::task::Poll;
use std::time::Duration;

use tokio::runtime::{EnterGuard, Handle, Runtime};
use tokio::time::{error::Elapsed, timeout};
use tokio_util::sync::ReusableBoxFuture;

type PollFuture<L, E> = ReusableBoxFuture<'static, (Box<L>, E)>;

/// Owns a synchronous event loop and the runtime that drives it.
pub struct SyncDriver<L, E> {
    // A suspended poll owns the event loop. Completed polls return it here.
    // If that poll unwinds, it is dropped in the runtime and both slots are empty.
    eventloop: Option<Box<L>>,
    poll: Option<PollFuture<L, E>>,
    runtime: Option<Runtime>,
}

impl<L, E> SyncDriver<L, E> {
    pub fn new(eventloop: L, runtime: Runtime) -> Self {
        Self {
            eventloop: Some(Box::new(eventloop)),
            poll: None,
            runtime: Some(runtime),
        }
    }

    pub fn eventloop(&self) -> Option<&L> {
        self.eventloop.as_deref()
    }

    pub fn eventloop_mut(&mut self) -> Option<&mut L> {
        self.eventloop.as_deref_mut()
    }

    #[allow(clippy::result_large_err)]
    pub fn try_into_parts(mut self) -> Result<(L, Runtime), Self> {
        if self.eventloop.is_none() {
            return Err(self);
        }
        if let Some(poll) = self.poll.take() {
            let runtime = self.runtime.as_ref().expect("connection owns its runtime");
            let _guard = enter_for_cleanup(runtime);
            drop(poll);
        }
        let eventloop = self.eventloop.take().expect("available event loop");
        let runtime = self.runtime.take().expect("connection owns its runtime");
        Ok((*eventloop, runtime))
    }

    pub fn recv(&mut self, poll: impl AsyncFnOnce(&mut L) -> E) -> E {
        let runtime = self.runtime.as_ref().expect("connection owns its runtime");
        if let Some(eventloop) = self.eventloop.as_deref_mut() {
            return runtime.block_on(poll(eventloop));
        }
        let (eventloop, event) = runtime.block_on(async {
            let mut pending = self
                .poll
                .take()
                .expect("event loop poll previously panicked");
            let output = (&mut pending).await;
            self.poll = Some(pending);
            output
        });
        self.eventloop = Some(eventloop);
        event
    }

    pub fn recv_timeout<F>(
        &mut self,
        duration: Duration,
        poll: impl FnOnce(Box<L>) -> F,
    ) -> Result<E, Elapsed>
    where
        F: Future<Output = (Box<L>, E)> + Send + 'static,
    {
        self.drive_owned_poll(poll, async |pending| timeout(duration, pending).await)
    }

    pub fn try_recv<F>(&mut self, poll: impl FnOnce(Box<L>) -> F) -> Option<E>
    where
        F: Future<Output = (Box<L>, E)> + Send + 'static,
    {
        self.drive_owned_poll(poll, async |pending| {
            // Yield from the root future on the connection's current-thread runtime
            // so the scheduler can check I/O and timers even when events are queued.
            tokio::task::yield_now().await;
            match poll_fn(|cx| Poll::Ready(pending.poll(cx))).await {
                Poll::Ready(event) => Ok(event),
                Poll::Pending => Err(()),
            }
        })
        .ok()
    }

    fn drive_owned_poll<F, T>(
        &mut self,
        poll: impl FnOnce(Box<L>) -> F,
        drive: impl AsyncFnOnce(&mut PollFuture<L, E>) -> Result<(Box<L>, E), T>,
    ) -> Result<E, T>
    where
        F: Future<Output = (Box<L>, E)> + Send + 'static,
    {
        let runtime = self.runtime.as_ref().expect("connection owns its runtime");
        let (eventloop, event) = runtime.block_on(async {
            let mut slot = self.poll.take();
            if let Some(eventloop) = self.eventloop.take() {
                let future = poll(eventloop);
                if let Some(completed) = &mut slot {
                    completed.set(future);
                } else {
                    slot = Some(ReusableBoxFuture::new(future));
                }
            }
            let mut pending = slot.expect("event loop poll previously panicked");
            // The receive borrows the poll. Return it to storage after driving it,
            // or let unwinding drop it while the runtime is still entered.
            let result = drive(&mut pending).await;
            self.poll = Some(pending);
            result
        })?;
        self.eventloop = Some(eventloop);
        Ok(event)
    }
}

impl<L, E> Drop for SyncDriver<L, E> {
    fn drop(&mut self) {
        if let Some(runtime) = &self.runtime {
            let _guard = enter_for_cleanup(runtime);
            drop(self.poll.take());
            drop(self.eventloop.take());
        }
    }
}

fn enter_for_cleanup(runtime: &Runtime) -> Option<EnterGuard<'_>> {
    // Runtime entry needs Tokio's thread-local context, which may already be destroyed.
    // Joining a helper from a thread-local destructor can deadlock on Windows.
    // A detached helper may still be running when the process exits.
    match Handle::try_current() {
        Err(error) if error.is_thread_local_destroyed() => None,
        _ => Some(runtime.enter()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::pending;
    use std::sync::mpsc;

    use tokio::runtime::TryCurrentError;

    struct DropProbe(mpsc::Sender<Result<(), TryCurrentError>>);

    impl Drop for DropProbe {
        fn drop(&mut self) {
            self.0.send(Handle::try_current().map(|_| ())).unwrap();
        }
    }

    #[test]
    fn try_recv_keeps_the_pending_poll_without_waiting_for_a_timer() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .unwrap();
        let mut driver = SyncDriver::new((), runtime);
        let poll = |eventloop| async move {
            let started = tokio::time::Instant::now();
            let mut first_poll = true;
            poll_fn(|_| {
                if std::mem::take(&mut first_poll) {
                    Poll::Pending
                } else {
                    Poll::Ready(())
                }
            })
            .await;
            (eventloop, started.elapsed())
        };

        assert_eq!(driver.try_recv(poll), None);
        assert_eq!(driver.try_recv(poll), Some(Duration::ZERO));
    }

    #[test]
    fn dropping_a_timed_out_poll_releases_it_in_the_runtime_context() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (sender, receiver) = mpsc::channel();
        let mut driver = SyncDriver::new(DropProbe(sender), runtime);
        assert!(
            driver
                .recv_timeout(Duration::ZERO, |eventloop| async move {
                    pending::<()>().await;
                    (eventloop, ())
                })
                .is_err()
        );
        assert!(receiver.try_recv().is_err());
        drop(driver);
        assert!(receiver.try_recv().unwrap().is_ok());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn dropping_a_thread_local_driver_after_tokio_context_teardown() {
        use std::cell::RefCell;

        thread_local! {
            static DRIVER: RefCell<Option<SyncDriver<DropProbe, ()>>> = const { RefCell::new(None) };
        }

        for retain_poll in [false, true] {
            let (sender, receiver) = mpsc::channel();
            std::thread::spawn(move || {
                // Register the driver's TLS destructor first so Tokio's TLS is destroyed first.
                DRIVER.with(|_| {});
                assert!(Handle::try_current().unwrap_err().is_missing_context());
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_time()
                    .build()
                    .unwrap();
                let mut driver = SyncDriver::new(DropProbe(sender), runtime);
                if retain_poll {
                    assert!(
                        driver
                            .recv_timeout(Duration::ZERO, |eventloop| async move {
                                pending::<()>().await;
                                (eventloop, ())
                            })
                            .is_err()
                    );
                }
                DRIVER.with(|slot| *slot.borrow_mut() = Some(driver));
            })
            .join()
            .unwrap();
            assert!(
                receiver
                    .try_recv()
                    .unwrap()
                    .unwrap_err()
                    .is_thread_local_destroyed()
            );
        }
    }

    fn driver_with_completed_poll(probe: DropProbe) -> SyncDriver<(), ()> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut driver = SyncDriver::new((), runtime);
        driver
            .recv_timeout(Duration::ZERO, |eventloop| {
                let mut eventloop = Some(eventloop);
                std::future::poll_fn(move |_| {
                    let _probe = &probe;
                    std::task::Poll::Ready((eventloop.take().unwrap(), ()))
                })
            })
            .unwrap();
        driver
    }

    #[test]
    fn extraction_drops_the_completed_poll_in_the_runtime_context() {
        let (sender, receiver) = mpsc::channel();
        let driver = driver_with_completed_poll(DropProbe(sender));
        assert!(receiver.try_recv().is_err());
        assert!(driver.try_into_parts().is_ok());
        assert!(receiver.try_recv().unwrap().is_ok());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn extracting_a_thread_local_driver_after_tokio_context_teardown() {
        use std::cell::RefCell;

        struct ExtractOnDrop {
            driver: Option<SyncDriver<(), ()>>,
            sender: mpsc::Sender<Runtime>,
        }

        impl Drop for ExtractOnDrop {
            fn drop(&mut self) {
                let driver = self.driver.take().unwrap();
                let Ok(((), runtime)) = driver.try_into_parts() else {
                    panic!("the event loop must be available after a completed receive");
                };
                self.sender.send(runtime).unwrap();
            }
        }

        thread_local! {
            static DRIVER: RefCell<Option<ExtractOnDrop>> = const { RefCell::new(None) };
        }

        let (probe_sender, probe_receiver) = mpsc::channel();
        let (sender, receiver) = mpsc::channel();
        std::thread::spawn(move || {
            // Register the extraction destructor before Tokio registers its own.
            DRIVER.with(|_| {});
            let driver = driver_with_completed_poll(DropProbe(probe_sender));
            DRIVER.with(|slot| {
                *slot.borrow_mut() = Some(ExtractOnDrop {
                    driver: Some(driver),
                    sender,
                });
            });
        })
        .join()
        .unwrap();

        let error = probe_receiver.try_recv().unwrap().unwrap_err();
        assert!(error.is_thread_local_destroyed());
        let runtime = receiver.try_recv().unwrap();
        runtime.block_on(async { tokio::time::sleep(Duration::ZERO).await });
    }

    #[test]
    fn a_panicking_retained_poll_is_released_in_the_runtime_context() {
        use std::panic::{AssertUnwindSafe, catch_unwind};

        for resume_with_recv in [false, true] {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let (unblock, gate) = mpsc::channel();
            let (sender, receiver) = mpsc::channel();
            let mut driver = SyncDriver::new(DropProbe(sender), runtime);
            let first = driver.recv_timeout(Duration::ZERO, |eventloop| {
                std::future::poll_fn(move |_| {
                    let _eventloop = &eventloop;
                    assert!(gate.try_recv().is_err(), "transport panicked");
                    std::task::Poll::<(Box<DropProbe>, ())>::Pending
                })
            });
            assert!(first.is_err());
            assert!(receiver.try_recv().is_err());

            let outer = tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap();
            let rejected = outer
                .block_on(async { catch_unwind(AssertUnwindSafe(|| driver.recv(async |_| ()))) });
            assert!(rejected.is_err());
            assert!(receiver.try_recv().is_err());

            unblock.send(()).unwrap();
            let failed = catch_unwind(AssertUnwindSafe(|| {
                if resume_with_recv {
                    driver.recv(async |_| ());
                } else {
                    let _result = driver.recv_timeout(Duration::ZERO, |_| async {
                        unreachable!("poll was retained")
                    });
                }
            }));
            assert!(failed.is_err());
            assert!(receiver.try_recv().unwrap().is_ok());
            assert!(driver.eventloop().is_none());
            assert!(driver.try_into_parts().is_err());
        }
    }
}
