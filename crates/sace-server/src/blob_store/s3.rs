//! S3-compatible content-addressed blob store (`RustFS`, `SeaweedFS`, Garage, `VersityGW`, AWS S3,
//! Cloudflare R2) over path-style URLs `<endpoint>/<bucket>/<key>`.
//!
//! The client is hyper's low-level HTTP/1.1 connection API over a small bounded keep-alive pool
//! ([`ConnectionPool`]): a connection goes back to the pool only once its response body has been
//! read to the end, so sequential requests reuse one TCP (+ TLS) session instead of paying a
//! handshake each. Plain `http://` serves local Docker object stores, `tokio-rustls` + `ring`
//! serves `https://`. Transient failures (connection errors, `429`, `5xx`, and S3 `InternalError`
//! / `SlowDown` bodies) are retried with bounded exponential backoff, except the one request that
//! is not idempotent (`CreateMultipartUpload`). Every request is `SigV4`-signed with the real
//! SHA-256 of its body, so the server verifies payload integrity. Files of at least
//! [`DEFAULT_STREAM_CHUNK_BYTES`] go up as S3 multipart uploads that stream one part at a time;
//! downloads stream to a temp file beside the destination while hashing, and only a verified blob
//! is atomically renamed into place. Error responses are decoded from S3's structured
//! `<Error><Code>..</Code><Message>..</Message></Error>` document.

use super::sigv4::{self, ParsedEndpoint};
use super::{
    BlobError, BlobMeta, BlobStoreStatus, DEFAULT_STREAM_CHUNK_BYTES, MAX_STREAM_CHUNK_BYTES,
    S3Config, StoredBlob, object_key,
};
use bytes::Bytes;
use http::header::{AUTHORIZATION, CONTENT_LENGTH, CONTENT_TYPE, ETAG, HOST};
use http::{Method, Request, Response, StatusCode};
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::{Body, Frame, Incoming, SizeHint};
use hyper::client::conn::http1::SendRequest;
use hyper_util::rt::TokioIo;
use rustls::pki_types::{CertificateDer, ServerName};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;

/// One HTTP/1.1 connection's request handle.
type Sender = SendRequest<Full<Bytes>>;

/// Standard AWS S3 `SigV4` blob store (`RustFS`, `SeaweedFS`, Garage, `VersityGW`, AWS S3, Cloudflare R2).
#[derive(Debug, Clone)]
pub struct S3BlobStore {
    /// Shared so the store stays small and cheap to clone inside `AnyBlobStore`.
    config: Arc<S3Config>,
    endpoint: ParsedEndpoint,
    /// rustls client configuration, present only for `https://` endpoints.
    tls: Option<Arc<rustls::ClientConfig>>,
    /// Idle keep-alive connections, shared by every clone of this store.
    pool: Arc<ConnectionPool>,
    retry: RetryPolicy,
}

impl S3BlobStore {
    pub fn new(config: S3Config) -> Result<Self, BlobError> {
        if config.endpoint.trim().is_empty() || config.bucket.trim().is_empty() {
            return Err(BlobError::Config(
                "S3 endpoint and bucket are required".into(),
            ));
        }
        validate_bucket(&config.bucket)?;
        let endpoint = ParsedEndpoint::parse(&config.endpoint)?;
        if let Some(public) = config
            .public_endpoint
            .as_deref()
            .filter(|public| !public.trim().is_empty())
        {
            ParsedEndpoint::parse(public)?;
        }
        let tls = if endpoint.https {
            Some(tls_client_config()?)
        } else {
            None
        };
        Ok(Self {
            config: Arc::new(config),
            endpoint,
            tls,
            pool: Arc::new(ConnectionPool::default()),
            retry: RetryPolicy::DEFAULT,
        })
    }

    pub fn bucket(&self) -> &str {
        &self.config.bucket
    }

    /// Endpoint handed to clients (presigned URLs, status): the public endpoint when configured.
    pub fn public_or_endpoint(&self) -> &str {
        self.config
            .public_endpoint
            .as_deref()
            .map(str::trim)
            .filter(|public| !public.is_empty())
            .unwrap_or(&self.config.endpoint)
    }

    /// `HEAD /<bucket>`; a missing bucket is created (`PUT /<bucket>`) when `create_bucket` is set.
    pub async fn ensure_ready(&self) -> Result<(), BlobError> {
        let status = self.head_bucket().await?;
        if status.is_success() {
            return Ok(());
        }
        if status != StatusCode::NOT_FOUND {
            return Err(BlobError::S3 {
                status: status.as_u16(),
                message: format!("HeadBucket {}: unexpected status", self.config.bucket),
            });
        }
        if !self.config.create_bucket {
            return Err(BlobError::Config(format!(
                "S3 bucket `{}` does not exist and bucket creation is disabled",
                self.config.bucket
            )));
        }
        let (body, content_type) = match self.create_bucket_body() {
            Some(xml) => (Bytes::from(xml), Some("application/xml")),
            None => (Bytes::new(), None),
        };
        let response = self
            .send(
                &Method::PUT,
                &self.bucket_path(),
                &[],
                body,
                None,
                content_type,
            )
            .await?;
        let status = response.status();
        // 409 = BucketAlreadyOwnedByYou (or a creation race); the re-check below proves access.
        if !status.is_success() && status != StatusCode::CONFLICT {
            return Err(into_s3_error(response, "CreateBucket").await);
        }
        discard(response).await;
        let status = self.head_bucket().await?;
        if status.is_success() {
            Ok(())
        } else {
            Err(BlobError::S3 {
                status: status.as_u16(),
                message: format!(
                    "bucket {} is not accessible after CreateBucket",
                    self.config.bucket
                ),
            })
        }
    }

    /// Store `bytes` under their SHA-256 (skipped when an equal-sized object already exists).
    pub async fn put_bytes(&self, bytes: &[u8]) -> Result<BlobMeta, BlobError> {
        let sha256 = sigv4::sha256_hex(bytes);
        let size_bytes = u64::try_from(bytes.len())
            .map_err(|_| BlobError::Io("blob length does not fit in u64".into()))?;
        if let Some(existing) = self.head(&sha256).await?
            && existing.size_bytes == size_bytes
        {
            return Ok(existing);
        }
        let key = object_key(&self.config.prefix, &sha256)?;
        self.put_object(&key, Bytes::copy_from_slice(bytes), &sha256)
            .await?;
        Ok(BlobMeta { sha256, size_bytes })
    }

    /// Upload the file at `src` under its SHA-256, deduplicated via `HEAD`. All hashing happens
    /// in ONE pass over the file:
    ///
    /// - below [`DEFAULT_STREAM_CHUNK_BYTES`] the file is read once into memory, hashed once, and
    ///   that hash doubles as the `SigV4` payload hash of the single `PUT`;
    /// - larger files need the content address before the upload starts (dedup and the object
    ///   key), so a first pass computes the whole-file SHA-256 together with the SHA-256 of every
    ///   multipart part. The second pass only reads and sends: each part is signed with its
    ///   first-pass digest, so the object store itself rejects a part whose bytes changed in
    ///   between (`XAmzContentSHA256Mismatch`) and no byte is hashed twice. Any failure after
    ///   initiation aborts the multipart upload.
    pub async fn put_file_from_path(&self, src: &Path) -> Result<BlobMeta, BlobError> {
        let threshold = u64::try_from(DEFAULT_STREAM_CHUNK_BYTES).unwrap_or(u64::MAX);
        let mut file = tokio::fs::File::open(src)
            .await
            .map_err(|e| io_error("opening", src, &e))?;
        let mut small = Vec::new();
        (&mut file)
            .take(threshold)
            .read_to_end(&mut small)
            .await
            .map_err(|e| io_error("reading", src, &e))?;
        let read = u64::try_from(small.len()).unwrap_or(u64::MAX);
        if read < threshold {
            let sha256 = sigv4::sha256_hex(&small);
            if let Some(existing) = self.head(&sha256).await?
                && existing.size_bytes == read
            {
                return Ok(existing);
            }
            let key = object_key(&self.config.prefix, &sha256)?;
            self.put_object(&key, Bytes::from(small), &sha256).await?;
            return Ok(BlobMeta {
                sha256,
                size_bytes: read,
            });
        }
        drop(small);
        drop(file);
        let digest = digest_parts(src).await?;
        if let Some(existing) = self.head(&digest.sha256).await?
            && existing.size_bytes == digest.size_bytes
        {
            return Ok(existing);
        }
        let key = object_key(&self.config.prefix, &digest.sha256)?;
        self.multipart_upload(&key, src, &digest).await?;
        Ok(BlobMeta {
            sha256: digest.sha256,
            size_bytes: digest.size_bytes,
        })
    }

    /// Stream `GET /<bucket>/<key>` into a temp file beside `dest`, verify the SHA-256, then
    /// atomically rename it to `dest`. Returns the number of bytes written.
    pub async fn materialize_to_path(&self, sha256: &str, dest: &Path) -> Result<u64, BlobError> {
        let key = object_key(&self.config.prefix, sha256)?;
        let response = self
            .send(
                &Method::GET,
                &self.object_path(&key),
                &[],
                Bytes::new(),
                None,
                None,
            )
            .await?;
        if response.status() == StatusCode::NOT_FOUND {
            discard(response).await;
            return Err(BlobError::NotFound(sha256.to_string()));
        }
        let response = expect_success(response, "GetObject").await?;
        if let Some(parent) = dest
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| io_error("creating", parent, &e))?;
        }
        let temp = temp_path_beside(dest);
        let result = async {
            let written = stream_to_file(response.into_body(), &temp, sha256).await?;
            tokio::fs::rename(&temp, dest)
                .await
                .map_err(|e| io_error("renaming into", dest, &e))?;
            Ok(written)
        }
        .await;
        if result.is_err() {
            // Best effort: never leave a partial or corrupt temp file behind.
            let _removed = tokio::fs::remove_file(&temp).await;
        }
        result
    }

    /// `HEAD /<bucket>/<key>`: `Some` with the stored size, `None` when absent.
    pub async fn head(&self, sha256: &str) -> Result<Option<BlobMeta>, BlobError> {
        let key = object_key(&self.config.prefix, sha256)?;
        let response = self
            .send(
                &Method::HEAD,
                &self.object_path(&key),
                &[],
                Bytes::new(),
                None,
                None,
            )
            .await?;
        let status = response.status();
        if status == StatusCode::NOT_FOUND {
            discard(response).await;
            return Ok(None);
        }
        if !status.is_success() {
            return Err(into_s3_error(response, "HeadObject").await);
        }
        let size_bytes = response
            .headers()
            .get(CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.trim().parse::<u64>().ok())
            .ok_or_else(|| BlobError::S3 {
                status: status.as_u16(),
                message: format!("HeadObject {key}: missing or invalid Content-Length"),
            })?;
        Ok(Some(BlobMeta {
            sha256: sha256.to_string(),
            size_bytes,
        }))
    }

    /// `DELETE /<bucket>/<key>` (idempotent: a missing object is not an error).
    pub async fn delete(&self, sha256: &str) -> Result<(), BlobError> {
        let key = object_key(&self.config.prefix, sha256)?;
        let response = self
            .send(
                &Method::DELETE,
                &self.object_path(&key),
                &[],
                Bytes::new(),
                None,
                None,
            )
            .await?;
        let status = response.status();
        if status.is_success() || status == StatusCode::NOT_FOUND {
            discard(response).await;
            Ok(())
        } else {
            Err(into_s3_error(response, "DeleteObject").await)
        }
    }

    /// Presigned `PUT` URL for an arbitrary object `key` in the bucket, on the public endpoint.
    pub fn presign_put(&self, key: &str, expires_secs: u64) -> Result<String, BlobError> {
        validate_object_key(key)?;
        self.presign("PUT", key, expires_secs)
    }

    /// Presigned `GET` URL for the content-addressed blob `sha256`, on the public endpoint.
    pub fn presign_get(&self, sha256: &str, expires_secs: u64) -> Result<String, BlobError> {
        let key = object_key(&self.config.prefix, sha256)?;
        self.presign("GET", &key, expires_secs)
    }

    /// Health summary from `HEAD /<bucket>`; never includes credentials.
    pub async fn status(&self) -> BlobStoreStatus {
        let (healthy, detail) = match self.head_bucket().await {
            Ok(status) if status.is_success() => (true, None),
            Ok(status) => (
                false,
                Some(format!(
                    "HeadBucket {} returned HTTP {}",
                    self.config.bucket,
                    status.as_u16()
                )),
            ),
            Err(err) => (false, Some(err.to_string())),
        };
        BlobStoreStatus {
            kind: "s3".to_string(),
            healthy,
            endpoint: Some(self.public_or_endpoint().to_string()),
            bucket: Some(self.config.bucket.clone()),
            chunk_size_bytes: DEFAULT_STREAM_CHUNK_BYTES,
            max_chunk_bytes: MAX_STREAM_CHUNK_BYTES,
            detail,
        }
    }

    fn bucket_path(&self) -> String {
        format!("/{}", self.config.bucket)
    }

    /// Request path of `key` relative to the endpoint base path.
    fn object_path(&self, key: &str) -> String {
        format!("/{}/{key}", self.config.bucket)
    }

    /// `CreateBucketConfiguration` body; AWS rejects one for `us-east-1`, R2 uses region `auto`.
    fn create_bucket_body(&self) -> Option<String> {
        let region = self.config.region.trim();
        if region.is_empty() || region == "us-east-1" || region == "auto" {
            return None;
        }
        Some(format!(
            "<CreateBucketConfiguration xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">\
             <LocationConstraint>{}</LocationConstraint></CreateBucketConfiguration>",
            xml_escape(region)
        ))
    }

    fn presign(&self, method: &str, key: &str, expires_secs: u64) -> Result<String, BlobError> {
        sigv4::presign_url(
            method,
            self.public_or_endpoint(),
            &self.object_path(key),
            &[],
            &self.config.access_key,
            &self.config.secret_key,
            &self.config.region,
            now_unix_secs(),
            expires_secs,
        )
    }

    async fn head_bucket(&self) -> Result<StatusCode, BlobError> {
        let response = self
            .send(
                &Method::HEAD,
                &self.bucket_path(),
                &[],
                Bytes::new(),
                None,
                None,
            )
            .await?;
        Ok(response.status())
    }

    async fn put_object(&self, key: &str, body: Bytes, sha256: &str) -> Result<(), BlobError> {
        let response = self
            .send(
                &Method::PUT,
                &self.object_path(key),
                &[],
                body,
                Some(sha256),
                Some("application/octet-stream"),
            )
            .await?;
        discard(expect_success(response, "PutObject").await?).await;
        Ok(())
    }

    /// Full S3 multipart upload of `src`; any failure after initiation aborts the upload.
    async fn multipart_upload(
        &self,
        key: &str,
        src: &Path,
        digest: &FileDigest,
    ) -> Result<(), BlobError> {
        let upload_id = self.initiate_multipart(key).await?;
        let result = self
            .upload_parts_and_complete(key, &upload_id, src, digest)
            .await;
        if result.is_err() {
            self.abort_multipart(key, &upload_id).await;
        }
        result
    }

    async fn initiate_multipart(&self, key: &str) -> Result<String, BlobError> {
        let query = [("uploads".to_string(), String::new())];
        let response = self
            .send(
                &Method::POST,
                &self.object_path(key),
                &query,
                Bytes::new(),
                None,
                Some("application/octet-stream"),
            )
            .await?;
        let response = expect_success(response, "CreateMultipartUpload").await?;
        let status = response.status();
        let body = read_body(response, XML_BODY_LIMIT).await?;
        xml_tag(&String::from_utf8_lossy(&body), "UploadId")
            .filter(|upload_id| !upload_id.is_empty())
            .ok_or_else(|| BlobError::S3 {
                status: status.as_u16(),
                message: "CreateMultipartUpload: response has no <UploadId>".into(),
            })
    }

    /// Stream `src` as parts (one part buffer in memory at a time), each signed with the part
    /// digest from [`digest_parts`], then complete the upload. A file that changed length since
    /// the digest pass is refused here; one that changed content is refused by the object store.
    async fn upload_parts_and_complete(
        &self,
        key: &str,
        upload_id: &str,
        src: &Path,
        digest: &FileDigest,
    ) -> Result<(), BlobError> {
        let changed = || {
            BlobError::Io(format!(
                "{} changed while it was being uploaded",
                src.display()
            ))
        };
        let part_capacity = usize::try_from(digest.part_size)
            .map_err(|_| BlobError::Io("multipart part size does not fit in memory".into()))?;
        let mut file = tokio::fs::File::open(src)
            .await
            .map_err(|e| io_error("opening", src, &e))?;
        let mut completed: Vec<(u32, String)> = Vec::with_capacity(digest.parts.len());
        for (index, part_sha256) in digest.parts.iter().enumerate() {
            let part_number = u32::try_from(index + 1).map_err(|_| changed())?;
            let mut buffer = Vec::with_capacity(part_capacity);
            (&mut file)
                .take(digest.part_size)
                .read_to_end(&mut buffer)
                .await
                .map_err(|e| io_error("reading", src, &e))?;
            let expected = digest.part_len(index);
            if u64::try_from(buffer.len()).ok() != Some(expected) {
                return Err(changed());
            }
            let etag = self
                .upload_part(
                    key,
                    upload_id,
                    part_number,
                    Bytes::from(buffer),
                    part_sha256,
                )
                .await?;
            completed.push((part_number, etag));
        }
        let mut trailing = [0u8; 1];
        if file
            .read(&mut trailing)
            .await
            .map_err(|e| io_error("reading", src, &e))?
            != 0
        {
            return Err(changed());
        }
        self.complete_multipart(key, upload_id, &completed, digest)
            .await
    }

    async fn upload_part(
        &self,
        key: &str,
        upload_id: &str,
        part_number: u32,
        body: Bytes,
        part_sha256: &str,
    ) -> Result<String, BlobError> {
        let query = [
            ("partNumber".to_string(), part_number.to_string()),
            ("uploadId".to_string(), upload_id.to_string()),
        ];
        let response = self
            .send(
                &Method::PUT,
                &self.object_path(key),
                &query,
                body,
                Some(part_sha256),
                None,
            )
            .await?;
        let response = expect_success(response, "UploadPart").await?;
        let etag = response
            .headers()
            .get(ETAG)
            .and_then(|value| value.to_str().ok())
            .map(str::trim)
            .filter(|etag| !etag.is_empty())
            .map(str::to_string);
        let status = response.status();
        discard(response).await;
        etag.ok_or_else(|| BlobError::S3 {
            status: status.as_u16(),
            message: format!("UploadPart {part_number}: response has no ETag"),
        })
    }

    /// `CompleteMultipartUpload`. S3 can answer `200 OK` and still report a failure in an
    /// `<Error>` document; `InternalError` / `SlowDown` there are retried like a `5xx`. A retry
    /// whose predecessor actually completed sees `NoSuchUpload`: the object then already exists
    /// at its content address, which `HEAD` confirms.
    async fn complete_multipart(
        &self,
        key: &str,
        upload_id: &str,
        parts: &[(u32, String)],
        digest: &FileDigest,
    ) -> Result<(), BlobError> {
        let mut xml = String::from(
            "<CompleteMultipartUpload xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">",
        );
        for (part_number, etag) in parts {
            xml.push_str("<Part><PartNumber>");
            xml.push_str(&part_number.to_string());
            xml.push_str("</PartNumber><ETag>");
            xml.push_str(&xml_escape(etag));
            xml.push_str("</ETag></Part>");
        }
        xml.push_str("</CompleteMultipartUpload>");
        let body = Bytes::from(xml);
        let query = [("uploadId".to_string(), upload_id.to_string())];
        let mut attempt: u32 = 0;
        loop {
            let response = self
                .send(
                    &Method::POST,
                    &self.object_path(key),
                    &query,
                    body.clone(),
                    None,
                    Some("application/xml"),
                )
                .await?;
            let status = response.status();
            let reply = read_body(response, XML_BODY_LIMIT).await?;
            let error = S3ErrorBody::parse(&reply);
            if status.is_success() {
                match error {
                    None => return Ok(()),
                    Some(error) if error.is_retryable() && attempt + 1 < self.retry.attempts => {
                        tokio::time::sleep(self.retry.delay(attempt)).await;
                        attempt += 1;
                        continue;
                    }
                    Some(_) => return Err(s3_error(status, &reply, "CompleteMultipartUpload")),
                }
            }
            if error.is_some_and(|error| error.code == "NoSuchUpload")
                && self
                    .head(&digest.sha256)
                    .await?
                    .is_some_and(|meta| meta.size_bytes == digest.size_bytes)
            {
                return Ok(());
            }
            return Err(s3_error(status, &reply, "CompleteMultipartUpload"));
        }
    }

    /// Best-effort `AbortMultipartUpload`: the caller reports the original error; a failed abort
    /// leaves an orphaned upload for the bucket's lifecycle rules to reap.
    async fn abort_multipart(&self, key: &str, upload_id: &str) {
        let query = [("uploadId".to_string(), upload_id.to_string())];
        if let Ok(response) = self
            .send(
                &Method::DELETE,
                &self.object_path(key),
                &query,
                Bytes::new(),
                None,
                None,
            )
            .await
        {
            discard(response).await;
        }
    }

    /// Every canonical content-addressed blob under `[<prefix>/]blobs/sha256/`, via paginated
    /// `ListObjectsV2`, sorted by hash. Keys that are not canonical object keys are skipped.
    pub async fn list_blobs(&self) -> Result<Vec<StoredBlob>, BlobError> {
        let prefix = blob_key_prefix(&self.config.prefix);
        let mut token: Option<String> = None;
        let mut blobs = Vec::new();
        loop {
            let mut query = vec![
                ("list-type".to_string(), "2".to_string()),
                ("prefix".to_string(), prefix.clone()),
            ];
            if let Some(token) = &token {
                query.push(("continuation-token".to_string(), token.clone()));
            }
            let response = self
                .send(
                    &Method::GET,
                    &self.bucket_path(),
                    &query,
                    Bytes::new(),
                    None,
                    None,
                )
                .await?;
            let response = expect_success(response, "ListObjectsV2").await?;
            let status = response.status();
            let body = read_body(response, LIST_BODY_LIMIT).await?;
            if S3ErrorBody::parse(&body).is_some() {
                return Err(s3_error(status, &body, "ListObjectsV2"));
            }
            let text = String::from_utf8_lossy(&body);
            for contents in xml_elements(&text, "Contents") {
                if let Some(blob) = self.listed_blob(contents) {
                    blobs.push(blob);
                }
            }
            if xml_tag(&text, "IsTruncated").as_deref() != Some("true") {
                break;
            }
            let next = xml_tag(&text, "NextContinuationToken")
                .filter(|next| !next.is_empty())
                .ok_or_else(|| BlobError::S3 {
                    status: status.as_u16(),
                    message: "ListObjectsV2: truncated page without <NextContinuationToken>".into(),
                })?;
            if token.as_deref() == Some(next.as_str()) {
                return Err(BlobError::S3 {
                    status: status.as_u16(),
                    message: "ListObjectsV2: continuation token did not advance".into(),
                });
            }
            token = Some(next);
        }
        blobs.sort_by(|a, b| a.sha256.cmp(&b.sha256));
        blobs.dedup_by(|a, b| a.sha256 == b.sha256);
        Ok(blobs)
    }

    /// One `<Contents>` entry as a [`StoredBlob`], when its key is a canonical blob key.
    fn listed_blob(&self, contents: &str) -> Option<StoredBlob> {
        let key = xml_tag(contents, "Key")?;
        let sha256 = key.rsplit('/').next()?;
        if object_key(&self.config.prefix, sha256).ok()? != key {
            return None;
        }
        Some(StoredBlob {
            sha256: sha256.to_string(),
            size_bytes: xml_tag(contents, "Size")?.parse().ok()?,
            modified_unix_secs: xml_tag(contents, "LastModified")
                .and_then(|text| parse_iso8601_utc(&text))
                .unwrap_or(0),
        })
    }

    /// Sign and send one request, retrying transient failures (connection errors, `429`, `5xx`)
    /// with bounded exponential backoff unless the request is not idempotent
    /// (`CreateMultipartUpload`, `POST ?uploads`). Returns once response headers arrive; the last
    /// attempt's response is returned as-is so the caller reports its error. `rel_path` is raw
    /// (unencoded) and relative to the endpoint base path; `payload_sha256` defaults to the SHA-256
    /// of `body`.
    async fn send(
        &self,
        method: &Method,
        rel_path: &str,
        query: &[(String, String)],
        body: Bytes,
        payload_sha256: Option<&str>,
        content_type: Option<&str>,
    ) -> Result<Response<PooledBody>, BlobError> {
        let payload_hash = payload_sha256.map_or_else(|| sigv4::sha256_hex(&body), str::to_string);
        let idempotent =
            !(*method == Method::POST && query.iter().any(|(name, _)| name == "uploads"));
        let mut attempt: u32 = 0;
        loop {
            let outcome = self
                .send_once(
                    method,
                    rel_path,
                    query,
                    body.clone(),
                    &payload_hash,
                    content_type,
                )
                .await;
            let transient = match &outcome {
                Ok(response) => is_transient_status(response.status()),
                Err(error) => matches!(error, BlobError::Io(_)),
            };
            if !transient || !idempotent || attempt + 1 >= self.retry.attempts {
                return outcome;
            }
            if let Ok(response) = outcome {
                discard(response).await;
            }
            tokio::time::sleep(self.retry.delay(attempt)).await;
            attempt += 1;
        }
    }

    /// One signed exchange on a pooled (or freshly opened) connection.
    async fn send_once(
        &self,
        method: &Method,
        rel_path: &str,
        query: &[(String, String)],
        body: Bytes,
        payload_hash: &str,
        content_type: Option<&str>,
    ) -> Result<Response<PooledBody>, BlobError> {
        let raw_path = self.endpoint.path_for(rel_path);
        let signed = sigv4::sign_request(
            method.as_str(),
            &self.endpoint.authority,
            &raw_path,
            query,
            payload_hash,
            &self.config.access_key,
            &self.config.secret_key,
            &self.config.region,
            now_unix_secs(),
        );
        let mut uri = sigv4::canonical_uri(&raw_path);
        let canonical_query = sigv4::canonical_query_string(query);
        if !canonical_query.is_empty() {
            uri.push('?');
            uri.push_str(&canonical_query);
        }
        let mut builder = Request::builder()
            .method(method.clone())
            .uri(uri.as_str())
            .header(HOST, self.endpoint.authority.as_str())
            .header("x-amz-date", signed.amz_date.as_str())
            .header("x-amz-content-sha256", signed.payload_hash.as_str())
            .header(AUTHORIZATION, signed.authorization.as_str());
        if *method == Method::PUT || *method == Method::POST {
            builder = builder.header(CONTENT_LENGTH, body.len());
        }
        if let Some(content_type) = content_type {
            builder = builder.header(CONTENT_TYPE, content_type);
        }
        let request = builder
            .body(Full::new(body))
            .map_err(|e| BlobError::Io(format!("building {method} {uri}: {e}")))?;
        let (mut sender, reused) = match self.pool.checkout().await {
            Some(sender) => (sender, true),
            None => (self.connect().await?, false),
        };
        let sent = tokio::time::timeout(RESPONSE_TIMEOUT, sender.send_request(request)).await;
        let response = match sent {
            Ok(Ok(response)) => response,
            Ok(Err(e)) => {
                if reused {
                    // The peer closed an idle keep-alive connection; its siblings are suspect too.
                    self.pool.clear();
                }
                return Err(BlobError::Io(format!("{method} {uri}: {e}")));
            }
            Err(_) => {
                return Err(BlobError::Io(format!(
                    "{method} {uri}: timed out waiting for a response"
                )));
            }
        };
        let (parts, incoming) = response.into_parts();
        let body = PooledBody::new(incoming, sender, Arc::clone(&self.pool));
        Ok(Response::from_parts(parts, body))
    }

    /// Open one HTTP/1.1 connection (TLS-wrapped for `https://` endpoints).
    async fn connect(&self) -> Result<Sender, BlobError> {
        let endpoint = &self.endpoint;
        let tcp = tokio::time::timeout(
            CONNECT_TIMEOUT,
            TcpStream::connect((endpoint.host.as_str(), endpoint.port)),
        )
        .await
        .map_err(|_| BlobError::Io(format!("connect {}: timed out", endpoint.authority)))?
        .map_err(|e| BlobError::Io(format!("connect {}: {e}", endpoint.authority)))?;
        self.pool.opened.fetch_add(1, Ordering::Relaxed);
        // Nagle only adds latency to small signed requests; failure is harmless.
        let _nodelay = tcp.set_nodelay(true);
        let Some(config) = &self.tls else {
            return handshake(tcp).await;
        };
        let server_name = ServerName::try_from(endpoint.host.clone()).map_err(|e| {
            BlobError::Config(format!("invalid TLS server name `{}`: {e}", endpoint.host))
        })?;
        let stream = TlsConnector::from(Arc::clone(config))
            .connect(server_name, tcp)
            .await
            .map_err(|e| {
                BlobError::Io(format!("TLS handshake with {}: {e}", endpoint.authority))
            })?;
        handshake(stream).await
    }
}

/// Read size used while hashing and streaming local files (64 KiB).
const HASH_CHUNK_BYTES: usize = 64 * 1024;

/// S3's limit on parts per multipart upload.
const MAX_MULTIPART_PARTS: u64 = 10_000;

/// Cap on an error response body read for diagnostics.
const ERROR_BODY_LIMIT: usize = 64 * 1024;

/// Cap on an XML response body (`InitiateMultipartUploadResult`, `CompleteMultipartUploadResult`).
const XML_BODY_LIMIT: usize = 1024 * 1024;

/// Cap on one `ListObjectsV2` page (1,000 keys of at most 1 KiB each, plus markup).
const LIST_BODY_LIMIT: usize = 4 * 1024 * 1024;

/// Most idle keep-alive connections kept per store.
const POOL_MAX_IDLE: usize = 8;

/// Upper bound on waiting for a pooled idle connection to report ready.
const POOL_READY_TIMEOUT: Duration = Duration::from_secs(5);

/// Upper bound on establishing a TCP connection to the object store.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

/// Upper bound on waiting for response headers, and on each idle gap while streaming a body.
const RESPONSE_TIMEOUT: Duration = Duration::from_mins(5);

/// Environment variable naming a PEM CA bundle for `https://` endpoints (checked before
/// `SSL_CERT_FILE`, the well-known system bundle paths and the OS trust store).
pub const CA_BUNDLE_ENV: &str = "SACE_S3_CA_PEM";

/// Well-known system CA bundle paths (Linux distributions, BSDs, Homebrew): the last fallback,
/// read only when the OS trust store ([`native_ca_certs`]) yields no certificate (e.g. a minimal
/// container whose `ca-certificates` lives at a path `openssl-probe` does not know).
const SYSTEM_CA_BUNDLES: &[&str] = &[
    "/etc/ssl/certs/ca-certificates.crt",
    "/etc/pki/tls/certs/ca-bundle.crt",
    "/etc/ssl/ca-bundle.pem",
    "/etc/ssl/cert.pem",
    "/opt/homebrew/etc/openssl@3/cert.pem",
    "/usr/local/etc/openssl@3/cert.pem",
];

/// Uniquifier for download temp files within this process.
static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[expect(
    clippy::disallowed_methods,
    reason = "SigV4 signs the real wall-clock time (S3 rejects requests skewed by more than 15 \
              minutes); the value only stamps request signatures and never feeds engine state"
)]
fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

fn io_error(action: &str, path: &Path, err: &std::io::Error) -> BlobError {
    BlobError::Io(format!("{action} {}: {err}", path.display()))
}

/// Bucket names: non-empty, at most 255 bytes of `[A-Za-z0-9._-]` (path-style safe).
fn validate_bucket(bucket: &str) -> Result<(), BlobError> {
    let valid = !bucket.is_empty()
        && bucket.len() <= 255
        && bucket
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_'));
    if valid {
        Ok(())
    } else {
        Err(BlobError::Config(format!(
            "invalid S3 bucket name `{bucket}`"
        )))
    }
}

/// Object keys: 1..=1024 bytes, relative, no empty / `.` / `..` segments, no control characters.
fn validate_object_key(key: &str) -> Result<(), BlobError> {
    let invalid = key.is_empty()
        || key.len() > 1024
        || key
            .split('/')
            .any(|segment| segment.is_empty() || segment == "." || segment == "..")
        || key.chars().any(char::is_control);
    if invalid {
        Err(BlobError::InvalidKey(key.chars().take(80).collect()))
    } else {
        Ok(())
    }
}

/// Part size for a multipart upload of `size_bytes`: 5 MiB, grown so the part count stays within
/// S3's 10,000-part limit.
fn multipart_part_size(size_bytes: u64) -> u64 {
    let min_part = u64::try_from(DEFAULT_STREAM_CHUNK_BYTES).unwrap_or(u64::MAX);
    min_part.max(size_bytes.div_ceil(MAX_MULTIPART_PARTS))
}

/// Content address of a file plus the SHA-256 of each multipart part, from one read pass.
#[derive(Debug, Clone, PartialEq, Eq)]
struct FileDigest {
    sha256: String,
    size_bytes: u64,
    part_size: u64,
    /// Hex SHA-256 of each `part_size` slice (the last one may be shorter).
    parts: Vec<String>,
}

impl FileDigest {
    /// Length of part `index` (every part is `part_size` bytes except a shorter last one).
    fn part_len(&self, index: usize) -> u64 {
        let start = u64::try_from(index)
            .unwrap_or(u64::MAX)
            .saturating_mul(self.part_size);
        self.size_bytes.saturating_sub(start).min(self.part_size)
    }
}

/// One streaming pass over `src` in 64 KiB reads computing the whole-file SHA-256 and the SHA-256
/// of every [`multipart_part_size`] part (sized from the file's length when the pass starts; a
/// file whose length changes during the pass is refused).
async fn digest_parts(src: &Path) -> Result<FileDigest, BlobError> {
    let mut file = tokio::fs::File::open(src)
        .await
        .map_err(|e| io_error("opening", src, &e))?;
    let expected_len = file
        .metadata()
        .await
        .map_err(|e| io_error("inspecting", src, &e))?
        .len();
    let part_size = multipart_part_size(expected_len);
    let mut whole = Sha256::new();
    let mut part = Sha256::new();
    let mut part_filled: u64 = 0;
    let mut parts = Vec::new();
    let mut chunk = vec![0u8; HASH_CHUNK_BYTES];
    let mut size_bytes: u64 = 0;
    loop {
        let read = file
            .read(&mut chunk)
            .await
            .map_err(|e| io_error("reading", src, &e))?;
        if read == 0 {
            break;
        }
        let mut data = &chunk[..read];
        whole.update(data);
        size_bytes = size_bytes.saturating_add(u64::try_from(read).unwrap_or(u64::MAX));
        while !data.is_empty() {
            let room = usize::try_from(part_size - part_filled).unwrap_or(usize::MAX);
            let (now, rest) = data.split_at(room.min(data.len()));
            part.update(now);
            part_filled += u64::try_from(now.len()).unwrap_or(u64::MAX);
            data = rest;
            if part_filled == part_size {
                parts.push(sigv4::hex_encode(
                    std::mem::take(&mut part).finalize().as_slice(),
                ));
                part_filled = 0;
            }
        }
    }
    if part_filled > 0 {
        parts.push(sigv4::hex_encode(part.finalize().as_slice()));
    }
    if size_bytes != expected_len
        || u64::try_from(parts.len()).unwrap_or(u64::MAX) > MAX_MULTIPART_PARTS
    {
        return Err(BlobError::Io(format!(
            "{} changed while it was being hashed",
            src.display()
        )));
    }
    Ok(FileDigest {
        sha256: sigv4::hex_encode(whole.finalize().as_slice()),
        size_bytes,
        part_size,
        parts,
    })
}

/// Hidden, process-unique temp file name in the same directory as `dest` (so the final rename is
/// atomic on one filesystem).
fn temp_path_beside(dest: &Path) -> PathBuf {
    let name = dest.file_name().map_or_else(
        || "blob".to_string(),
        |name| name.to_string_lossy().into_owned(),
    );
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    dest.with_file_name(format!(".{name}.sace-tmp-{}-{seq}", std::process::id()))
}

/// Stream a response body into `temp` while hashing; fails with [`BlobError::Corrupt`] when the
/// SHA-256 of the received bytes differs from `sha256`.
async fn stream_to_file(mut body: PooledBody, temp: &Path, sha256: &str) -> Result<u64, BlobError> {
    let mut file = tokio::fs::File::create(temp)
        .await
        .map_err(|e| io_error("creating", temp, &e))?;
    let mut hasher = Sha256::new();
    let mut written: u64 = 0;
    loop {
        let next = tokio::time::timeout(RESPONSE_TIMEOUT, body.frame())
            .await
            .map_err(|_| BlobError::Io(format!("GetObject {sha256}: response body stalled")))?;
        let Some(frame) = next else {
            break;
        };
        let frame = frame.map_err(|e| BlobError::Io(format!("GetObject {sha256}: {e}")))?;
        if let Ok(data) = frame.into_data() {
            hasher.update(&data);
            file.write_all(&data)
                .await
                .map_err(|e| io_error("writing", temp, &e))?;
            written = written.saturating_add(u64::try_from(data.len()).unwrap_or(u64::MAX));
        }
    }
    file.flush()
        .await
        .map_err(|e| io_error("flushing", temp, &e))?;
    file.sync_all()
        .await
        .map_err(|e| io_error("syncing", temp, &e))?;
    drop(file);
    let actual = sigv4::hex_encode(hasher.finalize().as_slice());
    if actual != sha256 {
        return Err(BlobError::Corrupt {
            expected: sha256.to_string(),
            actual,
        });
    }
    Ok(written)
}

/// HTTP/1.1 client handshake over `stream`; the connection is driven by a spawned task that ends
/// once every [`Sender`] for it is dropped (or the peer closes it).
async fn handshake<S>(stream: S) -> Result<Sender, BlobError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .map_err(|e| BlobError::Io(format!("HTTP handshake: {e}")))?;
    tokio::spawn(async move {
        // Connection errors surface on the request / body futures; nothing to report here.
        let _closed = connection.await;
    });
    Ok(sender)
}

/// Bounded pool of idle keep-alive connections. A connection enters it only after its response
/// body reached its end ([`PooledBody`]); a body dropped early takes its connection with it.
#[derive(Debug, Default)]
struct ConnectionPool {
    idle: Mutex<Vec<Sender>>,
    /// Connections opened over the pool's lifetime (observability and tests).
    opened: AtomicU64,
}

impl ConnectionPool {
    fn idle(&self) -> std::sync::MutexGuard<'_, Vec<Sender>> {
        // A panic while holding the lock cannot leave the Vec inconsistent: keep using it.
        self.idle.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Most recently released idle connection that is still open and ready for a request.
    async fn checkout(&self) -> Option<Sender> {
        loop {
            let mut sender = self.idle().pop()?;
            if sender.is_closed() {
                continue;
            }
            if matches!(
                tokio::time::timeout(POOL_READY_TIMEOUT, sender.ready()).await,
                Ok(Ok(()))
            ) {
                return Some(sender);
            }
        }
    }

    fn release(&self, sender: Sender) {
        if sender.is_closed() {
            return;
        }
        let mut idle = self.idle();
        if idle.len() < POOL_MAX_IDLE {
            idle.push(sender);
        }
    }

    fn clear(&self) {
        self.idle().clear();
    }
}

/// Response body that hands its connection back to the [`ConnectionPool`] once read to the end.
#[derive(Debug)]
struct PooledBody {
    inner: Incoming,
    connection: Option<(Sender, Arc<ConnectionPool>)>,
}

impl PooledBody {
    fn new(inner: Incoming, sender: Sender, pool: Arc<ConnectionPool>) -> Self {
        let mut body = Self {
            inner,
            connection: Some((sender, pool)),
        };
        // Bodiless replies (`HEAD`, `204`, `Content-Length: 0`) free the connection at once.
        if body.inner.is_end_stream() {
            body.release();
        }
        body
    }

    fn release(&mut self) {
        if let Some((sender, pool)) = self.connection.take() {
            pool.release(sender);
        }
    }
}

impl Body for PooledBody {
    type Data = Bytes;
    type Error = hyper::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, hyper::Error>>> {
        let polled = Pin::new(&mut self.inner).poll_frame(cx);
        match &polled {
            Poll::Ready(None) => self.release(),
            // A broken body leaves the connection in an unknown state: never reuse it.
            Poll::Ready(Some(Err(_))) => self.connection = None,
            Poll::Ready(Some(Ok(_))) | Poll::Pending => {}
        }
        polled
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

/// Bounded exponential backoff for transient failures.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RetryPolicy {
    /// Total attempts per request (first try included).
    attempts: u32,
    base_delay: Duration,
    max_delay: Duration,
}

impl RetryPolicy {
    const DEFAULT: Self = Self {
        attempts: 4,
        base_delay: Duration::from_millis(100),
        max_delay: Duration::from_secs(2),
    };

    /// Sleep before retry number `attempt + 1`: `base_delay * 2^attempt`, capped at `max_delay`.
    fn delay(&self, attempt: u32) -> Duration {
        self.base_delay
            .saturating_mul(1_u32.checked_shl(attempt).unwrap_or(u32::MAX))
            .min(self.max_delay)
    }
}

/// `429 Too Many Requests` and `5xx` server failures are worth retrying.
fn is_transient_status(status: StatusCode) -> bool {
    status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error()
}

/// S3's structured error document `<Error><Code>..</Code><Message>..</Message>..</Error>`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct S3ErrorBody {
    code: String,
    message: String,
    request_id: Option<String>,
    resource: Option<String>,
}

impl S3ErrorBody {
    /// Parse `body` only when its ROOT element is `<Error>` (after an optional BOM, whitespace and
    /// `<?xml ..?>` prolog), so a success document that merely mentions `<Error>` inside an
    /// element value is never mistaken for a failure.
    fn parse(body: &[u8]) -> Option<Self> {
        let text = std::str::from_utf8(body).ok()?;
        let mut rest = text.trim_start_matches('\u{feff}').trim_start();
        if let Some(prolog) = rest.strip_prefix("<?xml") {
            rest = prolog.get(prolog.find("?>")? + 2..)?.trim_start();
        }
        let inner = if let Some(inner) = rest.strip_prefix("<Error>") {
            inner
        } else {
            let attrs = rest.strip_prefix("<Error ")?;
            attrs.get(attrs.find('>')? + 1..)?
        };
        let inner = inner.get(..inner.rfind("</Error>")?)?;
        Some(Self {
            code: xml_tag(inner, "Code").unwrap_or_default(),
            message: xml_tag(inner, "Message").unwrap_or_default(),
            request_id: xml_tag(inner, "RequestId").filter(|id| !id.is_empty()),
            resource: xml_tag(inner, "Resource").filter(|resource| !resource.is_empty()),
        })
    }

    /// Codes AWS documents as transient (retry with backoff).
    fn is_retryable(&self) -> bool {
        matches!(
            self.code.as_str(),
            "InternalError" | "SlowDown" | "ServiceUnavailable" | "RequestTimeout"
        )
    }

    fn describe(&self) -> String {
        let mut detail = match (self.code.is_empty(), self.message.is_empty()) {
            (false, false) => format!("{}: {}", self.code, self.message),
            (false, true) => self.code.clone(),
            (true, false) => self.message.clone(),
            (true, true) => "unspecified error".to_string(),
        };
        if let Some(resource) = &self.resource {
            detail = format!("{detail} (resource {resource})");
        }
        if let Some(request_id) = &self.request_id {
            detail = format!("{detail} (request id {request_id})");
        }
        detail
    }
}

async fn read_body<B>(response: Response<B>, limit: usize) -> Result<Bytes, BlobError>
where
    B: Body<Data = Bytes>,
    B::Error: std::error::Error + Send + Sync + 'static,
{
    Limited::new(response.into_body(), limit)
        .collect()
        .await
        .map(http_body_util::Collected::to_bytes)
        .map_err(|e| BlobError::Io(format!("reading S3 response body: {e}")))
}

/// Read and drop a (small) response body so its connection can return to the pool.
async fn discard(response: Response<PooledBody>) {
    let _drained = read_body(response, ERROR_BODY_LIMIT).await;
}

/// Pass a 2xx response through; turn anything else into [`BlobError::S3`].
async fn expect_success(
    response: Response<PooledBody>,
    operation: &str,
) -> Result<Response<PooledBody>, BlobError> {
    if response.status().is_success() {
        Ok(response)
    } else {
        Err(into_s3_error(response, operation).await)
    }
}

async fn into_s3_error(response: Response<PooledBody>, operation: &str) -> BlobError {
    let status = response.status();
    let body = read_body(response, ERROR_BODY_LIMIT)
        .await
        .unwrap_or_default();
    s3_error(status, &body, operation)
}

/// [`BlobError::S3`] from a status and an (optional) S3 XML `<Error>` body; a body that is not an
/// S3 error document is quoted (truncated) instead.
fn s3_error(status: StatusCode, body: &[u8], operation: &str) -> BlobError {
    let detail = S3ErrorBody::parse(body).map_or_else(
        || {
            let text = String::from_utf8_lossy(body);
            let trimmed = text.trim();
            if trimmed.is_empty() {
                status
                    .canonical_reason()
                    .unwrap_or("request failed")
                    .to_string()
            } else {
                trimmed.chars().take(512).collect()
            }
        },
        |error| error.describe(),
    );
    BlobError::S3 {
        status: status.as_u16(),
        message: format!("{operation}: {detail}"),
    }
}

/// Bodies of every top-level `<tag>...</tag>` element in `xml`, in order.
fn xml_elements<'a>(xml: &'a str, tag: &str) -> Vec<&'a str> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let mut found = Vec::new();
    let mut rest = xml;
    while let Some(start) = rest.find(&open) {
        let after = &rest[start + open.len()..];
        let Some(len) = after.find(&close) else {
            break;
        };
        found.push(&after[..len]);
        rest = &after[len + close.len()..];
    }
    found
}

/// `[<prefix>/]blobs/sha256/`: the key prefix every canonical [`object_key`] starts with.
fn blob_key_prefix(prefix: &str) -> String {
    let trimmed = prefix.trim_matches('/');
    if trimmed.is_empty() {
        "blobs/sha256/".to_string()
    } else {
        format!("{trimmed}/blobs/sha256/")
    }
}

/// Unix seconds of an S3 `LastModified` timestamp `YYYY-MM-DDTHH:MM:SS[.fff]Z` (UTC only).
fn parse_iso8601_utc(text: &str) -> Option<u64> {
    let text = text.trim().strip_suffix('Z')?;
    let (date, time) = text.split_once('T')?;
    let mut date_parts = date.splitn(3, '-');
    let year: i64 = date_parts.next()?.parse().ok()?;
    let month: i64 = date_parts.next()?.parse().ok()?;
    let day: i64 = date_parts.next()?.parse().ok()?;
    let time = time.split_once('.').map_or(time, |(whole, fraction)| {
        if fraction.bytes().all(|b| b.is_ascii_digit()) {
            whole
        } else {
            ""
        }
    });
    let mut time_parts = time.splitn(3, ':');
    let hour: i64 = time_parts.next()?.parse().ok()?;
    let minute: i64 = time_parts.next()?.parse().ok()?;
    let second: i64 = time_parts.next()?.parse().ok()?;
    let valid = (1..=12).contains(&month)
        && (1..=31).contains(&day)
        && (0..24).contains(&hour)
        && (0..60).contains(&minute)
        && (0..=60).contains(&second);
    if !valid {
        return None;
    }
    // Howard Hinnant's days-from-civil (proleptic Gregorian).
    let shifted = if month <= 2 { year - 1 } else { year };
    let era = shifted.div_euclid(400);
    let year_of_era = shifted - era * 400;
    let month_index = (month + 9) % 12;
    let day_of_year = (153 * month_index + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    let days = era * 146_097 + day_of_era - 719_468;
    u64::try_from(days * 86_400 + hour * 3_600 + minute * 60 + second).ok()
}

/// Text of the first `<tag>...</tag>` element in `xml` (unescaped, trimmed).
fn xml_tag(xml: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = xml.find(&open)? + open.len();
    let len = xml.get(start..)?.find(&close)?;
    xml.get(start..start + len)
        .map(|text| xml_unescape(text.trim()))
}

fn xml_unescape(text: &str) -> String {
    text.replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

/// Escape XML text content (quotes stay literal: `ETag` values are sent as `"..."` like the AWS
/// SDKs do).
fn xml_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// rustls client config (`ring`, HTTP/1.1 ALPN) trusting the CA roots from [`load_ca_roots`].
fn tls_client_config() -> Result<Arc<rustls::ClientConfig>, BlobError> {
    let roots = load_ca_roots(
        &|var| std::env::var_os(var),
        SYSTEM_CA_BUNDLES,
        &native_ca_certs,
    )?;
    let mut config = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .map_err(|e| BlobError::Config(format!("TLS configuration: {e}")))?
    .with_root_certificates(roots)
    .with_no_client_auth();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(Arc::new(config))
}

/// The OS trust store: what [`native_ca_certs`] reads.
type NativeCerts<'a> = dyn Fn() -> Result<Vec<CertificateDer<'static>>, String> + 'a;

/// Trust roots for `https://` endpoints, in precedence order: `SACE_S3_CA_PEM`, else
/// `SSL_CERT_FILE` (an explicitly set variable must load), else the OS trust store read by
/// `native` ([`native_ca_certs`]), else the first readable PEM bundle in `bundles`. Never
/// disables verification. The OS store comes before the well-known bundles because only it
/// applies per-certificate trust settings: on macOS `/etc/ssl/cert.pem` is a static root copy that
/// still holds a root an administrator marked *Never Trust* (#244). The sources are injected
/// (`env` looks up a variable) so precedence and errors are testable without touching the
/// process environment or the host's trust store.
fn load_ca_roots(
    env: &dyn Fn(&str) -> Option<std::ffi::OsString>,
    bundles: &[&str],
    native: &NativeCerts<'_>,
) -> Result<rustls::RootCertStore, BlobError> {
    for var in [CA_BUNDLE_ENV, "SSL_CERT_FILE"] {
        if let Some(value) = env(var).filter(|value| !value.is_empty()) {
            let path = PathBuf::from(value);
            return read_ca_bundle(&path)?.ok_or_else(|| {
                BlobError::Config(format!("{var}={} holds no PEM certificate", path.display()))
            });
        }
    }
    let native_detail = match native() {
        Ok(certs) => match roots_from_certs(certs) {
            Some(roots) => return Ok(roots),
            None => "it holds no usable certificate".to_string(),
        },
        Err(detail) => detail,
    };
    for candidate in bundles {
        if let Ok(Some(roots)) = read_ca_bundle(Path::new(candidate)) {
            return Ok(roots);
        }
    }
    Err(BlobError::Config(format!(
        "https:// S3 endpoints need CA roots: set {CA_BUNDLE_ENV} or SSL_CERT_FILE to a PEM \
         bundle (the OS trust store is unavailable: {native_detail}; and none of {} is readable)",
        bundles.join(", ")
    )))
}

/// `Ok(None)` when `path` is readable but holds no parsable certificate.
fn read_ca_bundle(path: &Path) -> Result<Option<rustls::RootCertStore>, BlobError> {
    let pem = std::fs::read(path)
        .map_err(|e| BlobError::Config(format!("cannot read CA bundle {}: {e}", path.display())))?;
    Ok(roots_from_pem(&pem))
}

/// Every parsable `CERTIFICATE` block of `pem` (LF or CRLF line endings; text between blocks is
/// ignored), each distinct DER added once. `None` when no certificate parses.
fn roots_from_pem(pem: &[u8]) -> Option<rustls::RootCertStore> {
    let mut reader = pem;
    roots_from_certs(rustls_pemfile::certs(&mut reader).filter_map(Result::ok))
}

/// A root store of `certs`, each distinct DER added once (a root present in two OS stores is
/// trusted once). `None` when no certificate parses.
fn roots_from_certs(
    certs: impl IntoIterator<Item = CertificateDer<'static>>,
) -> Option<rustls::RootCertStore> {
    let mut seen = std::collections::BTreeSet::new();
    let unique = certs
        .into_iter()
        .filter(|der| seen.insert(der.as_ref().to_vec()));
    let mut roots = rustls::RootCertStore::empty();
    let (added, _ignored) = roots.add_parsable_certificates(unique);
    (added > 0).then_some(roots)
}

/// The OS trust store through `rustls-native-certs`, in process, never by shelling out (#244):
/// macOS reads the keychains through `Security.framework` AND applies their trust settings (a
/// root an administrator or user marked *Never Trust* is excluded, which
/// the old shell-out keychain export ignored); Windows reads the `ROOT` system stores through
/// `CryptoAPI`; other Unix hosts read the `openssl-probe` bundle locations (and `SSL_CERT_DIR`).
/// `Err` says why it is unavailable.
fn native_ca_certs() -> Result<Vec<CertificateDer<'static>>, String> {
    let result = rustls_native_certs::load_native_certs();
    if !result.certs.is_empty() {
        return Ok(result.certs);
    }
    let detail = result
        .errors
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("; ");
    Err(if detail.is_empty() {
        "it holds no certificate".to_string()
    } else {
        detail
    })
}

#[cfg(test)]
mod tests {
    use super::{
        RetryPolicy, S3BlobStore, S3ErrorBody, digest_parts, load_ca_roots, multipart_part_size,
        native_ca_certs, parse_iso8601_utc, roots_from_pem, s3_error, validate_object_key,
    };
    use crate::blob_store::sigv4::{self, sign_request_at};
    use crate::blob_store::{BlobError, DEFAULT_STREAM_CHUNK_BYTES, S3Config, object_key};
    use axum::Router;
    use axum::body::{Body, to_bytes};
    use axum::extract::{ConnectInfo, DefaultBodyLimit, Request, State};
    use axum::response::Response;
    use http::header::{CONTENT_LENGTH, ETAG};
    use http::{HeaderMap, Method, StatusCode};
    use rustls::pki_types::CertificateDer;
    use std::cell::Cell;
    use std::collections::{BTreeMap, BTreeSet, VecDeque};
    use std::ffi::OsString;
    use std::fmt::Write as _;
    use std::net::SocketAddr;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    const ACCESS_KEY: &str = "AKTESTEXAMPLE";
    const SECRET_KEY: &str = "mock/secret+key-do-not-leak";
    const REGION: &str = "us-east-1";
    const BUCKET: &str = "sace-blobs";
    const PREFIX: &str = "tenant-a";
    const MIB: usize = 1024 * 1024;

    static DIR_SEQ: AtomicU64 = AtomicU64::new(0);

    /// The production policy's shape with millisecond sleeps.
    const FAST_RETRY: RetryPolicy = RetryPolicy {
        attempts: 4,
        base_delay: Duration::from_millis(1),
        max_delay: Duration::from_millis(4),
    };

    /// In-memory S3 that recomputes and enforces the `SigV4` signature of every request.
    #[derive(Default)]
    struct MockS3 {
        buckets: Mutex<BTreeSet<String>>,
        objects: Mutex<BTreeMap<String, Vec<u8>>>,
        uploads: Mutex<BTreeMap<String, BTreeMap<u32, Vec<u8>>>>,
        log: Mutex<Vec<String>>,
        next_upload: AtomicU64,
        /// Part number whose `UploadPart` fails with HTTP 500 (0 = never).
        fail_part: AtomicU32,
        /// Flip the first byte of every `GetObject` body.
        corrupt_gets: AtomicBool,
        /// Client sockets seen (one per TCP connection).
        peers: Mutex<BTreeSet<SocketAddr>>,
        /// Requests let through before `inject` starts answering.
        inject_skip: AtomicUsize,
        /// Canned `(status, S3 error code)` replies for the next requests (after `inject_skip`).
        inject: Mutex<VecDeque<(StatusCode, &'static str)>>,
        /// Answer the next `CompleteMultipartUpload` with `200 OK` + `<Error>InternalError`.
        complete_error_once: AtomicBool,
        /// Complete the next multipart upload but answer `500` (a reply lost in transit).
        complete_lose_reply_once: AtomicBool,
        /// `ListObjectsV2` page size (0 = S3's default of 1,000).
        list_page: AtomicUsize,
    }

    impl MockS3 {
        fn take_log(&self) -> Vec<String> {
            std::mem::take(&mut *self.log.lock().unwrap())
        }

        fn object(&self, key: &str) -> Option<Vec<u8>> {
            self.objects
                .lock()
                .unwrap()
                .get(&format!("{BUCKET}/{key}"))
                .cloned()
        }

        fn injected(&self) -> Option<Response> {
            if self
                .inject_skip
                .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1))
                .is_ok()
            {
                return None;
            }
            let (status, code) = self.inject.lock().unwrap().pop_front()?;
            Some(reply(status, xml_error(code, "injected")))
        }

        fn list_op(&self, query: &[(String, String)]) -> Response {
            let prefix = query_param(query, "prefix").unwrap_or_default();
            let after = query_param(query, "continuation-token");
            let page = match self.list_page.load(Ordering::Relaxed) {
                0 => 1000,
                n => n,
            };
            let objects = self.objects.lock().unwrap();
            let keys: Vec<(String, usize)> = objects
                .iter()
                .filter_map(|(key, data)| {
                    let key = key.strip_prefix(&format!("{BUCKET}/"))?;
                    let wanted = key.starts_with(&prefix)
                        && after.as_deref().is_none_or(|after| key > after);
                    wanted.then(|| (key.to_string(), data.len()))
                })
                .collect();
            let truncated = keys.len() > page;
            let shown = &keys[..keys.len().min(page)];
            let mut xml = format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<ListBucketResult><Name>{BUCKET}</Name>\
                 <Prefix>{prefix}</Prefix><KeyCount>{}</KeyCount><IsTruncated>{truncated}</IsTruncated>",
                shown.len()
            );
            if truncated {
                write!(
                    xml,
                    "<NextContinuationToken>{}</NextContinuationToken>",
                    shown.last().unwrap().0
                )
                .unwrap();
            }
            for (key, size) in shown {
                write!(
                    xml,
                    "<Contents><Key>{key}</Key><LastModified>2024-01-02T03:04:05.000Z</LastModified>\
                     <ETag>&quot;x&quot;</ETag><Size>{size}</Size><StorageClass>STANDARD</StorageClass></Contents>"
                )
                .unwrap();
            }
            xml.push_str("</ListBucketResult>");
            reply(StatusCode::OK, xml)
        }

        fn bucket_op(&self, method: &Method, bucket: &str) -> Response {
            let mut buckets = self.buckets.lock().unwrap();
            if *method == Method::HEAD {
                let status = if buckets.contains(bucket) {
                    StatusCode::OK
                } else {
                    StatusCode::NOT_FOUND
                };
                reply(status, Body::empty())
            } else if *method == Method::PUT {
                if buckets.insert(bucket.to_string()) {
                    reply(StatusCode::OK, Body::empty())
                } else {
                    reply(
                        StatusCode::CONFLICT,
                        xml_error("BucketAlreadyOwnedByYou", bucket),
                    )
                }
            } else {
                reply(StatusCode::METHOD_NOT_ALLOWED, Body::empty())
            }
        }

        fn object_op(
            &self,
            method: &Method,
            object: &str,
            query: &[(String, String)],
            body: Vec<u8>,
        ) -> Response {
            let upload_id = query_param(query, "uploadId");
            if *method == Method::POST && query_param(query, "uploads").is_some() {
                let id = format!(
                    "upload-{}",
                    self.next_upload.fetch_add(1, Ordering::Relaxed)
                );
                self.uploads
                    .lock()
                    .unwrap()
                    .insert(id.clone(), BTreeMap::new());
                return reply(
                    StatusCode::OK,
                    format!(
                        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<InitiateMultipartUploadResult>\
                         <Bucket>{BUCKET}</Bucket><Key>{object}</Key><UploadId>{id}</UploadId>\
                         </InitiateMultipartUploadResult>"
                    ),
                );
            }
            if let Some(id) = upload_id {
                return self.multipart_op(method, object, &id, query, body);
            }
            let mut objects = self.objects.lock().unwrap();
            if *method == Method::PUT {
                let etag = mock_etag(&body);
                objects.insert(object.to_string(), body);
                return with_etag(&etag);
            }
            if *method == Method::DELETE {
                objects.remove(object);
                return reply(StatusCode::NO_CONTENT, Body::empty());
            }
            let Some(mut stored) = objects.get(object).cloned() else {
                return reply(StatusCode::NOT_FOUND, xml_error("NoSuchKey", object));
            };
            if *method == Method::GET
                && self.corrupt_gets.load(Ordering::Relaxed)
                && let Some(first) = stored.first_mut()
            {
                *first ^= 0xff;
            }
            let len = stored.len();
            Response::builder()
                .status(StatusCode::OK)
                .header(CONTENT_LENGTH, len)
                .body(Body::from(stored))
                .unwrap()
        }

        fn multipart_op(
            &self,
            method: &Method,
            object: &str,
            id: &str,
            query: &[(String, String)],
            body: Vec<u8>,
        ) -> Response {
            let mut uploads = self.uploads.lock().unwrap();
            if *method == Method::DELETE {
                uploads.remove(id);
                return reply(StatusCode::NO_CONTENT, Body::empty());
            }
            let Some(parts) = uploads.get_mut(id) else {
                return reply(StatusCode::NOT_FOUND, xml_error("NoSuchUpload", id));
            };
            if *method == Method::PUT {
                let number: u32 = query_param(query, "partNumber").unwrap().parse().unwrap();
                if self.fail_part.load(Ordering::Relaxed) == number {
                    return reply(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        xml_error("InternalError", "injected part failure"),
                    );
                }
                let etag = mock_etag(&body);
                parts.insert(number, body);
                return with_etag(&etag);
            }
            // CompleteMultipartUpload: validate the part list exactly like S3 does.
            if self.complete_error_once.swap(false, Ordering::Relaxed) {
                return reply(
                    StatusCode::OK,
                    xml_error("InternalError", "We encountered an internal error"),
                );
            }
            let xml = String::from_utf8(body).unwrap();
            let listed: Vec<(u32, String)> = xml
                .split("<Part>")
                .skip(1)
                .map(|part| {
                    (
                        tag(part, "PartNumber").parse().unwrap(),
                        tag(part, "ETag").to_string(),
                    )
                })
                .collect();
            let expected: Vec<u32> = parts.keys().copied().collect();
            let numbers: Vec<u32> = listed.iter().map(|(number, _)| *number).collect();
            if listed.is_empty() || numbers != expected {
                return reply(StatusCode::BAD_REQUEST, xml_error("InvalidPart", &xml));
            }
            let mut assembled = Vec::new();
            for (index, (number, etag)) in listed.iter().enumerate() {
                let data = &parts[number];
                if *etag != mock_etag(data) {
                    return reply(StatusCode::BAD_REQUEST, xml_error("InvalidPart", etag));
                }
                if index + 1 < listed.len() && data.len() < DEFAULT_STREAM_CHUNK_BYTES {
                    return reply(
                        StatusCode::BAD_REQUEST,
                        xml_error("EntityTooSmall", "non-final part below 5 MiB"),
                    );
                }
                assembled.extend_from_slice(data);
            }
            uploads.remove(id);
            self.objects
                .lock()
                .unwrap()
                .insert(object.to_string(), assembled);
            if self.complete_lose_reply_once.swap(false, Ordering::Relaxed) {
                return reply(StatusCode::BAD_GATEWAY, Body::empty());
            }
            reply(
                StatusCode::OK,
                format!(
                    "<CompleteMultipartUploadResult><Key>{object}</Key>\
                     <ETag>\"multipart\"</ETag></CompleteMultipartUploadResult>"
                ),
            )
        }
    }

    async fn handle(State(mock): State<Arc<MockS3>>, request: Request) -> Response {
        let (parts, body) = request.into_parts();
        let body = to_bytes(body, usize::MAX).await.unwrap().to_vec();
        let path = parts.uri.path().to_string();
        let raw_query = parts.uri.query().unwrap_or_default().to_string();
        let query = parse_query(&raw_query);
        let line = if raw_query.is_empty() {
            format!("{} {path}", parts.method)
        } else {
            format!("{} {path}?{raw_query}", parts.method)
        };
        mock.log.lock().unwrap().push(line);
        if let Some(ConnectInfo(peer)) = parts.extensions.get::<ConnectInfo<SocketAddr>>() {
            mock.peers.lock().unwrap().insert(*peer);
        }
        if let Some(injected) = mock.injected() {
            return injected;
        }
        if let Err(why) = verify_signature(&parts.method, &parts.headers, &path, &query, &body) {
            return reply(
                StatusCode::FORBIDDEN,
                xml_error("SignatureDoesNotMatch", &why),
            );
        }
        let trimmed = path.trim_start_matches('/');
        let (bucket, key) = trimmed.split_once('/').unwrap_or((trimmed, ""));
        if key.is_empty() {
            if parts.method == Method::GET && query_param(&query, "list-type").is_some() {
                return mock.list_op(&query);
            }
            return mock.bucket_op(&parts.method, bucket);
        }
        if !mock.buckets.lock().unwrap().contains(bucket) {
            return reply(StatusCode::NOT_FOUND, xml_error("NoSuchBucket", bucket));
        }
        mock.object_op(&parts.method, &format!("{bucket}/{key}"), &query, body)
    }

    fn verify_signature(
        method: &Method,
        headers: &HeaderMap,
        path: &str,
        query: &[(String, String)],
        body: &[u8],
    ) -> Result<(), String> {
        let header = |name: &str| {
            headers
                .get(name)
                .and_then(|value| value.to_str().ok())
                .map(str::to_string)
                .ok_or_else(|| format!("missing {name} header"))
        };
        let host = header("host")?;
        let amz_date = header("x-amz-date")?;
        let payload_hash = header("x-amz-content-sha256")?;
        let authorization = header("authorization")?;
        if payload_hash != sigv4::sha256_hex(body) {
            return Err("x-amz-content-sha256 does not match the body".to_string());
        }
        let expected = sign_request_at(
            method.as_str(),
            &host,
            path,
            query,
            &payload_hash,
            ACCESS_KEY,
            SECRET_KEY,
            REGION,
            &amz_date,
        );
        if expected.authorization == authorization {
            Ok(())
        } else {
            Err(format!(
                "expected `{}`, got `{authorization}`",
                expected.authorization
            ))
        }
    }

    fn reply(status: StatusCode, body: impl Into<Body>) -> Response {
        Response::builder()
            .status(status)
            .body(body.into())
            .unwrap()
    }

    fn with_etag(etag: &str) -> Response {
        Response::builder()
            .status(StatusCode::OK)
            .header(ETAG, etag)
            .body(Body::empty())
            .unwrap()
    }

    fn mock_etag(data: &[u8]) -> String {
        format!("\"{}\"", &sigv4::sha256_hex(data)[..32])
    }

    fn xml_error(code: &str, message: &str) -> String {
        format!("<Error><Code>{code}</Code><Message>{message}</Message></Error>")
    }

    fn tag<'a>(xml: &'a str, name: &str) -> &'a str {
        let open = format!("<{name}>");
        let start = xml.find(&open).unwrap() + open.len();
        let end = start + xml[start..].find(&format!("</{name}>")).unwrap();
        &xml[start..end]
    }

    fn query_param(query: &[(String, String)], name: &str) -> Option<String> {
        query
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.clone())
    }

    fn percent_decode(text: &str) -> String {
        let mut out = Vec::with_capacity(text.len());
        let mut rest = text.as_bytes();
        while let Some((&first, tail)) = rest.split_first() {
            if first == b'%' && tail.len() >= 2 {
                let hex = std::str::from_utf8(&tail[..2]).unwrap();
                out.push(u8::from_str_radix(hex, 16).unwrap());
                rest = &tail[2..];
            } else {
                out.push(first);
                rest = tail;
            }
        }
        String::from_utf8(out).unwrap()
    }

    fn parse_query(raw: &str) -> Vec<(String, String)> {
        raw.split('&')
            .filter(|pair| !pair.is_empty())
            .map(|pair| {
                let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
                (percent_decode(key), percent_decode(value))
            })
            .collect()
    }

    async fn boot(mock: &Arc<MockS3>) -> String {
        let app = Router::new()
            .fallback(handle)
            .layer(DefaultBodyLimit::disable())
            .with_state(Arc::clone(mock));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });
        format!("http://{addr}")
    }

    fn config(endpoint: &str, create_bucket: bool) -> S3Config {
        S3Config {
            endpoint: endpoint.to_string(),
            public_endpoint: None,
            bucket: BUCKET.to_string(),
            region: REGION.to_string(),
            access_key: ACCESS_KEY.to_string(),
            secret_key: SECRET_KEY.to_string(),
            create_bucket,
            prefix: PREFIX.to_string(),
        }
    }

    /// Mock server + store with the bucket already created (log cleared).
    async fn ready_store() -> (Arc<MockS3>, S3BlobStore) {
        let mock = Arc::new(MockS3::default());
        let mut store = S3BlobStore::new(config(&boot(&mock).await, true)).unwrap();
        store.retry = FAST_RETRY;
        store.ensure_ready().await.unwrap();
        mock.take_log();
        (mock, store)
    }

    fn temp_dir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "sace-s3-test-{}-{}",
            std::process::id(),
            DIR_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Self-signed CA certificate PEM with a unique key (so two calls never share a DER).
    fn ca_pem(common_name: &str) -> String {
        let key = rcgen::KeyPair::generate().unwrap();
        let mut params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
        params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        params
            .distinguished_name
            .push(rcgen::DnType::CommonName, common_name);
        params.self_signed(&key).unwrap().pem()
    }

    /// Write `contents` to `name` in a fresh temp dir; the path as a `String` bundle entry.
    fn pem_file(name: &str, contents: &str) -> String {
        let path = temp_dir().join(name);
        std::fs::write(&path, contents).unwrap();
        path.to_string_lossy().into_owned()
    }

    fn config_error(result: Result<rustls::RootCertStore, BlobError>) -> String {
        match result {
            Err(BlobError::Config(message)) => message,
            Err(other) => panic!("expected a configuration error, got {other}"),
            Ok(roots) => panic!("expected an error, got {} roots", roots.len()),
        }
    }

    fn no_env(_var: &str) -> Option<OsString> {
        None
    }

    /// Native store reader that fails the test when consulted.
    fn native_unreachable() -> Result<Vec<CertificateDer<'static>>, String> {
        panic!("the OS trust store must not be consulted")
    }

    /// Native store reader that holds no certificate (e.g. a minimal container).
    fn native_empty() -> Result<Vec<CertificateDer<'static>>, String> {
        Err("it holds no certificate".to_string())
    }

    /// The DER certificates of a PEM text.
    fn ders(pem: &str) -> Vec<CertificateDer<'static>> {
        let mut reader = pem.as_bytes();
        rustls_pemfile::certs(&mut reader)
            .map(Result::unwrap)
            .collect()
    }

    #[test]
    fn explicit_ca_bundle_env_wins_over_ssl_cert_file_bundles_and_native() {
        let explicit = pem_file("explicit.pem", &ca_pem("explicit"));
        let ssl = pem_file("ssl.pem", &format!("{}{}", ca_pem("s1"), ca_pem("s2")));
        let bundle = pem_file(
            "bundle.pem",
            &format!("{}{}{}", ca_pem("b1"), ca_pem("b2"), ca_pem("b3")),
        );
        let env = |var: &str| match var {
            "SACE_S3_CA_PEM" => Some(OsString::from(&explicit)),
            "SSL_CERT_FILE" => Some(OsString::from(&ssl)),
            _ => None,
        };
        let roots = load_ca_roots(&env, &[bundle.as_str()], &native_unreachable).unwrap();
        assert_eq!(roots.len(), 1);
    }

    #[test]
    fn ssl_cert_file_applies_when_the_sace_variable_is_unset_or_empty() {
        let ssl = pem_file("ssl.pem", &format!("{}{}", ca_pem("s1"), ca_pem("s2")));
        for sace in [None, Some(OsString::new())] {
            let env = |var: &str| match var {
                "SACE_S3_CA_PEM" => sace.clone(),
                "SSL_CERT_FILE" => Some(OsString::from(&ssl)),
                _ => None,
            };
            let roots = load_ca_roots(&env, &[], &native_unreachable).unwrap();
            assert_eq!(roots.len(), 2);
        }
    }

    #[test]
    fn explicit_bundle_that_fails_to_load_is_an_error_not_a_fallback() {
        let good = pem_file("good.pem", &ca_pem("good"));
        let junk = pem_file("junk.pem", "not a certificate\n");
        let missing = temp_dir().join("missing.pem");
        let missing = missing.to_string_lossy().into_owned();
        for (path, expected) in [
            (&missing, "cannot read CA bundle"),
            (&junk, "holds no PEM certificate"),
        ] {
            let env = |var: &str| (var == "SACE_S3_CA_PEM").then(|| OsString::from(path));
            let message = config_error(load_ca_roots(&env, &[good.as_str()], &native_unreachable));
            assert!(message.contains(expected), "{message}");
        }
    }

    /// #244: the OS store (which applies per-certificate trust settings) wins over the static
    /// well-known bundles, so a macOS root marked *Never Trust* in the keychain is not
    /// re-trusted through `/etc/ssl/cert.pem`. Each distinct root is trusted once.
    #[test]
    fn the_native_store_wins_over_well_known_bundles_and_duplicates_are_trusted_once() {
        let bundle = pem_file(
            "bundle.pem",
            &format!("{}{}{}", ca_pem("b1"), ca_pem("b2"), ca_pem("b3")),
        );
        let shared = ca_pem("in both stores");
        let only_system = ca_pem("system store only");
        let native_pem = format!("{shared}{only_system}{shared}");
        let called = Cell::new(false);
        let native = || {
            called.set(true);
            Ok(ders(&native_pem))
        };
        let roots = load_ca_roots(&no_env, &[bundle.as_str()], &native).unwrap();
        assert!(called.get());
        assert_eq!(roots.len(), 2);
    }

    #[test]
    fn first_readable_well_known_bundle_is_the_fallback_without_a_native_store() {
        let missing = temp_dir().join("missing.pem");
        let missing = missing.to_string_lossy().into_owned();
        let junk = pem_file("junk.pem", "# no certificates here\n");
        let first = pem_file("first.pem", &format!("{}{}", ca_pem("f1"), ca_pem("f2")));
        let second = pem_file("second.pem", &ca_pem("second"));
        let bundles = [
            missing.as_str(),
            junk.as_str(),
            first.as_str(),
            second.as_str(),
        ];
        let roots = load_ca_roots(&no_env, &bundles, &native_empty).unwrap();
        assert_eq!(roots.len(), 2);
        // A native store returning only unparsable DER also falls back.
        let garbage = || Ok(vec![CertificateDer::from(vec![0_u8, 1, 2])]);
        let roots = load_ca_roots(&no_env, &bundles, &garbage).unwrap();
        assert_eq!(roots.len(), 2);
    }

    #[test]
    fn roots_from_pem_parses_crlf_and_skips_text_between_blocks() {
        let a = ca_pem("a");
        let b = ca_pem("b").replace('\n', "\r\n");
        let pem = format!("subject=/CN=a\n{a}\nissuer: noise\r\n{b}{a}");
        assert_eq!(roots_from_pem(pem.as_bytes()).unwrap().len(), 2);
        assert!(roots_from_pem(b"").is_none());
        assert!(
            roots_from_pem(b"-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n")
                .is_none()
        );
    }

    #[test]
    fn no_roots_anywhere_reports_every_source_tried() {
        let missing = temp_dir().join("missing.pem");
        let missing = missing.to_string_lossy().into_owned();
        let unavailable = || Err("could not load platform certs: plan9".to_string());
        let message = config_error(load_ca_roots(&no_env, &[missing.as_str()], &unavailable));
        for needle in [
            "SACE_S3_CA_PEM",
            "SSL_CERT_FILE",
            missing.as_str(),
            "could not load platform certs: plan9",
        ] {
            assert!(message.contains(needle), "{needle} missing from: {message}");
        }

        let empty = || Ok(Vec::new());
        let message = config_error(load_ca_roots(&no_env, &[], &empty));
        assert!(message.contains("no usable certificate"), "{message}");
    }

    /// The real OS trust store on this host, read in process by `rustls-native-certs` (no
    /// `/usr/bin/security` or PowerShell child): every CI runner (Linux `ca-certificates`, the
    /// macOS keychains, the Windows `ROOT` store) has public roots.
    #[test]
    fn native_ca_certs_loads_the_host_trust_store_in_process() {
        let certs = native_ca_certs().unwrap();
        assert!(!certs.is_empty());
        let roots = load_ca_roots(&no_env, &[], &native_ca_certs).unwrap();
        assert!(!roots.is_empty());
    }

    /// #244: the trust-store code never shells out again.
    #[test]
    fn the_trust_store_is_never_read_by_a_child_process() {
        let source = include_str!("s3.rs");
        let (production, _tests) = source.split_once("#[cfg(test)]\nmod tests").unwrap();
        for exporter in [
            "/usr/bin/security",
            "find-certificate",
            "powershell",
            "Cert:",
            "Command::new",
        ] {
            assert!(
                !production.contains(exporter),
                "s3.rs production code mentions `{exporter}`"
            );
        }
    }

    fn pattern_bytes(len: usize, seed: usize) -> Vec<u8> {
        (0..len)
            .map(|i| u8::try_from((i * 31 + i / 4099 + seed) % 251).unwrap())
            .collect()
    }

    fn object_path(sha256: &str) -> String {
        format!("/{BUCKET}/{}", object_key(PREFIX, sha256).unwrap())
    }

    fn leftover_temp_files(dir: &Path) -> Vec<String> {
        std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains(".sace-tmp-"))
            .collect()
    }

    #[tokio::test]
    async fn ensure_ready_creates_missing_bucket() {
        let mock = Arc::new(MockS3::default());
        let endpoint = boot(&mock).await;
        let store = S3BlobStore::new(config(&endpoint, true)).unwrap();
        store.ensure_ready().await.unwrap();
        assert_eq!(
            mock.take_log(),
            [
                format!("HEAD /{BUCKET}"),
                format!("PUT /{BUCKET}"),
                format!("HEAD /{BUCKET}"),
            ]
        );
        store.ensure_ready().await.unwrap();
        assert_eq!(mock.take_log(), [format!("HEAD /{BUCKET}")]);

        let fresh = Arc::new(MockS3::default());
        let no_create = S3BlobStore::new(config(&boot(&fresh).await, false)).unwrap();
        assert!(matches!(
            no_create.ensure_ready().await,
            Err(BlobError::Config(_))
        ));
        assert_eq!(fresh.take_log(), [format!("HEAD /{BUCKET}")]);
    }

    #[tokio::test]
    async fn put_bytes_single_put_dedups_heads_and_deletes() {
        let (mock, store) = ready_store().await;
        let data = b"hello sace blob store".to_vec();
        let sha256 = sigv4::sha256_hex(&data);
        let path = object_path(&sha256);

        let meta = store.put_bytes(&data).await.unwrap();
        assert_eq!(meta.sha256, sha256);
        assert_eq!(meta.size_bytes, 21);
        assert_eq!(
            mock.take_log(),
            [format!("HEAD {path}"), format!("PUT {path}")]
        );
        assert_eq!(
            mock.object(&object_key(PREFIX, &sha256).unwrap()),
            Some(data.clone())
        );

        // Dedup: the second upload stops after HEAD.
        assert_eq!(store.put_bytes(&data).await.unwrap(), meta);
        assert_eq!(mock.take_log(), [format!("HEAD {path}")]);

        assert_eq!(store.head(&sha256).await.unwrap(), Some(meta));
        store.delete(&sha256).await.unwrap();
        assert_eq!(store.head(&sha256).await.unwrap(), None);
        // Deleting a missing blob is idempotent.
        store.delete(&sha256).await.unwrap();
        assert!(matches!(
            store.head("not-a-hash").await,
            Err(BlobError::InvalidHash(_))
        ));
    }

    #[tokio::test]
    async fn put_file_below_threshold_uses_single_put() {
        let (mock, store) = ready_store().await;
        let dir = temp_dir();
        let src = dir.join("small.bin");
        let data = pattern_bytes(MIB + 17, 3);
        std::fs::write(&src, &data).unwrap();
        let meta = store.put_file_from_path(&src).await.unwrap();
        assert_eq!(meta.sha256, sigv4::sha256_hex(&data));
        assert_eq!(meta.size_bytes, u64::try_from(data.len()).unwrap());
        let path = object_path(&meta.sha256);
        assert_eq!(
            mock.take_log(),
            [format!("HEAD {path}"), format!("PUT {path}")]
        );
        assert_eq!(
            mock.object(&object_key(PREFIX, &meta.sha256).unwrap()),
            Some(data)
        );
    }

    #[tokio::test]
    async fn put_file_multipart_streams_parts_and_completes() {
        let (mock, store) = ready_store().await;
        let dir = temp_dir();
        let src = dir.join("large.bin");
        let data = pattern_bytes(DEFAULT_STREAM_CHUNK_BYTES + MIB + 123, 7);
        std::fs::write(&src, &data).unwrap();

        let meta = store.put_file_from_path(&src).await.unwrap();
        assert_eq!(meta.sha256, sigv4::sha256_hex(&data));
        assert_eq!(meta.size_bytes, u64::try_from(data.len()).unwrap());
        let path = object_path(&meta.sha256);
        assert_eq!(
            mock.take_log(),
            [
                format!("HEAD {path}"),
                format!("POST {path}?uploads="),
                format!("PUT {path}?partNumber=1&uploadId=upload-0"),
                format!("PUT {path}?partNumber=2&uploadId=upload-0"),
                format!("POST {path}?uploadId=upload-0"),
            ]
        );
        assert_eq!(
            mock.object(&object_key(PREFIX, &meta.sha256).unwrap()),
            Some(data.clone())
        );
        assert!(mock.uploads.lock().unwrap().is_empty());

        // Dedup on re-upload, then a verified streaming download.
        assert_eq!(store.put_file_from_path(&src).await.unwrap(), meta);
        assert_eq!(mock.take_log(), [format!("HEAD {path}")]);
        let dest = dir.join("restored.bin");
        let written = store
            .materialize_to_path(&meta.sha256, &dest)
            .await
            .unwrap();
        assert_eq!(written, meta.size_bytes);
        assert_eq!(std::fs::read(&dest).unwrap(), data);
    }

    #[tokio::test]
    async fn multipart_failure_aborts_the_upload() {
        let (mock, store) = ready_store().await;
        mock.fail_part.store(2, Ordering::Relaxed);
        let dir = temp_dir();
        let src = dir.join("doomed.bin");
        let data = pattern_bytes(DEFAULT_STREAM_CHUNK_BYTES + 4_096, 11);
        std::fs::write(&src, &data).unwrap();

        let err = store.put_file_from_path(&src).await.unwrap_err();
        assert!(
            matches!(&err, BlobError::S3 { status: 500, message } if message.contains("injected part failure")),
            "{err:?}"
        );
        let path = object_path(&sigv4::sha256_hex(&data));
        let log = mock.take_log();
        assert_eq!(
            log.last().map(String::as_str),
            Some(format!("DELETE {path}?uploadId=upload-0").as_str()),
            "{log:?}"
        );
        assert!(
            mock.uploads.lock().unwrap().is_empty(),
            "upload must be aborted"
        );
        assert!(mock.objects.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn sequential_requests_reuse_one_keep_alive_connection() {
        let (mock, store) = ready_store().await;
        let small = pattern_bytes(4_096, 1);
        let meta = store.put_bytes(&small).await.unwrap();
        assert_eq!(store.head(&meta.sha256).await.unwrap(), Some(meta.clone()));
        let dir = temp_dir();
        let src = dir.join("pooled.bin");
        let large = pattern_bytes(DEFAULT_STREAM_CHUNK_BYTES + 777, 2);
        std::fs::write(&src, &large).unwrap();
        let large_meta = store.put_file_from_path(&src).await.unwrap();
        let dest = dir.join("pooled-restored.bin");
        store
            .materialize_to_path(&large_meta.sha256, &dest)
            .await
            .unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), large);
        assert!(matches!(
            store
                .materialize_to_path(&sigv4::sha256_hex(b"absent"), &dir.join("absent"))
                .await,
            Err(BlobError::NotFound(_))
        ));
        assert_eq!(store.list_blobs().await.unwrap().len(), 2);
        store.delete(&meta.sha256).await.unwrap();
        assert!(store.status().await.healthy);
        assert!(mock.take_log().len() >= 12);
        assert_eq!(
            mock.peers.lock().unwrap().len(),
            1,
            "every request must reuse the keep-alive connection"
        );
        assert_eq!(store.pool.opened.load(Ordering::Relaxed), 1);
        // Clones share the pool.
        let clone = store.clone();
        clone.head(&meta.sha256).await.unwrap();
        assert_eq!(store.pool.opened.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn transient_failures_are_retried_then_succeed() {
        let (mock, store) = ready_store().await;
        mock.inject.lock().unwrap().extend([
            (StatusCode::SERVICE_UNAVAILABLE, "SlowDown"),
            (StatusCode::TOO_MANY_REQUESTS, "TooManyRequests"),
            (StatusCode::INTERNAL_SERVER_ERROR, "InternalError"),
        ]);
        let data = b"retry me".to_vec();
        let meta = store.put_bytes(&data).await.unwrap();
        let path = object_path(&meta.sha256);
        assert_eq!(
            mock.take_log(),
            [
                format!("HEAD {path}"),
                format!("HEAD {path}"),
                format!("HEAD {path}"),
                format!("HEAD {path}"),
                format!("PUT {path}"),
            ]
        );
        assert_eq!(
            mock.object(&object_key(PREFIX, &meta.sha256).unwrap()),
            Some(data)
        );
    }

    #[tokio::test]
    async fn retries_are_bounded_and_permanent_errors_are_not_retried() {
        let (mock, store) = ready_store().await;
        let sha256 = sigv4::sha256_hex(b"bounded");
        mock.inject
            .lock()
            .unwrap()
            .extend([(StatusCode::SERVICE_UNAVAILABLE, "SlowDown"); 6]);
        let err = store.delete(&sha256).await.unwrap_err();
        assert!(
            matches!(&err, BlobError::S3 { status: 503, message } if message.contains("SlowDown")),
            "{err:?}"
        );
        assert_eq!(mock.take_log().len(), 4, "exactly `attempts` tries");
        mock.inject.lock().unwrap().clear();

        mock.inject
            .lock()
            .unwrap()
            .push_back((StatusCode::FORBIDDEN, "AccessDenied"));
        let err = store.delete(&sha256).await.unwrap_err();
        assert!(
            matches!(&err, BlobError::S3 { status: 403, message } if message == "DeleteObject: AccessDenied: injected"),
            "{err:?}"
        );
        assert_eq!(mock.take_log().len(), 1, "a 403 is permanent");
    }

    #[tokio::test]
    async fn create_multipart_upload_is_never_retried() {
        let (mock, store) = ready_store().await;
        let dir = temp_dir();
        let src = dir.join("no-retry.bin");
        let data = pattern_bytes(DEFAULT_STREAM_CHUNK_BYTES, 4);
        std::fs::write(&src, &data).unwrap();
        mock.inject_skip.store(1, Ordering::Relaxed);
        mock.inject
            .lock()
            .unwrap()
            .push_back((StatusCode::SERVICE_UNAVAILABLE, "SlowDown"));
        let err = store.put_file_from_path(&src).await.unwrap_err();
        assert!(matches!(err, BlobError::S3 { status: 503, .. }), "{err:?}");
        let path = object_path(&sigv4::sha256_hex(&data));
        assert_eq!(
            mock.take_log(),
            [format!("HEAD {path}"), format!("POST {path}?uploads=")]
        );
    }

    #[tokio::test]
    async fn complete_multipart_retries_a_200_internal_error_and_a_lost_reply() {
        let (mock, store) = ready_store().await;
        let dir = temp_dir();
        let src = dir.join("complete.bin");
        let data = pattern_bytes(DEFAULT_STREAM_CHUNK_BYTES + 99, 8);
        std::fs::write(&src, &data).unwrap();
        let path = object_path(&sigv4::sha256_hex(&data));

        mock.complete_error_once.store(true, Ordering::Relaxed);
        let meta = store.put_file_from_path(&src).await.unwrap();
        let completes = |log: &[String]| {
            log.iter()
                .filter(|line| line.starts_with(&format!("POST {path}?uploadId=")))
                .count()
        };
        assert_eq!(completes(&mock.take_log()), 2);
        assert_eq!(
            mock.object(&object_key(PREFIX, &meta.sha256).unwrap()),
            Some(data.clone())
        );

        // The upload completes but its reply is lost: the retry sees NoSuchUpload and HEAD proves
        // the object landed.
        store.delete(&meta.sha256).await.unwrap();
        mock.take_log();
        mock.complete_lose_reply_once.store(true, Ordering::Relaxed);
        assert_eq!(store.put_file_from_path(&src).await.unwrap(), meta);
        let log = mock.take_log();
        assert_eq!(completes(&log), 2, "{log:?}");
        assert_eq!(log.last(), Some(&format!("HEAD {path}")));
    }

    #[tokio::test]
    async fn list_blobs_paginates_and_skips_foreign_keys() {
        let (mock, store) = ready_store().await;
        let mut expected = Vec::new();
        for seed in 0..3 {
            let data = pattern_bytes(100 + seed, seed);
            expected.push(store.put_bytes(&data).await.unwrap());
        }
        expected.sort_by(|a, b| a.sha256.cmp(&b.sha256));
        {
            let mut objects = mock.objects.lock().unwrap();
            objects.insert(
                format!("{BUCKET}/{PREFIX}/blobs/sha256/zz/not-a-hash"),
                vec![1],
            );
            // Right hash, wrong shard: not a canonical key.
            let misplaced = sigv4::sha256_hex(b"misplaced");
            objects.insert(
                format!("{BUCKET}/{PREFIX}/blobs/sha256/00/{misplaced}"),
                vec![2],
            );
            objects.insert(format!("{BUCKET}/other-tenant/blobs/x"), vec![3]);
        }
        mock.list_page.store(2, Ordering::Relaxed);
        mock.take_log();
        let listed = store.list_blobs().await.unwrap();
        let summary: Vec<_> = listed
            .iter()
            .map(|blob| (blob.sha256.clone(), blob.size_bytes))
            .collect();
        let want: Vec<_> = expected
            .iter()
            .map(|meta| (meta.sha256.clone(), meta.size_bytes))
            .collect();
        assert_eq!(summary, want);
        assert!(
            listed
                .iter()
                .all(|blob| blob.modified_unix_secs == 1_704_164_645)
        );
        let log = mock.take_log();
        assert_eq!(log.len(), 3, "{log:?}");
        assert!(
            log.iter()
                .all(|line| line.starts_with(&format!("GET /{BUCKET}?")))
        );
        assert!(log[1].contains("continuation-token="), "{log:?}");
    }

    #[test]
    fn s3_error_documents_are_parsed_by_root_element() {
        let error = S3ErrorBody::parse(
            b"\xef\xbb\xbf<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<Error>\
              <Code>NoSuchKey</Code><Message>The key &lt;k&gt; does not exist</Message>\
              <Resource>/b/k</Resource><RequestId>R1</RequestId></Error>",
        )
        .unwrap();
        assert_eq!(error.code, "NoSuchKey");
        assert_eq!(error.message, "The key <k> does not exist");
        assert_eq!(error.resource.as_deref(), Some("/b/k"));
        assert_eq!(error.request_id.as_deref(), Some("R1"));
        assert!(!error.is_retryable());
        let attrs =
            S3ErrorBody::parse(br#"<Error xmlns="urn:x"><Code>SlowDown</Code></Error>"#).unwrap();
        assert!(attrs.is_retryable());
        // A success document that merely contains `<Error>` text is not an error.
        for not_error in [
            &b"<CompleteMultipartUploadResult><Key>a<Error>b</Error></Key></CompleteMultipartUploadResult>"[..],
            b"<ListBucketResult><Contents><Key>Error</Key></Contents></ListBucketResult>",
            b"plain text <Error>",
            b"<Errors><Code>x</Code></Errors>",
            b"",
            b"\xff\xfe",
        ] {
            assert_eq!(S3ErrorBody::parse(not_error), None, "{not_error:?}");
        }
        let err = s3_error(
            StatusCode::NOT_FOUND,
            b"<Error><Code>NoSuchBucket</Code><Message>gone</Message><RequestId>abc</RequestId></Error>",
            "HeadObject",
        );
        assert_eq!(
            err,
            BlobError::S3 {
                status: 404,
                message: "HeadObject: NoSuchBucket: gone (request id abc)".into()
            }
        );
        let plain = s3_error(StatusCode::BAD_GATEWAY, b"  upstream down ", "GetObject");
        assert_eq!(
            plain,
            BlobError::S3 {
                status: 502,
                message: "GetObject: upstream down".into()
            }
        );
        let empty = s3_error(StatusCode::SERVICE_UNAVAILABLE, b"", "PutObject");
        assert!(
            matches!(empty, BlobError::S3 { message, .. } if message == "PutObject: Service Unavailable")
        );
    }

    #[test]
    fn last_modified_timestamps_parse_strictly() {
        assert_eq!(parse_iso8601_utc("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(
            parse_iso8601_utc("2024-01-02T03:04:05.000Z"),
            Some(1_704_164_645)
        );
        assert_eq!(parse_iso8601_utc("2000-02-29T23:59:59Z"), Some(951_868_799));
        for bad in [
            "",
            "2024-01-02 03:04:05Z",
            "2024-01-02T03:04:05",
            "2024-13-02T03:04:05Z",
            "2024-01-02T24:00:00Z",
            "2024-01-02T03:04:05.x1Z",
            "1969-12-31T23:59:59Z",
        ] {
            assert_eq!(parse_iso8601_utc(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn retry_backoff_doubles_up_to_the_cap() {
        let policy = RetryPolicy::DEFAULT;
        assert_eq!(policy.attempts, 4);
        assert_eq!(policy.delay(0), Duration::from_millis(100));
        assert_eq!(policy.delay(1), Duration::from_millis(200));
        assert_eq!(policy.delay(2), Duration::from_millis(400));
        assert_eq!(policy.delay(10), Duration::from_secs(2));
        assert_eq!(policy.delay(u32::MAX), Duration::from_secs(2));
    }

    #[tokio::test]
    async fn digest_parts_hashes_the_file_and_each_part_in_one_pass() {
        let dir = temp_dir();
        let src = dir.join("parts.bin");
        let part = DEFAULT_STREAM_CHUNK_BYTES;
        let data = pattern_bytes(2 * part + 123, 9);
        std::fs::write(&src, &data).unwrap();
        let digest = digest_parts(&src).await.unwrap();
        assert_eq!(digest.sha256, sigv4::sha256_hex(&data));
        assert_eq!(digest.size_bytes, u64::try_from(data.len()).unwrap());
        assert_eq!(digest.part_size, u64::try_from(part).unwrap());
        let want: Vec<String> = data.chunks(part).map(sigv4::sha256_hex).collect();
        assert_eq!(digest.parts, want);
        assert_eq!(digest.part_len(0), u64::try_from(part).unwrap());
        assert_eq!(digest.part_len(2), 123);
    }

    #[tokio::test]
    async fn materialize_streams_verifies_and_detects_corruption() {
        let (mock, store) = ready_store().await;
        let data = pattern_bytes(300 * 1024, 5);
        let meta = store.put_bytes(&data).await.unwrap();
        let dir = temp_dir();
        let nested = dir.join("a/b");
        let dest = nested.join("blob.bin");

        let written = store
            .materialize_to_path(&meta.sha256, &dest)
            .await
            .unwrap();
        assert_eq!(written, meta.size_bytes);
        assert_eq!(std::fs::read(&dest).unwrap(), data);
        assert!(leftover_temp_files(&nested).is_empty());

        mock.corrupt_gets.store(true, Ordering::Relaxed);
        let corrupt_dest = nested.join("corrupt.bin");
        let err = store
            .materialize_to_path(&meta.sha256, &corrupt_dest)
            .await
            .unwrap_err();
        assert!(
            matches!(&err, BlobError::Corrupt { expected, .. } if *expected == meta.sha256),
            "{err:?}"
        );
        assert!(
            !corrupt_dest.exists(),
            "a corrupt blob must never reach dest"
        );
        assert!(leftover_temp_files(&nested).is_empty());
        // The previously materialized file is untouched.
        assert_eq!(std::fs::read(&dest).unwrap(), data);

        let missing = sigv4::sha256_hex(b"never uploaded");
        assert!(matches!(
            store.materialize_to_path(&missing, &nested.join("missing.bin")).await,
            Err(BlobError::NotFound(hash)) if hash == missing
        ));
        assert!(leftover_temp_files(&nested).is_empty());
    }

    #[tokio::test]
    async fn status_reports_health_without_secrets() {
        let mock = Arc::new(MockS3::default());
        let endpoint = boot(&mock).await;
        let mut cfg = config(&endpoint, true);
        cfg.public_endpoint = Some("https://blobs.example.com".to_string());
        let store = S3BlobStore::new(cfg).unwrap();

        let down = store.status().await;
        assert!(!down.healthy);
        assert!(down.detail.is_some());

        store.ensure_ready().await.unwrap();
        let up = store.status().await;
        assert!(up.healthy, "{up:?}");
        assert_eq!(up.kind, "s3");
        assert_eq!(up.endpoint.as_deref(), Some("https://blobs.example.com"));
        assert_eq!(up.bucket.as_deref(), Some(BUCKET));
        assert_eq!(up.chunk_size_bytes, DEFAULT_STREAM_CHUNK_BYTES);
        let json = serde_json::to_string(&up).unwrap();
        assert!(!json.contains(SECRET_KEY), "{json}");
        assert!(!format!("{store:?}").contains(SECRET_KEY));
    }

    #[test]
    fn presigned_urls_use_public_endpoint_and_validate_input() {
        let mut cfg = config("http://127.0.0.1:9000", false);
        cfg.public_endpoint = Some("https://cdn.example.com/s3".to_string());
        let store = S3BlobStore::new(cfg).unwrap();
        let sha256 = sigv4::sha256_hex(b"presign me");

        let get = store.presign_get(&sha256, 300).unwrap();
        assert!(
            get.starts_with(&format!(
                "https://cdn.example.com/s3/{BUCKET}/{}?X-Amz-Algorithm=AWS4-HMAC-SHA256&X-Amz-Credential={ACCESS_KEY}%2F",
                object_key(PREFIX, &sha256).unwrap()
            )),
            "{get}"
        );
        assert!(get.contains("&X-Amz-Expires=300&X-Amz-SignedHeaders=host&X-Amz-Signature="));
        assert!(!get.contains(SECRET_KEY));

        let put = store.presign_put("uploads/session-1/part.bin", 60).unwrap();
        assert!(put.starts_with(&format!(
            "https://cdn.example.com/s3/{BUCKET}/uploads/session-1/part.bin?"
        )));

        assert!(matches!(
            store.presign_get("zz", 60),
            Err(BlobError::InvalidHash(_))
        ));
        assert!(matches!(
            store.presign_get(&sha256, 0),
            Err(BlobError::Config(_))
        ));
        for bad in ["", "/abs", "a//b", "a/../b", "./a", "a\nb"] {
            assert!(
                matches!(store.presign_put(bad, 60), Err(BlobError::InvalidKey(_))),
                "{bad:?}"
            );
            assert!(validate_object_key(bad).is_err());
        }
    }

    #[test]
    fn new_rejects_invalid_configuration() {
        let ok = config("http://127.0.0.1:9000", false);
        assert!(S3BlobStore::new(ok.clone()).is_ok());
        for endpoint in ["", "127.0.0.1:9000", "ftp://host", "http://host:0"] {
            let cfg = S3Config {
                endpoint: endpoint.to_string(),
                ..ok.clone()
            };
            assert!(
                matches!(S3BlobStore::new(cfg), Err(BlobError::Config(_))),
                "{endpoint:?}"
            );
        }
        for bucket in ["", "  ", "a/b", "has space"] {
            let cfg = S3Config {
                bucket: bucket.to_string(),
                ..ok.clone()
            };
            assert!(
                matches!(S3BlobStore::new(cfg), Err(BlobError::Config(_))),
                "{bucket:?}"
            );
        }
        let bad_public = S3Config {
            public_endpoint: Some("not a url".to_string()),
            ..ok
        };
        assert!(matches!(
            S3BlobStore::new(bad_public),
            Err(BlobError::Config(_))
        ));
    }

    #[test]
    fn multipart_part_size_respects_part_limit() {
        let min_part = u64::try_from(DEFAULT_STREAM_CHUNK_BYTES).unwrap();
        assert_eq!(multipart_part_size(min_part), min_part);
        assert_eq!(multipart_part_size(min_part * 10_000), min_part);
        let huge = 200 * 1024 * 1024 * 1024_u64;
        let part = multipart_part_size(huge);
        assert!(part > min_part);
        assert!(huge.div_ceil(part) <= 10_000);
    }

    /// Live round trip against a real S3-compatible server (e.g. `docker run -p 9000:9000
    /// rustfs/rustfs:latest`). Skipped unless `SACE_TEST_S3_ENDPOINT` is set; optional
    /// `SACE_TEST_S3_{BUCKET,REGION,ACCESS_KEY,SECRET_KEY}` override the `RustFS` defaults.
    #[tokio::test]
    async fn live_s3_round_trip_when_configured() {
        let Ok(endpoint) = std::env::var("SACE_TEST_S3_ENDPOINT") else {
            eprintln!("skipping live S3 test: SACE_TEST_S3_ENDPOINT is unset");
            return;
        };
        let env =
            |name: &str, default: &str| std::env::var(name).unwrap_or_else(|_| default.to_string());
        let nonce = format!(
            "{}-{}",
            std::process::id(),
            DIR_SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let store = S3BlobStore::new(S3Config {
            endpoint,
            public_endpoint: None,
            bucket: env("SACE_TEST_S3_BUCKET", "sace-live-test"),
            region: env("SACE_TEST_S3_REGION", "us-east-1"),
            access_key: env("SACE_TEST_S3_ACCESS_KEY", "rustfsadmin"),
            secret_key: env("SACE_TEST_S3_SECRET_KEY", "rustfsadmin"),
            create_bucket: true,
            prefix: format!("sace-live-{nonce}"),
        })
        .unwrap();
        store.ensure_ready().await.unwrap();
        assert!(store.status().await.healthy);

        let mut small = format!("sace live test {nonce}").into_bytes();
        small.extend_from_slice(&pattern_bytes(4_096, 1));
        let small_meta = store.put_bytes(&small).await.unwrap();
        assert_eq!(
            store.head(&small_meta.sha256).await.unwrap(),
            Some(small_meta.clone())
        );

        let dir = temp_dir();
        let src = dir.join("live-large.bin");
        let mut large = pattern_bytes(DEFAULT_STREAM_CHUNK_BYTES + 2 * MIB + 5, 9);
        large.extend_from_slice(nonce.as_bytes());
        std::fs::write(&src, &large).unwrap();
        let large_meta = store.put_file_from_path(&src).await.unwrap();
        assert_eq!(large_meta.sha256, sigv4::sha256_hex(&large));

        let dest = dir.join("live-restored.bin");
        store
            .materialize_to_path(&large_meta.sha256, &dest)
            .await
            .unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), large);

        for meta in [&small_meta, &large_meta] {
            store.delete(&meta.sha256).await.unwrap();
            assert_eq!(store.head(&meta.sha256).await.unwrap(), None);
        }
    }
}
