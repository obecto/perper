//! Finding the datasets of a storage (spec §2.7, §5.6).

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read as _;
use std::sync::Arc;

use futures::TryStreamExt as _;
use object_store::path::Path;
use object_store::{ObjectMeta, ObjectStoreExt as _};
use perper_core::identity::{LogicalStreamId, LogicalStreamSpec, ParamMap, ParamValue};
use serde::{Deserialize, Serialize};
use tokio::sync::watch;

use crate::codec::{params_json, parse_digest, stream_hex};
use crate::error::{Error, Result};
use crate::schema::DatasetSchema;
use crate::storage::Storage;
use crate::table::{FETCH_CONCURRENCY, RawTable};

/// The cache owner of descriptors, which belong to no table.
const CATALOG_OWNER: &str = "catalog";

/// What a dataset is and how it is described to others.
#[derive(Clone, Debug)]
pub struct DatasetDefinition {
    /// Everything that forms the identity of the stream.
    pub spec: LogicalStreamSpec,
    /// The names of parameters and settings that must not be shown. They
    /// still take part in the identity.
    pub private: BTreeSet<String>,
    /// The columns.
    pub schema: DatasetSchema,
}

impl DatasetDefinition {
    /// A definition without private parameters.
    pub fn new(spec: LogicalStreamSpec, schema: DatasetSchema) -> Self {
        Self {
            spec,
            private: BTreeSet::new(),
            schema,
        }
    }

    /// The identity.
    pub fn stream(&self) -> LogicalStreamId {
        self.spec.logical_stream_id()
    }

    pub(crate) fn describe(&self, table_id: &str) -> Result<DatasetDescriptor> {
        let visible = |params: &ParamMap| {
            params
                .iter()
                .filter(|(name, _)| !self.private.contains(*name))
                .map(|(name, value)| (name.clone(), value.clone()))
                .collect()
        };
        Ok(DatasetDescriptor {
            stream: self.stream(),
            table_id: table_id.to_owned(),
            namespace: self.spec.namespace.clone(),
            name: self.spec.name.clone(),
            code_version: self.spec.code_version.clone(),
            schema_version: self.spec.schema_version.clone(),
            params: visible(&self.spec.params),
            settings: visible(&self.spec.affecting_settings),
            has_private_params: self
                .spec
                .params
                .keys()
                .chain(self.spec.affecting_settings.keys())
                .any(|name| self.private.contains(name)),
            key_column: self.schema.key_column().to_owned(),
            columns: self
                .schema
                .arrow()
                .fields()
                .iter()
                .map(|field| ColumnDescription {
                    name: field.name().clone(),
                    data_type: field.data_type().to_string(),
                    nullable: field.is_nullable(),
                })
                .collect(),
            arrow_schema: self.schema.encode()?,
            inputs: self
                .spec
                .inputs
                .iter()
                .map(|(role, stream)| (role.clone(), InputStream { stream: *stream }))
                .collect(),
        })
    }
}

/// The short description of one published dataset.
///
/// It holds no credentials and no private parameters. It says which table to
/// open, never what the table covers.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DatasetDescriptor {
    /// The identity of the stream.
    #[serde(with = "stream_hex")]
    pub stream: LogicalStreamId,
    /// The Delta table the descriptor belongs to.
    pub table_id: String,
    /// The data namespace.
    pub namespace: String,
    /// The family of the definition.
    pub name: String,
    /// The version of the computation code.
    pub code_version: String,
    /// The version of the output schema.
    pub schema_version: String,
    /// The visible parameters with their types.
    #[serde(with = "params_json")]
    pub params: ParamMap,
    /// The visible settings that change the result.
    #[serde(with = "params_json")]
    pub settings: ParamMap,
    /// Whether something was left out of `params` or `settings`.
    pub has_private_params: bool,
    /// The key column.
    pub key_column: String,
    /// The columns, for people.
    pub columns: Vec<ColumnDescription>,
    /// The exact Arrow schema.
    pub arrow_schema: String,
    /// The input streams by role.
    pub inputs: BTreeMap<String, InputStream>,
}

/// One column of a [`DatasetDescriptor`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ColumnDescription {
    /// The name.
    pub name: String,
    /// The Arrow type.
    pub data_type: String,
    /// Whether values can be missing.
    pub nullable: bool,
}

/// One input of a [`DatasetDescriptor`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InputStream {
    /// The identity of the input.
    #[serde(with = "stream_hex")]
    pub stream: LogicalStreamId,
}

impl DatasetDescriptor {
    /// The declared columns.
    pub fn schema(&self) -> Result<DatasetSchema> {
        DatasetSchema::decode(&self.arrow_schema, &self.key_column)
    }

    /// Whether every filter names a visible parameter of equal type and value.
    pub fn matches(&self, filters: &ParamMap) -> bool {
        filters.iter().all(|(name, wanted): (_, &ParamValue)| {
            let value = self.params.get(name);
            value.is_some_and(|value| value.canonical_eq(wanted))
        })
    }
}

/// The state of the search copy of one descriptor.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum CatalogStatus {
    /// The dataset has no coverage yet, so it is not in the catalog.
    #[default]
    NotDue,
    /// The copy is being compared or written.
    Writing,
    /// The copy is right.
    InPlace,
    /// The last attempt failed. The next publication tries again, and
    /// [`Storage::recover_catalog`] repairs all copies at any time.
    Failed {
        /// Why.
        error: String,
    },
}

#[derive(Debug, Default)]
struct CatalogProgress {
    status: CatalogStatus,
    failures: u64,
}

/// Watches the search copy that a publisher maintains in the background.
///
/// The table is the authority and the catalog is a copy, so neither a commit
/// nor a takeover waits for it or fails with it (spec §5.1). Cheap to clone,
/// and still valid after the publisher is gone.
#[derive(Clone, Debug, Default)]
pub struct CatalogCopy(Arc<watch::Sender<CatalogProgress>>);

impl CatalogCopy {
    /// The state now.
    pub fn status(&self) -> CatalogStatus {
        self.0.borrow().status.clone()
    }

    /// How many attempts have failed so far.
    pub fn failures(&self) -> u64 {
        self.0.borrow().failures
    }

    /// Waits until no attempt is running and returns its result.
    pub async fn settled(&self) -> CatalogStatus {
        let mut progress = self.0.subscribe();
        // The sender lives as long as `self`, so waiting cannot fail.
        let _ = progress
            .wait_for(|progress| progress.status != CatalogStatus::Writing)
            .await;
        self.status()
    }

    /// Starts writing the copy unless it is right or being written.
    pub(crate) fn start(&self, storage: &Storage, descriptor: &DatasetDescriptor) {
        let is_started = self.0.send_if_modified(|progress| {
            let is_due = matches!(
                progress.status,
                CatalogStatus::NotDue | CatalogStatus::Failed { .. }
            );
            if is_due {
                progress.status = CatalogStatus::Writing;
            }
            is_due
        });
        if !is_started {
            return;
        }
        let (copy, storage, descriptor) = (self.clone(), storage.clone(), descriptor.clone());
        tokio::spawn(async move {
            let written = storage.publish_descriptor(&descriptor).await;
            copy.0.send_modify(|progress| {
                progress.status = match written {
                    Ok(_) => CatalogStatus::InPlace,
                    Err(error) => {
                        progress.failures += 1;
                        CatalogStatus::Failed {
                            error: error.to_string(),
                        }
                    }
                }
            });
        });
    }
}

/// What [`Storage::recover_catalog`] did.
#[derive(Debug, Default)]
#[must_use]
pub struct CatalogRecovery {
    /// Datasets whose descriptor was missing or different.
    pub restored: Vec<LogicalStreamId>,
    /// Datasets whose descriptor was right.
    pub intact: Vec<LogicalStreamId>,
    /// Tables without any published coverage. They are not datasets yet.
    pub without_coverage: Vec<LogicalStreamId>,
    /// Tables that could not be read, and why. The rest was still recovered.
    pub failed: Vec<(Path, Error)>,
}

impl Storage {
    /// The published datasets of one family, or of the whole storage, whose
    /// parameters match, in all versions of the definition.
    ///
    /// Sees what the access scope of this storage may list. A page or a
    /// descriptor that cannot be read is an error, never a shorter list.
    pub async fn list_instances(
        &self,
        family: Option<&str>,
        filters: &ParamMap,
    ) -> Result<Vec<DatasetDescriptor>> {
        let prefix = match family {
            Some(family) => self.layout().catalog_family(family),
            None => self.layout().catalog(),
        };
        let mut found: Vec<DatasetDescriptor> = self
            .object_store()
            .list(Some(&prefix))
            .map_err(Error::from)
            .map_ok(|object| async move { self.read_descriptor(&object).await })
            .try_buffer_unordered(FETCH_CONCURRENCY)
            .try_filter(|descriptor| std::future::ready(descriptor.matches(filters)))
            .try_collect()
            .await?;
        found.sort_by(|a, b| {
            (&a.name, &a.code_version, a.stream).cmp(&(&b.name, &b.code_version, b.stream))
        });
        Ok(found)
    }

    /// Reads a listed descriptor, from the cache when it did not change.
    async fn read_descriptor(&self, object: &ObjectMeta) -> Result<DatasetDescriptor> {
        // A descriptor can be replaced, so its content identity includes what
        // the store changes with every write.
        let identity = format!(
            "{} {:?} {:?} {}",
            object.location,
            object.e_tag,
            object.version,
            object.last_modified.timestamp_micros()
        );
        let mut file = self
            .fetch_as(CATALOG_OWNER, &identity, &object.location, object.size)
            .await?;
        let mut text = String::new();
        file.read_to_string(&mut text)
            .map_err(Error::local(object.location.as_ref()))?;
        let descriptor: DatasetDescriptor =
            serde_json::from_str(&text).map_err(|error| Error::corrupt(&object.location, error))?;
        let expected = self
            .layout()
            .descriptor(&descriptor.name, &descriptor.stream);
        if expected != object.location {
            return Err(Error::corrupt(
                &object.location,
                format!("describes {} of `{}`", descriptor.stream, descriptor.name),
            ));
        }
        Ok(descriptor)
    }

    /// Writes the search copy of a descriptor when it is missing or differs.
    /// Returns whether it wrote.
    pub(crate) async fn publish_descriptor(&self, descriptor: &DatasetDescriptor) -> Result<bool> {
        let path = self
            .layout()
            .descriptor(&descriptor.name, &descriptor.stream);
        let bytes = serde_json::to_vec_pretty(descriptor)?;
        match self.object_store().get(&path).await {
            Ok(object) => {
                if object.bytes().await? == bytes {
                    return Ok(false);
                }
            }
            Err(object_store::Error::NotFound { .. }) => {}
            Err(error) => return Err(error.into()),
        }
        self.object_store().put(&path, bytes.into()).await?;
        Ok(true)
    }

    /// Rebuilds the search copies from the tables themselves.
    ///
    /// Finds the tables by listing their prefix, reads no rows and computes
    /// nothing. Safe to repeat.
    pub async fn recover_catalog(&self) -> Result<CatalogRecovery> {
        let tables = self
            .object_store()
            .list_with_delimiter(Some(&self.layout().tables()))
            .await?;
        let mut recovery = CatalogRecovery::default();
        for path in tables.common_prefixes {
            let stream = path
                .parts()
                .next_back()
                .and_then(|name| parse_digest(name.as_ref()))
                .map(LogicalStreamId);
            let Some(stream) = stream else {
                let error = Error::corrupt(&path, "the name is not a stream identifier");
                recovery.failed.push((path, error));
                continue;
            };
            match self.recover_descriptor(&stream).await {
                Ok(Some(true)) => recovery.restored.push(stream),
                Ok(Some(false)) => recovery.intact.push(stream),
                Ok(None) => recovery.without_coverage.push(stream),
                Err(error) => recovery.failed.push((path, error)),
            }
        }
        Ok(recovery)
    }

    async fn recover_descriptor(&self, stream: &LogicalStreamId) -> Result<Option<bool>> {
        let Some(table) = RawTable::load(self, stream, None, None).await? else {
            return Ok(None);
        };
        match table.descriptor()? {
            Some(descriptor) => self.publish_descriptor(&descriptor).await.map(Some),
            None => Ok(None),
        }
    }
}
