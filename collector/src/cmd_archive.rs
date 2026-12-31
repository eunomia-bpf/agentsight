//! `agentsight report archive`: copy a completed capture to S3 or an
//! S3-compatible object store.
//!
//! The upload runs on the node that holds the capture. Nothing passes through
//! the Controller, and nothing is added to the capture: the archived database
//! holds exactly what `record` wrote under its own content settings.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::model::SnapshotOptions;
use clap::ValueEnum;
use object_store::aws::AmazonS3Builder;
use object_store::path::Path as ObjectPath;
use object_store::{
    Attribute, Attributes, ObjectStore, PutMultipartOptions, PutOptions, PutPayload,
};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;

use crate::cli_db::load_agentsight_view;

type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// Files up to this size go up in one PUT; larger ones in parts of this size.
const UPLOAD_CHUNK: usize = 8 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub(crate) enum SseArg {
    /// SSE-S3 (AES256, keys managed by S3)
    Aes256,
    /// SSE-KMS; use --sse-kms-key-id to pick a key other than the bucket default
    #[value(name = "aws:kms")]
    AwsKms,
}

pub(crate) struct ArchiveOptions {
    pub db: String,
    pub destination: String,
    pub endpoint: Option<String>,
    pub region: Option<String>,
    pub gzip: bool,
    pub sse: Option<SseArg>,
    pub sse_kms_key_id: Option<String>,
    pub snapshot: bool,
    pub audit_limit: usize,
}

/// `s3://bucket/optional/prefix` split into bucket and prefix.
#[derive(Debug, PartialEq, Eq)]
struct Destination {
    bucket: String,
    prefix: String,
}

fn parse_destination(url: &str) -> Result<Destination, BoxError> {
    let rest = url.strip_prefix("s3://").ok_or_else(|| {
        format!("archive destination must look like s3://bucket/prefix, got {url:?}")
    })?;
    let (bucket, prefix) = rest.split_once('/').unwrap_or((rest, ""));
    if bucket.is_empty() {
        return Err(format!("archive destination {url:?} has no bucket name").into());
    }
    let prefix = prefix
        .split('/')
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("/");
    Ok(Destination {
        bucket: bucket.to_string(),
        prefix,
    })
}

/// Object key for one archived file. The capture name groups every archive of
/// one database, and the content hash makes the key deterministic: uploading
/// the same capture again, after an interruption or by a retrying job,
/// targets the same object instead of creating a second copy.
fn object_key(prefix: &str, capture: &str, sha256_hex: &str, suffix: &str) -> String {
    let name = format!("{capture}/{}{suffix}", &sha256_hex[..16]);
    if prefix.is_empty() {
        name
    } else {
        format!("{prefix}/{name}")
    }
}

fn capture_name(db: &Path) -> String {
    db.file_stem()
        .map(|stem| stem.to_string_lossy().to_string())
        .filter(|stem| !stem.is_empty())
        .unwrap_or_else(|| "agentsight".to_string())
}

/// Write a consistent single-file copy of the database. `VACUUM INTO` reads
/// one transaction, so a database still open by a recorder (or carrying a
/// WAL file) is captured as a committed state rather than as a torn copy.
fn consistent_copy(db: &Path, into: &Path) -> Result<(), BoxError> {
    if !db.is_file() {
        return Err(format!("capture database {} does not exist", db.display()).into());
    }
    let conn = rusqlite::Connection::open_with_flags(
        db,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.execute("VACUUM INTO ?1", [into.to_string_lossy().as_ref()])
        .map_err(|e| format!("could not copy {}: {e}", db.display()))?;
    Ok(())
}

/// Optionally gzip `src` into a sibling file, with a fixed header so the same
/// input always produces the same bytes (and so the same object key).
fn maybe_gzip(src: PathBuf, gzip: bool) -> Result<PathBuf, BoxError> {
    if !gzip {
        return Ok(src);
    }
    let dst = src.with_extension("gz");
    let mut input = std::fs::File::open(&src)?;
    let output = std::fs::File::create(&dst)?;
    let mut encoder = flate2::GzBuilder::new()
        .mtime(0)
        .write(output, flate2::Compression::default());
    std::io::copy(&mut input, &mut encoder)?;
    encoder.finish()?.sync_all()?;
    std::fs::remove_file(&src)?;
    Ok(dst)
}

fn sha256_file(path: &Path) -> Result<(String, u64), BoxError> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    let mut len = 0u64;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        len += n as u64;
    }
    let hex = hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>();
    Ok((hex, len))
}

fn build_store(opts: &ArchiveOptions, bucket: &str) -> Result<Arc<dyn ObjectStore>, BoxError> {
    // from_env picks up AWS_REGION, AWS_ENDPOINT_URL, static keys, web
    // identity (EKS), the ECS task endpoint, and otherwise falls back to the
    // EC2 instance profile through IMDSv2.
    let mut builder = AmazonS3Builder::from_env().with_bucket_name(bucket);
    if let Some(region) = &opts.region {
        builder = builder.with_region(region);
    }
    if let Some(endpoint) = &opts.endpoint {
        builder = builder
            .with_endpoint(endpoint)
            .with_allow_http(endpoint.starts_with("http://"));
    }
    match opts.sse {
        None => {
            if opts.sse_kms_key_id.is_some() {
                return Err("--sse-kms-key-id needs --sse aws:kms".into());
            }
        }
        Some(SseArg::Aes256) => {
            if opts.sse_kms_key_id.is_some() {
                return Err("--sse-kms-key-id needs --sse aws:kms, not aes256".into());
            }
            builder = builder.with_config("aws_server_side_encryption".parse()?, "AES256");
        }
        Some(SseArg::AwsKms) => {
            builder = builder.with_config("aws_server_side_encryption".parse()?, "aws:kms");
            if let Some(key) = &opts.sse_kms_key_id {
                builder = builder.with_sse_kms_encryption(key);
            }
        }
    }
    Ok(Arc::new(builder.build()?))
}

fn describe_store_error(action: &str, url: &str, err: object_store::Error) -> BoxError {
    let text = err.to_string();
    let hint = if text.contains("403") || text.contains("AccessDenied") {
        " (access denied: check the credentials in use and that they allow s3:PutObject on this prefix)"
    } else if text.contains("NoSuchBucket") || text.contains("404") {
        " (bucket not found: check the bucket name, --region and --endpoint)"
    } else if text.contains("credential")
        || text.contains("Credential")
        || text.contains("169.254.169.254")
    {
        " (no usable AWS credentials: set AWS_ACCESS_KEY_ID/AWS_SECRET_ACCESS_KEY, use an instance profile, or export temporary credentials)"
    } else {
        ""
    };
    format!("{action} {url} failed: {text}{hint}").into()
}

async fn upload_file(
    store: &Arc<dyn ObjectStore>,
    key: &str,
    file: &Path,
    content_type: &str,
    size: u64,
    url: &str,
) -> Result<bool, BoxError> {
    let path = ObjectPath::from(key);
    // Same key means same content: an object already there with the same size
    // is the result of an earlier upload of this exact file.
    match store.head(&path).await {
        Ok(meta) if meta.size == size => return Ok(false),
        Ok(_) | Err(object_store::Error::NotFound { .. }) => {}
        Err(err) => return Err(describe_store_error("checking", url, err)),
    }
    let mut attributes = Attributes::new();
    attributes.insert(Attribute::ContentType, content_type.to_string().into());

    if size <= UPLOAD_CHUNK as u64 {
        let bytes = std::fs::read(file)?;
        let opts = PutOptions {
            attributes,
            ..PutOptions::default()
        };
        store
            .put_opts(&path, PutPayload::from(bytes), opts)
            .await
            .map_err(|e| describe_store_error("uploading", url, e))?;
        return Ok(true);
    }

    let opts = PutMultipartOptions {
        attributes,
        ..PutMultipartOptions::default()
    };
    let mut upload = store
        .put_multipart_opts(&path, opts)
        .await
        .map_err(|e| describe_store_error("starting upload of", url, e))?;
    let mut input = std::fs::File::open(file)?;
    let sent: Result<(), BoxError> = async {
        loop {
            // Every part but the last must be a full chunk (S3 needs >= 5 MiB).
            let mut chunk = Vec::with_capacity(UPLOAD_CHUNK);
            (&mut input)
                .take(UPLOAD_CHUNK as u64)
                .read_to_end(&mut chunk)?;
            if chunk.is_empty() {
                break;
            }
            upload
                .put_part(PutPayload::from(chunk))
                .await
                .map_err(|e| describe_store_error("uploading", url, e))?;
        }
        upload
            .complete()
            .await
            .map_err(|e| describe_store_error("completing upload of", url, e))?;
        Ok(())
    }
    .await;
    if let Err(err) = sent {
        // Abort the unfinished multipart upload so its parts are not left
        // behind; the next attempt starts again at the same key.
        let _ = upload.abort().await;
        return Err(err);
    }
    Ok(true)
}

/// Write the `report export` snapshot of the database copy at `db`.
fn write_snapshot(db: &Path, capture: &str, audit_limit: usize) -> Result<PathBuf, BoxError> {
    let view = load_agentsight_view(Some(&db.to_string_lossy()))?;
    let snapshot = view.export_snapshot(SnapshotOptions { audit_limit });
    let json_path = db.with_file_name(format!("{capture}.snapshot.json"));
    let mut out = std::fs::File::create(&json_path)?;
    serde_json::to_writer_pretty(&mut out, &snapshot)?;
    out.write_all(b"\n")?;
    out.sync_all()?;
    Ok(json_path)
}

/// (file, key suffix, content type, hash that names the key)
type PreparedFile = (PathBuf, &'static str, &'static str, String);

/// Copy the database (and write its snapshot) into `work`, ready to upload.
fn prepare_files(
    db: &Path,
    capture: &str,
    work: &Path,
    gzip: bool,
    snapshot: bool,
    audit_limit: usize,
) -> Result<Vec<PreparedFile>, BoxError> {
    let copy = work.join(format!("{capture}.db"));
    consistent_copy(db, &copy)?;
    // Build the snapshot from the same consistent copy, before it is gzipped.
    let snapshot = if snapshot {
        Some(write_snapshot(&copy, capture, audit_limit)?)
    } else {
        None
    };

    let (db_suffix, db_type) = if gzip {
        (".db.gz", "application/gzip")
    } else {
        (".db", "application/vnd.sqlite3")
    };
    let db_file = maybe_gzip(copy, gzip)?;
    let (db_sha, _) = sha256_file(&db_file)?;
    let mut files: Vec<PreparedFile> = vec![(db_file, db_suffix, db_type, db_sha.clone())];
    if let Some(json_path) = snapshot {
        let (suffix, content_type) = if gzip {
            (".snapshot.json.gz", "application/gzip")
        } else {
            (".snapshot.json", "application/json")
        };
        // The snapshot carries its own `generated_at`, so its bytes differ on
        // every run. Name it by the database it was built from, so a rerun
        // targets the same key instead of adding another snapshot.
        files.push((maybe_gzip(json_path, gzip)?, suffix, content_type, db_sha));
    }

    Ok(files)
}

pub(crate) async fn run_archive(opts: ArchiveOptions) -> Result<(), BoxError> {
    let dest = parse_destination(&opts.destination)?;
    let db = PathBuf::from(&opts.db);
    let capture = capture_name(&db);
    let store = build_store(&opts, &dest.bucket)?;
    let work = tempfile::tempdir()?;

    let files = prepare_files(
        &db,
        &capture,
        work.path(),
        opts.gzip,
        opts.snapshot,
        opts.audit_limit,
    )?;

    for (file, suffix, content_type, key_sha) in files {
        let (sha, size) = sha256_file(&file)?;
        let key = object_key(&dest.prefix, &capture, &key_sha, suffix);
        let url = format!("s3://{}/{}", dest.bucket, key);
        let uploaded = upload_file(&store, &key, &file, content_type, size, &url).await?;
        let mut stdout = tokio::io::stdout();
        let line = if uploaded {
            format!("archived {url} ({size} bytes, sha256 {sha})\n")
        } else {
            format!("already archived {url} ({size} bytes, sha256 {sha})\n")
        };
        stdout.write_all(line.as_bytes()).await?;
        stdout.flush().await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn destination_needs_s3_scheme_and_bucket() {
        assert_eq!(
            parse_destination("s3://bucket/a//b/").unwrap(),
            Destination {
                bucket: "bucket".into(),
                prefix: "a/b".into()
            }
        );
        assert_eq!(parse_destination("s3://bucket").unwrap().prefix, "");
        assert!(parse_destination("https://bucket/a").is_err());
        assert!(parse_destination("s3:///a").is_err());
    }

    #[test]
    fn object_key_is_deterministic_per_content() {
        let sha = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        assert_eq!(
            object_key("logs/node1", "agentsight-20261214-010203", sha, ".db.gz"),
            "logs/node1/agentsight-20261214-010203/0123456789abcdef.db.gz"
        );
        assert_eq!(object_key("", "cap", sha, ".db"), "cap/0123456789abcdef.db");
    }

    /// A WAL database whose rows are still in the WAL file, held open the way
    /// a running recorder holds it.
    fn sample_db(dir: &Path) -> (PathBuf, rusqlite::Connection) {
        let db = dir.join("agentsight-20261214-010203.db");
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0; \
             CREATE TABLE t(x); INSERT INTO t VALUES (1), (2);",
        )
        .unwrap();
        (db, conn)
    }

    #[test]
    fn copy_includes_wal_rows_and_gzip_is_reproducible() {
        let temp = tempfile::tempdir().unwrap();
        let (db, _writer) = sample_db(temp.path());

        let first = temp.path().join("first.db");
        consistent_copy(&db, &first).unwrap();
        let rows: i64 = rusqlite::Connection::open(&first)
            .unwrap()
            .query_row("SELECT count(*) FROM t", [], |r| r.get(0))
            .unwrap();
        assert_eq!(rows, 2);

        let second = temp.path().join("second.db");
        consistent_copy(&db, &second).unwrap();
        let a = sha256_file(&maybe_gzip(first, true).unwrap()).unwrap();
        let b = sha256_file(&maybe_gzip(second, true).unwrap()).unwrap();
        assert_eq!(a, b);
    }

    #[test]
    fn missing_database_is_an_error_not_an_empty_archive() {
        let temp = tempfile::tempdir().unwrap();
        let err = consistent_copy(&temp.path().join("nope.db"), &temp.path().join("out.db"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("does not exist"), "{err}");
    }

    #[test]
    fn kms_key_needs_kms_mode() {
        let opts = ArchiveOptions {
            db: String::new(),
            destination: "s3://b".into(),
            endpoint: None,
            region: Some("us-east-1".into()),
            gzip: false,
            sse: Some(SseArg::Aes256),
            sse_kms_key_id: Some("key".into()),
            snapshot: false,
            audit_limit: 1,
        };
        assert!(build_store(&opts, "b").is_err());
    }

    #[tokio::test]
    async fn upload_is_skipped_when_the_same_object_exists() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("f.db");
        std::fs::write(&file, b"capture bytes").unwrap();
        let store: Arc<dyn ObjectStore> = Arc::new(object_store::memory::InMemory::new());
        let key = "p/cap/0123456789abcdef.db";
        assert!(
            upload_file(
                &store,
                key,
                &file,
                "application/vnd.sqlite3",
                13,
                "s3://b/k"
            )
            .await
            .unwrap()
        );
        assert!(
            !upload_file(
                &store,
                key,
                &file,
                "application/vnd.sqlite3",
                13,
                "s3://b/k"
            )
            .await
            .unwrap()
        );
        let got = store
            .get(&ObjectPath::from(key))
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap();
        assert_eq!(&got[..], b"capture bytes");
    }

    #[tokio::test]
    async fn large_files_go_up_in_parts_and_arrive_whole() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("big.db");
        let data: Vec<u8> = (0..(2 * UPLOAD_CHUNK + 12345))
            .map(|i| (i % 251) as u8)
            .collect();
        std::fs::write(&file, &data).unwrap();
        let store: Arc<dyn ObjectStore> = Arc::new(object_store::memory::InMemory::new());
        let size = data.len() as u64;
        assert!(
            upload_file(
                &store,
                "big.db",
                &file,
                "application/vnd.sqlite3",
                size,
                "s3://b/big.db"
            )
            .await
            .unwrap()
        );
        let got = store
            .get(&ObjectPath::from("big.db"))
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap();
        assert_eq!(got.len(), data.len());
        assert!(got[..] == data[..]);
    }

    #[test]
    fn snapshot_is_keyed_by_its_database_so_reruns_reuse_the_key() {
        let temp = tempfile::tempdir().unwrap();
        let db = temp.path().join("agentsight-20261214-010203.db");
        drop(crate::sinks::sqlite::SqliteStore::open(&db).unwrap());
        let capture = capture_name(&db);
        for gzip in [false, true] {
            let first_dir = tempfile::tempdir().unwrap();
            let second_dir = tempfile::tempdir().unwrap();
            let first = prepare_files(&db, &capture, first_dir.path(), gzip, true, 10).unwrap();
            let second = prepare_files(&db, &capture, second_dir.path(), gzip, true, 10).unwrap();
            assert_eq!(first.len(), 2);
            // The snapshot embeds generated_at, so its own bytes may differ
            // between runs; its key must not.
            assert_eq!(first[1].3, first[0].3);
            let keys = |files: &[PreparedFile]| {
                files
                    .iter()
                    .map(|(_, suffix, _, sha)| object_key("p", &capture, sha, suffix))
                    .collect::<Vec<_>>()
            };
            assert_eq!(keys(&first), keys(&second));
        }
    }
}
