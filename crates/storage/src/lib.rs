//! Object storage for the pipeline: staged batches between stages and the
//! lake's data files.
//!
//! One setting, `STORAGE_URL`, picks the provider, so moving from a local
//! folder to Amazon S3 or Google Cloud Storage changes configuration only:
//!
//! | `STORAGE_URL` | Where data goes |
//! | --- | --- |
//! | `/var/lib/cdq` or `file:///var/lib/cdq` | A local folder (default `.cdq/storage`) |
//! | `s3://bucket/prefix` | Amazon S3, or any S3-compatible store with `AWS_ENDPOINT` |
//! | `gs://bucket/prefix` | Google Cloud Storage |
//! | `memory://` | Memory only, for tests |
//!
//! Credentials come from the provider's usual environment variables
//! (`AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, `AWS_REGION`,
//! `AWS_ENDPOINT`; `GOOGLE_SERVICE_ACCOUNT` or `GOOGLE_APPLICATION_CREDENTIALS`)
//! and never from a request.
//!
//! Every key starts with the tenant id, so one tenant's files never sit under
//! another's prefix: `<tenant>/staging/<run>/...` and `<tenant>/...` in the lake.

#![doc(
    html_logo_url = "https://raw.githubusercontent.com/webobite/pipewright/main/docs/assets/logo.svg",
    html_favicon_url = "https://raw.githubusercontent.com/webobite/pipewright/main/docs/assets/logo.svg"
)]

use std::path::{Path as FsPath, PathBuf};
use std::sync::Arc;

use bytes::Bytes;
use futures::TryStreamExt;
use object_store::aws::AmazonS3Builder;
use object_store::gcp::GoogleCloudStorageBuilder;
use object_store::local::LocalFileSystem;
use object_store::memory::InMemory;
use object_store::path::Path;
use object_store::{ObjectStore, ObjectStoreExt, PutPayload};

/// Default local folder when `STORAGE_URL` is unset.
pub const DEFAULT_LOCAL_DIR: &str = ".cdq/storage";

/// Which provider holds the data.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Location {
    /// An absolute local folder.
    Local(PathBuf),
    /// An S3 bucket and key prefix (no leading or trailing slash).
    S3 { bucket: String, prefix: String },
    /// A Google Cloud Storage bucket and key prefix.
    Gcs { bucket: String, prefix: String },
    /// Memory only.
    Memory,
}

/// Errors from storage. `NotFound` is kept apart because a missing object is
/// a data problem, not something a retry fixes.
#[derive(Debug)]
pub enum StorageError {
    NotFound(String),
    Other(anyhow::Error),
}

impl std::fmt::Display for StorageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound(key) => write!(f, "object not found: {key}"),
            Self::Other(e) => write!(f, "{e:#}"),
        }
    }
}

impl std::error::Error for StorageError {}

impl From<object_store::Error> for StorageError {
    fn from(e: object_store::Error) -> Self {
        match e {
            object_store::Error::NotFound { path, .. } => Self::NotFound(path),
            other => Self::Other(other.into()),
        }
    }
}

/// A handle to the configured store. Cheap to clone.
#[derive(Clone)]
pub struct Storage {
    store: Arc<dyn ObjectStore>,
    location: Location,
}

impl std::fmt::Debug for Storage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Storage")
            .field("location", &self.location)
            .finish()
    }
}

impl Storage {
    /// Reads `STORAGE_URL` (default `.cdq/storage`).
    pub fn from_env() -> anyhow::Result<Self> {
        let url = cdq_common::config::env_or("STORAGE_URL", DEFAULT_LOCAL_DIR);
        Self::from_url(&url)
    }

    /// Opens a store from a URL or a local path. See the module docs.
    pub fn from_url(raw: &str) -> anyhow::Result<Self> {
        let location = parse_location(raw)?;
        let store: Arc<dyn ObjectStore> = match &location {
            Location::Local(dir) => {
                std::fs::create_dir_all(dir)
                    .map_err(|e| anyhow::anyhow!("cannot create the storage folder: {e}"))?;
                Arc::new(LocalFileSystem::new_with_prefix(dir)?.with_automatic_cleanup(true))
            }
            Location::S3 { bucket, .. } => Arc::new(
                AmazonS3Builder::from_env()
                    .with_bucket_name(bucket)
                    .build()?,
            ),
            Location::Gcs { bucket, .. } => Arc::new(
                GoogleCloudStorageBuilder::from_env()
                    .with_bucket_name(bucket)
                    .build()?,
            ),
            Location::Memory => Arc::new(InMemory::new()),
        };
        Ok(Self { store, location })
    }

    pub fn location(&self) -> &Location {
        &self.location
    }

    /// Where data goes, for logs (no credentials).
    pub fn describe(&self) -> String {
        match &self.location {
            Location::Local(dir) => format!("local folder {}", dir.display()),
            Location::S3 { bucket, prefix } => format!("s3://{bucket}/{prefix}"),
            Location::Gcs { bucket, prefix } => format!("gs://{bucket}/{prefix}"),
            Location::Memory => "memory".into(),
        }
    }

    fn path(&self, key: &str) -> Result<Path, StorageError> {
        check_key(key).map_err(|e| StorageError::Other(anyhow::anyhow!(e)))?;
        let full = match &self.location {
            Location::S3 { prefix, .. } | Location::Gcs { prefix, .. } if !prefix.is_empty() => {
                format!("{prefix}/{key}")
            }
            _ => key.to_string(),
        };
        Path::parse(full).map_err(|e| StorageError::Other(e.into()))
    }

    /// Writes an object, replacing any object with the same key. Writing the
    /// same key twice is how a retried stage stays safe.
    pub async fn put(&self, key: &str, bytes: Bytes) -> Result<(), StorageError> {
        let path = self.path(key)?;
        self.store.put(&path, PutPayload::from(bytes)).await?;
        Ok(())
    }

    /// Reads a whole object.
    pub async fn get(&self, key: &str) -> Result<Bytes, StorageError> {
        let path = self.path(key)?;
        Ok(self.store.get(&path).await?.bytes().await?)
    }

    /// Deletes every object under a prefix. Missing objects are fine.
    pub async fn delete_prefix(&self, prefix: &str) -> Result<usize, StorageError> {
        let path = self.path(prefix)?;
        let keys: Vec<Path> = self
            .store
            .list(Some(&path))
            .map_ok(|meta| meta.location)
            .try_collect()
            .await?;
        let mut deleted = 0;
        for key in keys {
            match self.store.delete(&key).await {
                Ok(()) => deleted += 1,
                Err(object_store::Error::NotFound { .. }) => {}
                Err(e) => return Err(e.into()),
            }
        }
        Ok(deleted)
    }

    /// Lists keys under a prefix, relative to the store's own prefix.
    pub async fn list(&self, prefix: &str) -> Result<Vec<String>, StorageError> {
        let path = self.path(prefix)?;
        let strip = match &self.location {
            Location::S3 { prefix, .. } | Location::Gcs { prefix, .. } if !prefix.is_empty() => {
                format!("{prefix}/")
            }
            _ => String::new(),
        };
        let mut keys: Vec<String> = self
            .store
            .list(Some(&path))
            .map_ok(|meta| {
                let k = meta.location.to_string();
                k.strip_prefix(&strip).unwrap_or(&k).to_string()
            })
            .try_collect()
            .await?;
        keys.sort();
        Ok(keys)
    }

    /// The URL DuckDB uses for the lake's data files, ending in `/`:
    /// a local folder path, `s3://bucket/prefix/lake/` or `gs://...`.
    pub fn lake_data_path(&self) -> anyhow::Result<String> {
        Ok(match &self.location {
            Location::Local(dir) => {
                let lake = dir.join("lake");
                std::fs::create_dir_all(&lake)?;
                format!("{}/", lake.to_string_lossy().trim_end_matches('/'))
            }
            Location::S3 { bucket, prefix } => format!("s3://{bucket}/{}", join(prefix, "lake/")),
            Location::Gcs { bucket, prefix } => format!("gs://{bucket}/{}", join(prefix, "lake/")),
            Location::Memory => anyhow::bail!("the lake needs a folder or a bucket, not memory://"),
        })
    }
}

fn join(prefix: &str, rest: &str) -> String {
    if prefix.is_empty() {
        rest.to_string()
    } else {
        format!("{prefix}/{rest}")
    }
}

/// Parses `STORAGE_URL`.
pub fn parse_location(raw: &str) -> anyhow::Result<Location> {
    let raw = raw.trim();
    anyhow::ensure!(!raw.is_empty(), "STORAGE_URL is empty");
    if raw == "memory://" || raw == "memory" {
        return Ok(Location::Memory);
    }
    if let Some(rest) = raw.strip_prefix("s3://") {
        let (bucket, prefix) = bucket_and_prefix(rest)?;
        return Ok(Location::S3 { bucket, prefix });
    }
    if let Some(rest) = raw.strip_prefix("gs://") {
        let (bucket, prefix) = bucket_and_prefix(rest)?;
        return Ok(Location::Gcs { bucket, prefix });
    }
    let path = if let Some(rest) = raw.strip_prefix("file://") {
        PathBuf::from(rest)
    } else {
        anyhow::ensure!(
            !raw.contains("://"),
            "STORAGE_URL must be a folder, file://, s3://, gs:// or memory://"
        );
        PathBuf::from(raw)
    };
    let absolute = if path.is_absolute() {
        path
    } else {
        std::env::current_dir()?.join(path)
    };
    Ok(Location::Local(normalize(&absolute)))
}

fn bucket_and_prefix(rest: &str) -> anyhow::Result<(String, String)> {
    let (bucket, prefix) = rest.split_once('/').unwrap_or((rest, ""));
    anyhow::ensure!(
        !bucket.is_empty()
            && bucket.len() <= 63
            && bucket
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'.'),
        "the bucket name in STORAGE_URL is not valid"
    );
    let prefix = prefix.trim_matches('/').to_string();
    if !prefix.is_empty() {
        check_key(&prefix).map_err(|e| anyhow::anyhow!("STORAGE_URL prefix: {e}"))?;
    }
    Ok((bucket.to_string(), prefix))
}

/// Removes `.` parts without touching the disk (the folder may not exist).
fn normalize(path: &FsPath) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

/// Keys are slash-separated parts of letters, digits, `-`, `_`, `.` and `=`;
/// no empty, `.` or `..` parts.
pub fn check_key(key: &str) -> Result<(), String> {
    if key.is_empty() || key.len() > 1024 {
        return Err("a storage key is 1 to 1024 characters".into());
    }
    for part in key.split('/') {
        let ok = !part.is_empty()
            && part != "."
            && part != ".."
            && part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'='));
        if !ok {
            return Err(format!("storage key part {part:?} is not allowed"));
        }
    }
    Ok(())
}

/// Where a run's staged files live: `<tenant>/staging/<run>/`.
pub fn staging_prefix(tenant: &str, run_id: &str) -> String {
    format!("{tenant}/staging/{run_id}")
}

/// One staged file of a run, such as `raw.parquet` or `passed.parquet`.
pub fn staging_key(tenant: &str, run_id: &str, name: &str) -> String {
    format!("{}/{name}", staging_prefix(tenant, run_id))
}

/// Where a trial run's files go (Phase 4): `<tenant>/trials/<run>`, apart
/// from live staging, so a trial can never be mistaken for a live batch and
/// cleaning up trials touches nothing else.
pub fn trial_prefix(tenant: &str, run_id: &str) -> String {
    format!("{tenant}/trials/{run_id}")
}

/// The prefix for a run of `run_kind`: trials under [`trial_prefix`],
/// every other run under [`staging_prefix`].
pub fn batch_prefix(tenant: &str, run_id: &str, run_kind: &str) -> String {
    if run_kind == "trial" {
        trial_prefix(tenant, run_id)
    } else {
        staging_prefix(tenant, run_id)
    }
}

/// One file of a run of `run_kind`, under [`batch_prefix`].
pub fn batch_key(tenant: &str, run_id: &str, run_kind: &str, name: &str) -> String {
    format!("{}/{name}", batch_prefix(tenant, run_id, run_kind))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trials_stage_apart_from_live_runs() {
        assert_eq!(
            batch_key("acme", "r1", "manual", "raw.parquet"),
            "acme/staging/r1/raw.parquet"
        );
        assert_eq!(
            batch_key("acme", "r1", "trial", "raw.parquet"),
            "acme/trials/r1/raw.parquet"
        );
        assert_eq!(
            batch_prefix("acme", "r1", "repair"),
            staging_prefix("acme", "r1")
        );
    }

    #[test]
    fn parses_locations() {
        assert_eq!(
            parse_location("s3://my-bucket/cdq/prod/").unwrap(),
            Location::S3 {
                bucket: "my-bucket".into(),
                prefix: "cdq/prod".into()
            }
        );
        assert_eq!(
            parse_location("gs://b").unwrap(),
            Location::Gcs {
                bucket: "b".into(),
                prefix: String::new()
            }
        );
        assert_eq!(
            parse_location("file:///var/lib/cdq").unwrap(),
            Location::Local("/var/lib/cdq".into())
        );
        assert_eq!(parse_location("memory://").unwrap(), Location::Memory);
        assert!(parse_location("s3://Bad_Bucket").is_err());
        assert!(parse_location("ftp://x").is_err());
        assert!(parse_location("s3://b/../x").is_err());
    }

    #[test]
    fn keys_cannot_escape() {
        assert!(check_key("default/staging/r1/raw.parquet").is_ok());
        assert!(check_key("../etc/passwd").is_err());
        assert!(check_key("a//b").is_err());
        assert!(check_key("/a").is_err());
        assert!(check_key("a b").is_err());
    }

    #[tokio::test]
    async fn local_round_trip_and_cleanup() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::from_url(dir.path().to_str().unwrap()).unwrap();
        let key = staging_key("default", "r1", "raw.parquet");
        storage.put(&key, Bytes::from_static(b"one")).await.unwrap();
        storage.put(&key, Bytes::from_static(b"two")).await.unwrap();
        assert_eq!(storage.get(&key).await.unwrap(), Bytes::from_static(b"two"));
        assert_eq!(
            storage.list("default/staging").await.unwrap(),
            vec![key.clone()]
        );
        assert_eq!(
            storage
                .delete_prefix(&staging_prefix("default", "r1"))
                .await
                .unwrap(),
            1
        );
        assert!(matches!(
            storage.get(&key).await,
            Err(StorageError::NotFound(_))
        ));
        assert!(storage.lake_data_path().unwrap().ends_with("/lake/"));
    }

    #[tokio::test]
    async fn memory_store_works_and_has_no_lake() {
        let storage = Storage::from_url("memory://").unwrap();
        storage
            .put("t/a.txt", Bytes::from_static(b"x"))
            .await
            .unwrap();
        assert_eq!(
            storage.get("t/a.txt").await.unwrap(),
            Bytes::from_static(b"x")
        );
        assert!(storage.lake_data_path().is_err());
    }
}
