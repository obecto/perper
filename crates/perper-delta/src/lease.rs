//! What `VACUUM` must spare, visible to every process (spec §5.5).
//!
//! Leases are small objects below `leases/<stream>/`, outside every table:
//!
//! - `pins/`: a version that somebody reads. The holder renews the object. An
//!   object that was not renewed within its time belongs to a dead process;
//! - `writers/`: a writer that may upload files and publish them. The writer
//!   renews the object, which exists before its first upload. Unpublished files
//!   carry the name of their writer and are spared while it is there;
//! - `commits/`: the files of a transaction, written before the request that
//!   may publish them. It has no time limit: only the log can tell what became
//!   of the transaction, and it does as soon as the version exists. Until then
//!   it spares these files and no others;
//! - `cleanups/`: the files that a running `VACUUM` is about to delete;
//! - `editions/`: a version that a published edition needs. Nobody renews it.
//!   It holds until it is released or until the time that it names, whatever
//!   happens to the process that wrote it.
//!
//! A reader writes its pin and then looks for cleanups. `VACUUM` writes its
//! cleanup and then looks for pins. Listing sees every finished write, so at
//! least one of the two notices the other, and that one gives way.
//!
//! A writer records its transaction in `commits/`, then checks that its own
//! lease holds, and only then sends the request. `VACUUM` writes its cleanup and
//! then reads `writers/`, `commits/` and the latest version, in this order. When
//! it takes a writer for expired, every check that succeeded was made before the
//! cleanup was written, so the record of that transaction is found. When a
//! record is gone, the version that settled it is read afterwards. A request
//! that was sent may be repeated after the lease has expired, because its record
//! stays.
//!
//! Every attempt to protect an edition has its own objects in the folder of
//! the edition:
//!
//! 1. `<attempt>.pending` is renewed like a pin and protects the version during
//!    the attempt. Then every file is looked for, because an earlier `VACUUM`
//!    may have deleted some.
//! 2. `<attempt>.json` is the record. It only announces the edition: nobody
//!    lists it, and it protects nothing. It names the last time of the store
//!    at which it can be confirmed, before anybody can take the pending object
//!    for expired. After writing it, the attempt looks for others. Each writes
//!    before it looks, so two with different terms never both go on.
//! 3. `<attempt>.confirmed` is a mark that asks the store for its time. The
//!    attempt goes on only if it was stored in time. Nobody else reads it.
//! 4. `<attempt>.settled` decides, and the store creates it only once. Empty, it
//!    makes the edition exist. With a content it refuses the attempt for good.
//!    Its time does not matter, so a copy of the storage, where all objects
//!    have new times, has the same editions.
//! 5. `<attempt>.released` ends an edition for good.
//!
//! The request that decides can arrive after its sender has given up. So the
//! pending object is not given back while the answer is missing, and whoever
//! relies on the end of an attempt refuses it first: `VACUUM` before it deletes
//! files that the attempt has protected, a release, and an attempt with other
//! terms. Where refusing fails, the edition exists. An attempt looks again at
//! the end, and fails if the edition was released meanwhile.
//!
//! A release writes its object first and then removes the record. The requests
//! of an attempt may be repeated and arrive once more, so `VACUUM` keeps the
//! decision and the release for [`DECISION_LIFETIME`] after the record is gone.
//! The store does not tell when an object was deleted. So whoever removes a
//! record creates a new `<attempt>.removed-<id>` right before, and the time
//! counts from the last of them. Nothing replaces any of these objects, so what
//! a listing says about them stays true.
//!
//! `VACUUM` deletes them only when the record is missing in one listing and in
//! the next, by the times in the second. Whoever has removed the record before
//! the first listing has created its object by then, so the second contains it.
//! A single listing would not do, because it can take several requests.
//!
//! `VACUUM` reads the pending objects first and the decisions afterwards, so it
//! sees at least one of the two for every attempt that succeeds.
//!
//! Ages are differences between times that the store itself assigned, so the
//! clocks of the machines do not matter.
//!
//! A lease that has expired never comes back, because a cleaning up may have
//! passed it by. The holder judges every renewal by the times of the store:
//! when the new time is less than the lifetime after the last one, no cleaning
//! up can have started that saw the lease expired. Otherwise, or when the
//! object is gone, the holder gives the lease up for good. This also holds for
//! a request that arrives late and for a machine that was suspended.
//!
//! Deleting ends long before anybody takes a cleanup for expired. With the
//! lifetime `ttl` since the last renewal of the cleanup,
//!
//! - `VACUUM` starts no deletion after `ttl / 2` by its own clocks, and gives
//!   one up after `ttl / 4`, before the client can repeat its request. This
//!   holds also when the machine was suspended meanwhile;
//! - others respect the cleanup for `ttl` and two seconds more by the times of
//!   the store, whose precision can take away one second.
//!
//! A deletion without an answer may still happen, so its cleanup is not given
//! back but left to expire.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fmt;
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, Utc};
use futures::future::ready;
use futures::{StreamExt as _, TryStreamExt as _};
use object_store::path::{Path, PathPart};
use object_store::{ObjectMeta, ObjectStore, ObjectStoreExt as _, PutMode, PutPayload};
use perper_core::identity::{Digest, LogicalStreamId};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use uuid::Uuid;

use crate::clock::{DeadlineFuture, Moment};
use crate::codec::digest_hex;
use crate::commit::log_entry;
use crate::error::{Error, Result};
use crate::storage::{Storage, lock};
use crate::table::{FETCH_CONCURRENCY, RawTable};

const PINS: &str = "pins";
const WRITERS: &str = "writers";
const COMMITS: &str = "commits";
const CLEANUPS: &str = "cleanups";
const EDITIONS: &str = "editions";

/// The endings of the objects of one attempt to protect an edition.
const PENDING: &str = "pending";
const RECORD: &str = "json";
const CONFIRMED: &str = "confirmed";
const SETTLED: &str = "settled";
const RELEASED: &str = "released";
/// This one goes on with `-` and a unique name.
const REMOVED: &str = "removed";

/// The content of a decision that refuses its attempt. One that confirms it is
/// empty, so a listing tells them apart.
const REFUSAL: &str = "refused";

/// The longest name of an edition. Together with its ending it has to fit into
/// the name of a file.
const MAX_EDITION_ID: usize = 200;

/// S3 reports the time of an object in whole seconds.
const STORE_TIME_PRECISION: Duration = Duration::from_secs(1);

/// How much longer than its lifetime a lease is respected by others. Covers
/// the precision of both times that are compared.
const EXPIRY_GRACE: Duration = Duration::from_secs(2);

/// How long the decision about an attempt and its release are kept after its
/// record was removed. S3 refuses a request that was signed more than
/// 15 minutes ago, so no request of the attempt arrives after this.
const DECISION_LIFETIME: Duration = Duration::from_secs(24 * 60 * 60);

/// The shortest usable lifetime. A lease is renewed after a third of it, which
/// the store can report as two whole seconds. With the precision that is three
/// seconds, and more would count as expired.
pub(crate) const MIN_LEASE_TTL: Duration = Duration::from_secs(4);

#[derive(Clone, Debug, Serialize, Deserialize)]
struct PinRecord {
    version: u64,
    ttl_millis: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct WriterRecord {
    ttl_millis: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct CommitRecord {
    version: u64,
    paths: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct CleanupRecord {
    ttl_millis: u64,
    paths: BTreeSet<String>,
}

/// The protection of one version for a published edition.
///
/// It keeps the files of the version from every `VACUUM` with this storage
/// root. The log needs no protection, because nothing here deletes from it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EditionLease {
    /// The name of the edition: letters, digits, `-`, `_` and `.`, which is
    /// not the first character.
    pub edition_id: String,
    /// The protected version of the table.
    pub table_version: u64,
    /// Who answers for the release.
    pub owner: String,
    /// The digest of the manifest of the edition.
    #[serde(with = "digest_hex")]
    pub manifest_sha256: Digest,
    /// The last moment of the protection. Without it only a release ends it.
    pub until_utc: Option<DateTime<Utc>>,
}

impl EditionLease {
    /// Whether it still protects its version at `now` by the clock of the
    /// store.
    pub fn is_active(&self, now: DateTime<Utc>) -> bool {
        self.until_utc.is_none_or(|until| now <= until)
    }

    /// Fails when it may protect nothing any more although the store reports
    /// `now`. The real time may be later by the precision.
    fn check_time(&self, now: DateTime<Utc>) -> Result<()> {
        if self.is_active(now + STORE_TIME_PRECISION) {
            return Ok(());
        }
        Err(Error::InvalidInput(format!(
            "the protection of the edition {} would already be over: the store has {now}",
            self.edition_id
        )))
    }
}

/// What an attempt announces before it protects an edition.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct EditionRecord {
    #[serde(flatten)]
    edition: EditionLease,
    /// An attempt without its mark at this time of the store gives up. Soon
    /// after it, others may refuse the attempt.
    stored_by: DateTime<Utc>,
}

/// Whether an attempt has had its time when the store has the time `now`. It
/// can still be confirmed until somebody refuses it.
fn is_over(stored_by: DateTime<Utc>, now: DateTime<Utc>) -> bool {
    now > stored_by + EXPIRY_GRACE
}

/// What became of an attempt to protect an edition.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Outcome {
    /// The edition exists.
    Confirmed,
    /// Nothing is decided yet.
    Open,
    /// It was refused or released, and protects nothing any more.
    Void,
}

/// What the listed objects tell about their attempts, by [`attempt_of`].
struct Outcomes<'a>(HashMap<&'a str, Outcome>);

impl<'a> Outcomes<'a> {
    fn new(listed: &'a [ObjectMeta]) -> Self {
        let mut found = HashMap::new();
        for object in listed {
            let outcome = match object.location.extension() {
                Some(SETTLED) if object.size == 0 => Outcome::Confirmed,
                Some(SETTLED | RELEASED) => Outcome::Void,
                _ => continue,
            };
            // Where there are both objects, the edition was released.
            found
                .entry(attempt_of(&object.location))
                .and_modify(|known| *known = Outcome::Void)
                .or_insert(outcome);
        }
        Self(found)
    }

    fn of(&self, record: &Path) -> Outcome {
        let known = self.0.get(attempt_of(record));
        known.copied().unwrap_or(Outcome::Open)
    }
}

/// An attempt whose record was found in the store.
#[derive(Debug)]
struct Attempt {
    edition: EditionLease,
    /// The record.
    path: Path,
    stored_by: DateTime<Utc>,
    outcome: Outcome,
}

impl Attempt {
    fn is_confirmed(&self) -> bool {
        self.outcome == Outcome::Confirmed
    }
}

/// Tells the time of the store without asking it again. It may be ahead by the
/// duration of the first request, and behind only by the precision.
struct StoreClock {
    /// The time of an object that was requested at the moment.
    stored_at: DateTime<Utc>,
    requested: Moment,
}

impl StoreClock {
    fn now(&self) -> DateTime<Utc> {
        self.stored_at + self.requested.elapsed()
    }
}

fn check_edition_id(id: &str) -> Result<()> {
    let is_allowed = |byte: u8| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte);
    if id.is_empty()
        || id.len() > MAX_EDITION_ID
        || id.starts_with('.')
        || !id.bytes().all(is_allowed)
    {
        return Err(Error::InvalidInput(format!(
            "`{id}` is not the name of an edition: it needs 1 to {MAX_EDITION_ID} letters, \
             digits, `-`, `_` or `.`, and `.` not in front"
        )));
    }
    Ok(())
}

/// A lease that a background task renews until it is given back.
#[derive(Debug)]
struct Renewed {
    storage: Storage,
    path: Path,
    state: Arc<Mutex<RenewalState>>,
    ttl: Duration,
    /// Dropping it ends the task.
    stop: Option<oneshot::Sender<()>>,
    task: Option<JoinHandle<()>>,
}

#[derive(Debug)]
struct RenewalState {
    /// When the last successful renewal was requested.
    renewed_at: Moment,
    /// The time that the store gave to that renewal.
    stored_at: Option<DateTime<Utc>>,
    last_error: Option<object_store::Error>,
    /// Why the lease was given up. Never taken back.
    expired: Option<String>,
    /// Whether a request was sent that may still take effect and that others
    /// have to reckon with. The object then stays until it expires.
    is_unsettled: bool,
}

/// The background task that writes a lease again and again.
struct Renewal {
    store: Arc<dyn ObjectStore>,
    path: Path,
    bytes: bytes::Bytes,
    ttl: Duration,
    state: Arc<Mutex<RenewalState>>,
}

impl Renewal {
    async fn run(
        self,
        written: oneshot::Sender<object_store::Result<DateTime<Utc>>>,
        mut stopped: oneshot::Receiver<()>,
    ) {
        let first = self.write().await;
        let mut last = first.as_ref().ok().copied();
        lock(&self.state).stored_at = last;
        // Nobody waits for the answer when the caller was cancelled. After a
        // failure the caller drops the lease, which ends the loop.
        let _ = written.send(first);
        while let Some(written_at) = last
            && tokio::time::timeout(self.ttl / 3, &mut stopped)
                .await
                .is_err()
        {
            last = match self.renew(written_at).await {
                Ok(renewed_at) => Some(renewed_at),
                Err(reason) => {
                    lock(&self.state).expired = Some(reason);
                    None
                }
            };
        }
        // An object that stays behind expires by itself, so a failure only
        // delays the next cleaning up.
        if !lock(&self.state).is_unsettled {
            let _ = self.store.delete(&self.path).await;
        }
    }

    /// Writes the object and returns the time of the store.
    async fn write(&self) -> object_store::Result<DateTime<Utc>> {
        self.store
            .put(&self.path, self.bytes.clone().into())
            .await?;
        Ok(self.store.head(&self.path).await?.last_modified)
    }

    /// Extends a lease that the store dated `written_at`, and returns the time
    /// that counts now. An error is the reason why the lease has expired.
    async fn renew(&self, written_at: DateTime<Utc>) -> Result<DateTime<Utc>, String> {
        self.check_age()?;
        // An object that is gone was expired for somebody, so it is not
        // written again.
        match self.store.head(&self.path).await {
            Ok(_) => {}
            Err(object_store::Error::NotFound { .. }) => {
                return Err("its lease was removed".into());
            }
            Err(error) => {
                lock(&self.state).last_error = Some(error);
                return Ok(written_at);
            }
        }
        self.check_age()?;
        let requested_at = Moment::now();
        let renewed = self.write().await;
        let mut state = lock(&self.state);
        if let Some(reason) = state.lapsed(self.ttl) {
            return Err(reason);
        }
        match renewed {
            Ok(renewed_at) => {
                let age = renewed_at.signed_duration_since(written_at).to_std();
                if age.unwrap_or_default() + STORE_TIME_PRECISION >= self.ttl {
                    return Err("its lease was not renewed in time".into());
                }
                state.renewed_at = requested_at;
                state.stored_at = Some(renewed_at);
                state.last_error = None;
                Ok(renewed_at)
            }
            // Whether it was written is not known, so the old time counts.
            Err(error) => {
                state.last_error = Some(error);
                Ok(written_at)
            }
        }
    }

    fn check_age(&self) -> Result<(), String> {
        lock(&self.state).lapsed(self.ttl).map_or(Ok(()), Err)
    }
}

impl RenewalState {
    /// Why the lease has expired. Once this was seen, no renewal and no clock
    /// can take it back.
    fn lapsed(&mut self, ttl: Duration) -> Option<String> {
        if self.expired.is_none() && self.renewed_at.elapsed() >= ttl {
            self.expired = Some(match &self.last_error {
                Some(error) => format!("its lease could not be renewed: {error}"),
                None => "its lease was not renewed in time".to_owned(),
            });
        }
        self.expired.clone()
    }

    /// Whether there is still time for a request that has to take effect while
    /// others respect the lease. The time of the request starts before this
    /// check, so that no suspension after the check is missed. It is limited to
    /// a quarter of the lifetime, see [`DeadlineFuture`].
    fn start_request(&mut self, ttl: Duration) -> Result<Moment> {
        let started = Moment::now();
        if let Some(reason) = self.lapsed(ttl) {
            return Err(Error::LeaseLost(reason));
        }
        if self.renewed_at.elapsed() >= ttl / 2 {
            return Err(Error::LeaseLost(
                "its lease was not renewed in time for another request".into(),
            ));
        }
        Ok(started)
    }

    /// Notes that a deletion is about to be sent, if there is time for it.
    fn start_deleting(&mut self, ttl: Duration) -> Result<Moment> {
        let started = self.start_request(ttl)?;
        self.is_unsettled = true;
        Ok(started)
    }
}

impl Renewed {
    /// Writes the lease and starts to renew it. Also returns the time of the
    /// store.
    async fn acquire(
        storage: &Storage,
        path: Path,
        record: &impl Serialize,
    ) -> Result<(Self, DateTime<Utc>)> {
        let ttl = storage.lease_ttl();
        let state = Arc::new(Mutex::new(RenewalState {
            renewed_at: Moment::now(),
            stored_at: None,
            last_error: None,
            expired: None,
            is_unsettled: false,
        }));
        let renewal = Renewal {
            store: Arc::clone(storage.object_store()),
            path: path.clone(),
            bytes: serde_json::to_vec(record)?.into(),
            ttl,
            state: Arc::clone(&state),
        };
        // From here on a cancelled caller gives the lease back.
        let (stop, stopped) = oneshot::channel();
        let (written, first_write) = oneshot::channel();
        let task = tokio::spawn(renewal.run(written, stopped));
        let lease = Self {
            storage: storage.clone(),
            path,
            state,
            ttl,
            stop: Some(stop),
            task: Some(task),
        };
        let written_at = first_write
            .await
            .map_err(|_| Error::LeaseLost("the renewal task was stopped".into()))??;
        Ok((lease, written_at))
    }

    /// Why the lease protects nothing any more. `None` while it does.
    fn lapsed(&self) -> Option<String> {
        lock(&self.state).lapsed(self.ttl)
    }

    fn check(&self) -> Result<()> {
        self.lapsed()
            .map_or(Ok(()), |reason| Err(Error::LeaseLost(reason)))
    }

    /// Notes the time before a request that needs this lease, see
    /// [`RenewalState::start_request`].
    fn start_request(&self) -> Result<Moment> {
        lock(&self.state).start_request(self.ttl)
    }

    /// The last time of the store at which others are sure to respect this
    /// lease, also when it is not renewed again.
    fn respected_until(&self) -> Result<DateTime<Utc>> {
        let stored_at = lock(&self.state).stored_at;
        let stored_at =
            stored_at.ok_or_else(|| Error::LeaseLost("its lease was not written".into()))?;
        Ok(stored_at + self.ttl * 3 / 4)
    }

    /// Notes whether a request may still have an effect that needs the lease.
    /// Then the lease is not given back but left to expire.
    fn set_unsettled(&self, is_unsettled: bool) {
        lock(&self.state).is_unsettled = is_unsettled;
    }

    /// Ends the renewal, and gives the lease back if that is safe.
    async fn release(mut self) -> Result<()> {
        self.stop = None;
        if let Some(task) = self.task.take() {
            task.await?;
        }
        Ok(())
    }
}

impl Drop for Renewed {
    fn drop(&mut self) {
        self.stop = None;
        if let Some(task) = self.task.take() {
            self.storage.track_release(task);
        }
    }
}

/// Protects the files of one version of a table from every `VACUUM` with this
/// storage root, in any process, until it is dropped or released.
///
/// A subscriber that may fall behind the retention holds one for the version
/// it still has to read. When the process dies, the protection ends after
/// [`crate::config::StorageConfig::lease_ttl`].
#[derive(Debug)]
pub struct VersionPin {
    version: u64,
    lease: Renewed,
}

impl VersionPin {
    /// The protected version.
    pub fn version(&self) -> u64 {
        self.version
    }

    /// Why the version is not protected any more: the lease was not renewed
    /// for as long as it lasts, or somebody removed it. That is final, so a
    /// new pin is needed. `None` while the version is protected.
    pub fn lapsed(&self) -> Option<String> {
        self.lease.lapsed()
    }

    /// Asks the store whether the lease is still there. [`VersionPin::lapsed`]
    /// learns only at the next renewal that somebody removed it.
    pub(crate) async fn is_held(&self) -> Result<bool> {
        let Renewed { storage, path, .. } = &self.lease;
        match storage.object_store().head(path).await {
            Ok(_) => Ok(self.lapsed().is_none()),
            Err(object_store::Error::NotFound { .. }) => Ok(false),
            Err(error) => Err(error.into()),
        }
    }
}

/// The name of a writer: random, and new for every [`WriterLease`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(into = "String", try_from = "String")]
pub struct WriterId(Uuid);

impl fmt::Display for WriterId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.simple().fmt(f)
    }
}

impl FromStr for WriterId {
    type Err = Error;

    fn from_str(text: &str) -> Result<Self> {
        Uuid::try_parse(text)
            .map(Self)
            .map_err(|error| Error::InvalidInput(format!("`{text}` names no writer: {error}")))
    }
}

impl From<WriterId> for String {
    fn from(id: WriterId) -> Self {
        id.to_string()
    }
}

impl TryFrom<String> for WriterId {
    type Error = Error;

    fn try_from(text: String) -> Result<Self> {
        text.parse()
    }
}

/// Protects the unpublished files of one writer from every `VACUUM` with this
/// storage root, in any process, until it is released or the last clone is
/// dropped.
///
/// It exists before the first upload and does not need the table. Files belong
/// to it by the name in their [`crate::service::Attempt`]. When the process
/// dies, the protection ends after [`crate::config::StorageConfig::lease_ttl`].
#[derive(Clone, Debug)]
pub struct WriterLease {
    id: WriterId,
    storage: Storage,
    stream: LogicalStreamId,
    /// `None` once it was given back.
    lease: Arc<Mutex<Option<Renewed>>>,
}

impl WriterLease {
    /// Announces a new writer of a stream.
    pub async fn start(storage: &Storage, stream: &LogicalStreamId) -> Result<Self> {
        let id = WriterId(Uuid::new_v4());
        let record = WriterRecord {
            ttl_millis: millis(storage.lease_ttl()),
        };
        let path = storage.layout().lease(stream, WRITERS, &id.to_string());
        let (lease, _) = Renewed::acquire(storage, path, &record).await?;
        Ok(Self {
            id,
            storage: storage.clone(),
            stream: *stream,
            lease: Arc::new(Mutex::new(Some(lease))),
        })
    }

    /// The name that the attempts of this writer carry.
    pub fn id(&self) -> WriterId {
        self.id
    }

    /// Why the files are not protected any more. That is final: the writer can
    /// publish nothing more, and a new one has to repeat what is missing.
    /// `None` while they are protected.
    pub fn lapsed(&self) -> Option<String> {
        match &*lock(&self.lease) {
            Some(lease) => lease.lapsed(),
            None => Some("its writer has ended".into()),
        }
    }

    pub(crate) fn check(&self) -> Result<()> {
        self.lapsed()
            .map_or(Ok(()), |reason| Err(Error::LeaseLost(reason)))
    }

    /// Checks that the files of a table are the ones this lease protects. The
    /// storage may be another client of the same root.
    pub(crate) fn check_protects(&self, storage: &Storage, stream: &LogicalStreamId) -> Result<()> {
        let reason = if self.stream != *stream {
            format!("the writer was announced for {}", self.stream)
        } else if !self.storage.is_same_store(storage) {
            "the writer was announced in another storage".to_owned()
        } else {
            return Ok(());
        };
        Err(Error::IdentityMismatch {
            stream: *stream,
            reason,
        })
    }

    /// Ends the writer for every clone and gives the lease back, however long
    /// the clones live. Nothing more is published, except by a request that was
    /// already sent, and what is not published can be cleaned up.
    ///
    /// A failure to delete the lease is no error: nobody renews it any more, so
    /// it only delays the cleaning up until it expires.
    pub async fn release(&self) -> Result<()> {
        let lease = lock(&self.lease).take();
        match lease {
            Some(lease) => lease.release().await,
            None => Ok(()),
        }
    }
}

/// What a cleaning up has to spare, except for the latest version of the table,
/// which has to be read after this.
#[derive(Debug, Default)]
pub(crate) struct Protected {
    /// The versions of readers and editions.
    pub versions: BTreeSet<u64>,
    /// The writers that can still publish their files.
    pub writers: BTreeSet<WriterId>,
    commits: Vec<(ObjectMeta, CommitRecord)>,
}

impl Protected {
    /// The files of transactions whose requests may still take effect, because
    /// their versions do not exist when `latest` is the latest one. Removes the
    /// records of the others.
    pub(crate) async fn unsettled(
        &self,
        storage: &Storage,
        latest: u64,
    ) -> Result<BTreeSet<String>> {
        let mut paths = BTreeSet::new();
        for (object, commit) in &self.commits {
            if commit.version > latest {
                paths.extend(commit.paths.iter().cloned());
            } else {
                storage.remove_lease(&object.location).await?;
            }
        }
        Ok(paths)
    }
}

impl Storage {
    /// Protects a published version for longer than one read. The latest one
    /// when `version` is absent; `None` when no table exists.
    pub async fn pin_version(
        &self,
        stream: &LogicalStreamId,
        version: Option<u64>,
    ) -> Result<Option<VersionPin>> {
        let raw = RawTable::load(self, stream, version, None).await?;
        match raw {
            Some(raw) => self.pin(stream, &raw).await.map(Some),
            None => Ok(None),
        }
    }

    /// Protects a loaded version, unless a cleaning up has already chosen or
    /// deleted one of its files.
    pub(crate) async fn pin(
        &self,
        stream: &LogicalStreamId,
        table: &RawTable,
    ) -> Result<VersionPin> {
        let id = Uuid::new_v4().to_string();
        let record = PinRecord {
            version: table.version,
            ttl_millis: millis(self.lease_ttl()),
        };
        let path = self.layout().lease(stream, PINS, &id);
        let (lease, now) = Renewed::acquire(self, path, &record).await?;
        self.check_cleanups(stream, table, now).await?;
        self.check_unchanged(stream, table).await?;
        // A cleaning up that saw this lease expired may be over by now.
        lease.check()?;
        Ok(VersionPin {
            version: table.version,
            lease,
        })
    }

    /// Fails when a file of the version was deleted between its loading and the
    /// writing of its lease. A cleaning up that is over leaves no other trace.
    ///
    /// The files need no look while the version is the latest one of the same
    /// table, because a cleaning up never takes those.
    async fn check_unchanged(&self, stream: &LogicalStreamId, table: &RawTable) -> Result<()> {
        let has_newer = self.has_newer_version(stream, table.version).await?;
        // The log of a table that was recreated may end at any version. Without
        // its first entries, which a checkpoint can replace, only the whole
        // state tells which table it is.
        let table_id = match RawTable::table_id_at_address(self, stream).await? {
            Some(id) => Some(id),
            None => RawTable::load(self, stream, None, None)
                .await?
                .map(|latest| latest.meta.table_id),
        };
        if table_id.as_ref() != Some(&table.meta.table_id) {
            let found = table_id.map_or("nothing".into(), |id| format!("table {id}"));
            return Err(Error::VersionUnavailable {
                stream: *stream,
                version: table.version,
                reason: format!(
                    "table {} is gone, its address holds {found}",
                    table.meta.table_id
                ),
            });
        }
        if has_newer {
            self.check_files(stream, table).await?;
        }
        Ok(())
    }

    /// Whether the log holds anything of a later version. The entry that
    /// follows `version` may be gone when a later checkpoint has replaced it,
    /// so any later entry or checkpoint counts.
    async fn has_newer_version(&self, stream: &LogicalStreamId, version: u64) -> Result<bool> {
        let log = self.table_object(stream, "_delta_log");
        let is_newer = |object: ObjectMeta| {
            let name = object.location.filename();
            let digits = name.and_then(|name| name.split('.').next());
            let found = digits.and_then(|digits| digits.parse::<u64>().ok());
            ready(found.is_some_and(|found| found > version))
        };
        let entry = log_entry(self, stream, version);
        let later = self.object_store().list_with_offset(Some(&log), &entry);
        Ok(later.try_any(is_newer).await?)
    }

    /// Fails when a cleaning up that is live at `now` has chosen a file of the
    /// version.
    async fn check_cleanups(
        &self,
        stream: &LogicalStreamId,
        table: &RawTable,
        now: DateTime<Utc>,
    ) -> Result<()> {
        let listed = self.list_leases(stream, CLEANUPS).await?;
        for (object, cleanup) in self.read_leases::<CleanupRecord>(listed).await? {
            if is_live(&object, cleanup.ttl_millis, now)
                && table.paths().any(|path| cleanup.paths.contains(path))
            {
                return Err(Error::VersionUnavailable {
                    stream: *stream,
                    version: table.version,
                    reason: "its files are being cleaned up".into(),
                });
            }
        }
        Ok(())
    }

    /// Fails when the store misses a file of the version. Copies in the local
    /// cache do not count.
    pub(crate) async fn check_files(
        &self,
        stream: &LogicalStreamId,
        table: &RawTable,
    ) -> Result<()> {
        let stored = self.stored_objects(stream).await?;
        self.check_listed(stream, table, &stored)
    }

    /// All objects of a table with their entity tags, as the store lists them.
    pub(crate) async fn stored_objects(
        &self,
        stream: &LogicalStreamId,
    ) -> Result<Vec<(Path, Option<String>)>> {
        let root = self.layout().table(stream);
        let objects = self.object_store().list(Some(&root));
        let objects = objects.map_ok(|object| (object.location, object.e_tag));
        Ok(objects.try_collect().await?)
    }

    /// Fails when a file of the version is not among the listed objects.
    pub(crate) fn check_listed(
        &self,
        stream: &LogicalStreamId,
        table: &RawTable,
        stored: &[(Path, Option<String>)],
    ) -> Result<()> {
        let stored: HashSet<&Path> = stored.iter().map(|(path, _)| path).collect();
        let mut paths = table.paths();
        match paths.find(|path| !stored.contains(&self.table_object(stream, path))) {
            Some(path) => Err(Error::VersionUnavailable {
                stream: *stream,
                version: table.version,
                reason: format!("{path} was removed from the store"),
            }),
            None => Ok(()),
        }
    }

    /// Protects a loaded version for an edition. When it returns, all files of
    /// the version are there and no `VACUUM` that is still running takes them.
    pub(crate) async fn protect_edition(
        &self,
        stream: &LogicalStreamId,
        table: &RawTable,
        edition: &EditionLease,
    ) -> Result<()> {
        check_edition_id(&edition.edition_id)?;
        if edition.owner.trim().is_empty() {
            return Err(Error::InvalidInput(format!(
                "the edition {} needs an owner, who releases it",
                edition.edition_id
            )));
        }
        let attempt = Uuid::new_v4();
        let record = PinRecord {
            version: table.version,
            ttl_millis: millis(self.lease_ttl()),
        };
        let path = self.edition_object(stream, edition, attempt, PENDING);
        let requested = Moment::now();
        let (pending, stored_at) = Renewed::acquire(self, path.clone(), &record).await?;
        let clock = StoreClock {
            stored_at,
            requested,
        };
        let confirm = async {
            let content = serde_json::to_vec(&record)?.into();
            self.ensure_atomic_create_at(&path, content).await?;
            self.confirm_edition(stream, table, edition, attempt, &pending, &clock)
                .await
        };
        let confirmed = confirm.await;
        // The first failure is the one to report.
        let released = pending.release().await;
        confirmed.and(released)
    }

    /// Protects an edition while a pending object protects its version.
    async fn confirm_edition(
        &self,
        stream: &LogicalStreamId,
        table: &RawTable,
        edition: &EditionLease,
        attempt: Uuid,
        pending: &Renewed,
        clock: &StoreClock,
    ) -> Result<()> {
        self.check_cleanups(stream, table, clock.stored_at).await?;
        self.check_files(stream, table).await?;
        let is_known = self.check_terms(stream, edition, None).await?;
        edition.check_time(clock.now())?;
        if is_known {
            return Ok(());
        }

        let path = self.edition_object(stream, edition, attempt, RECORD);
        let announced = async {
            let stored_by = self
                .announce_edition(stream, edition, &path, pending)
                .await?;
            let mark = self.edition_object(stream, edition, attempt, CONFIRMED);
            let marked = self.create_in_time(&mark, pending, PutPayload::new());
            let marked_at = marked.await?.last_modified;
            edition.check_time(marked_at)?;
            if marked_at > stored_by {
                return Err(Error::LeaseLost(format!("{mark} was stored too late")));
            }
            Ok(())
        };
        if let Err(error) = announced.await {
            // Nobody counts on an attempt that was not settled.
            let _ = self.remove_attempt(&path).await;
            return Err(error);
        }

        let settled = self.edition_object(stream, edition, attempt, SETTLED);
        // From here on the edition may exist without an answer.
        pending.set_unsettled(true);
        let decision = self.create_in_time(&settled, pending, PutPayload::new());
        let settled_at = decision.await?.last_modified;
        // A release may have come before or after that.
        let folder = [EDITIONS, &edition.edition_id];
        let found = self.find_attempts(stream, &folder).await?;
        let own = found
            .into_iter()
            .find(|found| found.path == path && found.is_confirmed());
        let confirmed = match &own {
            Some(own) => {
                let in_time = edition.check_time(settled_at);
                if in_time.is_err() {
                    // Others may count on an edition until its last moment,
                    // which has certainly passed after this.
                    tokio::time::sleep(STORE_TIME_PRECISION).await;
                    self.end_edition(&own.path).await?;
                }
                in_time
            }
            None => Err(Error::LeaseLost(format!(
                "the edition {} was released or refused meanwhile",
                edition.edition_id
            ))),
        };
        pending.set_unsettled(false);
        if confirmed.is_err() {
            let _ = self.remove_attempt(&path).await;
        }
        confirmed
    }

    /// Writes the record of an attempt and looks for others, which may have
    /// come after the first look. Returns the time by which the attempt has to
    /// be confirmed.
    async fn announce_edition(
        &self,
        stream: &LogicalStreamId,
        edition: &EditionLease,
        path: &Path,
        pending: &Renewed,
    ) -> Result<DateTime<Utc>> {
        let respected_until = pending.respected_until()?;
        let stored_by = edition
            .until_utc
            .map_or(respected_until, |until| until.min(respected_until));
        let record = serde_json::to_vec(&EditionRecord {
            edition: edition.clone(),
            stored_by,
        })?;
        let stored = self.create_in_time(path, pending, record.into()).await?;
        self.check_terms(stream, edition, Some(stored.last_modified))
            .await?;
        Ok(stored_by)
    }

    /// Tells whether the edition exists with these terms, and fails when it
    /// exists with others.
    ///
    /// An attempt also gives the time `recorded_at` of its own record. Then no
    /// other attempt with other terms can be confirmed after this: it is
    /// refused, or this fails because it still has time.
    async fn check_terms(
        &self,
        stream: &LogicalStreamId,
        edition: &EditionLease,
        recorded_at: Option<DateTime<Utc>>,
    ) -> Result<bool> {
        let exists = |known: &EditionLease| {
            Err(Error::InvalidInput(format!(
                "the edition {} already protects version {} for {} on other terms, \
                 release it first or take another name",
                known.edition_id, known.table_version, known.owner
            )))
        };
        let folder = [EDITIONS, &edition.edition_id];
        let found = self.find_attempts(stream, &folder).await?;
        let (confirmed, others): (Vec<_>, Vec<_>) =
            found.into_iter().partition(Attempt::is_confirmed);
        if let Some(other) = confirmed.iter().find(|found| found.edition != *edition) {
            return exists(&other.edition);
        }
        // An edition that exists has won against every other attempt.
        if !confirmed.is_empty() {
            return Ok(true);
        }
        let Some(now) = recorded_at else {
            return Ok(false);
        };
        let rivals = others
            .iter()
            .filter(|other| other.outcome == Outcome::Open && other.edition != *edition);
        for rival in rivals {
            if !is_over(rival.stored_by, now) {
                return Err(Error::InvalidInput(format!(
                    "another attempt may still protect the edition {} on other terms, \
                     for version {} and {}: repeat the call after {} or take another name",
                    edition.edition_id,
                    rival.edition.table_version,
                    rival.edition.owner,
                    rival.stored_by + EXPIRY_GRACE
                )));
            }
            if !self.refuse(&rival.path).await? {
                return exists(&rival.edition);
            }
        }
        Ok(false)
    }

    /// Creates an object of an attempt, and returns what the store has there.
    /// The request is not sent, and not repeated, when others could soon stop
    /// respecting the pending object.
    async fn create_in_time(
        &self,
        path: &Path,
        pending: &Renewed,
        content: PutPayload,
    ) -> Result<ObjectMeta> {
        let started = pending.start_request()?;
        // An earlier request that arrives after this one must not replace the
        // object or its time.
        let request = self
            .object_store()
            .put_opts(path, content, PutMode::Create.into());
        match DeadlineFuture::new(request, started, pending.ttl / 4).await {
            Some(Ok(_) | Err(object_store::Error::AlreadyExists { .. })) => {}
            Some(Err(error)) => return Err(error.into()),
            None => {
                return Err(Error::LeaseLost(format!(
                    "no answer in time to the writing of {path}"
                )));
            }
        }
        self.persist([path.clone()]).await?;
        // S3 lists objects with a more precise time than it gives for one.
        let parts = path.parts().count() - 1;
        let folder: Path = path.parts().take(parts).collect();
        let listed: Vec<_> = self
            .object_store()
            .list(Some(&folder))
            .try_collect()
            .await?;
        let mut listed = listed.into_iter();
        listed
            .find(|object| object.location == *path)
            .ok_or_else(|| Error::LeaseLost(format!("{path} was removed meanwhile")))
    }

    /// Makes sure that the open attempt with this record is never confirmed.
    /// Returns `false` when it is confirmed by now.
    async fn refuse(&self, record: &Path) -> Result<bool> {
        let path = sibling(record, SETTLED)?;
        loop {
            if self.create_once(&path, REFUSAL).await? {
                return Ok(true);
            }
            match self.object_store().head(&path).await {
                Ok(decision) => return Ok(decision.size > 0),
                // It was removed in between, so this has to decide again.
                Err(object_store::Error::NotFound { .. }) => {}
                Err(error) => return Err(error.into()),
            }
        }
    }

    /// Ends the edition that the attempt with this record has confirmed.
    async fn end_edition(&self, record: &Path) -> Result<()> {
        // It does not matter who has created it.
        self.create_once(&sibling(record, RELEASED)?, "").await?;
        Ok(())
    }

    /// Returns `false` when the object exists already.
    async fn create_once(&self, path: &Path, content: &'static str) -> Result<bool> {
        let store = self.object_store();
        let created = store.put_opts(path, content.into(), PutMode::Create.into());
        match created.await {
            Ok(_) => Ok(true),
            Err(object_store::Error::AlreadyExists { .. }) => Ok(false),
            Err(error) => Err(error.into()),
        }
    }

    /// Notes that the attempt with this object has no record from now on.
    async fn note_removal(&self, object: &Path) -> Result<()> {
        let ending = format!("{REMOVED}-{}", Uuid::new_v4());
        self.create_once(&sibling(object, &ending)?, "").await?;
        Ok(())
    }

    /// Removes the record of an attempt and its mark. The decision and
    /// the release stay.
    async fn remove_attempt(&self, record: &Path) -> Result<()> {
        // First, because `VACUUM` relies on it when the record is gone.
        self.note_removal(record).await?;
        self.remove_lease(record).await?;
        self.remove_lease(&sibling(record, CONFIRMED)?).await
    }

    fn edition_object(
        &self,
        stream: &LogicalStreamId,
        edition: &EditionLease,
        attempt: Uuid,
        ending: &str,
    ) -> Path {
        let name = format!("{attempt}.{ending}");
        let parts = [EDITIONS, &edition.edition_id, &name];
        let leases = self.layout().leases(stream);
        leases.parts().chain(parts.map(PathPart::from)).collect()
    }

    /// The attempts with a record in a folder of leases.
    async fn find_attempts(
        &self,
        stream: &LogicalStreamId,
        folder: &[&str],
    ) -> Result<Vec<Attempt>> {
        let listed = self.list_folder(stream, folder).await?;
        self.read_attempts(&listed).await
    }

    /// The attempts with a record among listed objects.
    async fn read_attempts(&self, listed: &[ObjectMeta]) -> Result<Vec<Attempt>> {
        let outcomes = Outcomes::new(listed);
        let read = self.read_leases(records_of(listed).cloned().collect());
        let found = read.await?.into_iter().map(|(object, record)| {
            let EditionRecord { edition, stored_by } = record;
            Attempt {
                edition,
                stored_by,
                outcome: outcomes.of(&object.location),
                path: object.location,
            }
        });
        Ok(found.collect())
    }

    /// Ends the protection by an edition, and stops attempts that are about to
    /// confirm it. Returns whether the edition existed.
    pub(crate) async fn release_edition(
        &self,
        stream: &LogicalStreamId,
        edition_id: &str,
    ) -> Result<bool> {
        check_edition_id(edition_id)?;
        let listed = self.list_folder(stream, &[EDITIONS, edition_id]).await?;
        let outcomes = Outcomes::new(&listed);
        let mut existed = false;
        // A record that nobody can read stops every `VACUUM`, so this does not
        // read them.
        for record in records_of(&listed).map(|object| &object.location) {
            let exists = match outcomes.of(record) {
                Outcome::Confirmed => true,
                Outcome::Open => !self.refuse(record).await?,
                Outcome::Void => false,
            };
            if exists {
                self.end_edition(record).await?;
            }
            existed |= exists;
            self.remove_attempt(record).await?;
        }
        Ok(existed)
    }

    /// The editions that were not released, by name. One whose time is over is
    /// among them until its owner releases it.
    pub(crate) async fn editions(&self, stream: &LogicalStreamId) -> Result<Vec<EditionLease>> {
        let mut found = self.find_attempts(stream, &[EDITIONS]).await?;
        found.retain(Attempt::is_confirmed);
        let mut editions: Vec<_> = found.into_iter().map(|found| found.edition).collect();
        editions.sort_by(|a, b| a.edition_id.cmp(&b.edition_id));
        // Attempts at the same time may each have been confirmed.
        editions.dedup();
        Ok(editions)
    }

    /// What is protected before a cleaning up announces its files: the versions
    /// of editions, also those of attempts that are under way, the writers
    /// besides `own`, and the transactions. Removes what others have left behind.
    pub(crate) async fn protected(
        &self,
        stream: &LogicalStreamId,
        own: WriterId,
    ) -> Result<Protected> {
        let own = self.layout().lease(stream, WRITERS, &own.to_string());
        let writers = self.list_leases(stream, WRITERS).await?;
        let has_others = writers.iter().any(|writer| writer.location != own);
        let mut found = Protected::default();
        if has_others || !self.list_leases(stream, EDITIONS).await?.is_empty() {
            // The store tells its time only for an object that is new.
            let nothing = self.announce_cleanup(stream, BTreeSet::new()).await?;
            found.versions = nothing.edition_versions().await?;
            found.writers = nothing.live_writers().await?;
            nothing.finish().await?;
        }
        found.commits = self.commits(stream).await?;
        Ok(found)
    }

    /// The versions that readers of any process hold now, one entry for each.
    ///
    /// It writes nothing, so it has to judge the ages by the clock of this
    /// machine. `VACUUM` uses the times of the store.
    pub(crate) async fn active_pins(&self, stream: &LogicalStreamId) -> Result<Vec<u64>> {
        let now = Utc::now();
        let listed = self.list_leases(stream, PINS).await?;
        let pins = self.read_leases::<PinRecord>(listed).await?;
        let live = pins
            .iter()
            .filter(|(object, pin)| is_live(object, pin.ttl_millis, now));
        Ok(live.map(|(_, pin)| pin.version).collect())
    }

    async fn list_leases(&self, stream: &LogicalStreamId, kind: &str) -> Result<Vec<ObjectMeta>> {
        self.list_folder(stream, &[kind]).await
    }

    async fn list_folder(
        &self,
        stream: &LogicalStreamId,
        folder: &[&str],
    ) -> Result<Vec<ObjectMeta>> {
        let leases = self.layout().leases(stream);
        let folder = folder.iter().map(|part| PathPart::from(*part));
        let prefix: Path = leases.parts().chain(folder).collect();
        Ok(self
            .object_store()
            .list(Some(&prefix))
            .try_collect()
            .await?)
    }

    /// Reads listed leases. One that was given back meanwhile is left out. One
    /// that cannot be understood is an error, because it may protect anything.
    async fn read_leases<T: DeserializeOwned>(
        &self,
        listed: Vec<ObjectMeta>,
    ) -> Result<Vec<(ObjectMeta, T)>> {
        let reads: Vec<_> = listed
            .into_iter()
            .map(|object| async move {
                let bytes = match self.object_store().get(&object.location).await {
                    Ok(found) => found.bytes().await?,
                    Err(object_store::Error::NotFound { .. }) => return Ok(None),
                    Err(error) => return Err(Error::from(error)),
                };
                let record = serde_json::from_slice(&bytes)
                    .map_err(|error| Error::corrupt(&object.location, error))?;
                Ok(Some((object, record)))
            })
            .collect();
        let read: Vec<_> = futures::stream::iter(reads)
            .buffer_unordered(FETCH_CONCURRENCY)
            .try_collect()
            .await?;
        Ok(read.into_iter().flatten().collect())
    }

    async fn remove_lease(&self, path: &Path) -> Result<()> {
        match self.object_store().delete(path).await {
            Ok(()) | Err(object_store::Error::NotFound { .. }) => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    /// Records the files of a transaction before the request that may publish
    /// them, so that they stay protected whatever happens to the caller.
    pub(crate) async fn register_commit(
        &self,
        stream: &LogicalStreamId,
        transaction: Uuid,
        version: u64,
        paths: Vec<String>,
    ) -> Result<()> {
        let path = self
            .layout()
            .lease(stream, COMMITS, &transaction.to_string());
        let record = serde_json::to_vec(&CommitRecord { version, paths })?;
        self.object_store().put(&path, record.into()).await?;
        Ok(())
    }

    /// Forgets a transaction whose fate is known, in the background.
    pub(crate) fn forget_commit(&self, stream: &LogicalStreamId, transaction: Uuid) {
        let path = self
            .layout()
            .lease(stream, COMMITS, &transaction.to_string());
        let store = Arc::clone(self.object_store());
        self.track_release(tokio::spawn(async move {
            // A lease that stays behind protects nothing once its version
            // exists in the log. The next cleaning up removes it.
            let _ = store.delete(&path).await;
        }));
    }

    /// The registered transactions, see [`Protected::unsettled`].
    async fn commits(&self, stream: &LogicalStreamId) -> Result<Vec<(ObjectMeta, CommitRecord)>> {
        let listed = self.list_leases(stream, COMMITS).await?;
        self.read_leases(listed).await
    }

    /// Announces which files will be deleted.
    pub(crate) async fn announce_cleanup(
        &self,
        stream: &LogicalStreamId,
        paths: BTreeSet<String>,
    ) -> Result<Cleanup> {
        let id = Uuid::new_v4().to_string();
        let record = CleanupRecord {
            ttl_millis: millis(self.lease_ttl()),
            paths,
        };
        let path = self.layout().lease(stream, CLEANUPS, &id);
        let (lease, started_at) = Renewed::acquire(self, path, &record).await?;
        Ok(Cleanup {
            stream: *stream,
            started_at,
            lease,
        })
    }
}

/// The right to delete the announced files.
#[derive(Debug)]
pub(crate) struct Cleanup {
    stream: LogicalStreamId,
    started_at: DateTime<Utc>,
    lease: Renewed,
}

impl Cleanup {
    /// What the announced files are spared for. The order matters, see the
    /// module.
    pub(crate) async fn protected(&self) -> Result<Protected> {
        Ok(Protected {
            versions: self.pinned_versions().await?,
            writers: self.live_writers().await?,
            commits: self.lease.storage.commits(&self.stream).await?,
        })
    }

    /// The writers whose leases hold. Removes the others.
    async fn live_writers(&self) -> Result<BTreeSet<WriterId>> {
        let storage = &self.lease.storage;
        let listed = storage.list_leases(&self.stream, WRITERS).await?;
        let mut writers = BTreeSet::new();
        for (object, writer) in storage.read_leases::<WriterRecord>(listed).await? {
            if is_live(&object, writer.ttl_millis, self.started_at) {
                let name = object.location.filename().unwrap_or_default();
                let id = name.strip_suffix(".json").unwrap_or(name).parse();
                writers.insert(id.map_err(|error| Error::corrupt(&object.location, error))?);
            } else {
                storage.remove_lease(&object.location).await?;
            }
        }
        Ok(writers)
    }

    /// The versions that anybody reads or that an edition protects. Leases of
    /// dead processes are removed.
    async fn pinned_versions(&self) -> Result<BTreeSet<u64>> {
        let storage = &self.lease.storage;
        let pins = storage.list_leases(&self.stream, PINS).await?;
        let mut versions = self.live_pins(pins).await?;
        versions.extend(self.edition_versions().await?);
        let listed = storage.list_leases(&self.stream, CLEANUPS).await?;
        for (object, cleanup) in storage.read_leases::<CleanupRecord>(listed).await? {
            if !is_live(&object, cleanup.ttl_millis, self.started_at) {
                storage.remove_lease(&object.location).await?;
            }
        }
        Ok(versions)
    }

    /// The versions of the pins that are live. Removes the others.
    async fn live_pins(&self, listed: Vec<ObjectMeta>) -> Result<BTreeSet<u64>> {
        let storage = &self.lease.storage;
        let mut versions = BTreeSet::new();
        for (object, pin) in storage.read_leases::<PinRecord>(listed).await? {
            if is_live(&object, pin.ttl_millis, self.started_at) {
                versions.insert(pin.version);
            } else {
                storage.remove_lease(&object.location).await?;
            }
        }
        Ok(versions)
    }

    /// The versions that editions protect, and those of attempts that are under
    /// way or that may still be confirmed. Removes what protects nothing.
    async fn edition_versions(&self) -> Result<BTreeSet<u64>> {
        let storage = &self.lease.storage;
        let listed = storage.list_leases(&self.stream, EDITIONS).await?;
        let (pending, others): (Vec<_>, Vec<_>) = listed
            .into_iter()
            .partition(|object| object.location.extension() == Some(PENDING));
        let mut versions = self.live_pins(pending).await?;

        // After the pending ones: one that is gone or expired by now has left
        // its decision, or its attempt can be refused.
        let listed = storage.list_leases(&self.stream, EDITIONS).await?;
        let found = storage.read_attempts(&listed).await?;
        // A record is written first, so the second list has the records of all
        // objects in the first, except those that were removed.
        let records = records_of(&others).chain(records_of(&listed));
        let recorded: HashSet<_> = records.map(|one| attempt_of(&one.location)).collect();
        // Only the second list has every removal before the first (see the
        // module).
        let mut removed_at = HashMap::new();
        for object in listed.iter().filter(|object| is_removal(object)) {
            let last = removed_at
                .entry(attempt_of(&object.location))
                .or_insert(object.last_modified);
            *last = object.last_modified.max(*last);
        }
        for path in others.iter().map(|object| &object.location) {
            let attempt = attempt_of(path);
            if recorded.contains(attempt) {
                continue;
            }
            let last = removed_at.get(attempt);
            let is_over = last.is_some_and(|last| self.started_at > *last + DECISION_LIFETIME);
            if path.extension() == Some(CONFIRMED) || is_over {
                storage.remove_lease(path).await?;
            } else if last.is_none() {
                storage.note_removal(path).await?;
                removed_at.insert(attempt, self.started_at);
            }
        }

        let (mut confirmed, others): (Vec<_>, Vec<_>) =
            found.into_iter().partition(Attempt::is_confirmed);
        for other in others {
            let has_lost = confirmed.iter().any(|Attempt { edition, .. }| {
                edition.edition_id == other.edition.edition_id && *edition != other.edition
            });
            let is_void = if other.outcome == Outcome::Void {
                true
            } else if has_lost || is_over(other.stored_by, self.started_at) {
                storage.refuse(&other.path).await?
            } else {
                continue;
            };
            if is_void {
                storage.remove_attempt(&other.path).await?;
            } else {
                confirmed.push(other);
            }
        }
        let editions = confirmed.iter().map(|found| &found.edition);
        let active = editions.filter(|edition| edition.is_active(self.started_at));
        versions.extend(active.map(|edition| edition.table_version));
        Ok(versions)
    }

    /// Deletes an announced file, or fails when that could end after readers
    /// take the announcement for expired (see the module).
    pub(crate) async fn delete(&self, object: &Path) -> Result<()> {
        let Renewed {
            storage,
            state,
            ttl,
            ..
        } = &self.lease;
        let started = lock(state).start_deleting(*ttl)?;
        let request = storage.object_store().delete(object);
        match DeadlineFuture::new(request, started, *ttl / 4).await {
            Some(Ok(()) | Err(object_store::Error::NotFound { .. })) => {
                lock(state).is_unsettled = false;
                Ok(())
            }
            Some(Err(error)) => Err(error.into()),
            None => Err(Error::LeaseLost(format!(
                "no answer in time to the deletion of {object}"
            ))),
        }
    }

    pub(crate) async fn finish(self) -> Result<()> {
        self.lease.release().await
    }
}

/// The records among listed objects.
fn records_of(listed: &[ObjectMeta]) -> impl Iterator<Item = &ObjectMeta> {
    let found = listed.iter();
    found.filter(|object| object.location.extension() == Some(RECORD))
}

/// Whether the object notes the removal of a record.
fn is_removal(object: &ObjectMeta) -> bool {
    let ending = object.location.extension();
    ending.is_some_and(|ending| ending.starts_with(REMOVED))
}

/// The path of an object of an attempt without its ending.
fn attempt_of(path: &Path) -> &str {
    let path = path.as_ref();
    path.rsplit_once('.').map_or(path, |(attempt, _)| attempt)
}

/// The path of another object of the attempt with this record.
fn sibling(record: &Path, ending: &str) -> Result<Path> {
    let path = Path::parse(format!("{}.{ending}", attempt_of(record)));
    Ok(path.map_err(object_store::Error::from)?)
}

fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// Whether the holder of a lease may still count on it at `now`. In doubt it
/// may.
fn is_live(object: &ObjectMeta, ttl_millis: u64, now: DateTime<Utc>) -> bool {
    let respected = Duration::from_millis(ttl_millis).saturating_add(EXPIRY_GRACE);
    let age = now.signed_duration_since(object.last_modified).to_std();
    age.unwrap_or_default() <= respected
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::task::Poll;
    use std::time::SystemTime;

    use chrono::SubsecRound as _;
    use object_store::memory::InMemory;
    use tokio::time::Instant;

    use super::*;

    #[tokio::test]
    async fn the_times_of_the_store_decide_whatever_the_local_clock_says() {
        let ttl = Duration::from_secs(60);
        let renewal = || Renewal {
            store: Arc::new(InMemory::new()),
            path: "pin".into(),
            bytes: "{}".into(),
            ttl,
            state: Arc::new(Mutex::new(RenewalState {
                renewed_at: Moment::now(),
                stored_at: None,
                last_error: None,
                expired: None,
                is_unsettled: false,
            })),
        };
        // The holder believes to be in time in every case.
        for (age, is_renewed) in [(0, true), (50, true), (59, false), (60, false), (90, false)] {
            let lease = renewal();
            let written_at = lease.write().await.unwrap();
            let earlier = written_at - Duration::from_secs(age);
            let renewed = lease.renew(earlier).await;
            assert_eq!(renewed.is_ok(), is_renewed, "{age}: {renewed:?}");
        }
        // Nothing is written for an object that is gone.
        let lease = renewal();
        assert!(lease.renew(Utc::now()).await.is_err());
        assert!(lease.store.head(&lease.path).await.is_err());
    }

    #[test]
    fn a_lease_is_respected_until_no_rounding_can_hide_its_renewal() {
        let whole_second = Utc::now().trunc_subsecs(0);
        // Renewed 0.9 seconds later than the store says.
        let lease = ObjectMeta {
            location: "cleanup".into(),
            last_modified: whole_second,
            size: 0,
            e_tag: None,
            version: None,
        };
        let cases = [
            (0, true),
            (3_900, true),
            (4_000, true),
            (5_000, true),
            (6_000, true),
            (6_001, false),
            (7_000, false),
        ];
        for (millis, is_respected) in cases {
            let now = whole_second + Duration::from_millis(millis);
            assert_eq!(is_live(&lease, 4_000, now), is_respected, "{millis}");
        }
        // The store was asked before the lease was renewed again.
        let before = whole_second - Duration::from_secs(1);
        assert!(is_live(&lease, 4_000, before));
    }

    /// Moments of the given age by one of the two clocks. The monotonic one
    /// stands still while the machine is suspended.
    fn aged(age: Duration) -> [Moment; 2] {
        let (monotonic, wall) = (Instant::now(), SystemTime::now());
        [Moment(monotonic - age, wall), Moment(monotonic, wall - age)]
    }

    #[test]
    fn no_deletion_starts_in_the_second_half_of_the_lifetime() {
        let ttl = Duration::from_secs(60);
        for (age, may_delete) in [(0, true), (20, true), (30, false), (45, false), (60, false)] {
            for renewed_at in aged(Duration::from_secs(age)) {
                let mut state = RenewalState {
                    renewed_at,
                    stored_at: None,
                    last_error: None,
                    expired: None,
                    is_unsettled: false,
                };
                assert_eq!(state.start_deleting(ttl).is_ok(), may_delete, "{age}");
                assert_eq!(state.is_unsettled, may_delete);
            }
        }
    }

    #[tokio::test]
    async fn an_overdue_request_is_not_polled_even_when_it_is_ready() {
        let limit = Duration::from_secs(60);
        for (age, is_polled) in [(0, true), (40, true), (60, false), (3600, false)] {
            for started in aged(Duration::from_secs(age)) {
                let polls = Cell::new(0);
                let request = async { polls.set(polls.get() + 1) };
                let answer = DeadlineFuture::new(request, started, limit).await;
                assert_eq!(answer.is_some(), is_polled, "{age}");
                assert_eq!(polls.get(), u32::from(is_polled), "{age}");
            }
        }
        // The timer wakes the task when the request never does.
        let limit = Duration::from_millis(20);
        let silent = DeadlineFuture::new(std::future::pending::<()>(), Moment::now(), limit);
        assert_eq!(silent.await, None);
        // It does not begin again for a request that comes later.
        let limit = Duration::from_secs(10);
        for started in aged(limit - Duration::from_millis(20)) {
            let begun = Instant::now();
            let silent = DeadlineFuture::new(std::future::pending::<()>(), started, limit);
            assert_eq!(silent.await, None);
            assert!(begun.elapsed() < limit / 2);
        }
    }

    #[tokio::test]
    async fn a_request_is_given_up_after_a_suspension_before_it_can_be_repeated() {
        let limit = Duration::from_secs(60);
        for resumed in aged(limit) {
            // Waits before it repeats the request, and is ready to do so at
            // the second poll.
            let polls = Cell::new(0);
            let request = std::future::poll_fn(|_| {
                polls.set(polls.get() + 1);
                if polls.get() == 1 {
                    Poll::Pending
                } else {
                    Poll::Ready(())
                }
            });
            let mut deletion = DeadlineFuture::new(request, Moment::now(), limit);
            assert_eq!(futures::poll!(&mut deletion), Poll::Pending);
            assert_eq!(polls.get(), 1);

            deletion.started = resumed;
            assert_eq!(futures::poll!(&mut deletion), Poll::Ready(None));
            assert_eq!(polls.get(), 1, "not polled after the deadline");
        }
    }
}
