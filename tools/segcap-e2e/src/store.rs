//! A local S3-compatible store as a process of its own.
//!
//! The store is `segcap_server::testing::LocalStore` (s3s-fs plus
//! `ListMultipartUploads`), the one the server's integration tests run
//! in-process. Here it listens on a fixed address and keeps its objects in
//! a directory that outlives the process, so that the real `segcap-server`
//! binary can be pointed at it with `S3_ENDPOINT`, and so that either of
//! them can be killed and started again on its own.
//!
//! Two additions for tests:
//!
//! - An access log: one JSON line on stdout for every part and object
//!   written and every multipart upload completed. A test counts in it how
//!   often a part was sent.
//! - Faults, armed by files in `--fault-dir`. Each file holds a number:
//!   how many more times the fault fires. The store reads the file on
//!   every request of that kind and counts it down.
//!   - `fail-upload-part`: the next UploadPart requests are answered with
//!     `500 InternalError` and store nothing.
//!   - `truncate-object`: the next multipart uploads complete normally,
//!     and the stored object is then cut to half its length (what a store
//!     that lost the tail of an object would hold).

use crate::emit;
use segcap_server::testing::LocalStore;
use serde_json::json;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use tokio::net::TcpListener;

/// Not secrets: the store only ever listens on localhost for a test run.
pub const DEFAULT_ACCESS_KEY: &str = "segcap-e2e-access";
pub const DEFAULT_SECRET_KEY: &str = "segcap-e2e-secret";

const FAIL_UPLOAD_PART: &str = "fail-upload-part";
const TRUNCATE_OBJECT: &str = "truncate-object";

#[derive(clap::Args)]
pub struct Args {
    /// Directory the objects are kept in. Created if missing.
    #[arg(long)]
    dir: PathBuf,
    /// Address to listen on.
    #[arg(long, default_value = "127.0.0.1:9100")]
    bind: SocketAddr,
    /// Bucket to create if it does not exist.
    #[arg(long, default_value = "segcap-e2e")]
    bucket: String,
    #[arg(long, default_value = DEFAULT_ACCESS_KEY)]
    access_key: String,
    #[arg(long, default_value = DEFAULT_SECRET_KEY)]
    secret_key: String,
    /// Directory watched for fault files (see the module documentation).
    /// Without it no fault can be armed.
    #[arg(long)]
    fault_dir: Option<PathBuf>,
}

struct FaultStore {
    inner: LocalStore,
    root: PathBuf,
    fault_dir: Option<PathBuf>,
}

impl FaultStore {
    /// Whether the fault `name` is armed; counts it down if so.
    fn take_fault(&self, name: &str) -> bool {
        let Some(dir) = &self.fault_dir else {
            return false;
        };
        let path = dir.join(name);
        let Ok(text) = std::fs::read_to_string(&path) else {
            return false;
        };
        let left: u64 = text.trim().parse().unwrap_or(0);
        if left == 0 {
            return false;
        }
        // Not atomic against a concurrent request: two requests at the
        // same instant may both fire on a count of one. A test that needs
        // an exact number sends its requests one at a time.
        let _ = std::fs::write(&path, (left - 1).to_string());
        true
    }
}

fn object_path(root: &Path, bucket: &str, key: &str) -> PathBuf {
    let mut p = root.join(bucket);
    for part in key.split('/') {
        p.push(part);
    }
    p
}

// The whole impl comes out of the macro, so that `async_trait` sees the
// methods it has to rewrite.
macro_rules! fault_store {
    ($($op:ident($input:ident) -> $output:ident;)*) => {
        #[async_trait::async_trait]
        impl s3s::S3 for FaultStore {
            $(async fn $op(
                &self,
                req: s3s::S3Request<s3s::dto::$input>,
            ) -> s3s::S3Result<s3s::S3Response<s3s::dto::$output>> {
                s3s::S3::$op(&self.inner, req).await
            })*

            async fn put_object(
                &self,
                req: s3s::S3Request<s3s::dto::PutObjectInput>,
            ) -> s3s::S3Result<s3s::S3Response<s3s::dto::PutObjectOutput>> {
                let key = req.input.key.clone();
                let bytes = req.input.content_length;
                let result = s3s::S3::put_object(&self.inner, req).await;
                emit(json!({"event": "put_object", "key": key, "bytes": bytes,
                            "ok": result.is_ok()}));
                result
            }

            async fn upload_part(
                &self,
                req: s3s::S3Request<s3s::dto::UploadPartInput>,
            ) -> s3s::S3Result<s3s::S3Response<s3s::dto::UploadPartOutput>> {
                let key = req.input.key.clone();
                let upload_id = req.input.upload_id.clone();
                let part_number = req.input.part_number;
                let bytes = req.input.content_length;
                if self.take_fault(FAIL_UPLOAD_PART) {
                    emit(json!({"event": "upload_part", "key": key, "upload_id": upload_id,
                                "part_number": part_number, "bytes": bytes, "ok": false,
                                "fault": FAIL_UPLOAD_PART}));
                    return Err(s3s::s3_error!(InternalError, "injected fault"));
                }
                let result = s3s::S3::upload_part(&self.inner, req).await;
                emit(json!({"event": "upload_part", "key": key, "upload_id": upload_id,
                            "part_number": part_number, "bytes": bytes,
                            "ok": result.is_ok()}));
                result
            }

            async fn complete_multipart_upload(
                &self,
                req: s3s::S3Request<s3s::dto::CompleteMultipartUploadInput>,
            ) -> s3s::S3Result<s3s::S3Response<s3s::dto::CompleteMultipartUploadOutput>> {
                let bucket = req.input.bucket.clone();
                let key = req.input.key.clone();
                let upload_id = req.input.upload_id.clone();
                let result = s3s::S3::complete_multipart_upload(&self.inner, req).await;
                let mut truncated_to = None;
                if result.is_ok() && self.take_fault(TRUNCATE_OBJECT) {
                    let path = object_path(&self.root, &bucket, &key);
                    let cut = std::fs::metadata(&path).and_then(|m| {
                        let to = m.len() / 2;
                        std::fs::File::options().write(true).open(&path)?.set_len(to)?;
                        Ok(to)
                    });
                    match cut {
                        Ok(to) => truncated_to = Some(to),
                        Err(e) => tracing::error!(path = %path.display(), error = %e,
                                                  "could not truncate the object"),
                    }
                }
                emit(json!({"event": "complete_multipart_upload", "key": key,
                            "upload_id": upload_id, "ok": result.is_ok(),
                            "truncated_to": truncated_to}));
                result
            }
        }
    };
}

fault_store! {
    create_bucket(CreateBucketInput) -> CreateBucketOutput;
    head_bucket(HeadBucketInput) -> HeadBucketOutput;
    get_object(GetObjectInput) -> GetObjectOutput;
    head_object(HeadObjectInput) -> HeadObjectOutput;
    copy_object(CopyObjectInput) -> CopyObjectOutput;
    delete_object(DeleteObjectInput) -> DeleteObjectOutput;
    list_objects_v2(ListObjectsV2Input) -> ListObjectsV2Output;
    create_multipart_upload(CreateMultipartUploadInput) -> CreateMultipartUploadOutput;
    list_parts(ListPartsInput) -> ListPartsOutput;
    abort_multipart_upload(AbortMultipartUploadInput) -> AbortMultipartUploadOutput;
    list_multipart_uploads(ListMultipartUploadsInput) -> ListMultipartUploadsOutput;
}

pub async fn run(a: Args) -> anyhow::Result<bool> {
    use anyhow::Context;
    use hyper_util::rt::{TokioExecutor, TokioIo};

    anyhow::ensure!(
        !a.bucket.is_empty() && !a.bucket.contains(['/', '\\', '.']),
        "--bucket must be a plain name"
    );
    // A bucket is a directory of the store.
    std::fs::create_dir_all(a.dir.join(&a.bucket))
        .with_context(|| format!("create {}", a.dir.display()))?;
    if let Some(d) = &a.fault_dir {
        std::fs::create_dir_all(d).with_context(|| format!("create {}", d.display()))?;
    }
    let mut b = s3s::service::S3ServiceBuilder::new(FaultStore {
        inner: LocalStore::new(&a.dir)?,
        root: a.dir.clone(),
        fault_dir: a.fault_dir.clone(),
    });
    b.set_auth(s3s::auth::SimpleAuth::from_single(
        a.access_key.as_str(),
        a.secret_key.as_str(),
    ));
    let service = b.build();
    let listener = TcpListener::bind(a.bind)
        .await
        .with_context(|| format!("bind {}", a.bind))?;
    emit(
        json!({"event": "listening", "endpoint": format!("http://{}", listener.local_addr()?),
                "bucket": a.bucket}),
    );
    let serve = async {
        loop {
            let Ok((sock, _)) = listener.accept().await else {
                continue;
            };
            let svc = service.clone();
            tokio::spawn(async move {
                let builder = hyper_util::server::conn::auto::Builder::new(TokioExecutor::new());
                let _ = builder.serve_connection(TokioIo::new(sock), svc).await;
            });
        }
    };
    tokio::select! {
        _ = serve => {}
        _ = tokio::signal::ctrl_c() => {}
    }
    Ok(true)
}
