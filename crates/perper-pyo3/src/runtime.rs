//! Awaitables over the Tokio runtime.
//!
//! The threads of the runtime never enter Python. CPython ends a thread that
//! asks for the interpreter during its finalization, and doing so in the middle
//! of Rust code crashes the process. No hook of `atexit` can prevent it: they
//! run in the reverse order of their registration, so none is sure to be last.
//! Results therefore go to the [`Inbox`] of an event loop, and the thread of
//! that loop makes the Python objects.
//!
//! So the runtime serves the program to its very end, also functions of
//! `atexit`. It ends after the interpreter, when all changes are complete.

use std::collections::HashMap;
use std::future::Future;
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use pyo3::exceptions::PyRuntimeError;
use pyo3::gc::{PyTraverseError, PyVisit};
use pyo3::prelude::*;
use pyo3::sync::{MutexExt, PyOnceLock};
use pyo3::types::PyWeakrefReference;
use pyo3::{IntoPyObjectExt, intern};
use tokio::runtime::{Handle, Runtime};
use tokio::task::{AbortHandle, JoinHandle};

use crate::arrow_bridge;
use crate::errors::{Failure, Kind, error};

/// How long the end of the process waits for reads that are in the middle of a
/// step. Changes are waited for as long as they take.
const LAST_STEPS: Duration = Duration::from_secs(10);

static RUNTIME: Mutex<Option<Runtime>> = Mutex::new(None);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // Nothing here can be left half changed.
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The runtime, started by the first operation.
fn handle(py: Python<'_>) -> PyResult<Handle> {
    let mut runtime = RUNTIME
        .lock_py_attached(py)
        .unwrap_or_else(PoisonError::into_inner);
    if let Some(runtime) = &*runtime {
        return Ok(runtime.handle().clone());
    }
    at_exit(end)?;
    let started = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name("perper")
        .build()?;
    Ok(runtime.insert(started).handle().clone())
}

/// Has a function called after the end of the interpreter.
#[allow(unsafe_code)]
fn at_exit(function: extern "C" fn()) -> PyResult<()> {
    // SAFETY: the caller is attached to the interpreter, and the function uses
    // nothing of Python, which is gone when it runs.
    if unsafe { pyo3::ffi::Py_AtExit(Some(function)) } != 0 {
        return Err(PyRuntimeError::new_err(
            "the interpreter takes no more functions to call at its exit",
        ));
    }
    Ok(())
}

/// Completes the changes and ends the runtime.
extern "C" fn end() {
    let Some(runtime) = lock(&RUNTIME).take() else {
        return;
    };
    let running = lock(&CHANGES.running);
    drop(CHANGES.ended.wait_while(running, |running| *running > 0));
    runtime.shutdown_timeout(LAST_STEPS);
}

/// The changes of durable state that have not ended yet.
struct Changes {
    running: Mutex<usize>,
    ended: Condvar,
}

static CHANGES: Changes = Changes {
    running: Mutex::new(0),
    ended: Condvar::new(),
};

/// Keeps the process alive while it exists.
struct Change;

impl Change {
    fn begin() -> Self {
        *lock(&CHANGES.running) += 1;
        Self
    }
}

impl Drop for Change {
    fn drop(&mut self) {
        *lock(&CHANGES.running) -= 1;
        CHANGES.ended.notify_all();
    }
}

/// Makes the Python object of a result, on the thread of the event loop.
type Delivery = Box<dyn FnOnce(Python<'_>) -> PyResult<Py<PyAny>> + Send>;

/// The results for one event loop by the number of their awaitable. `None` when
/// the loop is closed: what comes later is dropped at once.
struct Queue(Mutex<Option<Arrived>>);

struct Arrived {
    deliveries: Vec<(u64, Delivery)>,
    bell: UnixStream,
}

impl Queue {
    fn push(&self, number: u64, delivery: Delivery) {
        let mut arrived = lock(&self.0);
        let Some(open) = &mut *arrived else {
            return;
        };
        open.deliveries.push((number, delivery));
        if open.deliveries.len() == 1 {
            // Cannot fail: the inbox holds the other end until it has closed this
            // queue, and there is one byte at most for every time the loop has
            // emptied it.
            let _ = (&open.bell).write(&[1]);
        }
    }
}

/// An awaitable without a result, and the read to stop when nobody can get it.
struct Waiter {
    future: Py<PyAny>,
    read: Option<AbortHandle>,
}

/// What an event loop calls when results have arrived. It watches `ring` like
/// any socket.
///
/// Only the loop owns its inbox and gives it up when it closes. This releases
/// the awaitables, the results nobody can get any more and the sockets. The
/// awaitables refer to the loop, so the garbage collector has to see them to
/// find a loop that was dropped without being closed.
#[pyclass(frozen, weakref)]
struct Inbox {
    queue: Arc<Queue>,
    ring: UnixStream,
    waiters: Mutex<HashMap<u64, Waiter>>,
}

#[pymethods]
impl Inbox {
    fn __call__(&self, py: Python<'_>) {
        // First the bell, then the results: a later one rings again.
        while matches!((&self.ring).read(&mut [0; 64]), Ok(1..)) {}
        let deliveries = lock(&self.queue.0)
            .as_mut()
            .map(|arrived| std::mem::take(&mut arrived.deliveries));
        for (number, delivery) in deliveries.into_iter().flatten() {
            let waiter = lock(&self.waiters).remove(&number);
            if let Some(Waiter { future, .. }) = waiter {
                let future = future.bind(py);
                if let Err(failure) = deliver(future, delivery) {
                    failure.write_unraisable(py, Some(future));
                }
            }
        }
        arrow_bridge::release(py);
    }

    fn __traverse__(&self, visit: PyVisit<'_>) -> Result<(), PyTraverseError> {
        // The collector must not wait. What it does not see it keeps.
        if let Ok(waiters) = self.waiters.try_lock() {
            for waiter in waiters.values() {
                visit.call(&waiter.future)?;
            }
        }
        Ok(())
    }

    fn __clear__(&self) {
        self.close();
    }
}

impl Inbox {
    /// Drops everything outside of the locks, because the end of an awaitable
    /// can run Python code.
    fn close(&self) {
        let arrived = lock(&self.queue.0).take();
        drop(arrived);
        let waiters = std::mem::take(&mut *lock(&self.waiters));
        for waiter in waiters.into_values() {
            if let Some(read) = waiter.read {
                read.abort();
            }
        }
    }
}

impl Drop for Inbox {
    fn drop(&mut self) {
        self.close();
    }
}

fn deliver(future: &Bound<'_, PyAny>, delivery: Delivery) -> PyResult<()> {
    let py = future.py();
    if future.call_method0(intern!(py, "done"))?.is_truthy()? {
        return Ok(()); // Cancelled.
    }
    match delivery(py) {
        Ok(value) => future.call_method1(intern!(py, "set_result"), (value,))?,
        Err(failure) => future.call_method1(intern!(py, "set_exception"), (failure,))?,
    };
    Ok(())
}

/// The inbox of an event loop, made by the first operation there.
fn inbox<'py>(event_loop: &Bound<'py, PyAny>) -> PyResult<Bound<'py, Inbox>> {
    /// Weak references to the inboxes by a weak reference to their loop.
    static INBOXES: PyOnceLock<Py<PyAny>> = PyOnceLock::new();

    let py = event_loop.py();
    let inboxes = INBOXES
        .get_or_try_init(py, || {
            let new = py.import("weakref")?.getattr("WeakKeyDictionary")?;
            new.call0().map(Bound::unbind)
        })?
        .bind(py);
    let known = inboxes.call_method1(intern!(py, "get"), (event_loop,))?;
    if !known.is_none() {
        let known = known.call0()?;
        if !known.is_none() {
            return Ok(known.cast_into::<Inbox>()?);
        }
    }
    let (bell, ring) = UnixStream::pair()?;
    bell.set_nonblocking(true)?;
    ring.set_nonblocking(true)?;
    let watched = ring.as_raw_fd();
    let arrived = Arrived {
        deliveries: Vec::new(),
        bell,
    };
    let new = Inbox {
        queue: Arc::new(Queue(Mutex::new(Some(arrived)))),
        ring,
        waiters: Mutex::default(),
    };
    let new = Bound::new(py, new)?;
    event_loop.call_method1("add_reader", (watched, &new))?;
    inboxes.set_item(event_loop, PyWeakrefReference::new(&new)?)?;
    Ok(new)
}

/// Stops a task when its awaitable was cancelled.
#[pyclass(frozen)]
struct Stop(AbortHandle);

#[pymethods]
impl Stop {
    fn __call__(&self, waiter: &Bound<'_, PyAny>) -> PyResult<()> {
        if waiter.call_method0("cancelled")?.is_truthy()? {
            self.0.abort();
        }
        Ok(())
    }
}

static NUMBERS: AtomicU64 = AtomicU64::new(0);

/// Makes the awaitable first and only then starts the task: without a running
/// event loop nothing happens.
fn start<'py, T>(
    py: Python<'py>,
    spawn: impl FnOnce(&Handle) -> JoinHandle<Result<T, Failure>>,
    stops: bool,
) -> PyResult<Bound<'py, PyAny>>
where
    T: for<'a> IntoPyObject<'a> + Send + 'static,
{
    let event_loop = py
        .import(intern!(py, "asyncio"))?
        .call_method0(intern!(py, "get_running_loop"))?;
    let inbox = inbox(&event_loop)?;
    let future = event_loop.call_method0(intern!(py, "create_future"))?;
    let handle = handle(py)?;
    arrow_bridge::release(py);

    let task = spawn(&handle);
    let read = stops.then(|| task.abort_handle());
    if let Some(read) = read.clone() {
        future.call_method1(intern!(py, "add_done_callback"), (Stop(read),))?;
    }
    let waiter = Waiter {
        future: future.clone().unbind(),
        read,
    };
    let number = NUMBERS.fetch_add(1, Ordering::Relaxed);
    let inbox = inbox.get();
    lock(&inbox.waiters).insert(number, waiter);
    let queue = Arc::clone(&inbox.queue);
    handle.spawn(async move {
        let result = task
            .await
            .unwrap_or_else(|failure| Err(error(Kind::Perper, failure)));
        let delivery = move |py: Python<'_>| result?.into_py_any(py);
        queue.push(number, Box::new(delivery));
    });
    Ok(future)
}

/// An awaitable for a read. Cancelling it stops the read.
pub(crate) fn read<'py, T, F>(py: Python<'py>, future: F) -> PyResult<Bound<'py, PyAny>>
where
    F: Future<Output = Result<T, Failure>> + Send + 'static,
    T: for<'a> IntoPyObject<'a> + Send + 'static,
{
    start(py, |handle| handle.spawn(future), true)
}

/// An awaitable for a change of durable state. Once started it runs to its
/// end: cancelling the awaitable only stops the waiting, and the process ends
/// after it, so a commit is never abandoned half way.
pub(crate) fn change<'py, T, F>(py: Python<'py>, future: F) -> PyResult<Bound<'py, PyAny>>
where
    F: Future<Output = Result<T, Failure>> + Send + 'static,
    T: for<'a> IntoPyObject<'a> + Send + 'static,
{
    start(py, |handle| handle.spawn(to_its_end(future)), false)
}

/// Has the end of the process wait for a future.
pub(crate) fn to_its_end<F: Future>(future: F) -> impl Future<Output = F::Output> {
    let change = Change::begin();
    async move {
        let _change = change;
        future.await
    }
}
