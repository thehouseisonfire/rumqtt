use pyo3::prelude::*;
use pyo3::types::PyAny;
use pyo3_async_runtimes::{TaskLocals, generic};
use std::future::Future;
use std::pin::Pin;
use std::sync::RwLock;
use tokio::task::{JoinError, JoinHandle};

struct Runtime;

tokio::task_local! {
    static TASK_LOCALS: TaskLocals;
}

static DELIVER_COMPLETIONS: RwLock<bool> = RwLock::new(true);

impl generic::Runtime for Runtime {
    type JoinError = JoinError;
    type JoinHandle = JoinHandle<()>;

    fn spawn<F: Future<Output = ()> + Send + 'static>(future: F) -> Self::JoinHandle {
        pyo3_async_runtimes::tokio::get_runtime().spawn(future)
    }

    fn spawn_blocking<F: FnOnce() + Send + 'static>(deliver: F) -> Self::JoinHandle {
        pyo3_async_runtimes::tokio::get_runtime().spawn_blocking(move || {
            // PyO3's completion callback attaches to Python, even after cancellation.
            // Hold the gate until it has detached so atexit can wait for that boundary.
            let enabled = DELIVER_COMPLETIONS
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if *enabled {
                deliver();
            }
        })
    }
}

impl generic::ContextExt for Runtime {
    fn scope<F, R>(locals: TaskLocals, future: F) -> Pin<Box<dyn Future<Output = R> + Send>>
    where
        F: Future<Output = R> + Send + 'static,
    {
        Box::pin(TASK_LOCALS.scope(locals, future))
    }

    fn get_task_locals() -> Option<TaskLocals> {
        TASK_LOCALS.try_with(Clone::clone).ok()
    }
}

pub(crate) fn future_into_py<F, T>(py: Python<'_>, future: F) -> PyResult<Bound<'_, PyAny>>
where
    F: Future<Output = PyResult<T>> + Send + 'static,
    T: for<'py> IntoPyObject<'py> + Send + 'static,
{
    if !DELIVER_COMPLETIONS.try_read().is_ok_and(|enabled| *enabled) {
        return Err(pyo3::exceptions::PyRuntimeError::new_err(
            "native asyncio bridge is shutting down",
        ));
    }
    generic::future_into_py::<Runtime, _, _>(py, future)
}

#[pyfunction]
pub(crate) fn stop_async_delivery(py: Python<'_>) {
    // Active completion callbacks may still be waiting for the GIL.
    py.detach(|| {
        *DELIVER_COMPLETIONS
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = false;
    });
}
