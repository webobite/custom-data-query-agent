//! The files connector: one CSV or Parquet file from a local folder, Amazon
//! S3 (or an S3-compatible store) or Google Cloud Storage.
//!
//! Source settings (no secrets; credentials come from the ingest service's
//! environment):
//!
//! ```json
//! {"path": "sample_data.csv"}                                  // kind "file"
//! {"url": "s3://bucket/exports/employees.csv", "format": "csv"} // kind "s3"
//! {"url": "gs://bucket/exports/employees.parquet"}              // kind "s3"
//! ```
//!
//! Optional: `"format"` (`csv` or `parquet`, otherwise taken from the file
//! name), `"delimiter"` (one character, default `,`) and `"has_header"`
//! (default true).
//!
//! A local `path` is always relative to the ingest service's
//! `FILE_SOURCE_ROOT` folder and can never leave it, so registering a source
//! cannot read other files on the server.

use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use bytes::Bytes;
use object_store::aws::AmazonS3Builder;
use object_store::gcp::GoogleCloudStorageBuilder;
use object_store::path::Path as ObjectPath;
use object_store::{ObjectStore, ObjectStoreExt};
use polars::prelude::*;
use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::{Connector, ConnectorError, ReadOutput};

/// Default largest file the connector reads (512 MiB).
pub const DEFAULT_MAX_BYTES: u64 = 512 * 1024 * 1024;

/// The ingest service's settings for the files connector.
#[derive(Debug, Clone)]
pub struct FileEnv {
    /// `FILE_SOURCE_ROOT`: the only local folder `path` sources may read.
    /// Without it, local file sources are refused.
    pub root: Option<PathBuf>,
    /// `SOURCE_MAX_BYTES`, default 512 MiB.
    pub max_bytes: u64,
}

impl FileEnv {
    pub fn from_env() -> anyhow::Result<Self> {
        Ok(Self {
            root: cdq_common::config::env_opt("FILE_SOURCE_ROOT").map(PathBuf::from),
            max_bytes: cdq_common::config::env_parse("SOURCE_MAX_BYTES", DEFAULT_MAX_BYTES)?,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Format {
    Csv,
    Parquet,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSettings {
    path: Option<String>,
    url: Option<String>,
    format: Option<Format>,
    delimiter: Option<String>,
    has_header: Option<bool>,
}

#[derive(Debug, Clone)]
enum Target {
    Local(PathBuf),
    Object {
        store: Arc<dyn ObjectStore>,
        path: ObjectPath,
    },
}

/// Reads one file.
#[derive(Debug, Clone)]
pub struct FileConnector {
    kind: &'static str,
    target: Target,
    format: Format,
    delimiter: u8,
    has_header: bool,
    max_bytes: u64,
}

impl FileConnector {
    /// Checks the settings and builds the connector. Nothing is read yet.
    pub fn from_settings(
        kind: &str,
        settings_json: &str,
        env: &FileEnv,
    ) -> Result<Self, ConnectorError> {
        let raw: RawSettings = serde_json::from_str(if settings_json.trim().is_empty() {
            "{}"
        } else {
            settings_json
        })
        .map_err(|e| ConnectorError::Config(e.to_string()))?;
        let (kind, target, name) = match (kind, raw.path, raw.url) {
            ("file", Some(path), None) => {
                let root = env.root.as_ref().ok_or_else(|| {
                    ConnectorError::Config(
                        "local files are turned off; set FILE_SOURCE_ROOT on the ingest service"
                            .into(),
                    )
                })?;
                let full = resolve_under(root, &path)?;
                ("file", Target::Local(full), path)
            }
            ("s3", None, Some(url)) => {
                let (store, path) = object_target(&url)?;
                let name = path.filename().unwrap_or_default().to_string();
                ("s3", Target::Object { store, path }, name)
            }
            ("file", _, _) => {
                return Err(ConnectorError::Config(
                    "a file source needs \"path\" (relative to FILE_SOURCE_ROOT) and no \"url\""
                        .into(),
                ));
            }
            ("s3", _, _) => {
                return Err(ConnectorError::Config(
                    "an s3 source needs \"url\" (s3://bucket/key or gs://bucket/key) and no \"path\""
                        .into(),
                ));
            }
            (other, _, _) => {
                return Err(ConnectorError::Config(format!(
                    "the files connector does not read {other:?} sources"
                )));
            }
        };
        let format = match raw.format {
            Some(f) => f,
            None if name.to_ascii_lowercase().ends_with(".parquet") => Format::Parquet,
            None if name.to_ascii_lowercase().ends_with(".csv") => Format::Csv,
            None => {
                return Err(ConnectorError::Config(
                    "set \"format\" to csv or parquet".into(),
                ));
            }
        };
        let delimiter = match raw.delimiter.as_deref() {
            None => b',',
            Some(d) if d.len() == 1 && d.is_ascii() && d != "\"" && d != "\n" => d.as_bytes()[0],
            Some(_) => {
                return Err(ConnectorError::Config(
                    "delimiter must be one character".into(),
                ));
            }
        };
        Ok(Self {
            kind,
            target,
            format,
            delimiter,
            has_header: raw.has_header.unwrap_or(true),
            max_bytes: env.max_bytes,
        })
    }

    async fn fetch(&self) -> Result<Bytes, ConnectorError> {
        match &self.target {
            Target::Local(path) => {
                let meta = tokio_free_metadata(path)?;
                if meta > self.max_bytes {
                    return Err(ConnectorError::Invalid(format!(
                        "the file is larger than the {} byte limit",
                        self.max_bytes
                    )));
                }
                std::fs::read(path)
                    .map(Bytes::from)
                    .map_err(|e| match e.kind() {
                        std::io::ErrorKind::NotFound => ConnectorError::NotFound,
                        _ => ConnectorError::Unavailable(e.kind().to_string()),
                    })
            }
            Target::Object { store, path, .. } => {
                let head = store.head(path).await.map_err(object_error)?;
                if head.size > self.max_bytes {
                    return Err(ConnectorError::Invalid(format!(
                        "the file is larger than the {} byte limit",
                        self.max_bytes
                    )));
                }
                store
                    .get(path)
                    .await
                    .map_err(object_error)?
                    .bytes()
                    .await
                    .map_err(object_error)
            }
        }
    }

    fn parse(&self, bytes: Bytes) -> Result<DataFrame, ConnectorError> {
        let frame = match self.format {
            Format::Csv => {
                let delimiter = self.delimiter;
                CsvReadOptions::default()
                    .with_has_header(self.has_header)
                    // Every column as text: the quality service converts types
                    // and rejects the rows that do not fit.
                    .with_infer_schema_length(Some(0))
                    .with_raise_if_empty(false)
                    .map_parse_options(|p| p.with_separator(delimiter).with_missing_is_null(true))
                    .into_reader_with_file_handle(Cursor::new(bytes))
                    .finish()
            }
            Format::Parquet => ParquetReader::new(Cursor::new(bytes)).finish(),
        }
        .map_err(|e| ConnectorError::Invalid(short(&e.to_string())))?;
        if frame
            .get_column_names()
            .iter()
            .any(|c| c.as_str() == crate::frames::ROW_COLUMN)
        {
            return Err(ConnectorError::Invalid(format!(
                "the file uses the reserved column name {}",
                crate::frames::ROW_COLUMN
            )));
        }
        Ok(frame)
    }
}

#[async_trait]
impl Connector for FileConnector {
    fn kind(&self) -> &'static str {
        self.kind
    }

    async fn schema(&self) -> Result<Vec<String>, ConnectorError> {
        let frame = self.parse(self.fetch().await?)?;
        Ok(frame
            .get_column_names()
            .iter()
            .map(|c| c.to_string())
            .collect())
    }

    async fn read(&self, _cursor: Option<&str>) -> Result<ReadOutput, ConnectorError> {
        let bytes = self.fetch().await?;
        let fingerprint = hex::encode(Sha256::digest(&bytes));
        let bytes_read = bytes.len() as u64;
        let frame = self.parse(bytes)?;
        Ok(ReadOutput {
            frame,
            cursor: None,
            fingerprint,
            bytes_read,
        })
    }
}

fn tokio_free_metadata(path: &Path) -> Result<u64, ConnectorError> {
    std::fs::metadata(path)
        .map(|m| m.len())
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => ConnectorError::NotFound,
            _ => ConnectorError::Unavailable(e.kind().to_string()),
        })
}

/// Joins `relative` to `root` and makes sure the result stays inside it,
/// following symbolic links.
fn resolve_under(root: &Path, relative: &str) -> Result<PathBuf, ConnectorError> {
    let rel = Path::new(relative);
    if relative.is_empty()
        || rel.is_absolute()
        || rel
            .components()
            .any(|c| !matches!(c, std::path::Component::Normal(_)))
    {
        return Err(ConnectorError::Config(
            "path must be relative to FILE_SOURCE_ROOT, without .. or a leading /".into(),
        ));
    }
    let root = root
        .canonicalize()
        .map_err(|_| ConnectorError::Config("FILE_SOURCE_ROOT does not exist".into()))?;
    let full = root.join(rel);
    match full.canonicalize() {
        Ok(real) if real.starts_with(&root) => Ok(real),
        Ok(_) => Err(ConnectorError::Config(
            "path leads outside FILE_SOURCE_ROOT".into(),
        )),
        // A missing file is reported when the run reads it.
        Err(_) => Ok(full),
    }
}

/// Builds a store for `s3://bucket/key` or `gs://bucket/key`.
fn object_target(url: &str) -> Result<(Arc<dyn ObjectStore>, ObjectPath), ConnectorError> {
    let (scheme, rest) = url
        .split_once("://")
        .ok_or_else(|| ConnectorError::Config("url must start with s3:// or gs://".into()))?;
    let (bucket, key) = rest
        .split_once('/')
        .filter(|(b, k)| !b.is_empty() && !k.is_empty())
        .ok_or_else(|| ConnectorError::Config("url must name a bucket and a key".into()))?;
    let path = ObjectPath::parse(key)
        .map_err(|_| ConnectorError::Config("the key in url is not valid".into()))?;
    let store: Arc<dyn ObjectStore> = match scheme {
        "s3" => Arc::new(
            AmazonS3Builder::from_env()
                .with_bucket_name(bucket)
                .build()
                .map_err(|e| ConnectorError::Config(short(&e.to_string())))?,
        ),
        "gs" => Arc::new(
            GoogleCloudStorageBuilder::from_env()
                .with_bucket_name(bucket)
                .build()
                .map_err(|e| ConnectorError::Config(short(&e.to_string())))?,
        ),
        _ => {
            return Err(ConnectorError::Config(
                "url must start with s3:// or gs://".into(),
            ));
        }
    };
    Ok((store, path))
}

fn object_error(e: object_store::Error) -> ConnectorError {
    match e {
        object_store::Error::NotFound { .. } => ConnectorError::NotFound,
        object_store::Error::PermissionDenied { .. }
        | object_store::Error::Unauthenticated { .. } => ConnectorError::Config(
            "the ingest service's credentials cannot read this object".into(),
        ),
        other => ConnectorError::Unavailable(short(&other.to_string())),
    }
}

/// Keeps error text short; it ends up in run records.
fn short(s: &str) -> String {
    let mut out: String = s.chars().take(300).collect();
    if s.chars().count() > 300 {
        out.push('…');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit;

    fn env(dir: &Path) -> FileEnv {
        FileEnv {
            root: Some(dir.to_path_buf()),
            max_bytes: DEFAULT_MAX_BYTES,
        }
    }

    const CSV: &str = "id,name,hours\n1,Alice,120\n2,Bob,\n3,\"Cara, Jr\",x\n";

    #[tokio::test]
    async fn passes_the_shared_suite() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("people.csv"), CSV).unwrap();
        let good =
            FileConnector::from_settings("file", r#"{"path":"people.csv"}"#, &env(dir.path()))
                .unwrap();
        let missing =
            FileConnector::from_settings("file", r#"{"path":"gone.csv"}"#, &env(dir.path()))
                .unwrap();
        std::fs::write(dir.path().join("broken.parquet"), "not parquet").unwrap();
        let broken =
            FileConnector::from_settings("file", r#"{"path":"broken.parquet"}"#, &env(dir.path()))
                .unwrap();
        testkit::run_suite(&good, &missing, &broken, 3).await;
    }

    #[tokio::test]
    async fn csv_values_stay_text() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("p.csv"), CSV).unwrap();
        let c =
            FileConnector::from_settings("file", r#"{"path":"p.csv"}"#, &env(dir.path())).unwrap();
        let out = c.read(None).await.unwrap();
        let hours = out.frame.column("hours").unwrap();
        assert_eq!(hours.dtype(), &DataType::String);
        assert_eq!(hours.null_count(), 1);
        let names = out.frame.column("name").unwrap().str().unwrap().get(2);
        assert_eq!(names, Some("Cara, Jr"));
    }

    #[tokio::test]
    async fn reads_parquet_and_other_delimiters() {
        let dir = tempfile::tempdir().unwrap();
        let mut frame = df!("id" => [1i64, 2], "v" => ["a", "b"]).unwrap();
        std::fs::write(
            dir.path().join("d.parquet"),
            crate::frames::to_parquet(&mut frame).unwrap(),
        )
        .unwrap();
        let c = FileConnector::from_settings("file", r#"{"path":"d.parquet"}"#, &env(dir.path()))
            .unwrap();
        assert_eq!(c.read(None).await.unwrap().frame.height(), 2);

        std::fs::write(dir.path().join("semi.txt"), "a;b\n1;2\n").unwrap();
        let c = FileConnector::from_settings(
            "file",
            r#"{"path":"semi.txt","format":"csv","delimiter":";"}"#,
            &env(dir.path()),
        )
        .unwrap();
        assert_eq!(c.schema().await.unwrap(), vec!["a", "b"]);
    }

    #[test]
    fn paths_cannot_leave_the_root() {
        let dir = tempfile::tempdir().unwrap();
        let e = env(dir.path());
        for bad in [
            r#"{"path":"../x.csv"}"#,
            r#"{"path":"/etc/passwd","format":"csv"}"#,
            r#"{"path":"a/../../x.csv"}"#,
            r#"{"path":""}"#,
            r#"{"url":"s3://b/k.csv"}"#,
            r#"{"path":"x.csv","extra":1}"#,
            r#"{"path":"x.unknown"}"#,
            r#"{"path":"x.csv","delimiter":";;"}"#,
        ] {
            assert!(
                FileConnector::from_settings("file", bad, &e).is_err(),
                "{bad} should be refused"
            );
        }
        let no_root = FileEnv {
            root: None,
            max_bytes: 1,
        };
        assert!(FileConnector::from_settings("file", r#"{"path":"x.csv"}"#, &no_root).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_cannot_leave_the_root() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret.csv"), "a\n1\n").unwrap();
        std::os::unix::fs::symlink(
            outside.path().join("secret.csv"),
            dir.path().join("link.csv"),
        )
        .unwrap();
        assert!(
            FileConnector::from_settings("file", r#"{"path":"link.csv"}"#, &env(dir.path()))
                .is_err()
        );
    }

    #[test]
    fn object_urls_are_checked() {
        let e = env(Path::new("/"));
        assert!(FileConnector::from_settings("s3", r#"{"url":"s3://bucket"}"#, &e).is_err());
        assert!(FileConnector::from_settings("s3", r#"{"url":"ftp://b/k.csv"}"#, &e).is_err());
        assert!(FileConnector::from_settings("s3", r#"{"path":"k.csv"}"#, &e).is_err());
    }

    #[tokio::test]
    async fn size_limit_applies() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("p.csv"), CSV).unwrap();
        let e = FileEnv {
            root: Some(dir.path().to_path_buf()),
            max_bytes: 5,
        };
        let c = FileConnector::from_settings("file", r#"{"path":"p.csv"}"#, &e).unwrap();
        assert!(matches!(
            c.read(None).await,
            Err(ConnectorError::Invalid(_))
        ));
    }
}
