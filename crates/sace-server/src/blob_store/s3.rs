//! S3-compatible content-addressed blob store (`RustFS`, `SeaweedFS`, Garage, `VersityGW`, AWS S3,
//! Cloudflare R2) over path-style URLs `<endpoint>/<bucket>/<key>`.
//!
//! The client is hyper's low-level HTTP/1.1 connection API (one connection per request), plain
//! `http://` for local Docker object stores and `tokio-rustls` + `ring` for `https://`. Every
//! request is `SigV4`-signed with the real SHA-256 of its body, so the server verifies payload
//! integrity. Files of at least [`DEFAULT_STREAM_CHUNK_BYTES`] go up as S3 multipart uploads that
//! stream one part at a time; downloads stream to a temp file beside the destination while hashing,
//! and only a verified blob is atomically renamed into place.

use super::sigv4::{self, ParsedEndpoint};
use super::{
    BlobError, BlobMeta, BlobStoreStatus, DEFAULT_STREAM_CHUNK_BYTES, MAX_STREAM_CHUNK_BYTES,
    S3Config, object_key,
};
use bytes::Bytes;
use http::header::{AUTHORIZATION, CONTENT_LENGTH, CONTENT_TYPE, ETAG, HOST};
use http::{Method, Request, Response, StatusCode};
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::Incoming;
use hyper::client::conn::http1::SendRequest;
use hyper_util::rt::TokioIo;
use rustls::pki_types::ServerName;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;

/// Standard AWS S3 `SigV4` blob store (`RustFS`, `SeaweedFS`, Garage, `VersityGW`, AWS S3, Cloudflare R2).
#[derive(Debug, Clone)]
pub struct S3BlobStore {
    /// Shared so the store stays small and cheap to clone inside `AnyBlobStore`.
    config: Arc<S3Config>,
    endpoint: ParsedEndpoint,
    /// rustls client configuration, present only for `https://` endpoints.
    tls: Option<Arc<rustls::ClientConfig>>,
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

    /// Hash `src` in one streaming pass, dedup via `HEAD`, then upload with a single `PUT` (below
    /// [`DEFAULT_STREAM_CHUNK_BYTES`]) or a streamed multipart upload that is aborted on any error.
    pub async fn put_file_from_path(&self, src: &Path) -> Result<BlobMeta, BlobError> {
        let (sha256, size_bytes) = hash_file(src).await?;
        if let Some(existing) = self.head(&sha256).await?
            && existing.size_bytes == size_bytes
        {
            return Ok(existing);
        }
        let key = object_key(&self.config.prefix, &sha256)?;
        let multipart_threshold = u64::try_from(DEFAULT_STREAM_CHUNK_BYTES).unwrap_or(u64::MAX);
        if size_bytes < multipart_threshold {
            let bytes = tokio::fs::read(src)
                .await
                .map_err(|e| io_error("reading", src, &e))?;
            if sigv4::sha256_hex(&bytes) != sha256 {
                return Err(BlobError::Io(format!(
                    "{} changed while it was being uploaded",
                    src.display()
                )));
            }
            self.put_object(&key, Bytes::from(bytes), &sha256).await?;
        } else {
            self.multipart_upload(&key, src, &sha256, size_bytes)
                .await?;
        }
        Ok(BlobMeta { sha256, size_bytes })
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
        expect_success(response, "PutObject").await.map(drop)
    }

    /// Full S3 multipart upload of `src`; any failure after initiation aborts the upload.
    async fn multipart_upload(
        &self,
        key: &str,
        src: &Path,
        sha256: &str,
        size_bytes: u64,
    ) -> Result<(), BlobError> {
        let upload_id = self.initiate_multipart(key).await?;
        let result = self
            .upload_parts_and_complete(key, &upload_id, src, sha256, size_bytes)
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

    /// Stream `src` as parts (one part buffer in memory at a time), re-hashing as it goes so a file
    /// modified since the dedup hash is detected, then complete the upload.
    async fn upload_parts_and_complete(
        &self,
        key: &str,
        upload_id: &str,
        src: &Path,
        sha256: &str,
        size_bytes: u64,
    ) -> Result<(), BlobError> {
        let part_size = multipart_part_size(size_bytes);
        let part_capacity = usize::try_from(part_size)
            .map_err(|_| BlobError::Io("multipart part size does not fit in memory".into()))?;
        let mut file = tokio::fs::File::open(src)
            .await
            .map_err(|e| io_error("opening", src, &e))?;
        let mut whole_file = Sha256::new();
        let mut uploaded: u64 = 0;
        let mut completed: Vec<(u32, String)> = Vec::new();
        let mut part_number: u32 = 0;
        loop {
            let mut buffer = Vec::with_capacity(part_capacity);
            (&mut file)
                .take(part_size)
                .read_to_end(&mut buffer)
                .await
                .map_err(|e| io_error("reading", src, &e))?;
            if buffer.is_empty() {
                break;
            }
            part_number = part_number.saturating_add(1);
            if u64::from(part_number) > MAX_MULTIPART_PARTS {
                return Err(BlobError::Io(format!(
                    "{} grew past {MAX_MULTIPART_PARTS} multipart parts while uploading",
                    src.display()
                )));
            }
            whole_file.update(&buffer);
            uploaded = uploaded.saturating_add(u64::try_from(buffer.len()).unwrap_or(u64::MAX));
            let etag = self
                .upload_part(key, upload_id, part_number, Bytes::from(buffer))
                .await?;
            completed.push((part_number, etag));
        }
        let actual = sigv4::hex_encode(whole_file.finalize().as_slice());
        if actual != sha256 || uploaded != size_bytes {
            return Err(BlobError::Io(format!(
                "{} changed while it was being uploaded",
                src.display()
            )));
        }
        self.complete_multipart(key, upload_id, &completed).await
    }

    async fn upload_part(
        &self,
        key: &str,
        upload_id: &str,
        part_number: u32,
        body: Bytes,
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
                None,
                None,
            )
            .await?;
        let response = expect_success(response, "UploadPart").await?;
        response
            .headers()
            .get(ETAG)
            .and_then(|value| value.to_str().ok())
            .map(str::trim)
            .filter(|etag| !etag.is_empty())
            .map(str::to_string)
            .ok_or_else(|| BlobError::S3 {
                status: response.status().as_u16(),
                message: format!("UploadPart {part_number}: response has no ETag"),
            })
    }

    async fn complete_multipart(
        &self,
        key: &str,
        upload_id: &str,
        parts: &[(u32, String)],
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
        let query = [("uploadId".to_string(), upload_id.to_string())];
        let response = self
            .send(
                &Method::POST,
                &self.object_path(key),
                &query,
                Bytes::from(xml),
                None,
                Some("application/xml"),
            )
            .await?;
        let response = expect_success(response, "CompleteMultipartUpload").await?;
        let status = response.status();
        let body = read_body(response, XML_BODY_LIMIT).await?;
        // S3 may answer 200 OK and still report a failure in an <Error> body.
        if String::from_utf8_lossy(&body).contains("<Error>") {
            return Err(s3_error(status, &body, "CompleteMultipartUpload"));
        }
        Ok(())
    }

    /// Best-effort `AbortMultipartUpload`: the caller reports the original error; a failed abort
    /// leaves an orphaned upload for the bucket's lifecycle rules to reap.
    async fn abort_multipart(&self, key: &str, upload_id: &str) {
        let query = [("uploadId".to_string(), upload_id.to_string())];
        let _aborted = self
            .send(
                &Method::DELETE,
                &self.object_path(key),
                &query,
                Bytes::new(),
                None,
                None,
            )
            .await;
    }

    /// Sign and send one request on a fresh connection; returns once response headers arrive.
    /// `rel_path` is raw (unencoded) and relative to the endpoint base path; `payload_sha256`
    /// defaults to the SHA-256 of `body`.
    async fn send(
        &self,
        method: &Method,
        rel_path: &str,
        query: &[(String, String)],
        body: Bytes,
        payload_sha256: Option<&str>,
        content_type: Option<&str>,
    ) -> Result<Response<Incoming>, BlobError> {
        let raw_path = self.endpoint.path_for(rel_path);
        let payload_hash = payload_sha256.map_or_else(|| sigv4::sha256_hex(&body), str::to_string);
        let signed = sigv4::sign_request(
            method.as_str(),
            &self.endpoint.authority,
            &raw_path,
            query,
            &payload_hash,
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
        let mut sender = self.connect().await?;
        tokio::time::timeout(RESPONSE_TIMEOUT, sender.send_request(request))
            .await
            .map_err(|_| {
                BlobError::Io(format!("{method} {uri}: timed out waiting for a response"))
            })?
            .map_err(|e| BlobError::Io(format!("{method} {uri}: {e}")))
    }

    /// Open one HTTP/1.1 connection (TLS-wrapped for `https://` endpoints).
    async fn connect(&self) -> Result<SendRequest<Full<Bytes>>, BlobError> {
        let endpoint = &self.endpoint;
        let tcp = tokio::time::timeout(
            CONNECT_TIMEOUT,
            TcpStream::connect((endpoint.host.as_str(), endpoint.port)),
        )
        .await
        .map_err(|_| BlobError::Io(format!("connect {}: timed out", endpoint.authority)))?
        .map_err(|e| BlobError::Io(format!("connect {}: {e}", endpoint.authority)))?;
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

/// Upper bound on establishing a TCP connection to the object store.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

/// Upper bound on waiting for response headers, and on each idle gap while streaming a body.
const RESPONSE_TIMEOUT: Duration = Duration::from_mins(5);

/// Environment variable naming a PEM CA bundle for `https://` endpoints (checked before
/// `SSL_CERT_FILE`, the well-known system bundle paths and the OS trust store).
pub const CA_BUNDLE_ENV: &str = "SACE_S3_CA_PEM";

/// Well-known system CA bundle paths (Linux distributions, BSDs, Homebrew). This build bundles
/// no public root store; when none of these loads, the OS trust store is exported instead
/// ([`native_ca_command`]: macOS keychains, Windows `Root` stores).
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

/// One streaming pass over `src` in 64 KiB reads: `(sha256_hex, size_bytes)`.
async fn hash_file(src: &Path) -> Result<(String, u64), BlobError> {
    let mut file = tokio::fs::File::open(src)
        .await
        .map_err(|e| io_error("opening", src, &e))?;
    let mut hasher = Sha256::new();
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
        hasher.update(&chunk[..read]);
        size_bytes = size_bytes.saturating_add(u64::try_from(read).unwrap_or(u64::MAX));
    }
    Ok((sigv4::hex_encode(hasher.finalize().as_slice()), size_bytes))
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
async fn stream_to_file(mut body: Incoming, temp: &Path, sha256: &str) -> Result<u64, BlobError> {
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
/// once the (single) exchange and its response body are finished.
async fn handshake<S>(stream: S) -> Result<SendRequest<Full<Bytes>>, BlobError>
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

async fn read_body(response: Response<Incoming>, limit: usize) -> Result<Bytes, BlobError> {
    Limited::new(response.into_body(), limit)
        .collect()
        .await
        .map(http_body_util::Collected::to_bytes)
        .map_err(|e| BlobError::Io(format!("reading S3 response body: {e}")))
}

/// Pass a 2xx response through; turn anything else into [`BlobError::S3`].
async fn expect_success(
    response: Response<Incoming>,
    operation: &str,
) -> Result<Response<Incoming>, BlobError> {
    if response.status().is_success() {
        Ok(response)
    } else {
        Err(into_s3_error(response, operation).await)
    }
}

async fn into_s3_error(response: Response<Incoming>, operation: &str) -> BlobError {
    let status = response.status();
    let body = read_body(response, ERROR_BODY_LIMIT)
        .await
        .unwrap_or_default();
    s3_error(status, &body, operation)
}

/// [`BlobError::S3`] from a status and an (optional) S3 XML `<Error>` body.
fn s3_error(status: StatusCode, body: &[u8], operation: &str) -> BlobError {
    let text = String::from_utf8_lossy(body);
    let detail = match (xml_tag(&text, "Code"), xml_tag(&text, "Message")) {
        (Some(code), Some(message)) => format!("{code}: {message}"),
        (Some(only), None) | (None, Some(only)) => only,
        (None, None) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                status
                    .canonical_reason()
                    .unwrap_or("request failed")
                    .to_string()
            } else {
                trimmed.chars().take(512).collect()
            }
        }
    };
    BlobError::S3 {
        status: status.as_u16(),
        message: format!("{operation}: {detail}"),
    }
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
        &native_ca_pem,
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

/// Trust roots for `https://` endpoints, in precedence order: `SACE_S3_CA_PEM`, else
/// `SSL_CERT_FILE` (an explicitly set variable must load), else the first readable PEM bundle in
/// `bundles`, else the OS trust store read by `native` ([`native_ca_pem`]: the macOS system
/// keychains, the Windows `Root` stores). Never disables verification. The sources are injected
/// (`env` looks up a variable) so precedence and errors are testable without touching the
/// process environment.
fn load_ca_roots(
    env: &dyn Fn(&str) -> Option<std::ffi::OsString>,
    bundles: &[&str],
    native: &dyn Fn() -> Result<Vec<u8>, String>,
) -> Result<rustls::RootCertStore, BlobError> {
    for var in [CA_BUNDLE_ENV, "SSL_CERT_FILE"] {
        if let Some(value) = env(var).filter(|value| !value.is_empty()) {
            let path = PathBuf::from(value);
            return read_ca_bundle(&path)?.ok_or_else(|| {
                BlobError::Config(format!("{var}={} holds no PEM certificate", path.display()))
            });
        }
    }
    for candidate in bundles {
        if let Ok(Some(roots)) = read_ca_bundle(Path::new(candidate)) {
            return Ok(roots);
        }
    }
    let native_detail = match native() {
        Ok(pem) => match roots_from_pem(&pem) {
            Some(roots) => return Ok(roots),
            None => "it returned no certificate".to_string(),
        },
        Err(detail) => detail,
    };
    Err(BlobError::Config(format!(
        "https:// S3 endpoints need CA roots: set {CA_BUNDLE_ENV} or SSL_CERT_FILE to a PEM \
         bundle (none of {} is readable, and the OS trust store is unavailable: {native_detail})",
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
/// ignored), each distinct DER added once: a root present in two OS stores is trusted once.
/// `None` when no certificate parses.
fn roots_from_pem(pem: &[u8]) -> Option<rustls::RootCertStore> {
    let mut reader = pem;
    let mut seen = std::collections::BTreeSet::new();
    let unique = rustls_pemfile::certs(&mut reader)
        .filter_map(Result::ok)
        .filter(|der| seen.insert(der.as_ref().to_vec()));
    let mut roots = rustls::RootCertStore::empty();
    let (added, _ignored) = roots.add_parsable_certificates(unique);
    (added > 0).then_some(roots)
}

/// The OS trust store as PEM, exported by [`native_ca_command`] for this OS; `Err` says why it is
/// unavailable. Only consulted when no explicit or well-known PEM bundle loads.
fn native_ca_pem() -> Result<Vec<u8>, String> {
    /// A cold Windows PowerShell start can take several seconds on a loaded host.
    const TIMEOUT: Duration = Duration::from_secs(30);
    /// A full trust store exports to well under 1 MiB of PEM.
    const OUTPUT_LIMIT: u64 = 16 * 1024 * 1024;
    let os = std::env::consts::OS;
    let system_root = std::env::var_os("SystemRoot");
    let (program, args) = native_ca_command(os, system_root.as_deref())
        .ok_or_else(|| format!("SACE has no trust store exporter for {os}"))?;
    capture_stdout(&program, &args, TIMEOUT, OUTPUT_LIMIT)
}

/// Program and arguments printing the trust store of `os` (a `std::env::consts::OS` value) as
/// PEM, or `None` where SACE knows no exporter (Linux and the BSDs ship the PEM bundles of
/// [`SYSTEM_CA_BUNDLES`]). Absolute program paths only, never a `PATH` lookup.
///
/// - macOS: `/usr/bin/security find-certificate -a -p` over the system root keychain and the
///   admin `System` keychain (where MDM / enterprise roots are installed). Per-certificate trust
///   overrides are not consulted.
/// - Windows: Windows `PowerShell` 5.1 under `system_root` (`%SystemRoot%`, default `C:\Windows`)
///   exporting the `LocalMachine` and `CurrentUser` `Root` stores (Group Policy roots included).
///   The script has no double quotes, so Windows command-line quoting cannot split it.
fn native_ca_command(
    os: &str,
    system_root: Option<&std::ffi::OsStr>,
) -> Option<(PathBuf, Vec<String>)> {
    const MACOS_KEYCHAINS: [&str; 2] = [
        "/System/Library/Keychains/SystemRootCertificates.keychain",
        "/Library/Keychains/System.keychain",
    ];
    const WINDOWS_EXPORT: &str = "$ErrorActionPreference = 'SilentlyContinue'; \
         foreach ($location in 'LocalMachine', 'CurrentUser') { \
         foreach ($cert in Get-ChildItem -Path ('Cert:\\' + $location + '\\Root')) { \
         '-----BEGIN CERTIFICATE-----'; \
         [Convert]::ToBase64String($cert.RawData, 'InsertLineBreaks'); \
         '-----END CERTIFICATE-----' } }";
    match os {
        "macos" => {
            let mut args = vec![
                "find-certificate".to_string(),
                "-a".to_string(),
                "-p".to_string(),
            ];
            args.extend(MACOS_KEYCHAINS.map(String::from));
            Some((PathBuf::from("/usr/bin/security"), args))
        }
        "windows" => {
            let root = system_root
                .filter(|root| !root.is_empty())
                .map_or_else(|| PathBuf::from(r"C:\Windows"), PathBuf::from);
            let powershell = root
                .join("System32")
                .join("WindowsPowerShell")
                .join("v1.0")
                .join("powershell.exe");
            let args = [
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                WINDOWS_EXPORT,
            ]
            .map(String::from)
            .to_vec();
            Some((powershell, args))
        }
        _ => None,
    }
}

/// Run `program args` (stdin null, stderr discarded, own process group) and return its stdout,
/// killing the whole process tree after `timeout`. stdout drains on its own thread, so output
/// larger than the pipe buffer cannot stall the child; at most `limit` bytes are kept.
fn capture_stdout(
    program: &Path,
    args: &[String],
    timeout: Duration,
    limit: u64,
) -> Result<Vec<u8>, String> {
    use std::io::Read as _;
    let shown = program.display();
    let mut command = std::process::Command::new(program);
    command
        .args(args)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    let mut child =
        sace_host::spawn_in_group(&mut command).map_err(|e| format!("cannot run {shown}: {e}"))?;
    let Some(stdout) = child.stdout.take() else {
        sace_host::kill_tree(&mut child);
        let _reaped = child.wait();
        return Err(format!("{shown}: stdout was not captured"));
    };
    let reader = std::thread::spawn(move || {
        let mut output = Vec::new();
        stdout.take(limit).read_to_end(&mut output).map(|_| output)
    });
    let exit = sace_host::wait_bounded(&mut child, timeout)
        .map_err(|e| format!("waiting for {shown}: {e}"))?;
    let output = reader
        .join()
        .map_err(|_| format!("{shown}: stdout reader panicked"))?
        .map_err(|e| format!("reading {shown} output: {e}"))?;
    if exit.timed_out {
        return Err(format!(
            "{shown} timed out after {} ms",
            timeout.as_millis()
        ));
    }
    if !exit.status.success() {
        return Err(format!("{shown} failed ({})", exit.status));
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::{
        S3BlobStore, capture_stdout, load_ca_roots, multipart_part_size, native_ca_command,
        native_ca_pem, roots_from_pem, validate_object_key,
    };
    use crate::blob_store::sigv4::{self, sign_request_at};
    use crate::blob_store::{BlobError, DEFAULT_STREAM_CHUNK_BYTES, S3Config, object_key};
    use axum::Router;
    use axum::body::{Body, to_bytes};
    use axum::extract::{DefaultBodyLimit, Request, State};
    use axum::response::Response;
    use http::header::{CONTENT_LENGTH, ETAG};
    use http::{HeaderMap, Method, StatusCode};
    use std::cell::Cell;
    use std::collections::{BTreeMap, BTreeSet};
    use std::ffi::OsString;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    const ACCESS_KEY: &str = "AKTESTEXAMPLE";
    const SECRET_KEY: &str = "mock/secret+key-do-not-leak";
    const REGION: &str = "us-east-1";
    const BUCKET: &str = "sace-blobs";
    const PREFIX: &str = "tenant-a";
    const MIB: usize = 1024 * 1024;

    static DIR_SEQ: AtomicU64 = AtomicU64::new(0);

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
        if let Err(why) = verify_signature(&parts.method, &parts.headers, &path, &query, &body) {
            return reply(
                StatusCode::FORBIDDEN,
                xml_error("SignatureDoesNotMatch", &why),
            );
        }
        let trimmed = path.trim_start_matches('/');
        let (bucket, key) = trimmed.split_once('/').unwrap_or((trimmed, ""));
        if key.is_empty() {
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
            axum::serve(listener, app).await.unwrap();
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
        let store = S3BlobStore::new(config(&boot(&mock).await, true)).unwrap();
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
    fn native_unreachable() -> Result<Vec<u8>, String> {
        panic!("the OS trust store must not be consulted")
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

    #[test]
    fn first_readable_well_known_bundle_wins_before_the_native_store() {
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
        let roots = load_ca_roots(&no_env, &bundles, &native_unreachable).unwrap();
        assert_eq!(roots.len(), 2);
    }

    #[test]
    fn native_store_is_the_last_fallback_and_duplicates_are_trusted_once() {
        let missing = temp_dir().join("missing.pem");
        let missing = missing.to_string_lossy().into_owned();
        let shared = ca_pem("in both keychains");
        let only_system = ca_pem("system keychain only");
        // `security find-certificate -p` concatenates blocks; PowerShell writes CRLF.
        let export = format!("{shared}{only_system}{}", shared.replace('\n', "\r\n"));
        let called = Cell::new(false);
        let native = || {
            called.set(true);
            Ok(export.clone().into_bytes())
        };
        let roots = load_ca_roots(&no_env, &[missing.as_str()], &native).unwrap();
        assert!(called.get());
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
        let unavailable = || Err("SACE has no trust store exporter for plan9".to_string());
        let message = config_error(load_ca_roots(&no_env, &[missing.as_str()], &unavailable));
        for needle in [
            "SACE_S3_CA_PEM",
            "SSL_CERT_FILE",
            missing.as_str(),
            "no trust store exporter for plan9",
        ] {
            assert!(message.contains(needle), "{needle} missing from: {message}");
        }

        let empty_export = || Ok(b"no certificates\n".to_vec());
        let message = config_error(load_ca_roots(&no_env, &[], &empty_export));
        assert!(message.contains("it returned no certificate"), "{message}");
    }

    #[test]
    fn native_ca_command_uses_absolute_os_exporters() {
        let (program, args) = native_ca_command("macos", None).unwrap();
        assert_eq!(program, PathBuf::from("/usr/bin/security"));
        assert_eq!(
            args,
            [
                "find-certificate",
                "-a",
                "-p",
                "/System/Library/Keychains/SystemRootCertificates.keychain",
                "/Library/Keychains/System.keychain",
            ]
        );

        let custom = OsString::from(r"D:\Win");
        for (root, expected) in [(Some(custom.as_os_str()), r"D:\Win"), (None, r"C:\Windows")] {
            let (program, args) = native_ca_command("windows", root).unwrap();
            assert!(program.starts_with(expected), "{}", program.display());
            assert!(program.ends_with("powershell.exe"), "{}", program.display());
            assert_eq!(
                args[..4],
                ["-NoLogo", "-NoProfile", "-NonInteractive", "-Command"]
            );
            let script = &args[4];
            assert!(!script.contains('"'), "{script}");
            for needle in [
                "LocalMachine",
                "CurrentUser",
                r"'Cert:\'",
                r"'\Root'",
                "RawData",
            ] {
                assert!(script.contains(needle), "{needle} missing from: {script}");
            }
        }
        let empty = OsString::new();
        let (program, _args) = native_ca_command("windows", Some(empty.as_os_str())).unwrap();
        assert!(program.starts_with(r"C:\Windows"), "{}", program.display());

        for os in ["linux", "freebsd", "android"] {
            assert!(native_ca_command(os, None).is_none(), "{os}");
        }
    }

    #[cfg(unix)]
    fn sh(script: &str) -> Vec<String> {
        vec!["-c".to_string(), script.to_string()]
    }

    #[cfg(unix)]
    #[test]
    fn capture_stdout_drains_output_larger_than_a_pipe_buffer() {
        // ~400 KiB: a child writing more than the 64 KiB pipe buffer must not deadlock.
        let script = "i=0; while [ $i -lt 4000 ]; do \
                      echo 0123456789012345678901234567890123456789012345678901234567890123456789012345678901234567890123456789; \
                      i=$((i + 1)); done";
        let output = capture_stdout(
            Path::new("/bin/sh"),
            &sh(script),
            Duration::from_mins(1),
            16 * 1024 * 1024,
        )
        .unwrap();
        assert_eq!(output.len(), 4000 * 101);
    }

    #[cfg(unix)]
    #[test]
    fn capture_stdout_reports_failures_timeouts_and_missing_programs() {
        let limit = 1024 * 1024;
        let failed = capture_stdout(
            Path::new("/bin/sh"),
            &sh("exit 3"),
            Duration::from_secs(30),
            limit,
        )
        .unwrap_err();
        assert!(failed.contains("failed"), "{failed}");

        let slow = capture_stdout(
            Path::new("/bin/sh"),
            &sh("sleep 30"),
            Duration::from_millis(200),
            limit,
        )
        .unwrap_err();
        assert!(slow.contains("timed out"), "{slow}");

        let missing = temp_dir().join("no-such-exporter");
        let absent = capture_stdout(&missing, &[], Duration::from_secs(5), limit).unwrap_err();
        assert!(absent.contains("cannot run"), "{absent}");
    }

    /// The real OS exporter on this host, where SACE has one (macOS / Windows CI runners).
    #[test]
    fn native_ca_pem_loads_roots_where_an_exporter_exists() {
        if native_ca_command(std::env::consts::OS, None).is_none() {
            assert!(native_ca_pem().is_err());
            return;
        }
        let pem = native_ca_pem().unwrap();
        assert!(roots_from_pem(&pem).is_some_and(|roots| !roots.is_empty()));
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
