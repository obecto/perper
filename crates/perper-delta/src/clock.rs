//! Time sources. Tests replace them, production uses [`SystemClock`].

use std::fmt::Debug;
use std::pin::Pin;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::task::{Context, Poll};
use std::time::{Duration, SystemTime};

use tokio::time::{Instant, Sleep};

use crate::error::{Error, Result};

/// A monotonic and a wall clock.
///
/// Collection time is measured on the monotonic clock (spec §2.6). The wall
/// clock only stamps commits, so that ages survive a restart (spec §5.5).
pub trait Clock: Debug + Send + Sync {
    /// Nanoseconds since an arbitrary fixed point. Never steps back.
    fn monotonic_nanos(&self) -> u64;
    /// Milliseconds since the Unix epoch.
    fn wall_millis(&self) -> i64;
}

/// The clocks of the operating system.
#[derive(Debug)]
pub struct SystemClock {
    origin: Instant,
}

impl Default for SystemClock {
    fn default() -> Self {
        Self {
            origin: Instant::now(),
        }
    }
}

impl Clock for SystemClock {
    fn monotonic_nanos(&self) -> u64 {
        u64::try_from(self.origin.elapsed().as_nanos()).unwrap_or(u64::MAX)
    }

    fn wall_millis(&self) -> i64 {
        chrono::Utc::now().timestamp_millis()
    }
}

/// A clock that only moves when told to, for replays and tests.
#[derive(Debug)]
pub struct ManualClock {
    monotonic_nanos: AtomicU64,
    wall_millis: AtomicI64,
}

impl ManualClock {
    /// Starts at the given wall time and monotonic zero.
    pub fn new(wall_millis: i64) -> Self {
        Self {
            monotonic_nanos: AtomicU64::new(0),
            wall_millis: AtomicI64::new(wall_millis),
        }
    }

    /// Moves both clocks forward.
    pub fn advance_millis(&self, millis: u32) {
        self.monotonic_nanos
            .fetch_add(u64::from(millis) * 1_000_000, Ordering::SeqCst);
        self.wall_millis
            .fetch_add(i64::from(millis), Ordering::SeqCst);
    }
}

impl Clock for ManualClock {
    fn monotonic_nanos(&self) -> u64 {
        self.monotonic_nanos.load(Ordering::SeqCst)
    }

    fn wall_millis(&self) -> i64 {
        self.wall_millis.load(Ordering::SeqCst)
    }
}

/// A local time that also notices when the machine was suspended.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Moment(pub(crate) Instant, pub(crate) SystemTime);

impl Moment {
    pub(crate) fn now() -> Self {
        Self(Instant::now(), SystemTime::now())
    }

    /// The monotonic clock can stand still during a suspension and the wall
    /// clock can be set back, so the longer time counts.
    pub(crate) fn elapsed(&self) -> Duration {
        self.0.elapsed().max(self.1.elapsed().unwrap_or_default())
    }
}

/// Drives a request until `limit` has passed since `started`, and then never
/// again. `None` when there was no answer by then.
///
/// `tokio::time::timeout` polls the request before it looks at the time. After
/// a suspension that one poll could send a request that is long overdue.
pub(crate) struct DeadlineFuture<F> {
    request: Pin<Box<F>>,
    pub(crate) started: Moment,
    limit: Duration,
    /// Wakes the task when nothing else does.
    timer: Pin<Box<Sleep>>,
}

impl<F> DeadlineFuture<F> {
    pub(crate) fn new(request: F, started: Moment, limit: Duration) -> Self {
        // A part of the time may be over already.
        let left = limit.saturating_sub(started.elapsed());
        Self {
            request: Box::pin(request),
            started,
            limit,
            timer: Box::pin(tokio::time::sleep(left)),
        }
    }
}

impl<F: Future> Future for DeadlineFuture<F> {
    type Output = Option<F::Output>;

    fn poll(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        if self.timer.as_mut().poll(context).is_ready() || self.started.elapsed() >= self.limit {
            return Poll::Ready(None);
        }
        self.request.as_mut().poll(context).map(Some)
    }
}

/// The time by which a transaction must have been sent, or its files uploaded.
#[derive(Clone, Copy, Debug)]
pub struct Deadline {
    started: Moment,
    limit: Duration,
}

/// Drives what comes before a transaction until its deadline, if it has one.
pub(crate) async fn bound_by<T>(
    deadline: Option<Deadline>,
    work: impl Future<Output = Result<T>>,
) -> Result<T> {
    match deadline {
        Some(deadline) => deadline.bound(work).await,
        None => work.await,
    }
}

impl Deadline {
    /// A time of the wall clock. When that clock is set back afterwards, the
    /// monotonic one still counts.
    pub fn at(time: SystemTime) -> Self {
        let started = Moment::now();
        Self {
            started,
            limit: time.duration_since(started.1).unwrap_or_default(),
        }
    }

    pub(crate) fn check(&self) -> Result<()> {
        if self.started.elapsed() >= self.limit {
            return Err(Error::DeadlinePassed);
        }
        Ok(())
    }

    /// Drives what comes before the transaction, or the wait for it, but not
    /// after the deadline. Then it is dropped with [`Error::DeadlinePassed`].
    pub async fn bound<T>(&self, work: impl Future<Output = Result<T>>) -> Result<T> {
        let work = DeadlineFuture::new(work, self.started, self.limit);
        work.await.unwrap_or(Err(Error::DeadlinePassed))
    }
}
