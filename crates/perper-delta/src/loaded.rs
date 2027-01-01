//! What a process remembers of the logs it has read.
//!
//! Loading a version reads its whole log, an entry at a time. A version never
//! changes, so a process needs that once. What does change is the store: files
//! and logs are cleaned up, and another table can take the place of this one.
//! So the store is asked at every use whether it still has the very log that
//! made the version. If not, the version is forgotten and loaded as if nobody
//! had asked for it before.
//!
//! What is remembered only replaces the reading of the log. It holds no client,
//! and the files of rows are verified as without it.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard, Weak};

use futures::TryStreamExt as _;
use object_store::path::Path;
use perper_core::identity::{Digest, LogicalStreamId};
use sha2::{Digest as _, Sha256};

use crate::error::Result;
use crate::lease::VersionPin;
use crate::storage::{Storage, lock};
use crate::table::RawTable;

/// The versions that the storages of one process have loaded, see
/// [`Storage::remembering`]. Cheap to clone, and all clones share the content.
///
/// Storages of different places, or with different access scopes, can share it.
/// What was not used for the longest time is forgotten first. A version that is
/// over the limit alone does not count towards it, and only the last one of them
/// is remembered: whoever reads such a table needs that memory anyway. An error
/// is never remembered.
///
/// The limit is for what is remembered. What is being loaded, and what snapshots
/// in use hold, takes memory beside it.
#[derive(Clone, Debug)]
pub struct LoadedVersions(Arc<Shared>);

#[derive(Debug)]
struct Shared {
    process: u32,
    max_bytes: u64,
    content: Mutex<Content>,
}

#[derive(Debug, Default)]
struct Content {
    versions: BTreeMap<(Address, u64), Entry>,
    bytes: u64,
    /// Counts the uses, to order them.
    uses: u64,
    /// Held while something is loaded that nobody has loaded yet.
    turns: HashMap<(Address, Option<u64>), Weak<Turn>>,
    /// The tables that had a version over the limit, and those of them that
    /// nobody was told about yet.
    large: HashSet<Address>,
    untold: Vec<LargeTable>,
}

type Turn = tokio::sync::Mutex<()>;

/// A table with a version that is over the limit of [`LoadedVersions`] alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LargeTable {
    /// The stream of the table.
    pub stream: LogicalStreamId,
    /// How many active files the version has.
    pub files: usize,
    /// About how much memory it takes.
    pub bytes: u64,
}

/// Where a table is, and under which access scope it is read.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct Address {
    stream: LogicalStreamId,
    store_root: Arc<str>,
    access_scope: Arc<str>,
}

#[derive(Debug)]
struct Entry {
    found: Found,
    bytes: u64,
    last_use: u64,
    /// Whether somebody asked for this very version. Another one is dropped
    /// as soon as there is a newer one.
    is_fixed: bool,
}

/// A version together with its mark, see [`Listed::mark`].
#[derive(Clone, Debug)]
struct Found {
    raw: RawTable,
    mark: Digest,
}

/// The log of a table, as the store lists it: the entity tag of every file that
/// belongs to a version, by that version and the whole name. The version only
/// orders them: `4.json` is another file than `04.json`.
///
/// A name that is listed twice has no tag. An object whose key ends with a slash
/// is listed under the name without it, and nothing tells which of the two a
/// reader gets.
#[derive(Debug, Default)]
struct Listed(BTreeMap<(u64, String), Option<String>>);

impl Listed {
    /// Adds an object if it is a file of this log. What lies in a folder of the
    /// log, such as a copy, is not.
    fn add(&mut self, log: &Path, object: &Path, tag: Option<String>) {
        let mut below = object.prefix_match(log).into_iter().flatten();
        let (Some(name), None) = (below.next(), below.next()) else {
            return;
        };
        if let Some((digits, _)) = name.as_ref().split_once('.')
            && let Ok(version) = digits.parse()
        {
            let file = self.0.entry((version, name.as_ref().to_owned()));
            file.and_modify(|known| *known = None).or_insert(tag);
        }
    }

    /// The latest version. A checkpoint can stand for entries that are gone.
    fn last(&self) -> Option<u64> {
        self.0.last_key_value().map(|((version, _), _)| *version)
    }

    /// What tells a version from any other one at its address: the digest of the
    /// names and entity tags of all files up to it. Checkpoints take part like
    /// the entries, because a version is also read from them. The tags always
    /// come from a listing: a store may answer a download with another form of
    /// them. Without one of them a version has no mark and is not remembered.
    fn mark(&self, version: u64) -> Option<Digest> {
        let mut hasher = Sha256::new();
        let files = self.0.iter();
        for ((number, name), tag) in files.take_while(|((number, _), _)| *number <= version) {
            hasher.update(number.to_le_bytes());
            for text in [name, tag.as_ref()?] {
                hasher.update((text.len() as u64).to_le_bytes());
                hasher.update(text);
            }
        }
        Some(Digest::from_bytes(hasher.finalize().into()))
    }
}

impl LoadedVersions {
    /// Remembers versions of about `max_bytes` in all, and beside them at most
    /// one that is bigger than that. Nothing if it is 0.
    pub fn new(max_bytes: u64) -> Self {
        Self(Arc::new(Shared {
            process: std::process::id(),
            max_bytes,
            content: Mutex::default(),
        }))
    }

    /// Whether this process made it. In a process that was forked it remembers
    /// nothing, because another thread may have been in the middle of a change.
    pub fn is_of_this_process(&self) -> bool {
        self.0.process == std::process::id()
    }

    /// Forgets all versions. What is being loaded now may be remembered later.
    /// Which tables were over the limit stays known, so that each is told once.
    pub fn clear(&self) {
        if let Some(mut content) = self.content() {
            content.versions.clear();
            content.bytes = 0;
        }
    }

    /// About how much memory the remembered versions take.
    pub fn bytes(&self) -> u64 {
        self.content().map_or(0, |content| content.bytes)
    }

    /// The tables that were found to be over the limit since the last call. Each
    /// is told once.
    pub fn take_large_tables(&self) -> Vec<LargeTable> {
        let content = self.content();
        content.map_or_else(Vec::new, |mut content| std::mem::take(&mut content.untold))
    }

    fn content(&self) -> Option<MutexGuard<'_, Content>> {
        self.is_of_this_process().then(|| lock(&self.0.content))
    }

    /// The given version, or the greatest one that is known.
    fn get(&self, address: &Address, version: Option<u64>) -> Option<Found> {
        let mut content = self.content()?;
        content.uses += 1;
        let last_use = content.uses;
        let (first, last) = (version.unwrap_or(0), version.unwrap_or(u64::MAX));
        let range = (address.clone(), first)..=(address.clone(), last);
        let (_, entry) = content.versions.range_mut(range).next_back()?;
        entry.last_use = last_use;
        entry.is_fixed |= version.is_some();
        Some(entry.found.clone())
    }

    fn add(&self, address: &Address, found: Found, mut is_fixed: bool) {
        let limit = self.0.max_bytes;
        let Some(mut content) = self.content().filter(|_| limit > 0) else {
            return;
        };
        let version = found.raw.version;
        for (known, known_is_fixed) in content.versions_at(address) {
            is_fixed |= known_is_fixed && known == version;
            // Only the greatest version serves the question for the latest one. An older
            // one stays if somebody asked for it by its number, but without its state.
            // A large one goes even then: without its state it could count as a small
            // one, and push out versions of other tables. If somebody asks for it
            // again, it is loaded without a state, and then it stays.
            let entry = &content.versions[&(address.clone(), known)];
            let is_large = entry.bytes > limit && entry.found.raw.has_state();
            if known == version || (known < version && (!known_is_fixed || is_large)) {
                content.remove(address, known);
            } else if known < version {
                content.drop_state(address, known);
            }
        }
        content.uses += 1;
        let entry = Entry {
            bytes: found.raw.estimated_bytes(),
            found,
            last_use: content.uses,
            is_fixed,
        };
        if entry.bytes > limit {
            let other = content.versions.iter().find(|(_, e)| e.bytes > limit);
            if let Some((address, version)) = other.map(|(key, _)| key.clone()) {
                content.remove(&address, version);
            }
            if content.large.insert(address.clone()) {
                content.untold.push(LargeTable {
                    stream: address.stream,
                    files: entry.found.raw.paths().count(),
                    bytes: entry.bytes,
                });
            }
        }
        content.bytes += entry.bytes;
        content.versions.insert((address.clone(), version), entry);
        let sizes = content.versions.values().map(|e| e.bytes);
        let large: u64 = sizes.filter(|bytes| *bytes > limit).sum();
        while content.bytes - large > limit {
            let small = content.versions.iter().filter(|(_, e)| e.bytes <= limit);
            let oldest = small.min_by_key(|(_, e)| e.last_use);
            let Some((address, version)) = oldest.map(|(key, _)| key.clone()) else {
                break;
            };
            content.remove(&address, version);
        }
    }

    /// Remembers a version, unless its log was not the same before and after it
    /// was read.
    fn add_unchanged(
        &self,
        address: &Address,
        raw: &RawTable,
        [before, after]: [&Listed; 2],
        is_fixed: bool,
    ) {
        if let Some(mark) = after.mark(raw.version)
            && before.mark(raw.version) == Some(mark)
        {
            let raw = raw.clone();
            self.add(address, Found { raw, mark }, is_fixed);
        }
    }

    /// Forgets the versions of a table that have another mark in its log now.
    fn forget_changed(&self, address: &Address, listed: &Listed) {
        if let Some(mut content) = self.content() {
            for (version, _) in content.versions_at(address) {
                let known = &content.versions[&(address.clone(), version)];
                if listed.mark(version) != Some(known.found.mark) {
                    content.remove(address, version);
                }
            }
        }
    }

    /// Whoever holds the lock of it loads the version, the others wait. It is
    /// given back also when the loading fails or is cancelled, so a future that
    /// loads has to be polled to its end or dropped.
    fn turn(&self, address: &Address, version: Option<u64>) -> Arc<Turn> {
        let turn = Arc::<Turn>::default();
        let Some(mut content) = self.content() else {
            return turn;
        };
        content.turns.retain(|_, turn| turn.strong_count() > 0);
        let known = content.turns.entry((address.clone(), version));
        let known = known.or_default();
        known.upgrade().unwrap_or_else(|| {
            *known = Arc::downgrade(&turn);
            turn
        })
    }
}

impl Content {
    fn versions_at(&self, address: &Address) -> Vec<(u64, bool)> {
        let range = (address.clone(), 0)..=(address.clone(), u64::MAX);
        let known = self.versions.range(range);
        known
            .map(|((_, version), entry)| (*version, entry.is_fixed))
            .collect()
    }

    fn drop_state(&mut self, address: &Address, version: u64) {
        if let Some(entry) = self.versions.get_mut(&(address.clone(), version)) {
            entry.found.raw.drop_state();
            self.bytes -= entry.bytes;
            entry.bytes = entry.found.raw.estimated_bytes();
            self.bytes += entry.bytes;
        }
    }

    fn remove(&mut self, address: &Address, version: u64) {
        if let Some(entry) = self.versions.remove(&(address.clone(), version)) {
            self.bytes -= entry.bytes;
        }
    }
}

impl Storage {
    /// The latest or the given version for a reader that writes nothing. When
    /// versions are remembered, the store was asked for the files of a given one.
    pub(crate) async fn load_unpinned(
        &self,
        stream: &LogicalStreamId,
        version: Option<u64>,
    ) -> Result<Option<RawTable>> {
        match (self.loaded(), version) {
            (None, _) => RawTable::load(self, stream, version, None).await,
            (Some(loaded), None) => self.load_latest(loaded, stream).await,
            (Some(loaded), Some(version)) => {
                let found = self.load_fixed(loaded, stream, version, false).await?;
                Ok(found.map(|(raw, _)| raw))
            }
        }
    }

    /// The latest or the given version, protected from being cleaned up.
    pub(crate) async fn load_pinned(
        &self,
        stream: &LogicalStreamId,
        version: Option<u64>,
    ) -> Result<Option<(RawTable, VersionPin)>> {
        let raw = match (self.loaded(), version) {
            (Some(loaded), Some(version)) => {
                let found = self.load_fixed(loaded, stream, version, true).await?;
                return Ok(found.and_then(|(raw, pin)| Some((raw, pin?))));
            }
            (Some(loaded), None) => self.load_latest(loaded, stream).await?,
            (None, _) => RawTable::load(self, stream, version, None).await?,
        };
        let Some(raw) = raw else {
            return Ok(None);
        };
        let pin = self.pin(stream, &raw).await?;
        Ok(Some((raw, pin)))
    }

    /// The given version, whose files are either protected or looked for.
    async fn load_fixed(
        &self,
        loaded: &LoadedVersions,
        stream: &LogicalStreamId,
        version: u64,
        pinned: bool,
    ) -> Result<Option<(RawTable, Option<VersionPin>)>> {
        let address = self.address(stream);
        if let Some(found) = self.recall(loaded, &address, version, pinned).await? {
            return Ok(Some(found));
        }
        let turn = loaded.turn(&address, Some(version));
        let _turn = turn.lock().await;
        // Somebody else may have loaded it meanwhile.
        if let Some(found) = self.recall(loaded, &address, version, pinned).await? {
            return Ok(Some(found));
        }
        // The same mark before and after tells what was read in between.
        let before = self.list_log(stream).await?;
        let Some(mut raw) = RawTable::load(self, stream, Some(version), None).await? else {
            return Ok(None);
        };
        let (pin, after) = if pinned {
            let pin = self.pin(stream, &raw).await?;
            (Some(pin), self.list_log(stream).await?)
        } else {
            let stored = self.stored_objects(stream).await?;
            self.check_listed(stream, &raw, &stored)?;
            (None, self.log_among(stream, &stored))
        };
        // Most fixed versions are never asked about newer ones.
        raw.drop_state();
        loaded.add_unchanged(&address, &raw, [&before, &after], true);
        Ok(Some((raw, pin)))
    }

    /// The given version if it is remembered and the store still has its log.
    async fn recall(
        &self,
        loaded: &LoadedVersions,
        address: &Address,
        version: u64,
        pinned: bool,
    ) -> Result<Option<(RawTable, Option<VersionPin>)>> {
        let Some(Found { raw, mark }) = loaded.get(address, Some(version)) else {
            return Ok(None);
        };
        let stream = &address.stream;
        let listed = if pinned {
            let listed = self.list_log(stream).await?;
            if listed.mark(version) == Some(mark) {
                let pin = self.pin(stream, &raw).await?;
                return Ok(Some((raw, Some(pin))));
            }
            listed
        } else {
            let stored = self.stored_objects(stream).await?;
            let listed = self.log_among(stream, &stored);
            if listed.mark(version) == Some(mark) {
                self.check_listed(stream, &raw, &stored)?;
                return Ok(Some((raw, None)));
            }
            listed
        };
        loaded.forget_changed(address, &listed);
        Ok(None)
    }

    /// Asks the store for the latest version. Of the log, only what is newer
    /// than the greatest known version is read.
    async fn load_latest(
        &self,
        loaded: &LoadedVersions,
        stream: &LogicalStreamId,
    ) -> Result<Option<RawTable>> {
        let address = self.address(stream);
        let mut asked = None;
        if let Some(Found { raw, mark }) = loaded.get(&address, None) {
            let listed = self.list_log(stream).await?;
            if listed.mark(raw.version) != Some(mark) {
                loaded.forget_changed(&address, &listed);
            } else if listed.last() == Some(raw.version) {
                return Ok(Some(raw));
            } else {
                asked = Some(listed);
            }
        }
        // Also for the newer entries alone: each reader makes a state of its own
        // from them, and all at once these could take any amount of memory.
        let turn = loaded.turn(&address, None);
        let _turn = turn.lock().await;
        // Somebody else may have loaded it meanwhile.
        if let Some(raw) = self.go_on(loaded, &address, asked).await? {
            return Ok(Some(raw));
        }
        let before = self.list_log(stream).await?;
        let Some(raw) = RawTable::load(self, stream, None, None).await? else {
            return Ok(None);
        };
        let after = self.list_log(stream).await?;
        loaded.add_unchanged(&address, &raw, [&before, &after], false);
        Ok(Some(raw))
    }

    /// The latest version from the greatest known one on. `None` when that is
    /// not in the store any more, or when only the whole log leads further.
    /// `asked` is the log as this reader has found it already.
    async fn go_on(
        &self,
        loaded: &LoadedVersions,
        address: &Address,
        asked: Option<Listed>,
    ) -> Result<Option<RawTable>> {
        let Some(Found { raw: known, mark }) = loaded.get(address, None) else {
            return Ok(None);
        };
        let (stream, version) = (&address.stream, known.version);
        // While this reader waited, a later listing can have led to a later version.
        let asked = asked.filter(|listed| listed.last() >= Some(version));
        let mut listed = match asked {
            Some(listed) => listed,
            None => self.list_log(stream).await?,
        };
        if listed.mark(version) == Some(mark) {
            if listed.last() == Some(version) {
                return Ok(Some(known));
            }
            if !known.has_state() {
                return Ok(None);
            }
            let newer = RawTable::load(self, stream, None, Some(&known)).await;
            // The replay trusts that the log goes on from the known version.
            let before = std::mem::replace(&mut listed, self.list_log(stream).await?);
            if listed.mark(version) == Some(mark) {
                let newer = newer?;
                if let Some(raw) = &newer {
                    loaded.add_unchanged(address, raw, [&before, &listed], false);
                }
                return Ok(newer);
            }
        }
        loaded.forget_changed(address, &listed);
        Ok(None)
    }

    async fn list_log(&self, stream: &LogicalStreamId) -> Result<Listed> {
        let log = self.table_object(stream, "_delta_log");
        let mut objects = self.object_store().list(Some(&log));
        let mut listed = Listed::default();
        while let Some(object) = objects.try_next().await? {
            listed.add(&log, &object.location, object.e_tag);
        }
        Ok(listed)
    }

    /// The same from a listing of the whole table.
    fn log_among(&self, stream: &LogicalStreamId, stored: &[(Path, Option<String>)]) -> Listed {
        let log = self.table_object(stream, "_delta_log");
        let mut listed = Listed::default();
        for (object, tag) in stored {
            listed.add(&log, object, tag.clone());
        }
        listed
    }

    fn address(&self, stream: &LogicalStreamId) -> Address {
        Address {
            stream: *stream,
            store_root: self.store_root().into(),
            access_scope: self.access_scope().into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_mark_of_a_version_covers_every_file_of_the_log_up_to_it() {
        let listed = |objects: &[(&str, Option<&str>)]| {
            let mut listed = Listed::default();
            for (name, tag) in objects {
                let path = Path::parse(format!("t/_delta_log/{name}")).unwrap();
                listed.add(&Path::from("t/_delta_log"), &path, tag.map(str::to_owned));
            }
            listed
        };
        let checkpoint = ("01.checkpoint.parquet", Some("c"));
        let (zero, one) = (("00.json", Some("a")), ("01.json", Some("b")));
        let mark = listed(&[zero, one, checkpoint]).mark(1);
        assert!(mark.is_some());

        // A store on a local disk lists in any order. Later versions, the hint
        // and what lies in folders do not matter.
        let others = [
            ("02.json", None),
            ("02.checkpoint.parquet", None),
            ("_last_checkpoint", None),
            ("backup/00.json", Some("x")),
            ("backup/01.checkpoint.parquet", None),
            ("backup/03.json", Some("x")),
        ];
        let known = [checkpoint, one, zero];
        for objects in [
            [&others[..], &known].concat(),
            [&known[..], &others].concat(),
        ] {
            let listed = listed(&objects);
            assert_eq!(listed.mark(1), mark);
            assert_eq!(listed.last(), Some(2));
        }

        let part = "01.checkpoint.01.02.parquet";
        for other in [
            [zero, one].as_slice(),
            &[one, checkpoint],
            &[zero, checkpoint],
            &[("00.json", Some("x")), one, checkpoint],
            &[zero, ("01.json", Some("x")), checkpoint],
            &[zero, one, (checkpoint.0, Some("x"))],
            &[zero, one, (part, Some("c"))],
            &[zero, one, checkpoint, (part, Some("c"))],
            &[("00.json", Some("ab")), ("01.json", Some("")), checkpoint],
            // Names of the same number are different files, in any order.
            &[zero, one, ("1.checkpoint.parquet", Some("c"))],
            &[zero, one, ("1.checkpoint.parquet", Some("x")), checkpoint],
            &[zero, one, checkpoint, ("1.checkpoint.parquet", Some("x"))],
            &[zero, ("1.json", Some("x")), one, checkpoint],
        ] {
            let other = listed(other).mark(1);
            assert!(other.is_some() && other != mark);
        }
        for unknown in [
            [("00.json", None), one, checkpoint],
            [zero, ("01.json", None), checkpoint],
            [zero, one, (checkpoint.0, None)],
        ] {
            assert_eq!(listed(&unknown).mark(1), None);
        }

        // A name that is listed twice, whatever the tags and their order are.
        for tag in ["c", "x"] {
            let twin = ("01.checkpoint.parquet/", Some(tag));
            for objects in [[zero, one, twin, checkpoint], [zero, one, checkpoint, twin]] {
                let listed = listed(&objects);
                assert_eq!(listed.mark(1), None);
                assert!(listed.mark(0).is_some());
            }
        }
        let later = [("02.json", Some("d")), ("02.json/", Some("d"))];
        let listed = listed(&[&known[..], &later].concat());
        assert_eq!((listed.mark(1), listed.mark(2)), (mark, None));
    }

    #[test]
    fn a_forked_process_does_not_touch_what_it_inherited() {
        let content = Content {
            bytes: 7,
            ..Content::default()
        };
        let inherited = LoadedVersions(Arc::new(Shared {
            process: std::process::id() + 1,
            max_bytes: 100,
            content: Mutex::new(content),
        }));
        let address = Address {
            stream: LogicalStreamId(Digest::from_bytes([1; 32])),
            store_root: "root".into(),
            access_scope: "team".into(),
        };
        // A thread that does not exist here held it at the time of the fork.
        let _held = lock(&inherited.0.content);
        assert!(!inherited.is_of_this_process());
        assert_eq!(inherited.bytes(), 0);
        assert!(inherited.get(&address, None).is_none());
        inherited.clear();
        inherited.forget_changed(&address, &Listed::default());
        let one = inherited.turn(&address, None);
        let _one = one.try_lock().unwrap();
        assert!(inherited.turn(&address, None).try_lock().is_ok());
        assert!(LoadedVersions::new(1).is_of_this_process());
    }
}
