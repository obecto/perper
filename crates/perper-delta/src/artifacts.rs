//! Immutable external objects such as checkpoints and models (spec §5.1).

use std::fs::File;
use std::io::{ErrorKind, Read as _};

use bytes::Bytes;
use futures::TryStreamExt as _;
use object_store::path::{Path, PathPart};
use object_store::{GetResult, GetResultPayload, ObjectStoreExt as _, PutMode, PutOptions};
use perper_core::identity::{Digest, LogicalStreamId};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use crate::codec::digest_hex;
use crate::error::{Error, Result};
use crate::storage::Storage;

/// How much of a local file is read at once.
const FILE_BUFFER: usize = 64 * 1024;

/// A verified external object. It becomes visible when a published part
/// refers to it; an object nobody refers to proves nothing.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactRef {
    /// The full address.
    pub uri: String,
    /// The exact length.
    pub size_bytes: u64,
    /// The format, as the author names it.
    pub format: String,
    /// The SHA-256 of the content, which is also its name.
    #[serde(with = "digest_hex")]
    pub sha256: Digest,
}

impl Storage {
    fn artifact_path(&self, stream: &LogicalStreamId, sha256: &Digest) -> Path {
        self.layout()
            .artifacts(stream)
            .parts()
            .chain([PathPart::from(sha256.to_string())])
            .collect()
    }

    /// Uploads an object, reads it back and only then returns the reference.
    /// On a local disk the object also survives a loss of power by then.
    ///
    /// The name is the content hash, so a repeated upload is harmless.
    pub async fn put_artifact(
        &self,
        stream: &LogicalStreamId,
        format: impl Into<String>,
        bytes: Bytes,
    ) -> Result<ArtifactRef> {
        let sha256 = sha256(&bytes);
        let path = self.artifact_path(stream, &sha256);
        let artifact = ArtifactRef {
            uri: self.uri(&path),
            size_bytes: bytes.len() as u64,
            format: format.into(),
            sha256,
        };
        let options = PutOptions::from(PutMode::Create);
        match self
            .object_store()
            .put_opts(&path, bytes.into(), options)
            .await
        {
            Ok(_) | Err(object_store::Error::AlreadyExists { .. }) => {}
            Err(error) => return Err(error.into()),
        }
        self.check_artifact(stream, &artifact).await?;
        self.persist([path]).await?;
        Ok(artifact)
    }

    /// Reads an object and checks its length and content.
    ///
    /// An object of another length is refused before its content is read, and
    /// never more than the recorded length is kept in memory.
    pub async fn read_artifact(
        &self,
        stream: &LogicalStreamId,
        artifact: &ArtifactRef,
    ) -> Result<Bytes> {
        let path = self.verify_artifact_address(stream, artifact)?;
        let object = match self.object_store().get(&path).await {
            Ok(object) => object,
            Err(error) => return Err(missing(artifact, error)),
        };
        let mut content = Body::new(artifact, true).read(object).await?;
        content.shrink_to_fit();
        Ok(content.into())
    }

    /// Checks before a commit that the object is there with the right length
    /// and content. An object that this process has verified and that did not
    /// change since is not read again.
    pub(crate) async fn check_artifact(
        &self,
        stream: &LogicalStreamId,
        artifact: &ArtifactRef,
    ) -> Result<()> {
        let path = self.verify_artifact_address(stream, artifact)?;
        let object = match self.object_store().head(&path).await {
            Ok(object) => object,
            Err(error) => return Err(missing(artifact, error)),
        };
        check_size(artifact, object.size)?;
        if self.has_receipt(&path, object.e_tag.as_deref()) {
            return Ok(());
        }
        let object = match self.object_store().get(&path).await {
            Ok(object) => object,
            Err(error) => return Err(missing(artifact, error)),
        };
        let e_tag = object.meta.e_tag.clone();
        Body::new(artifact, false).read(object).await?;
        self.add_receipt(&path, e_tag.as_deref());
        Ok(())
    }

    /// The address follows from the stream and the content, so a reference to
    /// any other place is invalid.
    fn verify_artifact_address(
        &self,
        stream: &LogicalStreamId,
        artifact: &ArtifactRef,
    ) -> Result<Path> {
        let path = self.artifact_path(stream, &artifact.sha256);
        if self.uri(&path) != artifact.uri {
            return Err(unusable(
                artifact,
                format!("not an artifact of {stream} in this storage"),
            ));
        }
        Ok(path)
    }
}

/// The content of an object while it is read and checked.
struct Body {
    artifact: ArtifactRef,
    size: u64,
    hasher: Sha256,
    /// Whether the content is needed, or only the check.
    is_kept: bool,
    content: Vec<u8>,
}

impl Body {
    fn new(artifact: &ArtifactRef, is_kept: bool) -> Self {
        Self {
            artifact: artifact.clone(),
            size: 0,
            hasher: Sha256::new(),
            is_kept,
            content: Vec::new(),
        }
    }

    /// Reads and checks everything. The result is empty when the content is not
    /// kept.
    ///
    /// A connection that breaks off is an error of the store, because it says
    /// nothing about the object.
    async fn read(mut self, object: GetResult) -> Result<Vec<u8>> {
        check_size(&self.artifact, object.meta.size)?;
        match object.payload {
            // Not as a stream: that of `object_store` never ends when the file
            // has become shorter since it was opened.
            GetResultPayload::File(file, path) => {
                tokio::task::spawn_blocking(move || {
                    self.read_file(file, &path)?;
                    self.finish()
                })
                .await?
            }
            GetResultPayload::Stream(mut stream) => {
                while let Some(bytes) = stream.try_next().await? {
                    self.add(&bytes)?;
                }
                self.finish()
            }
        }
    }

    fn read_file(&mut self, mut file: File, path: &std::path::Path) -> Result<()> {
        let mut buffer = vec![0; FILE_BUFFER];
        loop {
            match file.read(&mut buffer) {
                Ok(0) => return Ok(()),
                Ok(length) => self.add(&buffer[..length])?,
                Err(error) if error.kind() == ErrorKind::Interrupted => {}
                Err(error) => return Err(Error::local(path)(error)),
            }
        }
    }

    /// Fails as soon as there is more than the recorded length.
    fn add(&mut self, bytes: &[u8]) -> Result<()> {
        let expected = self.artifact.size_bytes;
        if bytes.len() as u64 > expected - self.size {
            return Err(unusable(
                &self.artifact,
                format!("more than {expected} bytes"),
            ));
        }
        self.size += bytes.len() as u64;
        self.hasher.update(bytes);
        if self.is_kept {
            self.content.extend_from_slice(bytes);
        }
        Ok(())
    }

    fn finish(self) -> Result<Vec<u8>> {
        let sha256 = Digest::from_bytes(self.hasher.finalize().into());
        compare(&self.artifact, self.size, sha256)?;
        Ok(self.content)
    }
}

/// Compares the length that the store reports, before anything is read.
fn check_size(artifact: &ArtifactRef, size: u64) -> Result<()> {
    if size != artifact.size_bytes {
        let reason = format!("{size} bytes instead of {}", artifact.size_bytes);
        return Err(unusable(artifact, reason));
    }
    Ok(())
}

fn compare(artifact: &ArtifactRef, size: u64, sha256: Digest) -> Result<()> {
    if (size, sha256) != (artifact.size_bytes, artifact.sha256) {
        let reason = format!(
            "{size} bytes with SHA-256 {sha256} instead of {} bytes with {}",
            artifact.size_bytes, artifact.sha256
        );
        return Err(unusable(artifact, reason));
    }
    Ok(())
}

fn missing(artifact: &ArtifactRef, error: object_store::Error) -> Error {
    match error {
        object_store::Error::NotFound { .. } => unusable(artifact, "the object is missing"),
        error => error.into(),
    }
}

fn unusable(artifact: &ArtifactRef, reason: impl ToString) -> Error {
    Error::CorruptArtifact {
        uri: artifact.uri.clone(),
        reason: reason.to_string(),
    }
}

fn sha256(bytes: &[u8]) -> Digest {
    Digest::from_bytes(Sha256::digest(bytes).into())
}
